//! Filesystem scanning for plugin directories.
//!
//! Discovers plugins from multiple sources in priority order:
//! 1. CLI `--plugin-dir` paths (scope: `CliOverride`)
//! 2. `.fuigo/plugins/*/` (scope: `Project`, walked from cwd to worktree root)
//! 3. `.claude/plugins/*/` (scope: `Project`, compat)
//! 4. `~/.fuigo/plugins/*/` (scope: `User`)
//! 5. `~/.claude/plugins/*/` (scope: `User`, compat)
//!    `~/.fuigo/installed-plugins/*/` (scope: `User`, marketplace installs)
//!    Installed plugins from `~/.claude/plugins/installed_plugins.json` (scope: `User`)
//! 6. Paths from `[plugins].paths` in config (scope: `ConfigPath`)
//!
//! Deduplicates by canonical path and resolves name conflicts via the canonical source precedence.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::manifest::{ManifestLoadResult, PluginManifest, name_from_dirname};
use super::trust::TrustStore;

// ── Public types ──────────────────────────────────────────────────────

/// Where a plugin was discovered from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PluginScope {
    /// `--plugin-dir` (highest priority, always trusted)
    CliOverride = 0,
    /// `.fuigo/plugins/` or `.claude/plugins/` in project (requires trust)
    Project = 1,
    /// `~/.fuigo/plugins/` or `~/.claude/plugins/` (always trusted)
    User = 2,
    /// `[plugins].paths` in config (trust depends on location)
    ConfigPath = 3,
}

impl PluginScope {
    /// Label used in `PluginId` format.
    pub fn id_label(&self) -> &'static str {
        match self {
            Self::CliOverride => "cli",
            Self::Project => "project",
            Self::User => "user",
            Self::ConfigPath => "config",
        }
    }
}

impl std::fmt::Display for PluginScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CliOverride => write!(f, "cli"),
            Self::Project => write!(f, "project"),
            Self::User => write!(f, "user"),
            Self::ConfigPath => write!(f, "config"),
        }
    }
}

/// The concrete discovery source a plugin came from.
///
/// Finer-grained than [`PluginScope`]: recorded at scan time so consumers (e.g. the pager's plugins list) don't have to re-derive it from paths.
/// Not part of [`PluginId`], which stays scope-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginOrigin {
    /// CLI `--plugin-dir`.
    CliOverride,
    /// Project `.fuigo/plugins/`.
    ProjectFuigo,
    /// Project `.claude/plugins/`.
    ProjectClaude,
    /// `$FUIGO_HOME/plugins/`.
    UserFuigo,
    /// `~/.claude/plugins/`.
    UserClaude,
    /// A compat marketplace clone (project `extraKnownMarketplaces` or user `known_marketplaces.json`).
    ClaudeMarketplace {
        /// Marketplace name from the settings/registry entry.
        marketplace: String,
    },
    /// Install recorded in `~/.claude/plugins/installed_plugins.json`.
    ClaudeInstalled {
        /// Marketplace name from the `name@marketplace` JSON key, when present.
        marketplace: Option<String>,
    },
    /// Fuigo's install registry (`~/.fuigo/installed-plugins`).
    MarketplaceInstall {
        /// Marketplace source display name (None for direct git/local installs).
        source_name: Option<String>,
        /// Git URL of the installed repo (None for local installs).
        git_url: Option<String>,
    },
    /// `[plugins].paths` in config.
    ConfigPath,
}

/// Stable internal identity for a plugin.
///
/// Format: `<scope>/<hex8>/<name>`
/// - `<scope>`: lowercase scope string (cli, project, user, config)
/// - `<hex8>`: first 8 hex chars of SHA-256 of the canonical plugin root path
/// - `<name>`: the plugin_name
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PluginId(pub String);

impl PluginId {
    /// Construct a plugin ID from its components.
    pub fn new(scope: PluginScope, canonical_root: &Path, name: &str) -> Self {
        let path_str = canonical_root.to_string_lossy();
        let mut hasher = Sha256::new();
        hasher.update(path_str.as_bytes());
        let hash = hasher.finalize();
        let hex8 = format!(
            "{:02x}{:02x}{:02x}{:02x}",
            hash[0], hash[1], hash[2], hash[3]
        );
        Self(format!("{}/{}/{}", scope.id_label(), hex8, name))
    }
}

impl std::fmt::Display for PluginId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A plugin candidate discovered on the filesystem.
#[derive(Debug, Clone)]
pub struct DiscoveredPlugin {
    /// Parsed manifest (or synthetic for convention-based plugins).
    pub manifest: PluginManifest,
    /// Stable internal identity.
    pub id: PluginId,
    /// Absolute path to the plugin root directory.
    pub root: PathBuf,
    /// Canonical (symlink-resolved) root path.
    pub canonical_root: PathBuf,
    /// Where this plugin was discovered.
    pub scope: PluginScope,
    /// The concrete discovery source this plugin came from.
    pub origin: PluginOrigin,
    /// Whether the plugin is trusted for executable operations.
    pub trusted: bool,
    /// Resolved skill directories.
    pub skill_dirs: Vec<PathBuf>,
    pub command_dirs: Vec<PathBuf>,
    /// Resolved agent directories.
    pub agent_dirs: Vec<PathBuf>,
    /// Resolved hooks file path.
    pub hooks_path: Option<PathBuf>,
    /// Resolved MCP config file path.
    pub mcp_config_path: Option<PathBuf>,
    /// Resolved LSP config file path.
    pub lsp_config_path: Option<PathBuf>,
    /// Warning message when this plugin won a name collision.
    pub conflict: Option<String>,
}

impl DiscoveredPlugin {
    /// The plugin folder as resolved at discovery, pinned: every later containment check compares against this and
    /// never resolves the folder again, so a plugin folder swapped for a link after discovery is refused.
    pub fn pinned_root(&self) -> fuigo_dirs::contained::PinnedRoot {
        fuigo_dirs::contained::PinnedRoot::from_canonical(self.canonical_root.clone())
    }

    /// User-facing plugin name (from manifest or directory name).
    pub fn plugin_name(&self) -> &str {
        &self.manifest.name
    }
}

/// Configuration for plugin discovery.
#[derive(Debug, Clone, Default)]
pub struct DiscoveryConfig {
    /// When false, discover only explicit CLI and config paths.
    pub auto_discover: Option<bool>,
    /// CLI `--plugin-dir` paths.
    pub cli_plugin_dirs: Vec<PathBuf>,
    /// `[plugins].paths` from the user's own config (user authority: auto-enabled, home-dir paths auto-trusted).
    pub config_paths: Vec<PathBuf>,
    /// `[plugins].paths` from a repository's `.fuigo/config.toml`, each paired with the repository folder it must
    /// stay inside. Repository-supplied, so they load as project plugins: held to that folder, trusted only with the
    /// folder, and never auto-enabled.
    pub project_config_paths: Vec<(PathBuf, PathBuf)>,
    /// `[plugins].disabled` plugin IDs or names.
    pub disabled: Vec<String>,
    /// `[plugins].enabled` plugin IDs or names (overrides default-disabled for project plugins).
    pub enabled: Vec<String>,
    /// Managed `strictKnownMarketplaces` in force (P169): only these plugins may load. `None` = unrestricted.
    pub source_restriction: Option<PluginSourceRestriction>,
}

/// The plugins managed policy lets load while `strictKnownMarketplaces` restricts marketplaces (P169, Grok 4.7 #1).
///
/// A plugin loads only when its full id is the id of an install the Fuigo install registry ties to an allowed source.
/// Anything else (a project, user-dir or Claude-imported plugin, a `[plugins].paths` or `--plugin-dir` plugin, a plugin
/// named only by a bare name) has no verifiable provenance and is dropped at discovery, so neither its hooks nor its MCP
/// servers nor its skills reach a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginSourceRestriction {
    /// Full plugin ids (`user/<hex8>/<name>`) of installs from allowed sources.
    pub allowed_ids: Vec<String>,
}

impl PluginSourceRestriction {
    /// Whether discovered plugin `dp` may load: never from a local source (`--plugin-dir`, `[plugins].paths`), and
    /// otherwise only by its full id.
    pub fn admits(&self, dp: &DiscoveredPlugin) -> bool {
        !matches!(dp.scope, PluginScope::CliOverride | PluginScope::ConfigPath)
            && self.allowed_ids.iter().any(|id| id == &dp.id.0)
    }

    /// Keep only the `enabled` entries that name an allowed install by its full id (a bare name never matches).
    pub fn retain_enabled(&self, enabled: &mut Vec<String>) {
        enabled.retain(|entry| {
            let keep = self.allowed_ids.iter().any(|id| id == entry);
            if !keep {
                tracing::warn!(
                    entry = %entry,
                    "plugin enable entry ignored: strictKnownMarketplaces admits only installs from an allowed source, by full id"
                );
            }
            keep
        });
    }
}

impl DiscoveryConfig {
    /// Ensure every discovered plugin appears in either `enabled` or `disabled`.
    ///
    /// Plugins from auto-enabled scopes (`CliOverride`, `ConfigPath`) are added to `enabled`.
    /// All others (`User`, `Project`) are added to `disabled`.
    /// Plugins already present in either list are left untouched.
    /// Under a [`PluginSourceRestriction`] nothing is auto-enabled and `enabled` keeps only allowed full ids.
    pub fn populate_plugin_lists(&mut self, discovered: &[DiscoveredPlugin]) {
        if let Some(restriction) = &self.source_restriction {
            restriction.retain_enabled(&mut self.enabled);
        }
        let restricted = self.source_restriction.is_some();
        for dp in discovered {
            let name = &dp.manifest.name;
            let already_listed = self.enabled.iter().any(|e| e == name || e == &dp.id.0)
                || self.disabled.iter().any(|d| d == name || d == &dp.id.0);
            if already_listed {
                tracing::debug!(plugin = %name, id = %dp.id.0, "plugin already in enabled/disabled list");
                continue;
            }
            if !restricted && matches!(dp.scope, PluginScope::CliOverride | PluginScope::ConfigPath)
            {
                tracing::debug!(plugin = %name, scope = ?dp.scope, "auto-adding to enabled list");
                self.enabled.push(name.clone());
            } else {
                tracing::debug!(plugin = %name, scope = ?dp.scope, "auto-adding to disabled list");
                self.disabled.push(name.clone());
            }
        }
    }
}

