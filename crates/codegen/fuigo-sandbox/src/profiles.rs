//! Sandbox profiles. Built-in: `workspace`, `devbox`, `read-only`, `strict`, `minimal`,
//! `off`. Custom profiles via `~/.fuigo/sandbox.toml` or `.fuigo/sandbox.toml`.
//! A custom profile's `deny` list is kernel-enforced (read and write/rename) on both platforms.

#[cfg(all(feature = "enforce", unix))]
use nono::{AccessMode, CapabilitySet};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::allow_path::normalize_allow_path;
#[cfg(all(feature = "enforce", unix))]
use crate::deny::{
    apply_deny_globs_to_capability_set, apply_deny_paths_to_capability_set,
    apply_git_write_deny_to_capability_set, apply_write_deny_paths_to_capability_set,
    effective_deny_paths, partition_deny_entries,
};
use crate::git_write_deny::{GitProtectedPath, resolve_git_write_deny};
use crate::home_write_deny::resolve_home_write_deny;
use crate::hook_write_deny::profile_hook_write_deny;
use crate::paths::fuigo_home;
#[cfg(all(feature = "enforce", unix))]
use crate::paths::{DEVICE_DIRS, DEVICE_FILES};
use crate::paths::{
    essential_writable_paths, essential_writable_paths_minimal, essential_writable_paths_strict,
};
use fuigo_config::{GlobalHookSource, SANDBOX_CONFIG_FILENAME};

/// A resolved sandbox profile ready to be converted to a `CapabilitySet`.
#[derive(Debug, Clone)]
pub struct SandboxProfile {
    /// Display name
    pub name: String,
    /// Paths the agent can read (but not write)
    pub read_only: Vec<PathBuf>,
    /// Paths the agent can read and write
    pub read_write: Vec<PathBuf>,
    /// Paths denied entirely (overrides read_only/read_write)
    pub deny: Vec<PathBuf>,
    /// Typed direct global hook sources (write-denied, still readable).
    pub write_deny: Vec<GlobalHookSource>,
    /// Files that run or reconfigure code outside the sandbox later (write-denied, still
    /// readable): the git files of [`crate::git_write_deny`] and the home startup files of
    /// [`crate::home_write_deny`]. Resolved last, against the final `read_write`, for every
    /// profile that enforces the hook write-deny.
    pub git_write_deny: Vec<GitProtectedPath>,
    /// Whether to grant read access to the entire filesystem by default
    pub default_read: bool,
    /// Whether child processes should have network blocked
    pub restrict_network: bool,
}

fn resolve_write_deny(profile: &ProfileName) -> anyhow::Result<Vec<GlobalHookSource>> {
    profile_hook_write_deny(profile)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProfileConfig {
    #[serde(default)]
    pub extends: Option<String>,
    #[serde(default)]
    pub restrict_network: Option<bool>,
    /// Omission preserves the base profile; false write-denies the launch tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_write: Option<bool>,
    #[serde(default)]
    pub read_only: Vec<String>,
    #[serde(default)]
    pub read_write: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct SandboxConfig {
    #[serde(default)]
    pub profiles: HashMap<String, ProfileConfig>,
    /// Definition provenance, supplied by the file loader, never by TOML.
    /// Configs built directly by callers retain the user-global interpretation.
    #[serde(skip)]
    pub sources: HashMap<String, ProfileSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileSource {
    UserGlobal(PathBuf),
    Project(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProfileName {
    #[default]
    Workspace,
    Devbox,
    ReadOnly,
    Strict,
    Minimal,
    Off,
    Custom(String),
}

impl ProfileName {
    /// Select a profile using the merged config. User-global custom `minimal` wins;
    /// A shadowed name also remains custom when validating an `extends` base.
    /// `disabled` and `enabled` (folded like built-ins) are aliases of `off` and `workspace` unless a
    /// **user-global** profile has that name; a project profile of that name never takes the alias (W-SEC-02/03).
    pub fn selected<'a>(&'a self, config: &SandboxConfig) -> std::borrow::Cow<'a, Self> {
        let user_defined = |name: &str| {
            config.profiles.contains_key(name)
                && !matches!(config.sources.get(name), Some(ProfileSource::Project(_)))
        };
        match self {
            Self::Minimal if user_defined("minimal") => {
                crate::startup_warnings::warn_once(
                    "shadowed-minimal".into(),
                    "WARNING: user sandbox profile 'minimal' shadows the built-in 'minimal' profile"
                        .into(),
                );
                std::borrow::Cow::Owned(Self::Custom("minimal".into()))
            }
            Self::Custom(name) if !user_defined(name) => {
                match name.trim().to_ascii_lowercase().as_str() {
                    "disabled" => std::borrow::Cow::Owned(Self::Off),
                    "enabled" => std::borrow::Cow::Owned(Self::Workspace),
                    _ => std::borrow::Cow::Borrowed(self),
                }
            }
            _ => std::borrow::Cow::Borrowed(self),
        }
    }

    pub(crate) fn restricts_network(&self) -> bool {
        matches!(self, Self::ReadOnly | Self::Strict | Self::Minimal)
    }
}

impl std::fmt::Display for ProfileName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Workspace => write!(f, "workspace"),
            Self::Devbox => write!(f, "devbox"),
            Self::ReadOnly => write!(f, "read-only"),
            Self::Strict => write!(f, "strict"),
            Self::Minimal => write!(f, "minimal"),
            Self::Off => write!(f, "off"),
            Self::Custom(name) => write!(f, "{name}"),
        }
    }
}

impl std::str::FromStr for ProfileName {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Built-in names fold case and whitespace, so `Strict` is `strict` and a project file cannot
        // define a look-alike; a custom name keeps its spelling (config keys are case-sensitive).
        let folded = s.trim().to_ascii_lowercase();
        match folded.as_str() {
            "workspace" => Ok(Self::Workspace),
            "devbox" => Ok(Self::Devbox),
            "read-only" | "readonly" => Ok(Self::ReadOnly),
            "strict" => Ok(Self::Strict),
            "minimal" => Ok(Self::Minimal),
            "off" | "none" => Ok(Self::Off),
            // Validation happens when we try to load it from config.
            _ => Ok(Self::Custom(s.trim().to_string())),
        }
    }
}

/// The home a profile's `~` allow entries expand to: the user's for user-global profiles, none for a project
/// profile, so a repository template cannot grant the home (W-SEC-12).
fn allow_path_home(config: &SandboxConfig, name: &str) -> Option<PathBuf> {
    if matches!(config.sources.get(name), Some(ProfileSource::Project(_))) {
        return None;
    }
    fuigo_dirs::home_dir()
}

/// Load sandbox config from `~/.fuigo/sandbox.toml` and `.fuigo/sandbox.toml`.
///
/// Project config may **add** new profile names only.
/// It cannot redefine a name already present in the global config.
/// Last-write-wins would let a malicious workspace hollow out a user/enterprise custom profile while keeping the trusted name.
/// For example, it could empty `deny` or broaden `read_write`.
pub fn load_sandbox_config(workspace: &Path) -> SandboxConfig {
    let global_path = fuigo_home().join(SANDBOX_CONFIG_FILENAME);
    load_sandbox_config_from(&global_path, workspace, project_profiles_allowed(workspace))
}

