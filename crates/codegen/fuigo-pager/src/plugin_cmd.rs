//! `fuigo plugin` CLI subcommand: manage plugins and marketplace sources.
//!
//! Follows the `memory_cmd.rs`, `sessions_cmd.rs`, and `worktree_cmd` pattern: clap args and handler logic co-located in a dedicated module.
//! The pager's `main.rs` dispatches here with a one-liner.
//!
//! Business logic lives in `fuigo_shell::plugin` and lower crates (`fuigo-agent`, `fuigo-plugin-marketplace`).
//! This module is a thin CLI wrapper: parse args, call ops, format output, emit telemetry.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::Subcommand;
use serde::Serialize;

use fuigo_agent::plugins::install_registry::{InstallKind, InstallRegistry};
use fuigo_agent::plugins::manifest::{ManifestLoadResult, PluginManifest, load_manifest};
use fuigo_plugin_marketplace::SourceKind;
use fuigo_plugin_marketplace::git::SourceCacheLease;
use fuigo_shell::plugin::{self, RepoUpdateOutcome, UninstallError};

// ── JSON output types ───────────────────────────────────────────────

/// Typed entry for `fuigo plugin list --json`.
/// The `status` field is the discriminator.
/// `"installed"` entries have repo and path fields, `"available"` entries have description and component fields.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum PluginEntry {
    Installed {
        name: String,
        repo_key: String,
        version: Option<String>,
        path: PathBuf,
        source: String,
        marketplace: Option<String>,
    },
    Available {
        name: String,
        version: Option<String>,
        description: Option<String>,
        marketplace: String,
        skill_count: usize,
        has_hooks: bool,
        has_agents: bool,
        has_mcp: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        components: Option<fuigo_hooks_plugins_types::PluginComponents>,
    },
}

/// Typed entry for `fuigo plugin marketplace list --json`.
#[derive(Serialize)]
struct MarketplaceSourceEntry {
    name: String,
    kind: String,
    source: MarketplaceSourceDetail,
    #[serde(rename = "gitUrl")]
    git_url: Option<String>,
    #[serde(rename = "gitRef")]
    git_ref: Option<String>,
    /// `user` or `managed`, from the source's provenance. There is no project tier.
    scope: &'static str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum MarketplaceSourceDetail {
    Git { url: String, branch: Option<String> },
    Local { path: PathBuf },
}

impl MarketplaceSourceDetail {
    fn kind(&self) -> &'static str {
        match self {
            Self::Git { .. } => "git",
            Self::Local { .. } => "local",
        }
    }
}

/// `--format` for the marketplace `list`; `--json` stays as the alias of `--format json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ListFormat {
    Text,
    Json,
}

// ── CLI arg definitions ─────────────────────────────────────────────

#[derive(Debug, clap::Args, Clone)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub command: PluginCommand,
}

#[derive(Debug, Subcommand, Clone)]
pub enum PluginCommand {
    /// List installed plugins
    List {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
        /// Include available plugins from marketplace sources. Requires --json.
        #[arg(long, requires = "json")]
        available: bool,
    },
    /// Install a plugin from a git URL or local path
    Install {
        /// Git URL, GitHub shorthand (user/repo), or local path.
        /// Supports @ref suffix (e.g. user/repo@v1.0) and #subdir.
        source: String,
        /// Trust the plugin immediately (skip confirmation prompt).
        #[arg(long)]
        trust: bool,
    },
    /// Uninstall an installed plugin by name
    #[command(visible_alias = "rm", visible_alias = "remove")]
    Uninstall {
        /// Plugin name (as shown by `fuigo plugin list`).
        name: String,
        /// Skip confirmation for multi-plugin repos.
        #[arg(long)]
        confirm: bool,
        /// Preserve the plugin's persistent data directory.
        #[arg(long)]
        keep_data: bool,
    },
    /// Update installed plugin(s)
    Update {
        /// Plugin name to update. Omit to update all.
        name: Option<String>,
    },
    /// Enable a disabled plugin
    Enable {
        /// Plugin name to enable.
        name: String,
    },
    /// Disable a plugin without uninstalling it
    Disable {
        /// Plugin name to disable.
        name: String,
    },
    /// Show a plugin's component inventory
    Details {
        /// Plugin name.
        name: String,
    },
    /// Validate a plugin manifest
    Validate {
        /// Path to plugin directory (default: current directory).
        #[arg(default_value = ".")]
        path: String,
    },
    /// Create a release git tag from the plugin's manifest version
    Tag {
        /// Path to plugin directory (default: current directory).
        #[arg(default_value = ".")]
        path: String,
        /// Push the tag to the remote after creating it.
        #[arg(long)]
        push: bool,
        /// Create the tag even if the working tree is dirty or tag exists.
        #[arg(long, short = 'f')]
        force: bool,
        /// Print what would be tagged without creating the tag.
        #[arg(long)]
        dry_run: bool,
    },
    /// Manage marketplace sources
    Marketplace(MarketplaceArgs),
}

#[derive(Debug, clap::Args, Clone)]
pub struct MarketplaceArgs {
    #[command(subcommand)]
    pub command: MarketplaceCommand,
}

#[derive(Debug, Subcommand, Clone)]
pub enum MarketplaceCommand {
    /// List configured marketplace sources and their plugins
    List {
        /// Emit machine-readable JSON output (alias of `--format json`).
        #[arg(long)]
        json: bool,
        /// Output format.
        #[arg(long, value_enum)]
        format: Option<ListFormat>,
    },
    /// Add a marketplace source (git URL, GitHub shorthand, or local path)
    Add {
        /// Git URL, GitHub shorthand (e.g. user/repo), or local directory path.
        url: String,
        /// Skip the reachability probe (e.g. for hosts only reachable on VPN).
        #[arg(long)]
        force: bool,
        /// Pin a git branch, tag or commit for the source.
        #[arg(long = "git-ref", value_name = "REF")]
        git_ref: Option<String>,
    },
    /// Remove a marketplace source and uninstall its plugins
    Remove {
        /// Name, git URL, or local path of the source to remove.
        source: String,
    },
    /// Refresh marketplace source(s) and sync git caches
    Update {
        /// Source name, git URL or local path to refresh. Omit to refresh all.
        name: Option<String>,
    },
}

// ── Helpers ─────────────────────────────────────────────────────────

fn kind_label(kind: &InstallKind) -> String {
    match kind {
        InstallKind::Git { url, .. } => format!("git: {url}"),
        InstallKind::Local { source_path, .. } => format!("local: {}", source_path.display()),
    }
}

fn print_component_summary(manifest: &PluginManifest, root: &Path) {
    let skills = manifest.skill_dirs(root);
    let commands = manifest.command_dirs(root);
    let agents = manifest.agent_dirs(root);
    let has_hooks = manifest.hooks_path(root).is_some() || manifest.inline_hooks().is_some();
    let has_mcp =
        manifest.mcp_config_path(root).is_some() || manifest.inline_mcp_servers().is_some();
    let has_lsp =
        manifest.lsp_config_path(root).is_some() || manifest.inline_lsp_servers().is_some();
    fuigo_tty_utils::cli_println!(
        "  components: {} skill dir(s), {} command dir(s), {} agent dir(s){}{}{}",
        skills.len(),
        commands.len(),
        agents.len(),
        if has_hooks { ", hooks" } else { "" },
        if has_mcp { ", MCP servers" } else { "" },
        if has_lsp { ", LSP servers" } else { "" },
    );
}

fn abbreviated_commit(c: Option<&str>) -> &str {
    c.map(|s| &s[..7.min(s.len())]).unwrap_or("?")
}