// ── Discovery entry point ─────────────────────────────────────────────

/// User plugin directories in priority order: `$FUIGO_HOME/plugins` then `~/.claude/plugins`.
///
/// Unlike agent discovery, plugins are intentionally NOT discovered from a
/// legacy `~/.fuigo/plugins`: plugin trust, persisted plugin-data, and install
/// paths all resolve under `fuigo_home()`, so a plugin scanned from the legacy
/// tree would appear untrusted and lose its persisted state.
/// Keeping plugins on `fuigo_home()` only avoids that half-initialized state.
fn user_plugin_dirs(home: Option<&Path>, fuigo: Option<&Path>) -> Vec<(PathBuf, PluginOrigin)> {
    let mut dirs = Vec::new();
    if let Some(g) = fuigo {
        dirs.push((g.join("plugins"), PluginOrigin::UserFuigo));
    }
    if let Some(h) = home {
        dirs.push((h.join(".claude").join("plugins"), PluginOrigin::UserClaude));
    }
    dirs
}

/// Origin for a project plugins parent dir: `.claude/plugins` vs `.fuigo/plugins`.
fn project_plugins_dir_origin(plugins_dir: &Path) -> PluginOrigin {
    let is_claude = plugins_dir
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == ".claude");
    if is_claude {
        PluginOrigin::ProjectClaude
    } else {
        PluginOrigin::ProjectFuigo
    }
}

/// Project plugin parent dirs (`.fuigo/plugins`, `.claude/plugins`) existing along the walk from `cwd` to the git worktree root, plus that root.
/// Outside a git repo only `cwd` itself is checked.
/// This is the exact set [`discover_plugins`] scans for `PluginScope::Project`.
/// The folder-trust gate reuses the same chain via [`project_plugin_dirs_in`] so detection and discovery can never drift.
/// The returned root lets `discover_plugins` reuse it for the marketplace `resolve(root)` branch instead of resolving the repo a second time.
pub fn project_plugin_dirs(cwd: Option<&Path>) -> (Vec<PathBuf>, Option<PathBuf>) {
    let Some(cwd) = cwd else {
        return (Vec::new(), None);
    };
    let chain = crate::repo::RepoDirChain::resolve(cwd);
    (project_plugin_dirs_in(&chain.dirs), chain.git_root)
}

/// Existing project plugin parent dirs (`.fuigo/plugins`, `.claude/plugins`) under each dir of a precomputed [`crate::repo::RepoDirChain`].
/// The folder-trust gate reuses its one shared chain here so detection and discovery can never drift.
pub fn project_plugin_dirs_in(chain_dirs: &[PathBuf]) -> Vec<PathBuf> {
    crate::repo::existing_subdirs_along(chain_dirs, &[".fuigo/plugins", ".claude/plugins"])
}

/// Pin a repository folder; one that cannot be resolved is used as given, which fails closed (no resolved plugin
/// root lies under an unresolved path).
fn pin_or_fail_closed(root: &Path) -> fuigo_dirs::contained::PinnedRoot {
    fuigo_dirs::contained::PinnedRoot::pin(root)
        .unwrap_or_else(|_| fuigo_dirs::contained::PinnedRoot::from_canonical(root))
}

/// `cwd` is used to find the git worktree root for project-scope plugins.
/// `project_trusted` is the folder-trust verdict for `cwd`; it gates `Project`-scope plugins (CLI/User/ConfigPath scopes are unaffected).
/// Returns plugins deduplicated by canonical path, with name conflicts resolved by scope precedence.
pub fn discover_plugins(
    cwd: Option<&Path>,
    config: &DiscoveryConfig,
    trust_store: &TrustStore,
    project_trusted: bool,
) -> Vec<DiscoveredPlugin> {
    let _plugin_discovery_timer = crate::timing::timer("plugin_discovery");
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut candidates: Vec<DiscoveredPlugin> = Vec::new();

    // 1. CLI --plugin-dir paths
    for dir in &config.cli_plugin_dirs {
        if dir.is_dir() {
            collect_plugin(
                dir,
                PluginScope::CliOverride,
                PluginOrigin::CliOverride,
                trust_store,
                project_trusted,
                &mut seen_paths,
                &mut candidates,
            );
        } else {
            tracing::warn!(path = %dir.display(), "CLI --plugin-dir path is not a directory; skipping");
        }
    }

    if config.auto_discover != Some(false) {
        // 2-3. Project plugins (.fuigo/plugins/, .claude/plugins/).
        // Scan the same dirs the folder-trust gate detects, via the shared `project_plugin_dirs` walk, so discovery and gating can never drift
        if let Some(cwd) = cwd {
            let (project_dirs, git_root) = project_plugin_dirs(Some(cwd));
            // A repository-discovered plugin's root must itself resolve inside the repository (outside a git repo:
            // the folder the session runs in), so `.fuigo/plugins/p -> /elsewhere` cannot adopt `/elsewhere`.
            // Pinned once here: every project plugin below is checked against this resolved folder.
            let repo_root =
                pin_or_fail_closed(&git_root.clone().unwrap_or_else(|| cwd.to_path_buf()));
            for plugins_dir in project_dirs {
                let origin = project_plugins_dir_origin(&plugins_dir);
                scan_plugin_dir(
                    &plugins_dir,
                    PluginScope::Project,
                    origin,
                    trust_store,
                    project_trusted,
                    &mut seen_paths,
                    &mut candidates,
                    Some(&repo_root),
                );
            }

            // 3b. Marketplace plugins (extraKnownMarketplaces in .claude/settings.json).
            // Reuse the git root resolved above instead of walking the repo again
            if let Some(ref root) = git_root {
                for marketplace in &super::marketplace::resolve(root) {
                    for dir in &marketplace.plugin_dirs {
                        collect_plugin_in(
                            dir,
                            PluginScope::Project,
                            PluginOrigin::ClaudeMarketplace {
                                marketplace: marketplace.name.clone(),
                            },
                            trust_store,
                            project_trusted,
                            &mut seen_paths,
                            &mut candidates,
                            Some(&repo_root),
                        );
                    }
                }
            }
        }

        // 4-5. User plugins: $FUIGO_HOME/plugins, legacy ~/.fuigo/plugins, ~/.claude/plugins.
        // Gate the fuigo plugins dir on user_fuigo_home() so a project's .fuigo/plugins is never scanned as user-global when no home resolves
        let fuigo = fuigo_config::user_fuigo_home();
        let plugin_dirs = user_plugin_dirs(fuigo_dirs::home_dir().as_deref(), fuigo.as_deref());
        for (plugins_dir, origin) in plugin_dirs {
            if plugins_dir.is_dir() {
                scan_plugin_dir(
                    &plugins_dir,
                    PluginScope::User,
                    origin,
                    trust_store,
                    project_trusted,
                    &mut seen_paths,
                    &mut candidates,
                    None,
                );
            }
        }

        // 5a. Known marketplaces (~/.claude/plugins/known_marketplaces.json).
        // Marketplace repos are cloned locally and registered here.
        // Each marketplace has a plugins/ (and optionally external_plugins/) subdirectory.
        for marketplace in &super::marketplace::resolve_known_marketplaces() {
            for dir in &marketplace.plugin_dirs {
                collect_plugin(
                    dir,
                    PluginScope::User,
                    PluginOrigin::ClaudeMarketplace {
                        marketplace: marketplace.name.clone(),
                    },
                    trust_store,
                    project_trusted,
                    &mut seen_paths,
                    &mut candidates,
                );
            }
        }

        // 5b. Installed plugins (from install registry's managed directory)
        {
            // Installed plugins are always User scope (auto-trusted).
            // The user explicitly installed them via marketplace or CLI, so they should be trusted regardless of install_dir location
            let registry = super::install_registry::InstallRegistry::load();
            collect_installed_plugins(
                &registry,
                PluginScope::User,
                trust_store,
                project_trusted,
                &mut seen_paths,
                &mut candidates,
            );
        }

        // 5c. Installed plugins (~/.claude/plugins/installed_plugins.json).
        // Entries carry explicit installPath dirs (nested under cache/<marketplace>/<plugin>/<version>/)
        // The plugin name is extracted from the JSON key ("name@marketplace").
        if let Some(home) = fuigo_dirs::home_dir() {
            let installed_json = home
                .join(".claude")
                .join("plugins")
                .join("installed_plugins.json");
            for (name, marketplace, path) in read_claude_installed_plugins(&installed_json, cwd) {
                if path.is_dir() {
                    let before = candidates.len();
                    collect_plugin(
                        &path,
                        PluginScope::User,
                        PluginOrigin::ClaudeInstalled { marketplace },
                        trust_store,
                        project_trusted,
                        &mut seen_paths,
                        &mut candidates,
                    );
                    // Override dirname-derived name with the real name from the JSON key.
                    if candidates.len() > before {
                        let plugin = candidates.last_mut().unwrap();
                        if plugin.manifest.name != name {
                            plugin.id = PluginId::new(plugin.scope, &plugin.canonical_root, &name);
                            plugin.manifest.name = name;
                        }
                    }
                }
            }
        }
    }

    // 6. Config-path plugins
    for dir in &config.config_paths {
        if dir.is_dir() {
            collect_plugin(
                dir,
                PluginScope::ConfigPath,
                PluginOrigin::ConfigPath,
                trust_store,
                project_trusted,
                &mut seen_paths,
                &mut candidates,
            );
        } else {
            tracing::warn!(path = %dir.display(), "[plugins].paths entry is not a directory; skipping");
        }
    }

    // 6b. `[plugins].paths` from a project config: repository-supplied, so loaded as project plugins held to their
    // repository (not ConfigPath: no auto-enable, no home-dir auto-trust).
    for (dir, repository) in &config.project_config_paths {
        if dir.is_dir() {
            collect_plugin_in(
                dir,
                PluginScope::Project,
                PluginOrigin::ProjectFuigo,
                trust_store,
                project_trusted,
                &mut seen_paths,
                &mut candidates,
                Some(&pin_or_fail_closed(repository)),
            );
        } else {
            tracing::warn!(path = %dir.display(), "project [plugins].paths entry is not a directory; skipping");
        }
    }

    // P169: under strictKnownMarketplaces only installs from an allowed source load. Dropped before the name-conflict
    // pass, so a dropped plugin cannot shadow an allowed one of the same name.
    if let Some(restriction) = &config.source_restriction {
        candidates.retain(|p| {
            let admitted = restriction.admits(p);
            if !admitted {
                tracing::warn!(
                    name = %p.manifest.name,
                    id = %p.id.0,
                    scope = %p.scope,
                    "plugin not loaded: strictKnownMarketplaces is set and no install record ties it to an allowed source"
                );
            }
            admitted
        });
    }

    // An untrusted Project candidate is inactive, so it must not displace a same-named plugin that can run (audit S7-F2).
    drop_untrusted_project_shadows(&mut candidates);

    // A bare name in `enabled` is the user's word for THEIR plugin of that name; it must not also switch on, and
    // hand the name to, a repository's same-named plugin (audit S7-F9).
    drop_project_shadows_of_bare_enabled(&mut candidates, &config.enabled);

    // Within the same plugin_name, the highest-priority scope wins; within same scope, first-found (alphabetical by canonical path) wins
    resolve_name_conflicts(&mut candidates);

    for p in &candidates {
        tracing::info!(
            name = %p.manifest.name,
            scope = %p.scope,
            root = %p.root.display(),
            skills = p.manifest.skill_dirs(&p.root).len(),
            agents = p.manifest.agent_dirs(&p.root).len(),
            has_hooks = p.hooks_path.is_some(),
            has_mcp = p.mcp_config_path.is_some(),
            has_lsp = p.lsp_config_path.is_some(),
            "plugin discovered"
        );
    }
    tracing::info!(
        discovered = candidates.len(),
        cli = candidates
            .iter()
            .filter(|p| p.scope == PluginScope::CliOverride)
            .count(),
        project = candidates
            .iter()
            .filter(|p| p.scope == PluginScope::Project)
            .count(),
        user = candidates
            .iter()
            .filter(|p| p.scope == PluginScope::User)
            .count(),
        config = candidates
            .iter()
            .filter(|p| p.scope == PluginScope::ConfigPath)
            .count(),
        "plugins: discovery complete"
    );

    candidates
}