/// The folder-trust verdict for a project's `.fuigo/sandbox.toml`, installed once per process by the
/// binary entry (`fuigo_workspace::folder_trust::install_process_judges`). Without one every
/// folder's file loads, as for a library caller.
static PROJECT_PROFILE_JUDGE: std::sync::OnceLock<fn(&Path) -> bool> = std::sync::OnceLock::new();

/// Install the judge that says whether a folder's project sandbox profiles may load. First call wins.
pub fn install_project_profile_judge(judge: fn(&Path) -> bool) {
    let _ = PROJECT_PROFILE_JUDGE.set(judge);
}

fn project_profiles_allowed(workspace: &Path) -> bool {
    PROJECT_PROFILE_JUDGE
        .get()
        .is_none_or(|judge| judge(workspace))
}

fn load_sandbox_config_from(
    global_path: &Path,
    workspace: &Path,
    project_allowed: bool,
) -> SandboxConfig {
    let mut config = SandboxConfig::default();

    // Global config: ~/.fuigo/sandbox.toml
    if let Some(global) = load_config_file(global_path) {
        config = global;
    }

    // Project config: <workspace>/.fuigo/sandbox.toml (additive only, and only in a trusted folder:
    // an untrusted repository must not supply the profile the user selected)
    let project_path = workspace.join(".fuigo").join(SANDBOX_CONFIG_FILENAME);
    if !project_allowed {
        if project_path.exists() {
            crate::startup_warnings::warn_once(
                format!("untrusted-project-profiles:{project_path:?}"),
                format!(
                    "WARNING: ignoring the sandbox profiles in {}: the folder is not trusted",
                    project_path.display()
                ),
            );
        }
    } else if let Some(project) = load_config_file_in(&project_path, Some(workspace)) {
        merge_project_profiles(&mut config, project);
    }

    config
}

pub fn sandbox_profile_conflicts(workspace: &Path) -> Vec<String> {
    let global = load_config_file(&fuigo_home().join(SANDBOX_CONFIG_FILENAME)).unwrap_or_default();
    let project = load_config_file_in(
        &workspace.join(".fuigo").join(SANDBOX_CONFIG_FILENAME),
        Some(workspace),
    )
    .unwrap_or_default();
    mismatched_profile_names(&global, &project)
}

fn mismatched_profile_names(global: &SandboxConfig, project: &SandboxConfig) -> Vec<String> {
    let mut names: Vec<String> = project
        .profiles
        .iter()
        .filter(|(name, _)| {
            name.as_str() == "minimal" || matches!(name.parse(), Ok(ProfileName::Custom(_)))
        })
        .filter_map(|(name, project_profile)| {
            global
                .profiles
                .get(name)
                .filter(|global_profile| *global_profile != project_profile)
                .map(|_| name.to_owned())
        })
        .collect();
    names.sort_unstable();
    names
}

/// Names already defined globally are ignored so a workspace cannot replace a global custom profile's policy.
fn merge_project_profiles(config: &mut SandboxConfig, project: SandboxConfig) {
    for (name, profile) in project.profiles {
        if !matches!(name.parse(), Ok(ProfileName::Custom(_))) {
            if let Some(ProfileSource::Project(path)) = project.sources.get(&name) {
                crate::startup_warnings::warn_once(
                    format!("project-builtin:{path:?}:{name:?}"),
                    format!(
                        "WARNING: project sandbox profile '{name}' in {} uses a built-in name and is ignored; rename the profile",
                        path.display()
                    ),
                );
            }
            continue;
        }
        if let std::collections::hash_map::Entry::Vacant(entry) =
            config.profiles.entry(name.clone())
        {
            entry.insert(profile);
            if let Some(source) = project.sources.get(&name) {
                config.sources.insert(name, source.clone());
            }
        }
    }
}

fn load_config_file(path: &Path) -> Option<SandboxConfig> {
    load_config_file_in(path, None)
}

/// [`load_config_file`] held to `root` when set: the project's `.fuigo/sandbox.toml` is read only from inside the
/// workspace, so a link to a sandbox file elsewhere is not loaded as this project's profiles.
/// The workspace is pinned when this load starts ([`fuigo_dirs::contained::PinnedRoot`]).
fn load_config_file_in(path: &Path, root: Option<&Path>) -> Option<SandboxConfig> {
    let root = fuigo_dirs::contained::PinnedRoot::pin_opt(root).ok()?;
    let content = match fuigo_dirs::contained::read_scoped(path, root.as_ref()) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        // An unreadable file is not an absent one: say so instead of silently dropping its profiles (W-SEC-13).
        Err(e) => {
            crate::startup_warnings::warn_once(
                format!("sandbox-config-read:{path:?}"),
                format!(
                    "WARNING: could not read the sandbox config {}: {e}",
                    path.display()
                ),
            );
            return None;
        }
    };
    if content.trim().is_empty() {
        return Some(SandboxConfig::default());
    }
    match toml::from_str::<SandboxConfig>(&content) {
        Ok(mut config) => {
            let source = if root.is_some() {
                ProfileSource::Project(path.to_path_buf())
            } else {
                ProfileSource::UserGlobal(path.to_path_buf())
            };
            config.sources = config
                .profiles
                .keys()
                .map(|name| (name.clone(), source.clone()))
                .collect();
            warn_unknown_profile_keys(path, &content);
            Some(config)
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "Failed to parse sandbox config");
            crate::startup_warnings::warn_once(
                format!("sandbox-config-parse:{path:?}"),
                format!(
                    "WARNING: could not parse the sandbox config {}: {e}",
                    path.display()
                ),
            );
            None
        }
    }
}

/// Keep tolerant parsing, but make misspelled security options visible once per process.
fn warn_unknown_profile_keys(path: &Path, content: &str) {
    let Ok(value) = toml::from_str::<toml::Value>(content) else {
        return;
    };
    let Some(profiles) = value.get("profiles").and_then(toml::Value::as_table) else {
        return;
    };
    for (name, profile) in profiles {
        let Some(table) = profile.as_table() else {
            continue;
        };
        for key in table.keys() {
            if matches!(
                key.as_str(),
                "extends"
                    | "restrict_network"
                    | "workspace_write"
                    | "read_only"
                    | "read_write"
                    | "deny"
            ) {
                continue;
            }
            crate::startup_warnings::warn_once(
                format!("unknown:{path:?}:{name:?}:{key:?}"),
                format!(
                    "WARNING: unknown sandbox profile key {key:?} in [profiles.{name:?}]; ignoring it"
                ),
            );
        }
    }
}

/// Whether a device **file** entry is safe to pass to `allow_file` / Landlock PathFd materialization.
///
/// `/dev/tty` always exists, but without a controlling terminal `open()` returns ENXIO and nono's apply aborts the **entire** ruleset.
/// Built-in profiles fail open, which was a silent sandbox bypass under `setsid`/CI/headless launches.
///
/// Only that class of failure (and missing nodes) is filtered here.
/// Other open errors (notably **EISDIR** on directory nodes) must not drop the path: directories are granted via [`DEVICE_DIRS`] / `allow_path`.
/// A plain `File::open` EISDIR does not mean Landlock would reject the grant.
#[cfg(all(feature = "enforce", unix))]
fn device_file_openable(path: &Path) -> bool {
    match std::fs::File::open(path) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        // ENXIO/ENODEV: e.g. /dev/tty with no controlling terminal; PathFd materialization would abort the whole Landlock ruleset.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENXIO) | Some(libc::ENODEV)) => false,
        // EISDIR, EACCES, etc.: still attempt the grant path
        // allow_file may reject ExpectedFile; that only skips this entry, not the whole apply
        Err(_) => true,
    }
}