/// `subject` and `source_arg` may hold text from a project or the command line: both are scrubbed here, so a caller
/// cannot forget (pass them raw; do not pre-wrap).
fn trust_prompt(subject: &str, source_arg: &str) -> String {
    use fuigo_tty_utils::{scrub_unsafe_display_keep_text, untrusted};
    format!(
        "Installing {} requires confirmation.\n\
         Plugins can run hooks, MCP servers, and skills on your machine, so installation needs explicit trust.\n\
         \n\
         To proceed, re-run with --trust:\n  fuigo plugin install {} --trust",
        untrusted(scrub_unsafe_display_keep_text(subject)),
        untrusted(scrub_unsafe_display_keep_text(source_arg))
    )
}

// ── Top-level dispatch ──────────────────────────────────────────────

pub async fn run(args: PluginArgs) -> Result<()> {
    match args.command {
        PluginCommand::List { json, available } => cmd_list(json, available),
        PluginCommand::Install { source, trust } => cmd_install(&source, trust),
        PluginCommand::Uninstall {
            name,
            confirm,
            keep_data,
        } => cmd_uninstall(&name, confirm, keep_data),
        PluginCommand::Update { name } => cmd_update(name.as_deref()),
        PluginCommand::Enable { name } => cmd_enable(&name),
        PluginCommand::Disable { name } => cmd_disable(&name),
        PluginCommand::Details { name } => cmd_details(&name),
        PluginCommand::Validate { path } => cmd_validate(&path),
        PluginCommand::Tag {
            path,
            push,
            force,
            dry_run,
        } => cmd_tag(&path, push, force, dry_run),
        PluginCommand::Marketplace(mp) => run_marketplace(mp.command).await,
    }
}

// ── Plugin subcommands ──────────────────────────────────────────────

fn cmd_list(json: bool, available: bool) -> Result<()> {
    let registry = InstallRegistry::load();
    let repos = registry.list();

    if json {
        let mut entries = installed_plugins(&repos);
        if available {
            entries.extend(available_plugins(&registry));
        }
        fuigo_tty_utils::cli_println!("{}", serde_json::to_string_pretty(&entries)?);
    } else if repos.is_empty() {
        fuigo_tty_utils::cli_println!(
            "No plugins installed. Run `fuigo plugin install --help` to get started."
        );
    } else {
        for (repo_key, repo) in &repos {
            let mp = repo
                .marketplace
                .as_ref()
                .map(|mp| format!(" ({})", mp.source_display_name))
                .unwrap_or_default();
            let names: Vec<&str> = repo.plugins.keys().map(|s| s.as_str()).collect();
            fuigo_tty_utils::cli_println!(
                "  {}: {} [{}]{}",
                fuigo_tty_utils::untrusted(repo_key),
                fuigo_tty_utils::untrusted(names.join(", ")),
                fuigo_tty_utils::untrusted(kind_label(&repo.kind)),
                fuigo_tty_utils::untrusted(&mp)
            );
        }
    }
    Ok(())
}

fn installed_plugins(
    repos: &[(&str, &fuigo_agent::plugins::install_registry::InstalledRepo)],
) -> Vec<PluginEntry> {
    repos
        .iter()
        .flat_map(|(repo_key, repo)| {
            let source = match &repo.kind {
                InstallKind::Git { url, .. } => url.clone(),
                InstallKind::Local { source_path, .. } => source_path.display().to_string(),
            };
            let marketplace = repo
                .marketplace
                .as_ref()
                .map(|mp| mp.source_display_name.clone());
            repo.plugins
                .iter()
                .map(move |(name, plugin)| PluginEntry::Installed {
                    name: name.clone(),
                    repo_key: repo_key.to_string(),
                    version: plugin.version.clone(),
                    path: repo.path.clone(),
                    source: source.clone(),
                    marketplace: marketplace.clone(),
                })
        })
        .collect()
}

fn available_plugins(registry: &InstallRegistry) -> Vec<PluginEntry> {
    let config = fuigo_shell::config::load_effective_config()
        .ok()
        .unwrap_or(toml::Value::Table(toml::map::Map::new()));
    let mut sources = fuigo_plugin_marketplace::load_sources(&config);
    sources.extend(fuigo_plugin_marketplace::load_extra_sources_from_settings(
        &sources,
    ));

    let mut entries = Vec::new();
    for source in &sources {
        let identity = source_identity(source);
        let root = resolve_marketplace_root(source);
        let Some((root, lease)) = root else { continue };

        for plugin in fuigo_plugin_marketplace::scan_marketplace(&root).entries {
            let already_installed =
                fuigo_plugin_marketplace::installer::find_installed_marketplace_plugin(
                    registry,
                    &identity,
                    &plugin.relative_path,
                )
                .is_some();
            if already_installed {
                continue;
            }
            entries.push(PluginEntry::Available {
                name: plugin.name,
                version: plugin.version,
                description: plugin.description,
                marketplace: source.name.clone(),
                skill_count: plugin.skill_count,
                has_hooks: plugin.has_hooks,
                has_agents: plugin.has_agents,
                has_mcp: plugin.has_mcp,
                components: plugin.components,
            });
        }
        drop(lease);
    }
    entries
}

fn source_identity(source: &fuigo_plugin_marketplace::MarketplaceSource) -> String {
    match &source.kind {
        SourceKind::Git { url, .. } => url.clone(),
        SourceKind::Local { path } => path.display().to_string(),
    }
}

fn resolve_marketplace_root(
    source: &fuigo_plugin_marketplace::MarketplaceSource,
) -> Option<(std::path::PathBuf, Option<SourceCacheLease>)> {
    match &source.kind {
        SourceKind::Local { path } if path.is_dir() => Some((path.clone(), None)),
        SourceKind::Git { url, branch } => {
            let cache = fuigo_plugin_marketplace::git::default_cache_root();
            fuigo_plugin_marketplace::git::sync_source_cache_with_mode(
                url,
                branch.as_deref(),
                &cache,
                fuigo_plugin_marketplace::git::SyncMode::UseTtl,
            )
            .map(|lease| (lease.path.clone(), Some(lease)))
            .map_err(|e| tracing::warn!("failed to sync marketplace {url}: {e}"))
            .ok()
        }
        _ => None,
    }
}

fn install_kind(is_git: bool) -> fuigo_telemetry::events::InstallKind {
    if is_git {
        fuigo_telemetry::events::InstallKind::Git
    } else {
        fuigo_telemetry::events::InstallKind::Local
    }
}

fn log_plugin_installed(
    install_kind: fuigo_telemetry::events::InstallKind,
    success: bool,
    error_category: Option<String>,
) {
    fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::PluginInstalled {
        install_kind,
        success,
        trust: true,
        error_category,
    });
}

fn cmd_install(source: &str, trust: bool) -> Result<()> {
    if let Some(mref) = fuigo_plugin_marketplace::install_resolve::parse_marketplace_ref(source) {
        return cmd_install_marketplace(source, &mref, trust);
    }

    let cwd = std::env::current_dir().unwrap_or_default();

    if !trust {
        use fuigo_agent::plugins::git_install::{self, InstallSource};
        let subject = match git_install::parse_install_source(source, &cwd) {
            InstallSource::Git { url, .. } => format!("from git repo {url}"),
            InstallSource::Local { path, .. } => format!("from directory {}", path.display()),
        };
        fuigo_tty_utils::cli_eprintln!("{}", trust_prompt(&subject, source));
        std::process::exit(1);
    }

    match plugin::install_plugin(source, &cwd) {
        Ok(outcome) => {
            for w in &outcome.warnings {
                tracing::warn!("{w}");
            }
            log_plugin_installed(install_kind(!outcome.is_local), true, None);
            disable_on_engine_mismatch(&outcome.plugin_names);
            fuigo_tty_utils::cli_println!(
                "Installed {} plugin(s) from {}: {}",
                outcome.plugin_names.len(),
                fuigo_tty_utils::untrusted(source),
                fuigo_tty_utils::untrusted(outcome.plugin_names.join(", ")),
            );
            Ok(())
        }
        Err(e) => {
            let cat = plugin::classify_install_error(&e);
            // On failure we don't know the kind; default to Git (matches canonical).
            log_plugin_installed(fuigo_telemetry::events::InstallKind::Git, false, Some(cat));
            bail!("{e}");
        }
    }
}