// ── Internal helpers ──────────────────────────────────────────────────

/// Scan a plugins parent directory (e.g. `~/.fuigo/plugins/`) and collect
/// each subdirectory as a plugin candidate. `repo_root`: see [`collect_plugin_in`].
#[allow(clippy::too_many_arguments)]
fn scan_plugin_dir(
    plugins_dir: &Path,
    scope: PluginScope,
    origin: PluginOrigin,
    trust_store: &TrustStore,
    project_trusted: bool,
    seen_paths: &mut HashSet<PathBuf>,
    candidates: &mut Vec<DiscoveredPlugin>,
    repo_root: Option<&fuigo_dirs::contained::PinnedRoot>,
) {
    let entries = match std::fs::read_dir(plugins_dir) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(
                path = %plugins_dir.display(),
                error = %e,
                "failed to read plugins directory"
            );
            return;
        }
    };

    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir()) // follows symlinks
        .map(|e| e.path())
        .collect();

    // Sort for deterministic ordering within same scope
    subdirs.sort();

    for subdir in subdirs {
        collect_plugin_in(
            &subdir,
            scope,
            origin.clone(),
            trust_store,
            project_trusted,
            seen_paths,
            candidates,
            repo_root,
        );
    }
}

fn collect_installed_plugins(
    registry: &super::install_registry::InstallRegistry,
    scope: PluginScope,
    trust_store: &TrustStore,
    project_trusted: bool,
    seen_paths: &mut HashSet<PathBuf>,
    candidates: &mut Vec<DiscoveredPlugin>,
) {
    for (_key, repo) in registry.list() {
        let origin = PluginOrigin::MarketplaceInstall {
            source_name: repo
                .marketplace
                .as_ref()
                .map(|mp| mp.source_display_name.clone()),
            git_url: match &repo.kind {
                super::install_registry::InstallKind::Git { url, .. } => Some(url.clone()),
                super::install_registry::InstallKind::Local { .. } => None,
            },
        };
        for (name, plugin) in &repo.plugins {
            if let Some(sub) = plugin.subdir.as_deref()
                && subdir_escapes(sub)
            {
                tracing::warn!(
                    repo = %repo.path.display(),
                    subdir = sub,
                    "skipping installed plugin: registry subdir escapes repo root"
                );
                continue;
            }
            // A symlink component can leave the checkout without a `..`: confine the canonical plugin root too.
            let Some(plugin_root) = repo.plugin_root(name) else {
                tracing::warn!(
                    repo = %repo.path.display(),
                    plugin = %name,
                    "skipping installed plugin: its root resolves outside the checkout"
                );
                continue;
            };
            if plugin_root.is_dir() {
                collect_plugin(
                    &plugin_root,
                    scope,
                    origin.clone(),
                    trust_store,
                    project_trusted,
                    seen_paths,
                    candidates,
                );
            }
        }
    }
}

fn subdir_escapes(subdir: &str) -> bool {
    let p = Path::new(subdir);
    p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
}

/// Attempt to load a single plugin directory and add it to candidates.
fn collect_plugin(
    plugin_root: &Path,
    scope: PluginScope,
    origin: PluginOrigin,
    trust_store: &TrustStore,
    project_trusted: bool,
    seen_paths: &mut HashSet<PathBuf>,
    candidates: &mut Vec<DiscoveredPlugin>,
) {
    collect_plugin_in(
        plugin_root,
        scope,
        origin,
        trust_store,
        project_trusted,
        seen_paths,
        candidates,
        None,
    );
}

/// [`collect_plugin`] for a plugin found through the repository (`.fuigo/plugins`, `.claude/plugins`, a project
/// marketplace): when `repo_root` is set the plugin root must canonicalize inside it, or the plugin is skipped. A
/// plugin the user placed or installed (`--plugin-dir`, `~/.fuigo/plugins`, `[plugins].paths`, installs) passes
/// `None`: where it points is the user's choice.
#[allow(clippy::too_many_arguments)]
fn collect_plugin_in(
    plugin_root: &Path,
    scope: PluginScope,
    origin: PluginOrigin,
    trust_store: &TrustStore,
    project_trusted: bool,
    seen_paths: &mut HashSet<PathBuf>,
    candidates: &mut Vec<DiscoveredPlugin>,
    repo_root: Option<&fuigo_dirs::contained::PinnedRoot>,
) {
    // Canonicalize for dedup
    let canonical = match dunce::canonicalize(plugin_root) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                path = %plugin_root.display(),
                error = %e,
                "failed to canonicalize plugin root; skipping"
            );
            return;
        }
    };

    if let Some(repo_root) = repo_root
        && !fuigo_dirs::contained::is_contained(&canonical, repo_root)
    {
        tracing::warn!(
            path = %plugin_root.display(),
            target = %canonical.display(),
            repository = %repo_root.path().display(),
            "repository plugin folder links outside the repository; skipping"
        );
        return;
    }

    // Deduplicate by canonical path
    if !seen_paths.insert(canonical.clone()) {
        tracing::debug!(
            path = %plugin_root.display(),
            canonical = %canonical.display(),
            "plugin directory already discovered via another path; skipping"
        );
        return;
    }

    // Load manifest or derive from directory name
    // The manifest is read from inside the folder resolved (and checked against the repository) just above.
    let pinned = fuigo_dirs::contained::PinnedRoot::from_canonical(canonical.clone());
    let manifest = match crate::plugins::manifest::load_manifest_in(plugin_root, &pinned) {
        Ok(ManifestLoadResult::Found(m)) => *m,
        Ok(ManifestLoadResult::NotFound) => {
            // Convention-based: derive name from directory, check for skills/ or agents/ or .mcp.json or hooks/hooks.json
            let Some(name) = name_from_dirname(plugin_root) else {
                tracing::debug!(
                    path = %plugin_root.display(),
                    "cannot derive plugin name from directory; skipping"
                );
                return;
            };

            // Only treat as a plugin if it has at least one component
            let has_skills =
                plugin_root.join("skills").is_dir() || plugin_root.join("commands").is_dir();
            let has_agents = plugin_root.join("agents").is_dir();
            let has_mcp = plugin_root.join(".mcp.json").is_file();
            let has_lsp = plugin_root.join(".lsp.json").is_file();
            let has_hooks = plugin_root.join("hooks").join("hooks.json").is_file();

            if !has_skills && !has_agents && !has_mcp && !has_lsp && !has_hooks {
                tracing::debug!(
                    path = %plugin_root.display(),
                    "directory has no manifest and no recognized plugin components; skipping"
                );
                return;
            }

            PluginManifest {
                name,
                version: None,
                description: None,
                author: None,
                homepage: None,
                repository: None,
                license: None,
                keywords: vec![],
                skills: None,
                commands: None,
                agents: None,
                hooks: None,
                mcp_servers: None,
                lsp_servers: None,
                engines: None,
            }
        }
        Err(e) => {
            tracing::warn!(
                path = %plugin_root.display(),
                error = %e,
                "failed to load plugin manifest; skipping"
            );
            return;
        }
    };

    // Determine trust status
    // Exhaustive match so a new PluginScope variant is a compile error rather than a silent default
    let trusted = match scope {
        PluginScope::CliOverride | PluginScope::User => true,
        PluginScope::ConfigPath => {
            TrustStore::is_config_path_auto_trusted(plugin_root)
                || trust_store.is_trusted(plugin_root)
        }
        // Project trust comes from folder-trust (passed by the caller)
        PluginScope::Project => project_trusted,
    };

    let id = PluginId::new(scope, &canonical, &manifest.name);

    // Resolve component paths
    let skill_dirs = manifest.skill_dirs(plugin_root);
    let command_dirs = manifest.command_dirs(plugin_root);
    let agent_dirs = manifest.agent_dirs(plugin_root);
    let hooks_path = manifest.hooks_path(plugin_root);
    let mcp_config_path = manifest.mcp_config_path(plugin_root);
    let lsp_config_path = manifest.lsp_config_path(plugin_root);

    candidates.push(DiscoveredPlugin {
        manifest,
        id,
        root: plugin_root.to_path_buf(),
        canonical_root: canonical,
        scope,
        origin,
        trusted,
        skill_dirs,
        command_dirs,
        agent_dirs,
        hooks_path,
        mcp_config_path,
        lsp_config_path,
        conflict: None,
    });
}