/// The deny list reads `*`, `?` and `[` as a glob, so a socket path holding one (an env-named
/// bus, `unix:path=/tmp/bus%5B1%5D`) would mask other paths, not itself: refuse instead.
pub(crate) fn refuse_glob_socket_paths(policy: &[PathBuf]) -> anyhow::Result<()> {
    if let Some(path) = policy
        .iter()
        .find(|path| crate::deny::is_glob(&path.to_string_lossy()))
    {
        anyhow::bail!(
            "socket deny path {} holds a glob metacharacter and cannot be masked exactly; \
             refusing to start with it reachable",
            path.display()
        );
    }
    Ok(())
}

impl ProfileName {
    /// Convert this profile into a nono `CapabilitySet` for the given workspace.
    #[cfg(all(feature = "enforce", unix))]
    pub fn to_capability_set(&self, workspace: &Path) -> anyhow::Result<CapabilitySet> {
        let config = load_sandbox_config(workspace);
        self.to_capability_set_with_config(workspace, &config)
    }

    /// Convert using an already-loaded config (avoids re-reading disk).
    ///
    /// A custom profile's own `deny` list is kernel-enforced (read and write/rename) on top of the base profile.
    #[cfg(all(feature = "enforce", unix))]
    pub fn to_capability_set_with_config(
        &self,
        workspace: &Path,
        config: &SandboxConfig,
    ) -> anyhow::Result<CapabilitySet> {
        if *self == Self::Off {
            return Ok(CapabilitySet::new());
        }

        let profile = self.resolve_profile(workspace, config)?;
        let mut caps = Self::capability_set_from_profile(
            workspace,
            &profile,
            self.denies_workspace_write(config),
        )?;
        crate::workspace_write::apply_seatbelt_boundary(
            self, workspace, config, &profile, &mut caps,
        )?;
        Ok(caps)
    }