fn cmd_install_marketplace(
    source: &str,
    mref: &fuigo_plugin_marketplace::install_resolve::MarketplaceRef,
    trust: bool,
) -> Result<()> {
    if !trust {
        let from = match &mref.qualifier {
            Some(qualifier) => match plugin::resolve_qualified_source_name(qualifier) {
                Ok(_display) => qualifier.clone(),
                Err(e) => bail!("{e}"),
            },
            None => match plugin::resolve_marketplace_source_name(&mref.name, None) {
                Ok(display) => display,
                Err(e) => bail!("{e}"),
            },
        };
        let subject = format!("\"{}\" from marketplace \"{}\"", mref.name, from);
        fuigo_tty_utils::cli_eprintln!("{}", trust_prompt(&subject, source));
        std::process::exit(1);
    }

    match plugin::install_marketplace_plugin(&mref.name, mref.qualifier.as_deref()) {
        Ok(outcome) => {
            for w in &outcome.warnings {
                tracing::warn!("{w}");
            }
            if outcome.already_installed {
                log_plugin_installed(
                    install_kind(outcome.source_is_git),
                    false,
                    Some("already_installed".to_string()),
                );
                let update_name = outcome
                    .plugin_names
                    .first()
                    .map(String::as_str)
                    .unwrap_or(&mref.name);
                fuigo_tty_utils::cli_println!(
                    "Plugin \"{}\" is already installed from {}. \
                     Run `fuigo plugin update {}` to update it.",
                    fuigo_tty_utils::untrusted(&mref.name),
                    fuigo_tty_utils::untrusted(&outcome.source_display_name),
                    fuigo_tty_utils::untrusted(update_name),
                );
                return Ok(());
            }
            log_plugin_installed(install_kind(outcome.source_is_git), true, None);
            disable_on_engine_mismatch(&outcome.plugin_names);
            if let Some(note) = &outcome.other_copies_note {
                fuigo_tty_utils::cli_println!("{}", fuigo_tty_utils::untrusted(note));
            }
            fuigo_tty_utils::cli_println!(
                "Installed {} plugin(s) from {}: {}",
                outcome.plugin_names.len(),
                fuigo_tty_utils::untrusted(&outcome.source_display_name),
                fuigo_tty_utils::untrusted(outcome.plugin_names.join(", ")),
            );
            Ok(())
        }
        Err(e) => {
            // On failure we don't know the kind; default to Git (matches canonical).
            log_plugin_installed(
                fuigo_telemetry::events::InstallKind::Git,
                false,
                Some(e.category()),
            );
            bail!("{e}");
        }
    }
}

/// Why the installed plugin `name` does not suit this Fuigo (`engines.fuigo`), or `None`.
fn plugin_engine_mismatch(registry: &InstallRegistry, name: &str) -> Option<String> {
    let (_, repo, _) = registry.find_plugin(name)?;
    let root = match repo.plugins.get(name).and_then(|p| p.subdir.as_deref()) {
        Some(sub) => repo.path.join(sub),
        None => repo.path.clone(),
    };
    let Ok(ManifestLoadResult::Found(manifest)) = load_manifest(&root) else {
        return None;
    };
    manifest.engine_mismatch(fuigo_version::VERSION)
}

/// A plugin outside its `engines.fuigo` range stays installed but is left disabled, with the reason printed.
fn disable_on_engine_mismatch(names: &[String]) {
    let registry = InstallRegistry::load();
    for name in names {
        let Some(reason) = plugin_engine_mismatch(&registry, name) else {
            continue;
        };
        if let Err(e) = fuigo_shell::config::add_disabled_plugin(name) {
            tracing::warn!("failed to disable {name}: {e}");
        }
        fuigo_tty_utils::cli_eprintln!(
            "Warning: plugin \"{0}\" {1}; installed but left disabled. Run `fuigo plugin enable {0}` to use it anyway.",
            fuigo_tty_utils::untrusted(name),
            fuigo_tty_utils::untrusted(&reason)
        );
    }
}