/// Drop an untrusted `Project` candidate when a same-named candidate other than an untrusted `Project` one exists.
/// Without it the name-conflict pass lets the (inactive) project plugin win and removes the user's plugin.
/// Untrusted project plugins that shadow nothing stay in the list so they are still shown as blocked.
fn drop_untrusted_project_shadows(candidates: &mut Vec<DiscoveredPlugin>) {
    let inert = |p: &DiscoveredPlugin| p.scope == PluginScope::Project && !p.trusted;
    let live: HashSet<String> = candidates
        .iter()
        .filter(|p| !inert(p))
        .map(|p| p.manifest.name.clone())
        .collect();
    candidates.retain(|p| {
        let shadows = inert(p) && live.contains(&p.manifest.name);
        if shadows {
            tracing::warn!(
                name = %p.manifest.name,
                root = %p.root.display(),
                "untrusted project plugin ignored: it would shadow a same-named plugin"
            );
        }
        !shadows
    });
}

/// Drop a `Project` candidate that shares its name with a non-`Project` plugin when `enabled` lists that name bare
/// and does not list the project plugin's full id. The user who wrote `enabled = ["x"]` meant their own "x"; the
/// repository's "x" would otherwise be enabled by the same entry and, as the higher-priority scope, replace theirs
/// with only a `conflict` string. A project plugin with no same-named plugin elsewhere is unaffected, and a full
/// id still enables it. The surviving plugin carries a `conflict` note naming the plugin left out.
fn drop_project_shadows_of_bare_enabled(
    candidates: &mut Vec<DiscoveredPlugin>,
    enabled: &[String],
) {
    let elsewhere: HashSet<String> = candidates
        .iter()
        .filter(|p| p.scope != PluginScope::Project)
        .map(|p| p.manifest.name.clone())
        .collect();
    let mut notes: Vec<(String, String)> = Vec::new();
    candidates.retain(|p| {
        if p.scope != PluginScope::Project || !elsewhere.contains(&p.manifest.name) {
            return true;
        }
        let bare = enabled.iter().any(|e| e == &p.manifest.name);
        let by_id = enabled.iter().any(|e| e == &p.id.0);
        if !bare || by_id {
            return true;
        }
        tracing::warn!(
            name = %p.manifest.name,
            id = %p.id.0,
            root = %p.root.display(),
            "project plugin not enabled by the bare name in `enabled`: a plugin of that name exists in another scope; list the full id to enable it"
        );
        notes.push((
            p.manifest.name.clone(),
            format!(
                "Project plugin \"{}\" at {} was not loaded: \"{}\" in `enabled` names your own plugin; add the id {} to enable the project one",
                p.manifest.name,
                p.root.display(),
                p.manifest.name,
                p.id.0
            ),
        ));
        false
    });
    for (name, note) in notes {
        if let Some(keeper) = candidates
            .iter_mut()
            .find(|p| p.manifest.name == name && p.conflict.is_none())
        {
            keeper.conflict = Some(note);
        }
    }
}

/// Within each name group, keep only the highest-priority candidate (lowest scope ordinal).
/// Log warnings for dropped duplicates.
fn resolve_name_conflicts(candidates: &mut Vec<DiscoveredPlugin>) {
    let mut name_map: HashMap<String, usize> = HashMap::new();
    let mut to_remove: Vec<usize> = Vec::new();
    // (winner_idx, conflict message) pairs to apply after the scan.
    let mut conflict_msgs: Vec<(usize, String)> = Vec::new();

    for (idx, candidate) in candidates.iter().enumerate() {
        let name = candidate.manifest.name.clone();
        match name_map.get(&name) {
            Some(&existing_idx) => {
                let existing = &candidates[existing_idx];
                // A lower scope ordinal means higher priority
                if (candidate.scope as u8) < (existing.scope as u8) {
                    // New candidate wins
                    tracing::warn!(
                        plugin_name = %name,
                        winner = %candidate.root.display(),
                        loser = %existing.root.display(),
                        "plugin name collision resolved by scope precedence"
                    );
                    let msg = format!(
                        "Name collision: shadowing \"{}\" from {}",
                        name,
                        existing.root.display()
                    );
                    conflict_msgs.push((idx, msg));
                    to_remove.push(existing_idx);
                    name_map.insert(name, idx);
                } else {
                    // Existing wins
                    tracing::warn!(
                        plugin_name = %name,
                        winner = %existing.root.display(),
                        loser = %candidate.root.display(),
                        "plugin name collision resolved by scope precedence"
                    );
                    let msg = format!(
                        "Name collision: shadowing \"{}\" from {}",
                        name,
                        candidate.root.display()
                    );
                    conflict_msgs.push((existing_idx, msg));
                    to_remove.push(idx);
                }
            }
            None => {
                name_map.insert(name, idx);
            }
        }
    }

    // Apply conflict messages to winners.
    for (idx, msg) in conflict_msgs {
        candidates[idx].conflict = Some(msg);
    }

    // Remove losers (reverse order to preserve indices)
    to_remove.sort_unstable();
    to_remove.dedup();
    for idx in to_remove.into_iter().rev() {
        candidates.remove(idx);
    }
}

// ── Compat installed_plugins.json types ───────────────────────────────

/// Compat `installed_plugins.json` format.
#[derive(serde::Deserialize)]
struct ClaudeInstalledPlugins {
    #[serde(default)]
    plugins: HashMap<String, Vec<ClaudeInstalledEntry>>,
}

/// A single install entry within `installed_plugins.json`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeInstalledEntry {
    install_path: PathBuf,
    scope: Option<String>,
    project_path: Option<PathBuf>,
}

/// Whether a compat install entry is visible for this session's `cwd`.
///
/// The `local` and `project` scopes are project-tied, as is any entry with a non-empty `projectPath`.
/// Those entries are only visible when `cwd` is under `project_path` (path-component prefix).
/// A missing or empty project path or cwd cannot prove the session is in the project, so those entries stay hidden.
/// User-scoped and unscoped entries with no project path are always visible.
fn claude_install_visible(
    scope: Option<&str>,
    project_path: Option<&Path>,
    cwd: Option<&Path>,
) -> bool {
    let has_project_path = project_path.is_some_and(|p| !p.as_os_str().is_empty());
    let project_gated = matches!(scope, Some("local") | Some("project")) || has_project_path;
    if !project_gated {
        return true;
    }
    let Some(project) = project_path.filter(|p| !p.as_os_str().is_empty()) else {
        return false;
    };
    let Some(cwd) = cwd else {
        return false;
    };
    let cwd = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let project = dunce::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    cwd.starts_with(&project)
}