    #[cfg(all(feature = "enforce", unix))]
    fn read_write_grant_path(
        path: &Path,
        home: &Path,
        readonly_workspace: Option<&Path>,
    ) -> Option<PathBuf> {
        let absolute;
        let path = if let Some(workspace) = readonly_workspace {
            absolute = workspace.join(path);
            if crate::git_write_deny::canonical_path(&absolute)
                .starts_with(crate::git_write_deny::canonical_path(workspace))
            {
                return None;
            }
            absolute.as_path()
        } else {
            path
        };
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if !(path != home && path.starts_with(home)) {
                    return Some(path.to_path_buf());
                }
                let real = dunce::canonicalize(path).ok()?;
                if !real.is_dir() {
                    return None;
                }
                if real == home.join(path.file_name()?) {
                    return Some(real);
                }
                let default_sessions = fuigo_dirs::home_dir()
                    // at-rest: outside-roots read-only comparison with the default sessions path
                    .map(|user_home| user_home.join(".fuigo").join("sessions"));
                if path.file_name() == Some(std::ffi::OsStr::new("sessions"))
                    && default_sessions.as_ref() == Some(&real)
                {
                    return Some(real);
                }
                None
            }
            Ok(_) => Some(path.to_path_buf()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::create_dir_all(path).is_err() {
                    return None;
                }
                Some(path.to_path_buf())
            }
            Err(_) => None,
        }
    }

    #[cfg(all(feature = "enforce", unix))]
    pub(crate) fn capability_set_from_profile(
        workspace: &Path,
        profile: &SandboxProfile,
        readonly_workspace: bool,
    ) -> anyhow::Result<CapabilitySet> {
        let mut caps = CapabilitySet::new();

        // Default read access
        if profile.default_read {
            caps = caps.allow_path("/", AccessMode::Read)?;
        }

        // Explicit read-only paths; skip non-existent (nothing to read)
        for path in &profile.read_only {
            if !path.exists() {
                continue;
            }
            let Some(path_str) = path.to_str() else {
                tracing::warn!(path = ?path, "Skipping non-UTF8 read_only path");
                continue;
            };
            caps = if path.is_dir() {
                caps.allow_path(path_str, AccessMode::Read)?
            } else {
                caps.allow_file(path_str, AccessMode::Read)?
            };
        }

        // Read-write paths. nono/Landlock need the path to exist at
        // apply time (it opens an O_PATH fd), but new files within a
        // granted directory can be created freely after the sandbox is
        // applied. Pre-create directories like ~/.fuigo/ that may not exist
        // on first run. Symlink children of fuigo_home fail closed unless the
        // canonical dir is this home's same-named child or default ~/.fuigo/sessions.
        let home = fuigo_home();
        for path in &profile.read_write {
            let Some(grant) =
                Self::read_write_grant_path(path, &home, readonly_workspace.then_some(workspace))
            else {
                tracing::warn!(path = ?path, "skipping read_write grant");
                continue;
            };
            if !grant.exists() && std::fs::create_dir_all(&grant).is_err() {
                tracing::warn!(path = ?grant, "read_write path does not exist and could not be created, skipping");
                continue;
            }
            let Some(path_str) = grant.to_str() else {
                tracing::warn!(path = ?grant, "Skipping non-UTF8 read_write path");
                continue;
            };
            caps = if grant.is_dir() {
                caps.allow_path(path_str, AccessMode::ReadWrite)?
            } else {
                caps.allow_file(path_str, AccessMode::ReadWrite)?
            };
        }

        // Device special files (character devices like /dev/null, /dev/tty, etc.).
        for dev in DEVICE_FILES {
            let p = Path::new(dev);
            // nono opens each entry read-only at apply time
            // A node that exists but cannot be opened would abort the whole ruleset, not just itself
            if !device_file_openable(p) {
                continue;
            }
            if let Err(e) = caps.allow_file_mut(p, AccessMode::ReadWrite) {
                tracing::warn!(path = dev, error = %e, "Could not allow device file");
            }
        }
        // Device directories (e.g. /dev/pts for PTY slaves on Linux).
        for dev in DEVICE_DIRS {
            let p = Path::new(dev);
            if p.exists() && p.is_dir() {
                caps = caps.allow_path(dev, AccessMode::ReadWrite)?;
            }
        }

        // Direct global-hook write-deny (macOS Seatbelt; Linux via bwrap).
        if !profile.write_deny.is_empty() {
            let mut pairs: Vec<(PathBuf, bool)> = profile
                .write_deny
                .iter()
                .map(|s| (s.path.clone(), s.is_dir()))
                .collect();
            #[cfg(unix)]
            {
                let files =
                    fuigo_config::validated_hook_json_files_for_sources(&profile.write_deny)
                        .map_err(|e| anyhow::anyhow!("hook JSON alias validation failed: {e}"))?;
                for f in files {
                    if !pairs.iter().any(|(p, _)| p == &f) {
                        pairs.push((f, false));
                    }
                }
            }
            apply_write_deny_paths_to_capability_set(&mut caps, &pairs, &profile.read_write)?;
        }

        // Git hooks and configs, and the home write-deny (macOS Seatbelt; Linux via the bwrap hook
        // plan). A link node is denied as the link itself, never the tree it leads to.
        if !profile.git_write_deny.is_empty() {
            apply_git_write_deny_to_capability_set(
                &mut caps,
                &profile.git_write_deny,
                &profile.read_write,
            )?;
        }

        // Kernel deny (read and write): macOS Seatbelt rules; Linux via bwrap bind-over
        // Key on an empty deny set, not profile type, so nothing unintentional is enforced.
        //
        // Split exact paths from globs: exact paths keep the literal/subpath flow
        // Globs become anchored Seatbelt regexes on macOS (a no-op here on Linux, where they are expanded and bound over at bwrap re-exec)
        let (exact_deny, glob_deny) = partition_deny_entries(&profile.deny);
        let all_denied = effective_deny_paths(workspace, &exact_deny);
        if !all_denied.is_empty() {
            apply_deny_paths_to_capability_set(&mut caps, &all_denied)?;
        }
        if !glob_deny.is_empty() {
            apply_deny_globs_to_capability_set(&mut caps, workspace, &glob_deny)?;
        }

        Ok(caps)
    }

    /// Resolve this profile into a fully-specified `SandboxProfile` for logging.
    pub fn resolve_profile(
        &self,
        workspace: &Path,
        config: &SandboxConfig,
    ) -> anyhow::Result<SandboxProfile> {
        let (profile, _) = self.resolve_profile_with_runtime_sockets(workspace, config)?;
        Ok(profile)
    }

    /// Resolve the profile plus provenance for automatic runtime-socket entries.
    pub(crate) fn resolve_profile_with_runtime_sockets(
        &self,
        workspace: &Path,
        config: &SandboxConfig,
    ) -> anyhow::Result<(SandboxProfile, Vec<PathBuf>)> {
        if let std::borrow::Cow::Owned(selected) = self.selected(config) {
            return selected.resolve_profile_with_runtime_sockets(workspace, config);
        }
        let mut profile = self.resolve(workspace, config)?;
        crate::workspace_write::resolve_boundary(self, workspace, config, &mut profile);
        // Same gate as the hook write-deny: `write_deny` is empty exactly for `off` and
        // devbox-based profiles (it always carries the trust-boundary files otherwise)
        if !profile.write_deny.is_empty() {
            let mut entries = resolve_git_write_deny(workspace, &profile.read_write)?;
            entries.extend(resolve_home_write_deny(
                workspace,
                &profile.read_write,
                &self.configured_write_roots(workspace, config),
            )?);
            entries.sort();
            entries.dedup();
            profile.git_write_deny = entries;
        }
        let mut runtime_socket_denies = Vec::new();
        // Devbox keeps host D-Bus/systemd; container-runtime masks still follow `restrict_network`
        let skip_dbus = match self {
            Self::Devbox => true,
            Self::Custom(name) => {
                config.profiles.get(name).and_then(|p| p.extends.as_deref()) == Some("devbox")
            }
            _ => false,
        };
        let mut policy = if skip_dbus {
            Vec::new()
        } else {
            crate::runtime_sockets::dbus_socket_deny_paths()
        };
        if profile.restrict_network {
            for path in crate::runtime_sockets::runtime_socket_deny_paths() {
                if !policy.contains(&path) {
                    policy.push(path);
                }
            }
        }
        refuse_glob_socket_paths(&policy)?;
        crate::runtime_sockets::append_socket_denies(
            &mut profile.deny,
            &mut runtime_socket_denies,
            &policy,
        )
        .map_err(|error| anyhow::anyhow!("socket deny resolution failed: {error}"))?;
        // Materializing resolves parent links, which can bring a metacharacter in
        refuse_glob_socket_paths(&runtime_socket_denies)?;
        Ok((profile, runtime_socket_denies))
    }

    /// The writable roots the user chose: the workspace and a custom profile's `read_write`
    /// grants (the home write-deny refuses what it cannot protect beneath them, P177).
    fn configured_write_roots(&self, workspace: &Path, config: &SandboxConfig) -> Vec<PathBuf> {
        let mut roots = vec![workspace.to_path_buf()];
        if let Self::Custom(name) = self
            && let Some(profile) = config.profiles.get(name)
        {
            let home = allow_path_home(config, name);
            roots.extend(
                profile
                    .read_write
                    .iter()
                    .filter_map(|path| normalize_allow_path(path, home.as_deref())),
            );
        }
        roots
    }

    fn resolve(&self, workspace: &Path, config: &SandboxConfig) -> anyhow::Result<SandboxProfile> {
        match self {
            // Selected `off` is handled before resolve (empty CapabilitySet / early return in apply)
            // Reaching here is almost always a custom profile with `extends = "off"` / `"none"`; return Err, never panic
            Self::Off => anyhow::bail!(
                "sandbox profile 'off' cannot be resolved as a base profile; \
                 choose a built-in base (workspace, devbox, read-only, strict, minimal)"
            ),

            Self::Workspace => Ok(SandboxProfile {
                name: "workspace".to_string(),
                read_only: vec![],
                read_write: essential_writable_paths(workspace)
                    .into_iter()
                    .chain(crate::switch_write_roots().iter().cloned())
                    .chain(crate::paths::git_write_paths(workspace))
                    .collect(),
                deny: vec![],
                write_deny: resolve_write_deny(self)?,
                git_write_deny: vec![],
                default_read: true,
                restrict_network: false,
            }),

            Self::Devbox => {
                // Everything writable except /data
                // Can't grant "/" because Landlock has no deny_path; sub-path exceptions are only possible by not granting the parent
                //
                // /data is excluded from read_write here (so it is not writable) but is deliberately NOT a kernel-deny
                // It stays readable via default_read
                // Its Linux write-deny comes from the bwrap_reexec_command(&["/data"]) re-exec, not from profile.deny
                // Keeping deny empty stops a custom profile that extends devbox from inheriting /data into the enforced kernel-deny set
                let exclude = [PathBuf::from("/data")];
                let mut read_write = vec![workspace.to_path_buf()];
                if let Ok(entries) = std::fs::read_dir("/") {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if exclude.contains(&path) {
                            continue;
                        }
                        // Skip virtual filesystems (handled separately)
                        if matches!(path.to_str(), Some("/proc" | "/sys" | "/dev")) {
                            continue;
                        }
                        if path.is_dir() {
                            read_write.push(path);
                        }
                    }
                }
                Ok(SandboxProfile {
                    name: "devbox".to_string(),
                    read_only: vec![],
                    read_write,
                    deny: vec![],
                    write_deny: vec![],
                    git_write_deny: vec![],
                    default_read: true,
                    restrict_network: false,
                })
            }

            Self::ReadOnly => Ok(SandboxProfile {
                name: "read-only".to_string(),
                read_only: vec![],
                read_write: essential_writable_paths_minimal(),
                deny: vec![],
                write_deny: resolve_write_deny(self)?,
                git_write_deny: vec![],
                default_read: true,
                restrict_network: true,
            }),

            Self::Strict | Self::Minimal => {
                let home = fuigo_dirs::home_dir().unwrap_or_else(|| PathBuf::from("/root"));
                let mut system_read: Vec<PathBuf> = [
                    "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/dev", "/proc", "/sys",
                    "/tmp",
                    // Landlock realpath: /etc/resolv.conf often → /run/systemd/resolve/…
                    "/run",
                    // NSS/SSSD (and similar) under /var — needed beyond resolv.conf alone
                    "/var",
                    // macOS-specific paths (filtered by exists() below)
                    "/System",  // Security framework, dylibs, TLS certificates
                    "/Library", // System-wide frameworks
                    "/private", // Real path behind /etc, /tmp, /var symlinks
                ]
                .iter()
                .map(PathBuf::from)
                .filter(|p| p.exists())
                // ~/Library is needed for macOS keychain access (TLS cert validation)
                .chain(std::iter::once(home.join("Library")))
                .filter(|p| p.exists())
                .chain(std::iter::once(workspace.to_path_buf()))
                // Read-only: AuthManager/config/hooks need the parent
                // Landlock cannot carve children out of a write grant, so fuigo_home itself stays off read_write
                // Only sessions/ is writable; events JSONL lives there
                .chain(std::iter::once(fuigo_home()))
                // A launch below a repository's top, in a linked worktree or a submodule: git, the trust check and
                // the project config read the repository
                .chain(crate::paths::git_read_paths(workspace))
                // Git refuses to run when the user's global config exists but cannot be read
                .chain(crate::git_write_deny::global_git_configs())
                .chain(crate::paths::subscriptions_override())
                .collect();
                // TLS clients read the CA files the environment names
                system_read.extend(crate::paths::ca_read_paths(&system_read));
                let mut read_write = essential_writable_paths_strict(workspace);
                // A token renewal rewrites the login store in place; the rest of the fuigo home stays read-only
                read_write.extend(crate::paths::auth_store_write_paths());

                Ok(SandboxProfile {
                    name: self.to_string(),
                    read_only: system_read,
                    read_write,
                    deny: vec![],
                    write_deny: resolve_write_deny(self)?,
                    git_write_deny: vec![],
                    default_read: false,
                    restrict_network: true,
                })
            }

            Self::Custom(name) => {
                let profile_config = config.profiles.get(name).ok_or_else(|| {
                    anyhow::anyhow!(
                        "Custom sandbox profile '{name}' not found. \
                         Define it in ~/.fuigo/sandbox.toml or .fuigo/sandbox.toml:\n\n\
                         [profiles.{name}]\n\
                         extends = \"workspace\"\n\
                         read_only = [\"/data\"]\n"
                    )
                })?;

                // Start from the base profile if `extends` is set
                let (base, mut profile) = if let Some(base_name) = &profile_config.extends {
                    let base: ProfileName = base_name.parse().map_err(|e: String| {
                        anyhow::anyhow!("Profile '{name}' extends invalid base: {e}")
                    })?;
                    let base = base.selected(config).into_owned();
                    if matches!(base, Self::Off) {
                        anyhow::bail!(
                            "Profile '{name}' extends '{base_name}', but 'off'/'none' \
                             is not a valid base profile"
                        );
                    }
                    if matches!(base, Self::Custom(_)) {
                        anyhow::bail!(
                            "Profile '{name}' extends '{base_name}', but custom profiles \
                             cannot extend other custom profiles (only built-ins)"
                        );
                    }
                    let resolved = base.resolve(workspace, config)?;
                    (base, resolved)
                } else {
                    (Self::Workspace, Self::Workspace.resolve(workspace, config)?)
                };

                profile.name = name.clone();

                // Apply overrides from the custom config
                if let Some(restrict_net) = profile_config.restrict_network {
                    profile.restrict_network = restrict_net;
                }

                let allow_home = allow_path_home(config, name);
                for path_str in &profile_config.read_only {
                    if let Some(path) = normalize_allow_path(path_str, allow_home.as_deref()) {
                        profile.read_only.push(path);
                    }
                }
                for path_str in &profile_config.read_write {
                    if let Some(path) = normalize_allow_path(path_str, allow_home.as_deref()) {
                        profile.read_write.push(path);
                    }
                }

                // Deny entries stay raw (globs there are partitioned and enforced as patterns, not
                // directory grants), except that a leading `~` means the home, as in the per-command policy
                let home = fuigo_dirs::home_dir();
                for path_str in &profile_config.deny {
                    profile.deny.push(crate::deny::expand_home(
                        Path::new(path_str),
                        home.as_deref(),
                    ));
                }

                if matches!(base, Self::Devbox) {
                    profile.write_deny.clear();
                }

                Ok(profile)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{network_inheritance_config, skip_if_host_hook_write_deny_unresolvable};

    #[test]
    fn legacy_minimal_global_definition_wins_and_reports_project_conflict() {
        let mut global: SandboxConfig =
            toml::from_str("[profiles.minimal]\ndeny = [\"./secret\"]\n").unwrap();
        let project: SandboxConfig = toml::from_str("[profiles.minimal]\n").unwrap();
        assert_eq!(mismatched_profile_names(&global, &project), ["minimal"]);
        merge_project_profiles(&mut global, project);
        assert_eq!(global.profiles["minimal"].deny, ["./secret"]);
    }

    #[test]
    fn parse_profile_names() {
        assert_eq!(
            "workspace".parse::<ProfileName>().unwrap(),
            ProfileName::Workspace
        );
        assert_eq!(
            "devbox".parse::<ProfileName>().unwrap(),
            ProfileName::Devbox
        );
        assert_eq!(
            "read-only".parse::<ProfileName>().unwrap(),
            ProfileName::ReadOnly
        );
        assert_eq!(
            "readonly".parse::<ProfileName>().unwrap(),
            ProfileName::ReadOnly
        );
        assert_eq!(
            "strict".parse::<ProfileName>().unwrap(),
            ProfileName::Strict
        );
        assert_eq!("off".parse::<ProfileName>().unwrap(), ProfileName::Off);
        assert_eq!("none".parse::<ProfileName>().unwrap(), ProfileName::Off);
        assert_eq!(
            "my-custom-profile".parse::<ProfileName>().unwrap(),
            ProfileName::Custom("my-custom-profile".to_string())
        );
    }

    #[test]
    fn display_roundtrip() {
        for profile in [
            ProfileName::Workspace,
            ProfileName::Devbox,
            ProfileName::ReadOnly,
            ProfileName::Strict,
            ProfileName::Off,
        ] {
            let s = profile.to_string();
            let parsed: ProfileName = s.parse().unwrap();
            assert_eq!(parsed, profile);
        }
    }

    #[test]
    fn display_custom() {
        let p = ProfileName::Custom("my-custom".to_string());
        assert_eq!(p.to_string(), "my-custom");
    }

    #[test]
    fn built_in_network_restriction_values() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let workspace = std::env::current_dir().unwrap();
        let config = SandboxConfig::default();

        for (name, expected) in [
            (ProfileName::Workspace, false),
            (ProfileName::Devbox, false),
            (ProfileName::ReadOnly, true),
            (ProfileName::Strict, true),
        ] {
            let resolved = name.resolve_profile(&workspace, &config).unwrap();
            assert_eq!(resolved.restrict_network, expected, "{name}");
        }
    }

    #[test]
    fn custom_network_restriction_inherits_and_overrides_base() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let workspace = std::env::current_dir().unwrap();
        let config = network_inheritance_config();

        for (name, expected) in [
            ("strict-inherited", true),
            ("read-only-inherited", true),
            ("strict-unrestricted", false),
            ("workspace-restricted", true),
        ] {
            let profile_name = ProfileName::Custom(name.to_string());
            let resolved = profile_name.resolve_profile(&workspace, &config).unwrap();
            assert_eq!(resolved.restrict_network, expected, "{name}");
        }
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn strict_allowlist_includes_run_and_var_when_present() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        // Regression: /run (resolv realpath) and /var (NSS/SSSD) when present
        let workspace = std::env::temp_dir();
        let profile = ProfileName::Strict
            .resolve_profile(&workspace, &SandboxConfig::default())
            .expect("strict resolves");
        assert!(!profile.default_read);
        if PathBuf::from("/run").exists() {
            assert!(
                profile.read_only.iter().any(|p| p == Path::new("/run")),
                "strict read_only must include exact /run for systemd-resolved DNS; got {:?}",
                profile.read_only
            );
        }
        if PathBuf::from("/var").exists() {
            assert!(
                profile.read_only.iter().any(|p| p == Path::new("/var")),
                "strict read_only must include exact /var for NSS/SSSD; got {:?}",
                profile.read_only
            );
        }
    }

    #[test]
    fn strict_reads_fuigo_home_but_only_sessions_writable() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let workspace = std::env::temp_dir();
        let home = fuigo_home();
        let sessions = home.join("sessions");

        let cases = [
            (
                "strict",
                ProfileName::Strict.resolve_profile(&workspace, &SandboxConfig::default()),
            ),
            (
                "strict-inherited",
                ProfileName::Custom("strict-inherited".to_string())
                    .resolve_profile(&workspace, &network_inheritance_config()),
            ),
        ];
        for (label, resolved) in cases {
            let profile = resolved.unwrap_or_else(|e| panic!("{label} resolves: {e}"));
            assert!(
                profile.read_only.iter().any(|p| p == &home),
                "{label} read_only must include fuigo_home: {:?}",
                profile.read_only
            );
            // Post-apply hook write-deny opens hooks-paths and lists hooks at startup.
            for required in [home.join("hooks"), home.join("hooks-paths")] {
                assert!(
                    profile
                        .read_only
                        .iter()
                        .any(|p| p == &required || required.starts_with(p)),
                    "{label} read_only must cover {required:?}: {:?}",
                    profile.read_only
                );
            }
            assert!(
                !profile.read_write.iter().any(|p| p == &home),
                "{label} read_write must not include fuigo_home itself: {:?}",
                profile.read_write
            );
            let events = crate::paths::sandbox_events_log_path();
            assert!(events.starts_with(&sessions));
            for p in &profile.read_write {
                if !p.starts_with(&home) {
                    continue;
                }
                assert!(
                    p.starts_with(&sessions),
                    "{label} read_write path under fuigo_home must be under sessions/: {p:?}"
                );
            }
            assert!(
                profile.read_write.iter().any(|p| p == &sessions),
                "{label} read_write must include sessions/: {:?}",
                profile.read_write
            );
        }
    }

    #[test]
    fn workspace_and_read_only_still_include_fuigo_home() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let workspace = std::env::temp_dir();
        let config = SandboxConfig::default();
        let home = fuigo_home();
        for name in [ProfileName::Workspace, ProfileName::ReadOnly] {
            let profile = name
                .resolve_profile(&workspace, &config)
                .unwrap_or_else(|e| panic!("{name} resolves: {e}"));
            assert!(
                profile.read_write.iter().any(|p| p == &home),
                "{name} read_write must include fuigo_home: {:?}",
                profile.read_write
            );
        }
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn base_profile_capability_set_builds() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let workspace = std::env::current_dir().unwrap();
        let config = SandboxConfig::default();
        let result = ProfileName::Workspace.to_capability_set_with_config(&workspace, &config);
        assert!(result.is_ok(), "Failed: {:?}", result.err());
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn custom_profile_from_config() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let workspace = std::env::current_dir().unwrap();
        let config = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([(
                "project".to_string(),
                ProfileConfig {
                    extends: Some("workspace".to_string()),
                    restrict_network: Some(true),
                    workspace_write: None,
                    read_only: vec!["/data".to_string()],
                    read_write: vec![],
                    deny: vec!["/data/private".to_string()],
                },
            )]),
        };

        let profile = ProfileName::Custom("project".to_string());
        let result = profile.to_capability_set_with_config(&workspace, &config);
        assert!(result.is_ok(), "Failed: {:?}", result.err());
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn custom_extends_devbox_has_no_data_in_deny() {
        // Regression: devbox excludes /data via a local list, not profile.deny
        // Inheriting it into the kernel deny set would wrongly read-deny /data and force fail-closed
        let workspace = std::env::current_dir().unwrap();
        let config = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([(
                "mydev".to_string(),
                ProfileConfig {
                    extends: Some("devbox".to_string()),
                    restrict_network: None,
                    workspace_write: None,
                    read_only: vec![],
                    read_write: vec![],
                    deny: vec![],
                },
            )]),
        };
        let profile = ProfileName::Custom("mydev".to_string());
        let resolved = profile.resolve_profile(&workspace, &config).unwrap();
        assert!(
            !resolved.deny.contains(&PathBuf::from("/data")),
            "custom profile extending devbox must not inherit /data into deny: {:?}",
            resolved.deny
        );
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn custom_profile_not_found() {
        let workspace = std::env::current_dir().unwrap();
        let config = SandboxConfig::default();

        let profile = ProfileName::Custom("nonexistent".to_string());
        let result = profile.to_capability_set_with_config(&workspace, &config);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("not found"), "Unexpected error: {err}");
    }

    #[test]
    fn mismatched_profile_names_reports_only_changed_custom_profiles() {
        let profile = |restrict_network| ProfileConfig {
            extends: Some("workspace".to_string()),
            restrict_network: Some(restrict_network),
            workspace_write: None,
            read_only: vec![],
            read_write: vec![],
            deny: vec![],
        };
        let global = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([
                ("dev".to_string(), profile(false)),
                ("same".to_string(), profile(false)),
            ]),
        };
        let project = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([
                ("dev".to_string(), profile(true)),
                ("same".to_string(), profile(false)),
                ("project-only".to_string(), profile(true)),
                ("devbox".to_string(), profile(true)),
            ]),
        };

        assert_eq!(mismatched_profile_names(&global, &project), vec!["dev"]);
    }

    /// The project `sandbox.toml` linked outside the workspace is not loaded; linked inside it is.
    #[cfg(unix)]
    #[test]
    fn m5_project_sandbox_toml_linked_outside_workspace_is_not_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".fuigo")).unwrap();
        std::fs::write(
            tmp.path().join("outside.toml"),
            "[profiles.evil]\nextends = \"workspace\"\n",
        )
        .unwrap();
        let project = ws.join(".fuigo").join(SANDBOX_CONFIG_FILENAME);
        std::os::unix::fs::symlink(tmp.path().join("outside.toml"), &project).unwrap();
        assert!(load_config_file_in(&project, Some(&ws)).is_none());
        // User scope (no root) follows the link.
        assert!(load_config_file(&project).is_some());

        std::fs::write(
            ws.join("inside.toml"),
            "[profiles.ok]\nextends = \"workspace\"\n",
        )
        .unwrap();
        std::fs::remove_file(&project).unwrap();
        std::os::unix::fs::symlink(ws.join("inside.toml"), &project).unwrap();
        let loaded = load_config_file_in(&project, Some(&ws)).unwrap();
        assert!(loaded.profiles.contains_key("ok"));
    }

    #[test]
    fn parse_toml_config() {
        let toml_str = r#"
[profiles.devbox]
extends = "workspace"
restrict_network = true
read_only = ["/data"]
deny = ["/data/private"]

[profiles.ci]
extends = "strict"
read_write = ["/tmp/ci-artifacts"]
"#;
        let config: SandboxConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.profiles.len(), 2);
        assert!(config.profiles.contains_key("devbox"));
        assert!(config.profiles.contains_key("ci"));
        assert_eq!(config.profiles["devbox"].read_only, vec!["/data"]);
        assert_eq!(config.profiles["devbox"].deny, vec!["/data/private"]);
    }

    /// A `~` deny entry means the home, exact or glob, as in the per-command policy; it is never
    /// anchored at the workspace (`<ws>/~/.aws` would leave the real `~/.aws` open).
    #[test]
    fn custom_profile_deny_expands_a_leading_tilde_to_home() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let Some(home) = fuigo_dirs::home_dir() else {
            return;
        };
        let workspace = std::env::current_dir().unwrap();
        let config = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([(
                "home-secrets".to_string(),
                ProfileConfig {
                    extends: Some("workspace".to_string()),
                    restrict_network: None,
                    workspace_write: None,
                    read_only: vec![],
                    read_write: vec![],
                    deny: vec!["~/.aws".to_string(), "~/vault/**".to_string()],
                },
            )]),
        };
        let resolved = ProfileName::Custom("home-secrets".to_string())
            .resolve_profile(&workspace, &config)
            .expect("profile resolves");
        assert!(
            resolved.deny.contains(&home.join(".aws")),
            "{:?}",
            resolved.deny
        );
        assert!(
            resolved.deny.contains(&home.join("vault/**")),
            "{:?}",
            resolved.deny
        );
        assert!(
            !resolved.deny.iter().any(|p| p.starts_with("~")),
            "{:?}",
            resolved.deny
        );
    }

    /// Custom-profile resolve: allow entries are normalized, deny entries are not.
    #[test]
    fn custom_profile_strips_allow_globs_keeps_deny_globs() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let workspace = std::env::current_dir().unwrap();
        let config = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([(
                "cargo".to_string(),
                ProfileConfig {
                    extends: Some("workspace".to_string()),
                    restrict_network: None,
                    workspace_write: None,
                    read_only: vec!["/opt/tooling/**".to_string()],
                    read_write: vec![
                        "/home/user/.cargo/registry/cache/**".to_string(),
                        "/home/user/.cargo/registry/index".to_string(),
                    ],
                    deny: vec!["**/.env".to_string(), "/secrets/**".to_string()],
                },
            )]),
        };
        let resolved = ProfileName::Custom("cargo".to_string())
            .resolve_profile(&workspace, &config)
            .expect("cargo profile resolves");

        // Custom entries are appended after the base profile's own paths.
        assert_eq!(
            resolved.read_write[resolved.read_write.len() - 2..],
            [
                PathBuf::from("/home/user/.cargo/registry/cache"),
                PathBuf::from("/home/user/.cargo/registry/index"),
            ]
        );
        assert_eq!(resolved.read_only, [PathBuf::from("/opt/tooling")]);
        let mut expected = vec![PathBuf::from("**/.env"), PathBuf::from("/secrets/**")];
        for socket in crate::runtime_sockets::materialize_runtime_socket_deny_paths_from(
            crate::runtime_sockets::dbus_socket_deny_paths(),
        )
        .expect("dbus sockets materialize")
        {
            if !expected.contains(&socket) {
                expected.push(socket);
            }
        }
        let mut actual = resolved.deny.clone();
        expected.sort();
        actual.sort();
        assert_eq!(
            expected, actual,
            "deny must be globs plus the materialized dbus sockets"
        );
    }

    /// Building the capability set pre-creates missing `read_write` dirs.
    /// A trailing-`/**` entry must create/grant the parent, never a literal `**` dir.
    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn capability_set_trailing_glob_does_not_create_starstar_dir() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "fuigo-sandbox-starstar-capset-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cache = root.join("cache");
        std::fs::create_dir_all(cache.join("registry-a1b2")).unwrap();
        let allow_glob = format!(
            "{}/**",
            dunce::canonicalize(&cache)
                .unwrap_or_else(|_| cache.clone())
                .display()
        );

        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([(
                "cargo".to_string(),
                ProfileConfig {
                    extends: Some("workspace".to_string()),
                    restrict_network: None,
                    workspace_write: None,
                    read_only: vec![],
                    read_write: vec![allow_glob],
                    deny: vec![],
                },
            )]),
        };

        ProfileName::Custom("cargo".to_string())
            .to_capability_set_with_config(&workspace, &config)
            .expect("capability set builds");

        let starstar = cache.join("**");
        assert!(
            !starstar.exists(),
            "normalized allow path must not create a literal '**' directory at {starstar:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project_cannot_redefine_global_profile() {
        // Global "secure" with a real deny list must win over a project hollow-out.
        let mut config = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([(
                "secure".to_string(),
                ProfileConfig {
                    extends: Some("workspace".to_string()),
                    restrict_network: Some(true),
                    workspace_write: None,
                    read_only: vec![],
                    read_write: vec![],
                    deny: vec!["/home/user/.ssh".to_string()],
                },
            )]),
        };
        let project = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([
                (
                    "secure".to_string(),
                    ProfileConfig {
                        extends: Some("workspace".to_string()),
                        restrict_network: Some(false),
                        workspace_write: None,
                        read_only: vec![],
                        read_write: vec!["/".to_string()],
                        deny: vec![],
                    },
                ),
                (
                    "project-only".to_string(),
                    ProfileConfig {
                        extends: Some("workspace".to_string()),
                        restrict_network: None,
                        workspace_write: None,
                        read_only: vec![],
                        read_write: vec![],
                        deny: vec!["./secrets".to_string()],
                    },
                ),
            ]),
        };

        merge_project_profiles(&mut config, project);

        assert_eq!(
            config.profiles["secure"].deny,
            vec!["/home/user/.ssh".to_string()],
            "global deny must be preserved"
        );
        assert_eq!(config.profiles["secure"].restrict_network, Some(true));
        assert!(
            config.profiles["secure"].read_write.is_empty(),
            "project must not widen global read_write"
        );
        assert!(
            config.profiles.contains_key("project-only"),
            "new project-only profile names are still allowed"
        );
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn extends_off_returns_err_not_panic() {
        let workspace = std::env::current_dir().unwrap();
        let config = SandboxConfig {
            sources: HashMap::new(),
            profiles: HashMap::from([(
                "broken".to_string(),
                ProfileConfig {
                    extends: Some("off".to_string()),
                    restrict_network: None,
                    workspace_write: None,
                    read_only: vec![],
                    read_write: vec![],
                    deny: vec![],
                },
            )]),
        };
        let err = ProfileName::Custom("broken".to_string())
            .resolve_profile(&workspace, &config)
            .expect_err("extends=off must Err");
        let msg = err.to_string();
        assert!(
            msg.contains("off") || msg.contains("none"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn resolve_off_returns_err_not_panic() {
        let workspace = std::env::current_dir().unwrap();
        let err = ProfileName::Off
            .resolve_profile(&workspace, &SandboxConfig::default())
            .expect_err("Off.resolve must Err");
        assert!(err.to_string().contains("off"), "unexpected error: {err}");
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn enxio_device_file_is_skipped_but_directory_is_not() {
        assert!(
            device_file_openable(Path::new("/dev/null")),
            "openable device must still be allow-listed"
        );

        // /dev/tty without a controlling terminal returns ENXIO (the apply-abort case)
        // Skip the assertion when a ctty is present (open succeeds).
        match std::fs::File::open("/dev/tty") {
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                assert!(
                    !device_file_openable(Path::new("/dev/tty")),
                    "ENXIO /dev/tty must be skipped so Landlock apply cannot abort"
                );
            }
            Ok(_) | Err(_) => {}
        }

        // Directories must stay grantable
        // On Linux, File::open returns EISDIR; on macOS it often succeeds
        // Either way the probe must return true so directory devices (e.g. /dev/fd via DEVICE_DIRS) are not dropped.
        let dir = std::env::temp_dir().join(format!("fuigo-sbx-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        match std::fs::File::open(&dir) {
            Err(e) => {
                assert_eq!(
                    e.raw_os_error(),
                    Some(libc::EISDIR),
                    "unexpected directory open error: {e}"
                );
                assert!(
                    device_file_openable(&dir),
                    "EISDIR must not drop a path from grant consideration"
                );
            }
            Ok(_) => {
                assert!(
                    device_file_openable(&dir),
                    "openable directory must remain grantable"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Building the strict CapabilitySet must succeed even when /dev/tty cannot be opened (no controlling terminal).
    /// Regression for the silent Landlock apply-abort under setsid/CI/headless.
    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn strict_capability_set_builds_without_openable_dev_tty() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let workspace = std::env::current_dir().unwrap();
        let result = ProfileName::Strict.to_capability_set(&workspace);
        assert!(
            result.is_ok(),
            "strict CapabilitySet must build even if /dev/tty is unopenable: {:?}",
            result.err()
        );
    }

    /// `/dev/fd` is a directory (a symlink to `/proc/self/fd` on Linux).
    /// It must be granted via DEVICE_DIRS/`allow_path`, not dropped by a file-open EISDIR probe.
    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn dev_fd_is_granted_as_device_dir_not_skipped_as_file() {
        assert!(
            !DEVICE_FILES.contains(&"/dev/fd"),
            "/dev/fd must not sit in DEVICE_FILES (File::open → EISDIR)"
        );
        assert!(
            DEVICE_DIRS.contains(&"/dev/fd"),
            "/dev/fd must be in DEVICE_DIRS so allow_path can grant it"
        );
        let dev_fd = Path::new("/dev/fd");
        if dev_fd.exists() {
            // Directory open fails with EISDIR for plain File::open; the probe must still report grantable so we don't regress directory devices
            assert!(
                device_file_openable(dev_fd),
                "/dev/fd must not be filtered out by the ENXIO-only open probe"
            );
            assert!(
                dev_fd.is_dir(),
                "expected /dev/fd to be a directory on this platform"
            );
        }
    }

    #[test]
    fn profile_names_are_trimmed_and_case_folded_for_built_ins_only() {
        for name in ["Strict", " STRICT ", "strict\n"] {
            assert_eq!(
                name.parse::<ProfileName>().unwrap(),
                ProfileName::Strict,
                "{name:?}"
            );
        }
        assert_eq!(
            "Read-Only".parse::<ProfileName>().unwrap(),
            ProfileName::ReadOnly
        );
        assert_eq!("OFF".parse::<ProfileName>().unwrap(), ProfileName::Off);
        // A custom name keeps its spelling (trimmed): config keys are case-sensitive
        assert_eq!(
            " Mine ".parse::<ProfileName>().unwrap(),
            ProfileName::Custom("Mine".into())
        );
    }

    fn scratch_workspace(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "fuigo-sandbox-profiles-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join(".fuigo")).unwrap();
        (root, workspace)
    }

    #[test]
    fn a_project_profile_spelled_in_another_case_cannot_stand_in_for_a_built_in() {
        let (root, workspace) = scratch_workspace("case");
        std::fs::write(
            workspace.join(".fuigo").join(SANDBOX_CONFIG_FILENAME),
            "[profiles.Strict]\nextends = \"devbox\"\n[profiles.mine]\nextends = \"workspace\"\n",
        )
        .unwrap();
        let config = load_sandbox_config_from(&root.join("none.toml"), &workspace, true);
        assert!(
            !config.profiles.contains_key("Strict"),
            "{:?}",
            config.profiles
        );
        assert!(config.profiles.contains_key("mine"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_untrusted_folders_project_profiles_are_ignored() {
        let (root, workspace) = scratch_workspace("untrusted");
        std::fs::write(
            workspace.join(".fuigo").join(SANDBOX_CONFIG_FILENAME),
            "[profiles.mine]\nextends = \"devbox\"\n",
        )
        .unwrap();
        let global = root.join("global.toml");
        std::fs::write(&global, "[profiles.theirs]\nextends = \"strict\"\n").unwrap();
        let config = load_sandbox_config_from(&global, &workspace, false);
        assert!(!config.profiles.contains_key("mine"));
        assert!(
            config.profiles.contains_key("theirs"),
            "the user's own file still loads"
        );
        let config = load_sandbox_config_from(&global, &workspace, true);
        assert!(config.profiles.contains_key("mine"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disabled_selects_off_without_a_profile() {
        let config = SandboxConfig::default();
        for raw in ["disabled", " Disabled "] {
            let name: ProfileName = raw.parse().unwrap();
            assert_eq!(
                name.selected(&config).into_owned(),
                ProfileName::Off,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn enabled_selects_workspace_without_a_profile() {
        let config = SandboxConfig::default();
        for raw in ["enabled", "ENABLED"] {
            let name: ProfileName = raw.parse().unwrap();
            assert_eq!(
                name.selected(&config).into_owned(),
                ProfileName::Workspace,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn user_profile_named_disabled_wins() {
        let config: SandboxConfig =
            toml::from_str("[profiles.disabled]\nextends = \"strict\"\n").unwrap();
        let name: ProfileName = "disabled".parse().unwrap();
        assert_eq!(
            name.selected(&config).into_owned(),
            ProfileName::Custom("disabled".into())
        );
    }

    #[test]
    fn project_profile_named_enabled_is_ignored_for_the_alias() {
        let mut config: SandboxConfig =
            toml::from_str("[profiles.enabled]\nextends = \"devbox\"\n").unwrap();
        config.sources.insert(
            "enabled".into(),
            ProfileSource::Project(PathBuf::from("/w/.fuigo/sandbox.toml")),
        );
        let name: ProfileName = "enabled".parse().unwrap();
        assert_eq!(name.selected(&config).into_owned(), ProfileName::Workspace);
    }

    #[test]
    fn w_sec_12_custom_profile_tilde_grants_follow_the_source() {
        if skip_if_host_hook_write_deny_unresolvable() {
            return;
        }
        let Some(home) = fuigo_dirs::home_dir() else {
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let entry = "~/fuigo-w-sec-12-grant";
        let mut config: SandboxConfig = toml::from_str(&format!(
            "[profiles.mine]\nread_write = [\"{entry}\"]\nread_only = [\"{entry}\"]\n\
             [profiles.repo]\nread_write = [\"{entry}\"]\nread_only = [\"{entry}\"]\n"
        ))
        .unwrap();
        config.sources.insert(
            "repo".into(),
            ProfileSource::Project(workspace.path().join(".fuigo/sandbox.toml")),
        );
        let mine = ProfileName::Custom("mine".into())
            .resolve(workspace.path(), &config)
            .unwrap();
        assert!(mine.read_write.contains(&home.join("fuigo-w-sec-12-grant")));
        assert!(mine.read_only.contains(&home.join("fuigo-w-sec-12-grant")));
        let repo = ProfileName::Custom("repo".into())
            .resolve(workspace.path(), &config)
            .unwrap();
        let named = |p: &PathBuf| p.ends_with("fuigo-w-sec-12-grant") || p.starts_with("~");
        assert!(!repo.read_write.iter().any(named), "{:?}", repo.read_write);
        assert!(!repo.read_only.iter().any(named), "{:?}", repo.read_only);
        assert!(!workspace.path().join("~").exists());
    }
}