fn cmd_uninstall(name: &str, confirm: bool, keep_data: bool) -> Result<()> {
    match plugin::uninstall_plugin(name, confirm, keep_data) {
        Ok(outcome) => {
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::PluginUninstalled {
                confirmed: true,
                success: true,
            });
            let suffix = if keep_data { " (data preserved)" } else { "" };
            fuigo_tty_utils::cli_println!(
                "Uninstalled {} plugin(s): {}{suffix}",
                outcome.removed_plugins.len(),
                fuigo_tty_utils::untrusted(outcome.removed_plugins.join(", ")),
            );
            Ok(())
        }
        Err(UninstallError::NeedsConfirm {
            name,
            repo_key,
            other_plugins,
            total,
        }) => bail!(
            "Plugin \"{name}\" belongs to repo \"{repo_key}\" which also contains:\n\
             {}\n\n\
             Uninstalling will remove all {total} plugin(s). To proceed:\n\
               fuigo plugin uninstall {name} --confirm",
            other_plugins
                .iter()
                .map(|p| format!("  - {p}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Err(e @ UninstallError::NotFound { .. }) => bail!("{e}"),
    }
}

fn cmd_update(name: Option<&str>) -> Result<()> {
    let outcomes = plugin::update_plugins(name).map_err(|e| anyhow::anyhow!("{e}"))?;

    if outcomes.is_empty() {
        fuigo_tty_utils::cli_println!("No installed plugins to update.");
        return Ok(());
    }

    let mut failed = 0;
    for o in &outcomes {
        match o {
            RepoUpdateOutcome::Updated {
                repo_key,
                old_commit,
                new_commit,
            } => {
                fuigo_tty_utils::cli_println!(
                    "{}: updated ({} -> {})",
                    fuigo_tty_utils::untrusted(repo_key),
                    fuigo_tty_utils::untrusted(abbreviated_commit(old_commit.as_deref())),
                    fuigo_tty_utils::untrusted(abbreviated_commit(new_commit.as_deref())),
                );
            }
            RepoUpdateOutcome::AlreadyUpToDate { repo_key } => {
                fuigo_tty_utils::cli_println!(
                    "{}: already up to date",
                    fuigo_tty_utils::untrusted(repo_key)
                );
            }
            RepoUpdateOutcome::Pinned { repo_key, ref_name } => {
                fuigo_tty_utils::cli_println!(
                    "{}: pinned to {}, skipping",
                    fuigo_tty_utils::untrusted(repo_key),
                    fuigo_tty_utils::untrusted(ref_name)
                );
            }
            RepoUpdateOutcome::LiveLocal { repo_key } => {
                fuigo_tty_utils::cli_println!(
                    "{}: local symlink, already live",
                    fuigo_tty_utils::untrusted(repo_key)
                );
            }
            RepoUpdateOutcome::Failed { repo_key, error } => {
                failed += 1;
                fuigo_tty_utils::cli_eprintln!(
                    "{}: update failed: {}",
                    fuigo_tty_utils::untrusted(repo_key),
                    fuigo_tty_utils::untrusted(error)
                );
            }
        }
    }
    if failed > 0 {
        bail!("{failed} plugin repo(s) failed to update");
    }
    Ok(())
}

fn cmd_enable(name: &str) -> Result<()> {
    let registry = InstallRegistry::load();
    if registry.find_plugin(name).is_none() {
        bail!(
            "Plugin \"{name}\" not found.\n\
               Run `fuigo plugin list` to see installed plugins."
        );
    }
    // P169: managed marketplace policy refuses before either config write; under a restriction the bare name is
    // persisted as the one allowed install's full id.
    let target = fuigo_shell::plugin::plugin_enable_target(name)
        .map_err(|reason| anyhow::anyhow!(reason))?;
    if let Err(e) = fuigo_shell::config::remove_disabled_plugin(name) {
        tracing::warn!("failed to remove from disabled list: {e}");
    }
    fuigo_shell::config::add_enabled_plugin(&target)
        .map_err(|e| anyhow::anyhow!("Failed to enable plugin: {e}"))?;
    if let Some(reason) = plugin_engine_mismatch(&registry, name) {
        fuigo_tty_utils::cli_eprintln!(
            "Warning: plugin \"{}\" {}; enabling it anyway.",
            fuigo_tty_utils::untrusted(name),
            fuigo_tty_utils::untrusted(&reason)
        );
    }
    fuigo_tty_utils::cli_println!("Enabled plugin: {}", fuigo_tty_utils::untrusted(name));
    Ok(())
}

fn cmd_disable(name: &str) -> Result<()> {
    let registry = InstallRegistry::load();
    if registry.find_plugin(name).is_none() {
        bail!(
            "Plugin \"{name}\" not found.\n\
               Run `fuigo plugin list` to see installed plugins."
        );
    }
    if let Err(e) = fuigo_shell::config::remove_enabled_plugin(name) {
        tracing::warn!("failed to remove from enabled list: {e}");
    }
    fuigo_shell::config::add_disabled_plugin(name)
        .map_err(|e| anyhow::anyhow!("Failed to disable plugin: {e}"))?;
    fuigo_tty_utils::cli_println!("Disabled plugin: {}", fuigo_tty_utils::untrusted(name));
    Ok(())
}

fn cmd_details(name: &str) -> Result<()> {
    let registry = InstallRegistry::load();
    let (repo_key, repo, _) = registry.find_plugin(name).ok_or_else(|| {
        anyhow::anyhow!(
            "Plugin \"{name}\" not found.\n\
             Run `fuigo plugin list` to see installed plugins."
        )
    })?;

    let mp = repo
        .marketplace
        .as_ref()
        .map(|mp| format!("\n  source: {}", mp.source_display_name))
        .unwrap_or_default();

    fuigo_tty_utils::cli_println!("{}", fuigo_tty_utils::untrusted(repo_key));
    fuigo_tty_utils::cli_println!(
        "  path: {}",
        fuigo_tty_utils::untrusted(repo.path.display())
    );
    fuigo_tty_utils::cli_println!(
        "  kind: {}{}",
        fuigo_tty_utils::untrusted(kind_label(&repo.kind)),
        fuigo_tty_utils::untrusted(&mp)
    );
    fuigo_tty_utils::cli_println!(
        "  installed: {}",
        fuigo_tty_utils::untrusted(&repo.installed_at)
    );
    fuigo_tty_utils::cli_println!(
        "  updated: {}",
        fuigo_tty_utils::untrusted(&repo.updated_at)
    );
    fuigo_tty_utils::cli_println!("  plugins ({}):", repo.plugins.len());
    for (pname, p) in &repo.plugins {
        let ver = p
            .version
            .as_deref()
            .map(|v| format!(" v{v}"))
            .unwrap_or_default();
        let sub = p
            .subdir
            .as_deref()
            .map(|s| format!(" (subdir: {s})"))
            .unwrap_or_default();
        fuigo_tty_utils::cli_println!(
            "    {}{}{}",
            fuigo_tty_utils::untrusted(pname),
            fuigo_tty_utils::untrusted(&ver),
            fuigo_tty_utils::untrusted(&sub)
        );
    }

    if let Ok(ManifestLoadResult::Found(manifest)) = load_manifest(&repo.path) {
        if let Some(ref desc) = manifest.description {
            fuigo_tty_utils::cli_println!("  description: {}", fuigo_tty_utils::untrusted(desc));
        }
        print_component_summary(&manifest, &repo.path);
    }
    Ok(())
}

fn cmd_validate(path: &str) -> Result<()> {
    let root = PathBuf::from(path);
    if !root.is_dir() {
        bail!("Not a directory: {path}");
    }
    match load_manifest(&root) {
        Ok(ManifestLoadResult::Found(manifest)) => {
            manifest
                .validate()
                .map_err(|e| anyhow::anyhow!("Manifest validation failed: {e}"))?;
            fuigo_tty_utils::cli_println!("Plugin manifest is valid.");
            fuigo_tty_utils::cli_println!("  name: {}", fuigo_tty_utils::untrusted(&manifest.name));
            if let Some(ref v) = manifest.version {
                fuigo_tty_utils::cli_println!("  version: {}", fuigo_tty_utils::untrusted(v));
            }
            if let Some(ref d) = manifest.description {
                fuigo_tty_utils::cli_println!("  description: {}", fuigo_tty_utils::untrusted(d));
            }
            print_component_summary(&manifest, &root);
            Ok(())
        }
        Ok(ManifestLoadResult::NotFound) => {
            fuigo_tty_utils::cli_println!(
                "No plugin.json found. Fuigo discovers skills, agents, and hooks \
                 automatically from standard directories. A manifest is only needed \
                 for custom paths or metadata."
            );
            Ok(())
        }
        Err(e) => bail!("Failed to load manifest: {e}"),
    }
}

fn cmd_tag(path: &str, push: bool, force: bool, dry_run: bool) -> Result<()> {
    let root = PathBuf::from(path);
    if !root.is_dir() {
        bail!("Not a directory: {path}");
    }
    let version = match load_manifest(&root) {
        Ok(ManifestLoadResult::Found(m)) => m.version.ok_or_else(|| {
            anyhow::anyhow!(
                "No `version` field in plugin.json. Set a version to use `fuigo plugin tag`."
            )
        })?,
        Ok(ManifestLoadResult::NotFound) => bail!("No plugin.json found in {path}."),
        Err(e) => bail!("Failed to load manifest: {e}"),
    };

    let tag = format!(
        "v{}",
        version
            .strip_prefix('v')
            .or_else(|| version.strip_prefix('V'))
            .unwrap_or(&version)
    );

    if !force {
        // `fuigo plugin tag` is a command the user typed: git runs as typed (not judged).
        let mut status_cmd = fuigo_tty_utils::git_command_user_invoked(&root);
        let out = status_cmd.args(["status", "--porcelain"]).output()?;
        if !out.stdout.is_empty() {
            bail!("Working tree is dirty. Commit changes first, or use --force.");
        }
    }

    if dry_run {
        fuigo_tty_utils::cli_println!("Would create tag: {}", fuigo_tty_utils::untrusted(&tag));
        if push {
            fuigo_tty_utils::cli_println!("Would push tag to remote.");
        }
        return Ok(());
    }

    let mut cmd = fuigo_tty_utils::git_command_locking_user_invoked(&root);
    cmd.args(["tag", &tag]);
    if force {
        cmd.arg("--force");
    }
    let out = cmd.output()?;
    if !out.status.success() {
        bail!(
            "Failed to create tag: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fuigo_tty_utils::cli_println!("Created tag: {}", fuigo_tty_utils::untrusted(&tag));

    if push {
        let mut push_cmd = fuigo_tty_utils::git_command_locking_user_invoked(&root);
        push_cmd.args(["push", "origin", &tag]);
        if force {
            push_cmd.arg("--force");
        }
        let out = push_cmd.output()?;
        if !out.status.success() {
            bail!(
                "Failed to push tag: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        fuigo_tty_utils::cli_println!("Pushed tag {} to origin.", fuigo_tty_utils::untrusted(&tag));
    }
    Ok(())
}

// ── Marketplace subcommands ─────────────────────────────────────────

async fn run_marketplace(cmd: MarketplaceCommand) -> Result<()> {
    let config = fuigo_shell::config::load_effective_config()
        .ok()
        .unwrap_or(toml::Value::Table(toml::map::Map::new()));
    // The layers of the same read (`load_effective_config` records them), so provenance matches what was merged.
    let managed: Vec<toml::Value> = fuigo_shell::util::config::last_good_config_layers()
        .map(|l| vec![l.system_managed.clone(), l.managed.clone()])
        .unwrap_or_default();
    let managed: Vec<&toml::Value> = managed.iter().collect();
    let mut sources = fuigo_plugin_marketplace::load_sources_with_tiers(&config, &managed);
    sources.extend(fuigo_plugin_marketplace::load_extra_sources_from_settings(
        &sources,
    ));

    match cmd {
        MarketplaceCommand::List { json, format } => {
            marketplace_list(&sources, json || format == Some(ListFormat::Json))
        }
        MarketplaceCommand::Add {
            url,
            force,
            git_ref,
        } => marketplace_add(&sources, &url, force, git_ref.as_deref()),
        MarketplaceCommand::Remove { source } => marketplace_remove(&sources, &source),
        MarketplaceCommand::Update { name } => marketplace_update(&sources, name.as_deref()),
    }
}

fn marketplace_entries(
    sources: &[fuigo_plugin_marketplace::MarketplaceSource],
) -> Vec<MarketplaceSourceEntry> {
    sources
        .iter()
        .map(|s| {
            let detail = match &s.kind {
                SourceKind::Git { url, branch } => MarketplaceSourceDetail::Git {
                    url: url.clone(),
                    branch: branch.clone(),
                },
                SourceKind::Local { path } => MarketplaceSourceDetail::Local { path: path.clone() },
            };
            let (git_url, git_ref) = match &s.kind {
                SourceKind::Git { url, branch } => (Some(url.clone()), branch.clone()),
                SourceKind::Local { .. } => (None, None),
            };
            MarketplaceSourceEntry {
                name: s.name.clone(),
                kind: detail.kind().to_string(),
                source: detail,
                git_url,
                git_ref,
                scope: s.tier.as_str(),
            }
        })
        .collect()
}

fn marketplace_list(
    sources: &[fuigo_plugin_marketplace::MarketplaceSource],
    json: bool,
) -> Result<()> {
    if json {
        let entries = marketplace_entries(sources);
        fuigo_tty_utils::cli_println!("{}", serde_json::to_string_pretty(&entries)?);
    } else if sources.is_empty() {
        fuigo_tty_utils::cli_println!(
            "No marketplace sources configured.\n\
             Run `fuigo plugin marketplace add --help` to get started."
        );
    } else {
        for s in sources {
            let id = match &s.kind {
                SourceKind::Git { url, .. } => url.clone(),
                SourceKind::Local { path } => path.display().to_string(),
            };
            fuigo_tty_utils::cli_println!(
                "  {}: {}",
                fuigo_tty_utils::untrusted(&s.name),
                fuigo_tty_utils::untrusted(&id)
            );
        }
    }
    Ok(())
}

pub(crate) fn marketplace_add(
    sources: &[fuigo_plugin_marketplace::MarketplaceSource],
    url: &str,
    force: bool,
    git_ref: Option<&str>,
) -> Result<()> {
    use fuigo_shell::plugin::MarketplaceAddInput;

    let url = url.trim();
    if url.is_empty() {
        bail!("URL cannot be empty.");
    }

    let cwd = std::env::current_dir().unwrap_or_default();
    let input = plugin::classify_marketplace_add_input(url, &cwd);

    // Fail fast on missing local paths: otherwise a path input is stored as a git URL and only errors after network clone attempts
    if let MarketplaceAddInput::LocalPath(path) = &input
        && !path.is_dir()
    {
        bail!(
            "Local marketplace path not found (or is not a directory): {}",
            path.display()
        );
    }

    let identity = match &input {
        MarketplaceAddInput::GitUrl(u) => u.clone(),
        MarketplaceAddInput::LocalPath(p) => p.display().to_string(),
    };

    // Local paths never match the git-URL allowlist, so a restricted strictKnownMarketplaces policy blocks them; intentionally fail-closed
    let allowlist =
        &fuigo_workspace::permission::resolution::managed_settings().marketplace_allowlist;
    if let Some(reason) = allowlist.add_block_reason(&identity) {
        bail!("Marketplace source blocked: {reason}");
    }

    let already_configured = match &input {
        MarketplaceAddInput::GitUrl(git_url) => {
            let normalized = git_url.trim_end_matches(".git");
            sources.iter().any(|s| {
                matches!(&s.kind, SourceKind::Git { url: u, .. }
                    if u.trim_end_matches(".git") == normalized)
            })
        }
        MarketplaceAddInput::LocalPath(path) => sources
            .iter()
            .any(|s| matches!(&s.kind, SourceKind::Local { path: p } if p == path)),
    };
    if already_configured {
        bail!("Marketplace source already configured: {identity}");
    }

    if !force && let MarketplaceAddInput::GitUrl(git_url) = &input {
        fuigo_plugin_marketplace::git::probe_git_remote(git_url).map_err(|e| {
            anyhow::anyhow!(
                "{e}\nNot adding \"{url}\": it doesn't look like a reachable git repository. \
                 Re-run with --force to add it anyway (e.g. a host only reachable on VPN)."
            )
        })?;
    }

    let name = match &input {
        MarketplaceAddInput::GitUrl(u) => plugin::name_from_url(u),
        MarketplaceAddInput::LocalPath(p) => plugin::name_from_path(p),
    };
    let config_path = fuigo_config::fuigo_home().join(fuigo_config::USER_CONFIG_FILENAME);

    // The shared read-modify-write (`fuigo_config::fs_atomic::edit_locked`):
    // under the lock every writer of this file takes, renamed only over the
    // version read. This runs in the CLI process while a TUI may be editing the
    // same file, which is exactly the cross-process lost update the lock exists
    // to prevent. The closure may run more than once; it only edits text.
    edit_user_config(&config_path, |current| {
        // Only a missing file is empty; a hard read error must not become a
        // whole-file replacement.
        let content = match current.map(|b| std::str::from_utf8(b.unwrap_or_default())) {
            Ok(Ok(text)) => text,
            Ok(Err(_)) => {
                return Err(anyhow::anyhow!(
                    "refusing to edit {}: it could not be read (stream did not contain valid UTF-8)",
                    config_path.display()
                ));
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "refusing to edit {}: it could not be read ({e})",
                    config_path.display()
                ));
            }
        };
        let mut doc: toml_edit::DocumentMut = content
            .parse()
            .map_err(|e| anyhow::anyhow!("Failed to parse config.toml: {e}"))?;

        if doc.get("marketplace").is_none() {
            doc["marketplace"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        if doc["marketplace"].get("sources").is_none() {
            doc["marketplace"]["sources"] =
                toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
        }

        let sources = doc["marketplace"]["sources"]
            .as_array_of_tables_mut()
            .ok_or_else(|| anyhow::anyhow!("marketplace.sources is not an array of tables"))?;

        // Re-checked against the document read *under the lock*. The check further
        // up ran before the lock existed, so two concurrent identical adds both
        // passed it and then serialized into two identical entries.
        let duplicate = sources.iter().any(|t| match &input {
            MarketplaceAddInput::GitUrl(git_url) => t
                .get("git")
                .and_then(toml_edit::Item::as_str)
                .is_some_and(|u| u.trim_end_matches(".git") == git_url.trim_end_matches(".git")),
            MarketplaceAddInput::LocalPath(path) => t
                .get("path")
                .and_then(toml_edit::Item::as_str)
                .is_some_and(|p| std::path::Path::new(p) == path.as_path()),
        });
        if duplicate {
            bail!("Marketplace source already configured: {identity}");
        }

        let mut entry = toml_edit::Table::new();
        entry["name"] = toml_edit::value(&name);
        match &input {
            MarketplaceAddInput::GitUrl(git_url) => {
                entry["git"] = toml_edit::value(git_url);
                // The existing `branch` field holds any git ref (branch, tag or commit).
                if let Some(r) = git_ref {
                    entry["branch"] = toml_edit::value(r);
                }
            }
            MarketplaceAddInput::LocalPath(path) => {
                entry["path"] = toml_edit::value(path.display().to_string());
            }
        }
        sources.push(entry);
        Ok(fuigo_config::fs_atomic::Edit::Replace {
            contents: doc.to_string().into_bytes(),
            value: (),
        })
    })?;

    fuigo_tty_utils::cli_println!(
        "Added marketplace source: {} ({})",
        fuigo_tty_utils::untrusted(&name),
        fuigo_tty_utils::untrusted(&identity)
    );
    if git_ref.is_some() && matches!(input, MarketplaceAddInput::LocalPath(_)) {
        fuigo_tty_utils::cli_eprintln!("Warning: --git-ref only applies to git sources; ignored.");
    }
    let _ = warn_if_no_plugins(&fuigo_plugin_marketplace::MarketplaceSource {
        tier: Default::default(),
        name,
        kind: match input {
            MarketplaceAddInput::GitUrl(url) => SourceKind::Git {
                url,
                branch: git_ref.map(str::to_owned),
            },
            MarketplaceAddInput::LocalPath(path) => SourceKind::Local { path },
        },
    });
    Ok(())
}

/// A source with no plugins is kept (warn, don't refuse); say so and how to remove it.
fn warn_if_no_plugins(source: &fuigo_plugin_marketplace::MarketplaceSource) -> bool {
    let Some((root, lease)) = resolve_marketplace_root(source) else {
        fuigo_tty_utils::cli_eprintln!(
            "Warning: could not read plugins from \"{}\" now; the source was kept.",
            fuigo_tty_utils::untrusted(&source.name)
        );
        return false;
    };
    let empty = fuigo_plugin_marketplace::scan_marketplace(&root)
        .entries
        .is_empty();
    drop(lease);
    if empty {
        fuigo_tty_utils::cli_eprintln!(
            "Warning: \"{0}\" lists no plugins. The source was kept; to remove it run:\n  fuigo plugin marketplace remove {0}",
            fuigo_tty_utils::untrusted(&source.name)
        );
    }
    empty
}

/// Read-modify-write the user's `config.toml` through the shared helper
/// (`fuigo_config::fs_atomic::edit_locked`, on `config.toml.lock`): the temp is
/// synced outside the lock, renamed only over the version `edit` was given, and
/// removed on every failure. The replacement keeps the file's owner bits
/// (group/world dropped; `0600` for a new file), as `write_atomically` with
/// `replacement_mode(.., 0o600)` did.
fn edit_user_config<T>(
    config_path: &Path,
    edit: impl FnMut(fuigo_config::fs_atomic::Current<'_>) -> Result<fuigo_config::fs_atomic::Edit<T>>,
) -> Result<T> {
    use fuigo_config::fs_atomic::EditError;
    fuigo_config::fs_atomic::edit_locked(
        config_path,
        |bytes| fuigo_config::fs_atomic::stage_atomically_from_existing(config_path, bytes, 0o600),
        edit,
    )
    .map_err(|e| match e {
        EditError::Edit(e) => e,
        EditError::Lock(e) | EditError::Write(e) => e.into(),
    })
}

/// Resolve `remove` input to a source: exact name match first, then the same URL or path matching `marketplace add` uses.
fn find_removal_source<'a>(
    sources: &'a [fuigo_plugin_marketplace::MarketplaceSource],
    input: &str,
    cwd: &Path,
) -> Result<&'a fuigo_plugin_marketplace::MarketplaceSource, String> {
    let mut by_name = sources.iter().filter(|s| s.name == input);
    if let Some(first) = by_name.next() {
        if by_name.next().is_some() {
            let identities: Vec<String> = sources
                .iter()
                .filter(|s| s.name == input)
                .map(source_identity)
                .collect();
            return Err(format!(
                "Multiple sources are named \"{input}\"; remove by URL/path instead: {}",
                identities.join(", ")
            ));
        }
        return Ok(first);
    }

    let expanded = plugin::normalize_git_url(input);
    let norm = input.trim_end_matches(".git");
    let exp_norm = expanded.trim_end_matches(".git");
    // Loaded local sources carry expanded paths, so expand `~` and relative inputs the same way `marketplace add` does before comparing
    let local_input = match plugin::classify_marketplace_add_input(input, cwd) {
        fuigo_shell::plugin::MarketplaceAddInput::LocalPath(p) => Some(p),
        _ => None,
    };

    sources
        .iter()
        .find(|s| match &s.kind {
            SourceKind::Git { url: u, .. } => {
                let un = u.trim_end_matches(".git");
                un == norm || un == exp_norm
            }
            SourceKind::Local { path } => {
                path.display().to_string() == input
                    || local_input.as_ref().is_some_and(|p| p == path)
            }
        })
        .ok_or_else(|| {
            let names: Vec<&str> = sources.iter().map(|s| s.name.as_str()).collect();
            if names.is_empty() {
                format!("Marketplace source \"{input}\" not found; no sources are configured.")
            } else {
                format!(
                    "Marketplace source \"{input}\" not found. Configured sources: {}",
                    names.join(", ")
                )
            }
        })
}

fn marketplace_remove(
    sources: &[fuigo_plugin_marketplace::MarketplaceSource],
    name_or_url: &str,
) -> Result<()> {
    let input = name_or_url.trim();
    if input.is_empty() {
        bail!("Provide the source name, git URL, or local path to remove.");
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let source = find_removal_source(sources, input, &cwd).map_err(|e| anyhow::anyhow!("{e}"))?;

    let identity = source_identity(source);

    // Config first, plugins second. Uninstalling before the config edit meant a
    // lock failure left the source still configured with its plugins already
    // gone -- and the command printed "Removed marketplace source" anyway.
    let config_path = fuigo_config::fuigo_home().join(fuigo_config::USER_CONFIG_FILENAME);
    let mut removed_from_config = false;
    // The shared read-modify-write, as every other writer of this file does it.
    match edit_user_config(&config_path, |current| {
        let Ok(Some(bytes)) = current else {
            return Ok(fuigo_config::fs_atomic::Edit::Keep(false));
        };
        let Ok(content) = std::str::from_utf8(bytes) else {
            return Ok(fuigo_config::fs_atomic::Edit::Keep(false));
        };
        Ok(
            match plugin::remove_toml_marketplace_block(content, &identity) {
                Some(new) => fuigo_config::fs_atomic::Edit::Replace {
                    contents: new.into_bytes(),
                    value: true,
                },
                None => fuigo_config::fs_atomic::Edit::Keep(false),
            },
        )
    }) {
        Ok(removed) => removed_from_config = removed,
        Err(e) => tracing::warn!("failed to update config.toml: {e}"),
    }

    // Fallback: settings.json or known_marketplaces.json
    let removed_anywhere =
        removed_from_config || plugin::try_remove_source_from_json_files(&identity);
    if !removed_anywhere {
        fuigo_tty_utils::cli_eprintln!(
            "Warning: source was found but could not be removed from config files.\n\
             It may be defined in a managed or read-only settings file."
        );
    }

    // Refuse to uninstall when the source is still configured. Deleting the
    // plugins anyway would leave the user with a source that still lists them
    // and nothing on disk -- and the next sync would reinstall them, so the
    // command would appear to do nothing.
    if !removed_anywhere {
        bail!(
            "Refusing to uninstall plugins: {identity} could not be removed from any config file, \
             so it is still configured. Fix the config (or its permissions) and retry."
        );
    }
    let uninstalled = plugin::uninstall_marketplace_source_plugins(&identity);

    if uninstalled.is_empty() {
        fuigo_tty_utils::cli_println!(
            "Removed marketplace source: {} ({})",
            fuigo_tty_utils::untrusted(&source.name),
            fuigo_tty_utils::untrusted(&identity)
        );
    } else {
        fuigo_tty_utils::cli_println!(
            "Removed marketplace source and uninstalled {} plugin(s): {}",
            uninstalled.len(),
            fuigo_tty_utils::untrusted(uninstalled.join(", ")),
        );
    }
    Ok(())
}

fn marketplace_update(
    sources: &[fuigo_plugin_marketplace::MarketplaceSource],
    name: Option<&str>,
) -> Result<()> {
    marketplace_update_with_cache_root(
        sources,
        name,
        &fuigo_plugin_marketplace::git::default_cache_root(),
    )
}

fn marketplace_update_with_cache_root(
    sources: &[fuigo_plugin_marketplace::MarketplaceSource],
    name: Option<&str>,
    cache_root: &Path,
) -> Result<()> {
    let mut refreshed = 0;
    let mut errors = Vec::new();
    let mut name_matched = false;
    // Name, git URL or path: the same resolver `remove` uses.
    let wanted = match name {
        Some(filter) => match find_removal_source(
            sources,
            filter.trim(),
            &std::env::current_dir().unwrap_or_default(),
        ) {
            Ok(found) => Some(source_identity(found)),
            Err(e) => bail!("{e}"),
        },
        None => None,
    };

    for source in sources {
        if let Some(id) = &wanted {
            if source_identity(source) != *id {
                continue;
            }
            name_matched = true;
        }
        if let SourceKind::Git { url, branch } = &source.kind {
            // `fuigo plugin marketplace update` is a command the user typed: the fetch is not judged.
            match fuigo_plugin_marketplace::git::sync_source_cache_user_invoked(
                url,
                branch.as_deref(),
                cache_root,
                fuigo_plugin_marketplace::git::SyncMode::Force,
            )
            .map(|lease| lease.path.clone())
            {
                Ok(_) => {
                    fuigo_tty_utils::cli_println!(
                        "  {}: synced",
                        fuigo_tty_utils::untrusted(&source.name)
                    );
                    refreshed += 1;
                }
                Err(e) => {
                    fuigo_tty_utils::cli_eprintln!(
                        "  {}: update failed: {}",
                        fuigo_tty_utils::untrusted(&source.name),
                        fuigo_tty_utils::untrusted(&e)
                    );
                    errors.push(source.name.clone());
                }
            }
        }
    }

    if refreshed == 0 && errors.is_empty() {
        if let Some(filter) = name {
            if name_matched {
                fuigo_tty_utils::cli_println!(
                    "Source \"{}\" is local, nothing to sync.",
                    fuigo_tty_utils::untrusted(filter)
                );
            } else {
                bail!("Marketplace source \"{filter}\" not found.");
            }
        } else {
            fuigo_tty_utils::cli_println!("No marketplace sources configured.");
        }
    } else if errors.is_empty() {
        fuigo_tty_utils::cli_println!("Refreshed {refreshed} source(s).");
    } else {
        bail!(
            "Refreshed {refreshed} source(s); {} failed: {}",
            errors.len(),
            errors.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_plugin_marketplace::MarketplaceSource;

    fn removal_fixture() -> Vec<MarketplaceSource> {
        vec![
            MarketplaceSource {
                tier: Default::default(),
                name: "jira".into(),
                kind: SourceKind::Git {
                    url: "https://nova.example.com:4466/mcp/jira".into(),
                    branch: None,
                },
            },
            MarketplaceSource {
                tier: Default::default(),
                name: "official".into(),
                kind: SourceKind::Git {
                    url: "https://github.com/fuigo-org/plugin-marketplace.git".into(),
                    branch: None,
                },
            },
            MarketplaceSource {
                tier: Default::default(),
                name: "local".into(),
                kind: SourceKind::Local {
                    path: "/tmp/my-marketplace".into(),
                },
            },
        ]
    }

    #[test]
    fn find_removal_source_matches_by_name() {
        let sources = removal_fixture();
        let found = find_removal_source(&sources, "jira", Path::new("/")).unwrap();
        assert_eq!(found.name, "jira");
    }

    #[test]
    fn find_removal_source_matches_by_url_ignoring_git_suffix() {
        let sources = removal_fixture();
        let found = find_removal_source(
            &sources,
            "https://github.com/fuigo-org/plugin-marketplace",
            Path::new("/"),
        )
        .unwrap();
        assert_eq!(found.name, "official");
    }

    #[test]
    fn find_removal_source_matches_local_path() {
        let sources = removal_fixture();
        let found = find_removal_source(&sources, "/tmp/my-marketplace", Path::new("/")).unwrap();
        assert_eq!(found.name, "local");
    }

    #[test]
    fn find_removal_source_not_found_lists_names() {
        let sources = removal_fixture();
        let err = find_removal_source(&sources, "nope", Path::new("/")).unwrap_err();
        assert!(err.contains("\"nope\" not found"), "{err}");
        assert!(err.contains("jira, official, local"), "{err}");
    }

    #[test]
    fn find_removal_source_duplicate_names_require_url() {
        let mut sources = removal_fixture();
        sources.push(MarketplaceSource {
            tier: Default::default(),
            name: "jira".into(),
            kind: SourceKind::Git {
                url: "https://other.example.com/jira.git".into(),
                branch: None,
            },
        });
        let err = find_removal_source(&sources, "jira", Path::new("/")).unwrap_err();
        assert!(err.contains("Multiple sources are named \"jira\""), "{err}");
        assert!(
            err.contains("https://nova.example.com:4466/mcp/jira"),
            "{err}"
        );
        assert!(err.contains("https://other.example.com/jira.git"), "{err}");
    }

    #[test]
    fn trust_prompt_marketplace_has_no_error_framing() {
        let msg = trust_prompt(
            "\"sentry\" from marketplace \"Ferrox Labs Official\"",
            "sentry@fuigo-org/plugin-marketplace",
        );
        assert!(
            msg.starts_with(
                "Installing \"sentry\" from marketplace \"Ferrox Labs Official\" requires confirmation."
            ),
            "{msg}"
        );
        assert!(msg.contains("hooks, MCP servers, and skills"));
        assert!(msg.contains(
            "To proceed, re-run with --trust:\n  fuigo plugin install sentry@fuigo-org/plugin-marketplace --trust"
        ));
        assert!(!msg.contains("Error"));
        assert!(!msg.contains("Failed"));
        assert!(!msg.contains("Plugin source:"));
    }

    #[test]
    fn trust_prompt_scrubs_the_subject_itself() {
        let msg = trust_prompt(
            "from git repo x\x1b]0;t\x07\nInstalling forged",
            "u/r\x1b[2J",
        );
        assert!(!msg.contains('\x1b') && !msg.contains('\x07'), "{msg:?}");
        assert!(
            msg.starts_with(
                "Installing from git repo x ]0;t  Installing forged requires confirmation.\n"
            ),
            "{msg:?}"
        );
        assert!(
            msg.contains("fuigo plugin install u/r [2J --trust"),
            "{msg:?}"
        );
    }

    #[test]
    fn trust_prompt_git_and_local_subjects() {
        let git = trust_prompt("from git repo https://github.com/u/r", "u/r");
        assert!(
            git.starts_with(
                "Installing from git repo https://github.com/u/r requires confirmation."
            ),
            "{git}"
        );
        assert!(git.ends_with("  fuigo plugin install u/r --trust"), "{git}");
        let local = trust_prompt("from directory /tmp/p", "./p");
        assert!(
            local.starts_with("Installing from directory /tmp/p requires confirmation."),
            "{local}"
        );
    }

    #[test]
    fn marketplace_update_force_syncs_fresh_git_cache() {
        if !git_available() {
            fuigo_tty_utils::cli_eprintln!("skipping git-dependent test: git binary not available");
            return;
        }
        let remote = tempfile::tempdir().unwrap();
        init_remote_repo(remote.path());
        let cache_root = tempfile::tempdir().unwrap();
        let url = remote.path().to_string_lossy().to_string();
        let source = MarketplaceSource {
            tier: Default::default(),
            name: "test-marketplace".into(),
            kind: SourceKind::Git {
                url: url.clone(),
                branch: Some("main".into()),
            },
        };

        let cache_dir =
            fuigo_plugin_marketplace::git::sync_source_cache(&url, Some("main"), cache_root.path())
                .unwrap();
        let first_head = current_head(&cache_dir);
        add_commit(remote.path(), "second.txt", "second");

        marketplace_update_with_cache_root(&[source], None, cache_root.path()).unwrap();
        assert_ne!(current_head(&cache_dir), first_head);
    }

    // ── CLI/E (W-CLI M7) ────────────────────────────────────────────

    /// A git URL that refuses at once: no DNS, no network wait.
    const DEAD_GIT_URL: &str = "https://127.0.0.1:1/x.git";

    fn config_in(home: &Path) -> toml::Value {
        let text = std::fs::read_to_string(home.join(fuigo_config::USER_CONFIG_FILENAME)).unwrap();
        toml::from_str(&text).unwrap()
    }

    #[test]
    #[serial_test::serial(FUIGO_HOME)]
    fn marketplace_add_git_ref_pins() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _h = crate::test_util::EnvVarGuard::set("FUIGO_HOME", home.path());
        marketplace_add(&[], DEAD_GIT_URL, true, Some("v1.2.3")).unwrap();
        let v = config_in(home.path());
        let src = &v["marketplace"]["sources"][0];
        assert_eq!(src["git"].as_str(), Some(DEAD_GIT_URL));
        assert_eq!(src["branch"].as_str(), Some("v1.2.3"));
    }

    #[test]
    #[serial_test::serial(FUIGO_HOME)]
    fn marketplace_add_with_no_plugins_warns_and_keeps() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _h = crate::test_util::EnvVarGuard::set("FUIGO_HOME", home.path());
        let empty = tempfile::tempdir().unwrap();
        marketplace_add(&[], &empty.path().display().to_string(), false, None).unwrap();
        let v = config_in(home.path());
        assert_eq!(v["marketplace"]["sources"].as_array().unwrap().len(), 1);
        let source = MarketplaceSource {
            tier: Default::default(),
            name: "e".into(),
            kind: SourceKind::Local {
                path: empty.path().to_path_buf(),
            },
        };
        assert!(warn_if_no_plugins(&source), "an empty source must warn");
    }

    #[test]
    fn marketplace_update_failure_exits_1() {
        let cache = tempfile::tempdir().unwrap();
        let source = MarketplaceSource {
            tier: Default::default(),
            name: "dead".into(),
            kind: SourceKind::Git {
                url: DEAD_GIT_URL.into(),
                branch: None,
            },
        };
        // Matched by name, by URL, and by none: a failed sync is an Err (exit 1) every time.
        for pick in [None, Some("dead"), Some(DEAD_GIT_URL)] {
            let err = marketplace_update_with_cache_root(
                std::slice::from_ref(&source),
                pick,
                cache.path(),
            )
            .unwrap_err();
            assert!(err.to_string().contains("1 failed"), "{err}");
        }
    }

    #[test]
    #[allow(non_snake_case)] // the name W-CLI §8 fixes
    fn list_format_json_has_gitUrl_gitRef_scope() {
        let mut sources = removal_fixture();
        sources[0] = MarketplaceSource {
            tier: Default::default(),
            name: "pinned".into(),
            kind: SourceKind::Git {
                url: "https://example.com/p.git".into(),
                branch: Some("v2".into()),
            },
        };
        let v = serde_json::to_value(marketplace_entries(&sources)).unwrap();
        assert_eq!(v[0]["gitUrl"], "https://example.com/p.git");
        assert_eq!(v[0]["gitRef"], "v2");
        assert_eq!(v[0]["scope"], "user");
        sources[1].tier = fuigo_plugin_marketplace::SourceTier::Managed;
        let v = serde_json::to_value(marketplace_entries(&sources)).unwrap();
        assert_eq!(v[1]["scope"], "managed");
        assert_eq!(v[2]["gitUrl"], serde_json::Value::Null);
        assert_eq!(v[0]["kind"], "git");
    }

    #[test]
    #[serial_test::serial(FUIGO_HOME)]
    fn git_missing_error_says_install_git() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _h = crate::test_util::EnvVarGuard::set("FUIGO_HOME", home.path());
        let _g = crate::test_util::EnvVarGuard::set("GIT_BIN_PATH", "/nonexistent/no-git");
        let err = plugin::install_plugin(DEAD_GIT_URL, Path::new("/"))
            .err()
            .expect("no git binary must fail the install");
        assert!(
            err.to_string()
                .contains("git is not installed. Install git, then restart Fuigo."),
            "{err}"
        );
    }

    #[test]
    #[serial_test::serial(FUIGO_HOME)]
    fn engines_mismatch_installs_disabled_with_reason() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _h = crate::test_util::EnvVarGuard::set("FUIGO_HOME", home.path());
        let src = tempfile::tempdir().unwrap();
        std::fs::write(
            src.path().join("plugin.json"),
            r#"{"name":"engine-gated","engines":{"fuigo":">=999.0.0"}}"#,
        )
        .unwrap();
        cmd_install(&src.path().display().to_string(), true).unwrap();
        // Installed...
        assert!(
            InstallRegistry::load()
                .find_plugin("engine-gated")
                .is_some()
        );
        // ...and left disabled.
        let v = config_in(home.path());
        assert!(
            v.to_string().contains("engine-gated") && v.to_string().contains("disabled"),
            "{v}"
        );
        let reg = InstallRegistry::load();
        assert!(
            plugin_engine_mismatch(&reg, "engine-gated")
                .unwrap()
                .contains(">=999.0.0")
        );
    }

    fn init_remote_repo(path: &Path) {
        run_git(path, &["init", "--initial-branch", "main"]);
        run_git(path, &["config", "user.email", "test@example.com"]);
        run_git(path, &["config", "user.name", "Test User"]);
        add_commit(path, "file.txt", "initial");
    }

    fn add_commit(repo: &Path, file: &str, contents: &str) {
        std::fs::write(repo.join(file), contents).unwrap();
        run_git(repo, &["add", file]);
        run_git(repo, &["commit", "-m", file]);
    }

    fn current_head(repo: &Path) -> String {
        let output = fuigo_tty_utils::git_command()
            .current_dir(repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn git_available() -> bool {
        let git_bin = std::env::var("GIT_BIN_PATH").unwrap_or_else(|_| "git".to_string());
        std::process::Command::new(git_bin)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let git_bin = std::env::var("GIT_BIN_PATH").unwrap_or_else(|_| "git".to_string());
        let output = std::process::Command::new(git_bin)
            .current_dir(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