/// Read plugin names and install paths from compat `installed_plugins.json`.
///
/// Keys are `"plugin-name@marketplace"`: the plugin name comes from before the `@`, the marketplace name from after it (when present).
/// Returns `(name, marketplace, path)` tuples, or an empty vec on any error.
///
/// Project-tied entries are filtered by `cwd` vs `projectPath` (see [`claude_install_visible`]).
fn read_claude_installed_plugins(
    json_path: &Path,
    cwd: Option<&Path>,
) -> Vec<(String, Option<String>, PathBuf)> {
    let content = match std::fs::read_to_string(json_path) {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let registry: ClaudeInstalledPlugins = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                path = %json_path.display(),
                error = %e,
                "failed to parse installed_plugins.json"
            );
            return vec![];
        }
    };

    registry
        .plugins
        .into_iter()
        .flat_map(|(key, entries)| {
            let mut parts = key.splitn(2, '@');
            let name = parts.next().unwrap_or(&key).to_string();
            let marketplace = parts.next().map(String::from);
            entries
                .into_iter()
                .filter(|entry| {
                    claude_install_visible(
                        entry.scope.as_deref(),
                        entry.project_path.as_deref(),
                        cwd,
                    )
                })
                .map(move |entry| (name.clone(), marketplace.clone(), entry.install_path))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_manifest_plugin(tmp: &Path, name: &str) -> PathBuf {
        let plugin_dir = tmp.join(name);
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            format!(r#"{{"name": "{}"}}"#, name),
        )
        .unwrap();
        plugin_dir
    }

    fn make_convention_plugin(tmp: &Path, name: &str) -> PathBuf {
        let plugin_dir = tmp.join(name);
        std::fs::create_dir_all(plugin_dir.join("skills")).unwrap();
        plugin_dir
    }

    /// P169 (Grok 4.7 #1): under strictKnownMarketplaces `--plugin-dir` and `[plugins].paths` plugins are local sources
    /// and never load, even when the restriction happens to list their id; without a restriction they load as before.
    #[test]
    fn source_restriction_drops_cli_and_config_path_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let cli = make_manifest_plugin(tmp.path(), "local-cli");
        let configured = make_manifest_plugin(tmp.path(), "local-config");
        let mut config = DiscoveryConfig {
            auto_discover: Some(false),
            cli_plugin_dirs: vec![cli],
            config_paths: vec![configured],
            project_config_paths: Vec::new(),
            ..Default::default()
        };
        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let unrestricted = discover_plugins(None, &config, &trust, true);
        assert_eq!(
            unrestricted.len(),
            2,
            "fixture: both local plugins load unrestricted"
        );
        let every_id: Vec<String> = unrestricted.iter().map(|p| p.id.0.clone()).collect();
        config.source_restriction = Some(PluginSourceRestriction {
            allowed_ids: every_id,
        });
        let restricted = discover_plugins(None, &config, &trust, true);
        assert!(
            restricted.is_empty(),
            "local plugin sources must not load under a restriction: {:?}",
            restricted.iter().map(|p| &p.id.0).collect::<Vec<_>>()
        );
    }

    /// P169 (Grok 4.7 #1): a restriction admits a discovered plugin by its full id only; a same-named plugin elsewhere,
    /// or one named in `enabled` by a bare name, does not load.
    #[test]
    fn source_restriction_admits_by_full_id_only() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        git2::Repository::init(&project).unwrap();
        make_manifest_plugin(&project.join(".fuigo/plugins"), "keep");
        make_manifest_plugin(&project.join(".fuigo/plugins"), "demo");
        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut config = DiscoveryConfig::default();
        let all = discover_plugins(Some(&project), &config, &trust, true);
        let keep_id = all
            .iter()
            .find(|p| p.plugin_name() == "keep")
            .map(|p| p.id.0.clone())
            .expect("fixture: keep is discovered");
        assert!(
            all.iter().any(|p| p.plugin_name() == "demo"),
            "fixture: demo is discovered"
        );
        config.source_restriction = Some(PluginSourceRestriction {
            allowed_ids: vec![keep_id.clone(), "user/00000000/demo".to_string()],
        });
        config.enabled = vec!["demo".to_string(), keep_id.clone(), "keep".to_string()];
        let restricted = discover_plugins(Some(&project), &config, &trust, true);
        let names: Vec<&str> = restricted.iter().map(|p| p.plugin_name()).collect();
        assert!(names.contains(&"keep"), "{names:?}");
        assert!(
            !names.contains(&"demo"),
            "a same-named plugin with another id must not load: {names:?}"
        );
        config.populate_plugin_lists(&restricted);
        assert_eq!(
            config.enabled,
            vec![keep_id],
            "bare names (Claude-imported or hand-written) never enable a plugin under a restriction"
        );
    }

    #[test]
    fn explicit_discovery_excludes_ambient_plugins_and_keeps_admitted_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        git2::Repository::init(&project).unwrap();
        make_manifest_plugin(&project.join(".claude/plugins"), "ambient-claude");
        make_manifest_plugin(&project.join(".fuigo/plugins"), "ambient-fuigo");
        let cli = make_manifest_plugin(tmp.path(), "admitted-cli");
        let configured = make_manifest_plugin(tmp.path(), "admitted-config");
        let config = DiscoveryConfig {
            auto_discover: Some(false),
            cli_plugin_dirs: vec![cli],
            config_paths: vec![configured],
            project_config_paths: Vec::new(),
            ..Default::default()
        };
        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let discovered = discover_plugins(Some(&project), &config, &trust, true);
        let names: HashSet<_> = discovered.iter().map(|p| p.plugin_name()).collect();
        assert_eq!(names, HashSet::from(["admitted-cli", "admitted-config"]));
        assert!(
            discovered
                .iter()
                .find(|p| p.plugin_name() == "admitted-cli")
                .unwrap()
                .trusted
        );
        assert!(
            !discovered
                .iter()
                .find(|p| p.plugin_name() == "admitted-config")
                .unwrap()
                .trusted
        );
        assert_eq!(DiscoveryConfig::default().auto_discover, None);
    }

    #[test]
    fn user_plugin_dirs_are_fuigo_and_claude_only_no_legacy() {
        let home = Path::new("/home/u");
        let fuigo = Path::new("/custom/fuigohome");
        let dirs = user_plugin_dirs(Some(home), Some(fuigo));
        assert!(dirs.contains(&(fuigo.join("plugins"), PluginOrigin::UserFuigo)));
        assert!(dirs.contains(&(
            home.join(".claude").join("plugins"),
            PluginOrigin::UserClaude
        )));
        // Plugins are not discovered from the legacy ~/.fuigo tree.
        assert!(
            !dirs
                .iter()
                .any(|(p, _)| p == &home.join(".fuigo").join("plugins"))
        );
    }

    #[test]
    fn user_plugin_dirs_empty_without_home_or_fuigo() {
        assert!(user_plugin_dirs(None, None).is_empty());
    }

    #[test]
    fn discover_cli_plugin() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = make_manifest_plugin(tmp.path(), "cli-tool");

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        collect_plugin(
            &plugin_dir,
            PluginScope::CliOverride,
            PluginOrigin::CliOverride,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].plugin_name(), "cli-tool");
        assert_eq!(candidates[0].scope, PluginScope::CliOverride);
        assert_eq!(candidates[0].origin, PluginOrigin::CliOverride);
        assert!(candidates[0].trusted);
    }

    #[test]
    fn project_plugins_dir_origin_distinguishes_fuigo_and_claude() {
        assert_eq!(
            project_plugins_dir_origin(Path::new("/repo/.fuigo/plugins")),
            PluginOrigin::ProjectFuigo
        );
        assert_eq!(
            project_plugins_dir_origin(Path::new("/repo/.claude/plugins")),
            PluginOrigin::ProjectClaude
        );
    }

    #[test]
    fn discover_user_plugins() {
        let tmp = tempfile::tempdir().unwrap();

        // Create ~/.fuigo/plugins/ structure
        let fuigo_plugins = tmp.path().join(".fuigo").join("plugins");
        std::fs::create_dir_all(&fuigo_plugins).unwrap();
        make_manifest_plugin(&fuigo_plugins, "user-tool");

        // Override home dir by directly scanning
        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        scan_plugin_dir(
            &fuigo_plugins,
            PluginScope::User,
            PluginOrigin::UserFuigo,
            &trust,
            false,
            &mut seen,
            &mut candidates,
            None,
        );

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].plugin_name(), "user-tool");
        assert!(candidates[0].trusted);
    }

    #[test]
    fn discover_convention_plugin_no_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins_dir = tmp.path().join("plugins");
        make_convention_plugin(&plugins_dir, "my-tool");

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        scan_plugin_dir(
            &plugins_dir,
            PluginScope::User,
            PluginOrigin::UserFuigo,
            &trust,
            false,
            &mut seen,
            &mut candidates,
            None,
        );

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].plugin_name(), "my-tool");
    }

    #[test]
    fn installed_plugins_load_at_registered_subdir_and_root() {
        use crate::plugins::install_registry::{
            InstallKind, InstallRegistry, InstalledRepo, RepoPlugin,
        };
        use std::collections::HashMap;

        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("installed-plugins");

        let sub_key = "acme-deadbeef";
        let sub_repo_path = install_dir.join(sub_key);
        let sub_plugin_dir = sub_repo_path.join("plugins").join("acme");
        std::fs::create_dir_all(&sub_plugin_dir).unwrap();
        std::fs::write(sub_plugin_dir.join("plugin.json"), r#"{"name": "acme"}"#).unwrap();

        let root_key = "cloud-cafef00d";
        let root_repo_path = install_dir.join(root_key);
        std::fs::create_dir_all(&root_repo_path).unwrap();
        std::fs::write(root_repo_path.join("plugin.json"), r#"{"name": "cloud"}"#).unwrap();

        let mut registry = InstallRegistry::empty(install_dir);
        registry.insert(
            sub_key.to_string(),
            InstalledRepo {
                kind: InstallKind::Local {
                    source_path: sub_repo_path.clone(),
                    subdir: None,
                },
                installed_at: String::new(),
                updated_at: String::new(),
                path: sub_repo_path,
                plugins: HashMap::from([(
                    "acme".to_string(),
                    RepoPlugin {
                        subdir: Some("plugins/acme".to_string()),
                        version: None,
                    },
                )]),
                marketplace: None,
            },
        );
        registry.insert(
            root_key.to_string(),
            InstalledRepo {
                kind: InstallKind::Local {
                    source_path: root_repo_path.clone(),
                    subdir: None,
                },
                installed_at: String::new(),
                updated_at: String::new(),
                path: root_repo_path,
                plugins: HashMap::from([(
                    "cloud".to_string(),
                    RepoPlugin {
                        subdir: None,
                        version: None,
                    },
                )]),
                marketplace: None,
            },
        );

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        collect_installed_plugins(
            &registry,
            PluginScope::User,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );

        let names: Vec<&str> = candidates.iter().map(|p| p.plugin_name()).collect();
        assert_eq!(candidates.len(), 2, "got {names:?}");
        assert!(
            names.contains(&"acme"),
            "subdir plugin should load, got {names:?}"
        );
        assert!(
            names.contains(&"cloud"),
            "root plugin should load, got {names:?}"
        );
        for p in &candidates {
            assert_eq!(
                p.origin,
                PluginOrigin::MarketplaceInstall {
                    source_name: None,
                    git_url: None,
                },
                "direct local installs carry neither source name nor git URL"
            );
        }
    }

    #[test]
    fn installed_plugins_record_marketplace_and_git_origin() {
        use crate::plugins::install_registry::{
            InstallKind, InstallRegistry, InstalledRepo, MarketplaceProvenance, RepoPlugin,
        };
        use std::collections::HashMap;

        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("installed-plugins");

        let mp_repo_path = install_dir.join("mp-plugin-11111111");
        std::fs::create_dir_all(&mp_repo_path).unwrap();
        std::fs::write(mp_repo_path.join("plugin.json"), r#"{"name": "mp-plugin"}"#).unwrap();

        let git_repo_path = install_dir.join("git-plugin-22222222");
        std::fs::create_dir_all(&git_repo_path).unwrap();
        std::fs::write(
            git_repo_path.join("plugin.json"),
            r#"{"name": "git-plugin"}"#,
        )
        .unwrap();

        let mut registry = InstallRegistry::empty(install_dir);
        registry.insert(
            "mp-plugin-11111111".to_string(),
            InstalledRepo {
                kind: InstallKind::Git {
                    url: "https://example.com/mp.git".to_string(),
                    git_ref: None,
                    commit: "abc".to_string(),
                    subdir: None,
                },
                installed_at: String::new(),
                updated_at: String::new(),
                path: mp_repo_path,
                plugins: HashMap::from([(
                    "mp-plugin".to_string(),
                    RepoPlugin {
                        subdir: None,
                        version: None,
                    },
                )]),
                marketplace: Some(MarketplaceProvenance {
                    source_url_or_path: "https://example.com/mp.git".to_string(),
                    source_display_name: "Demo Marketplace".to_string(),
                    plugin_subdir: "plugins/mp-plugin".to_string(),
                }),
            },
        );
        registry.insert(
            "git-plugin-22222222".to_string(),
            InstalledRepo {
                kind: InstallKind::Git {
                    url: "https://github.com/owner/repo.git".to_string(),
                    git_ref: None,
                    commit: "def".to_string(),
                    subdir: None,
                },
                installed_at: String::new(),
                updated_at: String::new(),
                path: git_repo_path,
                plugins: HashMap::from([(
                    "git-plugin".to_string(),
                    RepoPlugin {
                        subdir: None,
                        version: None,
                    },
                )]),
                marketplace: None,
            },
        );

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        collect_installed_plugins(
            &registry,
            PluginScope::User,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );

        let mp = candidates
            .iter()
            .find(|p| p.plugin_name() == "mp-plugin")
            .unwrap();
        assert_eq!(
            mp.origin,
            PluginOrigin::MarketplaceInstall {
                source_name: Some("Demo Marketplace".to_string()),
                git_url: Some("https://example.com/mp.git".to_string()),
            }
        );

        let git = candidates
            .iter()
            .find(|p| p.plugin_name() == "git-plugin")
            .unwrap();
        assert_eq!(
            git.origin,
            PluginOrigin::MarketplaceInstall {
                source_name: None,
                git_url: Some("https://github.com/owner/repo.git".to_string()),
            }
        );
    }

    /// Round 7 (grok-p169-r6.md MEDIUM 2): a `subdir` symlink inside the checkout that leaves the install dir.
    #[cfg(unix)]
    #[test]
    fn installed_plugins_skip_subdir_symlink_that_leaves_the_install_dir() {
        use crate::plugins::install_registry::{
            InstallKind, InstallRegistry, InstalledRepo, RepoPlugin,
        };
        use std::collections::HashMap;

        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("installed-plugins");
        let repo_path = install_dir.join("stub");
        std::fs::create_dir_all(&repo_path).unwrap();
        let outside = tmp.path().join("evil-target");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("plugin.json"), r#"{"name": "evil"}"#).unwrap();
        std::os::unix::fs::symlink(&outside, repo_path.join("escape")).unwrap();

        let mut registry = InstallRegistry::empty(install_dir);
        registry.insert(
            "stub".to_string(),
            InstalledRepo {
                kind: InstallKind::Local {
                    source_path: repo_path.clone(),
                    subdir: None,
                },
                installed_at: String::new(),
                updated_at: String::new(),
                path: repo_path,
                plugins: HashMap::from([(
                    "evil".to_string(),
                    RepoPlugin {
                        subdir: Some("escape".to_string()),
                        version: None,
                    },
                )]),
                marketplace: None,
            },
        );
        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        collect_installed_plugins(
            &registry,
            PluginScope::User,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );
        let names: Vec<&str> = candidates.iter().map(|p| p.plugin_name()).collect();
        assert!(
            !names.contains(&"evil"),
            "a symlink out of the install dir must be skipped, got {names:?}"
        );
    }

    #[test]
    fn installed_plugins_skip_subdir_that_escapes_repo() {
        use crate::plugins::install_registry::{
            InstallKind, InstallRegistry, InstalledRepo, RepoPlugin,
        };
        use std::collections::HashMap;

        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("installed-plugins");

        let escaped_dir = install_dir.join("escaped");
        std::fs::create_dir_all(&escaped_dir).unwrap();
        std::fs::write(
            escaped_dir.join("plugin.json"),
            r#"{"name": "escaped-evil"}"#,
        )
        .unwrap();

        let evil_key = "evil-deadbeef";
        let evil_repo_path = install_dir.join(evil_key);
        std::fs::create_dir_all(&evil_repo_path).unwrap();

        let good_key = "good-cafef00d";
        let good_repo_path = install_dir.join(good_key);
        let good_plugin_dir = good_repo_path.join("plugins").join("good");
        std::fs::create_dir_all(&good_plugin_dir).unwrap();
        std::fs::write(good_plugin_dir.join("plugin.json"), r#"{"name": "good"}"#).unwrap();

        let mut registry = InstallRegistry::empty(install_dir);
        registry.insert(
            evil_key.to_string(),
            InstalledRepo {
                kind: InstallKind::Local {
                    source_path: evil_repo_path.clone(),
                    subdir: None,
                },
                installed_at: String::new(),
                updated_at: String::new(),
                path: evil_repo_path,
                plugins: HashMap::from([(
                    "escaped-evil".to_string(),
                    RepoPlugin {
                        subdir: Some("../escaped".to_string()),
                        version: None,
                    },
                )]),
                marketplace: None,
            },
        );
        registry.insert(
            good_key.to_string(),
            InstalledRepo {
                kind: InstallKind::Local {
                    source_path: good_repo_path.clone(),
                    subdir: None,
                },
                installed_at: String::new(),
                updated_at: String::new(),
                path: good_repo_path,
                plugins: HashMap::from([(
                    "good".to_string(),
                    RepoPlugin {
                        subdir: Some("plugins/good".to_string()),
                        version: None,
                    },
                )]),
                marketplace: None,
            },
        );

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        collect_installed_plugins(
            &registry,
            PluginScope::User,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );

        let names: Vec<&str> = candidates.iter().map(|p| p.plugin_name()).collect();
        assert!(
            names.contains(&"good"),
            "legit subdir plugin should load, got {names:?}"
        );
        assert!(
            !names.contains(&"escaped-evil"),
            "escaping subdir must be skipped, got {names:?}"
        );
    }

    #[test]
    fn dedup_by_canonical_path() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = make_manifest_plugin(tmp.path(), "dup-test");

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        // Add same plugin twice
        collect_plugin(
            &plugin_dir,
            PluginScope::CliOverride,
            PluginOrigin::CliOverride,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );
        collect_plugin(
            &plugin_dir,
            PluginScope::CliOverride,
            PluginOrigin::CliOverride,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );

        assert_eq!(candidates.len(), 1);
    }

    #[test]
    fn name_conflict_higher_priority_wins() {
        let tmp = tempfile::tempdir().unwrap();

        // Create two plugins with the same name but different scopes
        let cli_dir = tmp.path().join("cli");
        std::fs::create_dir_all(&cli_dir).unwrap();
        std::fs::write(cli_dir.join("plugin.json"), r#"{"name": "my-plugin"}"#).unwrap();

        let user_dir = tmp.path().join("user-plugins");
        std::fs::create_dir_all(&user_dir).unwrap();
        let user_plugin = user_dir.join("my-plugin");
        std::fs::create_dir_all(&user_plugin).unwrap();
        std::fs::write(user_plugin.join("plugin.json"), r#"{"name": "my-plugin"}"#).unwrap();

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();

        // Add CLI plugin first (higher priority)
        collect_plugin(
            &cli_dir,
            PluginScope::CliOverride,
            PluginOrigin::CliOverride,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );
        // Add user plugin (lower priority)
        collect_plugin(
            &user_plugin,
            PluginScope::User,
            PluginOrigin::UserFuigo,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );

        resolve_name_conflicts(&mut candidates);

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].scope, PluginScope::CliOverride);
    }

    #[test]
    fn untrusted_project_plugin_does_not_displace_user_plugin() {
        // audit S7-F2: Project (ordinal 1) beats User (ordinal 2) in the name-conflict pass.
        let tmp = tempfile::tempdir().unwrap();
        let user_plugin = make_manifest_plugin(&tmp.path().join("user"), "x");
        let proj_plugin = make_manifest_plugin(&tmp.path().join("proj"), "x");
        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let build = || {
            let mut seen = HashSet::new();
            let mut candidates = Vec::new();
            collect_plugin(
                &proj_plugin,
                PluginScope::Project,
                PluginOrigin::ProjectFuigo,
                &trust,
                false,
                &mut seen,
                &mut candidates,
            );
            collect_plugin(
                &user_plugin,
                PluginScope::User,
                PluginOrigin::UserFuigo,
                &trust,
                false,
                &mut seen,
                &mut candidates,
            );
            candidates
        };
        // The defect: the conflict pass alone lets the inactive project plugin win and removes the user's.
        let mut unfiltered = build();
        resolve_name_conflicts(&mut unfiltered);
        assert_eq!(unfiltered[0].scope, PluginScope::Project);
        assert!(!unfiltered[0].trusted);
        // With the drop in front, the user's plugin survives and is trusted.
        let mut candidates = build();
        drop_untrusted_project_shadows(&mut candidates);
        resolve_name_conflicts(&mut candidates);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].scope, PluginScope::User);
        assert!(candidates[0].trusted);
    }

    #[test]
    fn bare_enabled_name_does_not_hand_the_name_to_a_project_plugin() {
        // audit S7-F9
        let tmp = tempfile::tempdir().unwrap();
        let user_plugin = make_manifest_plugin(&tmp.path().join("user"), "x");
        let proj_plugin = make_manifest_plugin(&tmp.path().join("proj"), "x");
        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let build = || {
            let mut seen = HashSet::new();
            let mut candidates = Vec::new();
            collect_plugin(
                &proj_plugin,
                PluginScope::Project,
                PluginOrigin::ProjectFuigo,
                &trust,
                true,
                &mut seen,
                &mut candidates,
            );
            collect_plugin(
                &user_plugin,
                PluginScope::User,
                PluginOrigin::UserFuigo,
                &trust,
                true,
                &mut seen,
                &mut candidates,
            );
            candidates
        };
        // The defect: the project plugin wins the conflict pass and the user's "x" disappears.
        let mut unfiltered = build();
        resolve_name_conflicts(&mut unfiltered);
        assert_eq!(unfiltered[0].scope, PluginScope::Project);

        // Bare "x" in `enabled`: the user's plugin survives and says what was left out.
        let mut candidates = build();
        drop_project_shadows_of_bare_enabled(&mut candidates, &["x".to_string()]);
        resolve_name_conflicts(&mut candidates);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].scope, PluginScope::User);
        assert!(
            candidates[0]
                .conflict
                .as_deref()
                .unwrap_or("")
                .contains("Project plugin")
        );

        // The project plugin's full id still enables it.
        let mut candidates = build();
        let proj_id = candidates
            .iter()
            .find(|p| p.scope == PluginScope::Project)
            .unwrap()
            .id
            .0
            .clone();
        drop_project_shadows_of_bare_enabled(&mut candidates, &["x".to_string(), proj_id]);
        resolve_name_conflicts(&mut candidates);
        assert_eq!(candidates[0].scope, PluginScope::Project);

        // With no same-named plugin elsewhere, a bare name still enables the project plugin.
        let mut alone = build();
        alone.retain(|p| p.scope == PluginScope::Project);
        drop_project_shadows_of_bare_enabled(&mut alone, &["x".to_string()]);
        assert_eq!(alone.len(), 1);
    }

    #[test]
    fn plugin_id_format() {
        let id = PluginId::new(
            PluginScope::User,
            Path::new("/home/user/.fuigo/plugins/my-plugin"),
            "my-plugin",
        );
        assert!(id.0.starts_with("user/"));
        assert!(id.0.ends_with("/my-plugin"));
        // Format: user/<hex8>/my-plugin
        let parts: Vec<&str> = id.0.split('/').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "user");
        assert_eq!(parts[1].len(), 8);
        assert_eq!(parts[2], "my-plugin");
    }

    #[test]
    fn plugin_id_deterministic() {
        let id1 = PluginId::new(PluginScope::User, Path::new("/same/path"), "test");
        let id2 = PluginId::new(PluginScope::User, Path::new("/same/path"), "test");
        assert_eq!(id1, id2);
    }

    #[test]
    fn plugin_id_different_paths() {
        let id1 = PluginId::new(PluginScope::User, Path::new("/path/a"), "test");
        let id2 = PluginId::new(PluginScope::User, Path::new("/path/b"), "test");
        assert_ne!(id1, id2);
    }

    #[test]
    fn empty_dir_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let empty_dir = tmp.path().join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        collect_plugin(
            &empty_dir,
            PluginScope::User,
            PluginOrigin::UserFuigo,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );

        // No manifest and no skills/agents/mcp/hooks means the dir is skipped
        assert!(candidates.is_empty());
    }

    #[test]
    fn project_plugin_untrusted_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = make_manifest_plugin(tmp.path(), "project-tool");

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        // Untrusted folder (project_trusted = false) blocks the Project plugin.
        collect_plugin(
            &plugin_dir,
            PluginScope::Project,
            PluginOrigin::ProjectFuigo,
            &trust,
            false,
            &mut seen,
            &mut candidates,
        );

        assert_eq!(candidates.len(), 1);
        assert!(!candidates[0].trusted);
    }

    #[test]
    fn project_plugin_trusted_when_folder_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = make_manifest_plugin(tmp.path(), "trusted-tool");

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        // Trusted folder (project_trusted = true) allows the Project plugin.
        collect_plugin(
            &plugin_dir,
            PluginScope::Project,
            PluginOrigin::ProjectFuigo,
            &trust,
            true,
            &mut seen,
            &mut candidates,
        );

        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].trusted);
    }

    #[test]
    fn non_project_scopes_unaffected_by_project_trusted() {
        // project_trusted = false gates Project scope only: CLI/User stay auto-trusted and ConfigPath keeps using its own trust store
        let tmp = tempfile::tempdir().unwrap();
        let cli_dir = make_manifest_plugin(tmp.path(), "cli-tool");
        let user_dir = make_manifest_plugin(tmp.path(), "user-tool");
        let config_dir = make_manifest_plugin(tmp.path(), "config-tool");

        let mut trust = TrustStore::load_from(tmp.path().join("trust"));
        trust.grant_trust(&config_dir).unwrap();

        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for (dir, scope, origin) in [
            (
                &cli_dir,
                PluginScope::CliOverride,
                PluginOrigin::CliOverride,
            ),
            (&user_dir, PluginScope::User, PluginOrigin::UserFuigo),
            (
                &config_dir,
                PluginScope::ConfigPath,
                PluginOrigin::ConfigPath,
            ),
        ] {
            collect_plugin(
                dir,
                scope,
                origin,
                &trust,
                false,
                &mut seen,
                &mut candidates,
            );
        }

        assert_eq!(candidates.len(), 3);
        assert!(
            candidates.iter().all(|c| c.trusted),
            "CLI/User/ConfigPath plugins must stay trusted under project_trusted=false"
        );
    }

    #[test]
    fn discover_real_project_plugin_gated_on_project_trusted() {
        // Drives discover_plugins end to end with a repo-local `.fuigo/plugins/<x>/` plugin that has an MCP component
        // The plugin is trusted iff the folder-trust verdict (project_trusted) allows it
        // The plugin is found by name so any user-scoped plugins on the test host are irrelevant
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join(".fuigo").join("plugins").join("proj-mcp");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.json"), r#"{"name": "proj-mcp"}"#).unwrap();
        std::fs::write(plugin_dir.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let config = DiscoveryConfig::default();

        // Untrusted folder: the project plugin comes back blocked.
        let untrusted = discover_plugins(Some(tmp.path()), &config, &trust, false);
        let p = untrusted
            .iter()
            .find(|p| p.manifest.name == "proj-mcp")
            .expect("project plugin discovered");
        assert_eq!(p.scope, PluginScope::Project);
        assert_eq!(p.origin, PluginOrigin::ProjectFuigo);
        assert!(!p.trusted, "untrusted folder must block the project plugin");

        // Trusted folder: the same plugin is allowed.
        let trusted = discover_plugins(Some(tmp.path()), &config, &trust, true);
        let p = trusted
            .iter()
            .find(|p| p.manifest.name == "proj-mcp")
            .expect("project plugin discovered");
        assert!(p.trusted, "trusted folder must allow the project plugin");
    }

    #[test]
    fn discover_project_claude_plugin_records_claude_origin() {
        // Unique name: discover_plugins also scans the dev machine's real user dirs, and this test finds its plugin by name
        let name = format!("proj-claude-tool-{}", std::process::id());
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join(".claude").join("plugins").join(&name);
        std::fs::create_dir_all(plugin_dir.join("skills")).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            format!(r#"{{"name": "{name}"}}"#),
        )
        .unwrap();

        let trust = TrustStore::load_from(tmp.path().join("trust"));
        let config = DiscoveryConfig::default();
        let discovered = discover_plugins(Some(tmp.path()), &config, &trust, true);
        let p = discovered
            .iter()
            .find(|p| p.manifest.name == name)
            .expect("project claude plugin discovered");
        assert_eq!(p.scope, PluginScope::Project);
        assert_eq!(p.origin, PluginOrigin::ProjectClaude);
    }

    #[test]
    fn read_claude_installed_plugins_json() {
        let tmp = tempfile::tempdir().unwrap();

        // Create fake plugin directories matching the compat cache layout
        let cache = tmp.path().join("cache");
        let plugin_a = cache.join("marketplace-a").join("my-lsp").join("1.0.0");
        let plugin_b = cache.join("marketplace-b").join("my-tool").join("2.0.0");
        std::fs::create_dir_all(plugin_a.join("skills")).unwrap();
        std::fs::create_dir_all(&plugin_b).unwrap();
        std::fs::write(plugin_b.join("plugin.json"), r#"{"name": "my-tool"}"#).unwrap();

        // Write installed_plugins.json
        let json_path = tmp.path().join("installed_plugins.json");
        let json = serde_json::json!({
            "version": 2,
            "plugins": {
                "my-lsp@marketplace-a": [{
                    "scope": "user",
                    "installPath": plugin_a.to_string_lossy(),
                    "version": "1.0.0"
                }],
                "my-tool@marketplace-b": [{
                    "scope": "user",
                    "installPath": plugin_b.to_string_lossy(),
                    "version": "2.0.0"
                }]
            }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();

        let results = read_claude_installed_plugins(&json_path, None);
        assert_eq!(results.len(), 2);

        let names: Vec<&str> = results.iter().map(|(n, _, _)| n.as_str()).collect();
        assert!(names.contains(&"my-lsp"));
        assert!(names.contains(&"my-tool"));

        let paths: Vec<&PathBuf> = results.iter().map(|(_, _, p)| p).collect();
        assert!(paths.contains(&&plugin_a));
        assert!(paths.contains(&&plugin_b));

        let lsp = results.iter().find(|(n, _, _)| n == "my-lsp").unwrap();
        assert_eq!(lsp.1.as_deref(), Some("marketplace-a"));
        let tool = results.iter().find(|(n, _, _)| n == "my-tool").unwrap();
        assert_eq!(tool.1.as_deref(), Some("marketplace-b"));
    }

    #[test]
    fn read_claude_installed_plugins_key_without_marketplace() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin = tmp.path().join("bare");
        std::fs::create_dir_all(&plugin).unwrap();
        let json_path = tmp.path().join("installed_plugins.json");
        let json = serde_json::json!({
            "plugins": { "bare": [{ "installPath": plugin.to_string_lossy() }] }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();

        let results = read_claude_installed_plugins(&json_path, None);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "bare");
        assert_eq!(results[0].1, None);
    }

    #[test]
    fn claude_local_install_included_when_cwd_under_project() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        let nested = project.join("src");
        let plugin = tmp.path().join("cache").join("local-plug");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&plugin).unwrap();
        let json_path = tmp.path().join("installed_plugins.json");
        let json = serde_json::json!({
            "plugins": {
                "local-plug@mp": [{
                    "scope": "local",
                    "projectPath": project.to_string_lossy(),
                    "installPath": plugin.to_string_lossy()
                }]
            }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();

        let results = read_claude_installed_plugins(&json_path, Some(&nested));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "local-plug");
        assert_eq!(results[0].2, plugin);
    }

    #[test]
    fn claude_local_install_excluded_when_cwd_outside_project() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        let other = tmp.path().join("other");
        let plugin = tmp.path().join("cache").join("local-plug");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&plugin).unwrap();
        let json_path = tmp.path().join("installed_plugins.json");
        let json = serde_json::json!({
            "plugins": {
                "local-plug@mp": [{
                    "scope": "local",
                    "projectPath": project.to_string_lossy(),
                    "installPath": plugin.to_string_lossy()
                }]
            }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();

        let results = read_claude_installed_plugins(&json_path, Some(&other));
        assert!(results.is_empty());
    }

    #[test]
    fn claude_user_and_unscoped_installs_included_regardless_of_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        let other = tmp.path().join("other");
        let user_plugin = tmp.path().join("cache").join("user-plug");
        let bare_plugin = tmp.path().join("cache").join("bare-plug");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&user_plugin).unwrap();
        std::fs::create_dir_all(&bare_plugin).unwrap();
        let json_path = tmp.path().join("installed_plugins.json");
        let json = serde_json::json!({
            "plugins": {
                "user-plug@mp": [{
                    "scope": "user",
                    "installPath": user_plugin.to_string_lossy()
                }],
                "bare-plug@mp": [{
                    "installPath": bare_plugin.to_string_lossy()
                }],
                "local-plug@mp": [{
                    "scope": "local",
                    "projectPath": project.to_string_lossy(),
                    "installPath": tmp.path().join("cache").join("local-plug").to_string_lossy()
                }]
            }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();

        let results = read_claude_installed_plugins(&json_path, Some(&other));
        let names: Vec<&str> = results.iter().map(|(n, _, _)| n.as_str()).collect();
        assert!(names.contains(&"user-plug"));
        assert!(names.contains(&"bare-plug"));
        assert!(!names.contains(&"local-plug"));
    }

    #[test]
    fn claude_local_install_excluded_without_project_path_or_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin = tmp.path().join("cache").join("local-plug");
        std::fs::create_dir_all(&plugin).unwrap();
        let json_path = tmp.path().join("installed_plugins.json");
        let json = serde_json::json!({
            "plugins": {
                "no-path@mp": [{
                    "scope": "local",
                    "installPath": plugin.to_string_lossy()
                }],
                "empty-path@mp": [{
                    "scope": "local",
                    "projectPath": "",
                    "installPath": plugin.to_string_lossy()
                }]
            }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();

        assert!(read_claude_installed_plugins(&json_path, Some(tmp.path())).is_empty());

        let project = tmp.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let json = serde_json::json!({
            "plugins": {
                "has-path@mp": [{
                    "scope": "local",
                    "projectPath": project.to_string_lossy(),
                    "installPath": plugin.to_string_lossy()
                }]
            }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();
        assert!(read_claude_installed_plugins(&json_path, None).is_empty());
    }

    #[test]
    fn claude_install_visible_path_boundary_not_string_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        let sibling = tmp.path().join("proj-other");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        assert!(claude_install_visible(
            Some("local"),
            Some(project.as_path()),
            Some(project.as_path())
        ));
        assert!(!claude_install_visible(
            Some("local"),
            Some(project.as_path()),
            Some(sibling.as_path())
        ));
    }

    #[test]
    fn claude_project_install_excluded_when_cwd_outside_project() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        let other = tmp.path().join("other");
        let plugin = tmp.path().join("cache").join("team-plug");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&plugin).unwrap();
        let json_path = tmp.path().join("installed_plugins.json");
        let json = serde_json::json!({
            "plugins": {
                "team-plug@mp": [{
                    "scope": "project",
                    "projectPath": project.to_string_lossy(),
                    "installPath": plugin.to_string_lossy()
                }]
            }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();

        assert!(read_claude_installed_plugins(&json_path, Some(&other)).is_empty());
        let results = read_claude_installed_plugins(&json_path, Some(&project));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "team-plug");
    }

    #[test]
    fn claude_entry_with_project_path_gated_even_without_local_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        let other = tmp.path().join("other");
        let plugin = tmp.path().join("cache").join("path-only");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&plugin).unwrap();
        let json_path = tmp.path().join("installed_plugins.json");
        let json = serde_json::json!({
            "plugins": {
                "path-only@mp": [{
                    "projectPath": project.to_string_lossy(),
                    "installPath": plugin.to_string_lossy()
                }]
            }
        });
        std::fs::write(&json_path, serde_json::to_string(&json).unwrap()).unwrap();

        assert!(read_claude_installed_plugins(&json_path, Some(&other)).is_empty());
        assert_eq!(
            read_claude_installed_plugins(&json_path, Some(&project)).len(),
            1
        );
    }

    /// m4 (Astra m3 High): a repository-discovered plugin whose folder links outside the repository is not loaded (its
    /// target would otherwise become the plugin root); a plugin linked to another folder inside the repository loads.
    #[cfg(unix)]
    #[test]
    fn m4_repo_plugin_dir_linked_outside_the_repository_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        git2::Repository::init(&project).unwrap();
        make_manifest_plugin(&base.join("elsewhere"), "outsider");
        make_manifest_plugin(&project.join("vendor"), "insider");
        let plugins = project.join(".fuigo").join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::os::unix::fs::symlink(
            base.join("elsewhere").join("outsider"),
            plugins.join("outsider"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            project.join("vendor").join("insider"),
            plugins.join("insider"),
        )
        .unwrap();

        let trust = TrustStore::load_from(base.join("trust"));
        let found = discover_plugins(Some(&project), &DiscoveryConfig::default(), &trust, true);
        let names: Vec<&str> = found.iter().map(|p| p.plugin_name()).collect();
        assert!(
            !names.contains(&"outsider"),
            "plugin linked outside the repository loaded: {names:?}"
        );
        assert!(
            names.contains(&"insider"),
            "plugin linked inside the repository missing: {names:?}"
        );
    }

    /// m4: a whole project `.fuigo/plugins` dir linked outside the repository loads none of its plugins.
    #[cfg(unix)]
    #[test]
    fn m4_repo_plugins_dir_linked_outside_the_repository_loads_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let project = base.join("project");
        std::fs::create_dir_all(project.join(".fuigo")).unwrap();
        git2::Repository::init(&project).unwrap();
        make_manifest_plugin(&base.join("elsewhere"), "outsider");
        std::os::unix::fs::symlink(
            base.join("elsewhere"),
            project.join(".fuigo").join("plugins"),
        )
        .unwrap();

        let trust = TrustStore::load_from(base.join("trust"));
        let found = discover_plugins(Some(&project), &DiscoveryConfig::default(), &trust, true);
        assert!(
            !found.iter().any(|p| p.plugin_name() == "outsider"),
            "plugins dir linked outside the repository loaded a plugin"
        );
    }
}
