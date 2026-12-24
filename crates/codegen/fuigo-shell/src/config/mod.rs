mod atomic_write;
pub mod reloader;
pub mod watcher;
use crate::bundle;
pub use fuigo_config_types::{
    DEFAULT_RECENCY_DECAY, MemoryConfig, MemoryDreamConfig, MemoryDreamSettings,
    MemoryEmbeddingConfig, MemoryEmbeddingSettings, MemoryFlushConfig, MemoryFlushSettings,
    MemoryGcConfig, MemoryGcSettings, MemoryIndexConfig, MemoryIndexSettings,
    MemoryInitialInjectionConfig, MemoryInitialInjectionSettings, MemorySearchConfig,
    MemorySearchSettings, MemorySessionConfig, MemorySessionSettings, MemorySettings,
    MemoryWatcherConfig, MemoryWatcherSettings, MmrConfig, MmrSettings, PruningConfig,
    PruningSettings, TemporalDecayConfig, TemporalDecaySettings,
};
use serde::Deserialize;
/// Configuration for subagent (task tool) support.
///
/// Parsed from the `[subagents]` section of `~/.fuigo/config.toml` or
/// `.fuigo/config.toml`.
/// Enabled by default; can be disabled via the `FUIGO_SUBAGENTS=0` env var or `[subagents] enabled = false` in config.toml.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SubagentsConfig {
    /// Whether subagent support is enabled.
    pub enabled: bool,
    /// Raw `[subagents] max_depth` (i64 so out-of-range parses; clamped to at least 1 at resolve).
    #[serde(default)]
    pub max_depth: Option<i64>,
    #[serde(default)]
    pub max_concurrent: Option<i64>,
    /// Concurrent subagent turn-sampling limit. See [`Self::resolve_sampling_limit`].
    #[serde(default)]
    pub sampling_limit: Option<i64>,
    /// `"queue"` or `"fail"`.
    #[serde(default)]
    pub limit_behavior: Option<String>,
    #[serde(default)]
    pub workflow_max_concurrent: Option<i64>,
    /// Per-subagent model ID overrides.
    /// Keys are agent names, values are model IDs that must exist in the available models registry.
    /// Parsed from `[subagents.models]` in config.toml.
    ///
    /// ```toml
    /// [subagents.models]
    /// explore = "grok-3-fast"
    /// plan = "grok-3"
    /// ```
    #[serde(default)]
    pub models: std::collections::HashMap<String, String>,
    /// Per-subagent enable/disable toggles.
    /// Keys are agent names, values are booleans.
    /// Omitted agents default to enabled (`true`).
    ///
    /// ```toml
    /// [subagents.toggle]
    /// explore = true
    /// plan = false
    /// ```
    #[serde(default)]
    pub toggle: std::collections::HashMap<String, bool>,
    /// Declarative subagent role definitions.
    ///
    /// ```toml
    /// [subagents.roles.researcher]
    /// description = "Deep research agent"
    /// default_capability_mode = "read-only"
    /// model = "grok-3"
    ///
    /// [subagents.roles.implementer]
    /// description = "Implementation agent with full access"
    /// default_capability_mode = "all"
    /// prompt_file = ".fuigo/prompts/implementer.md"
    /// ```
    #[serde(default)]
    pub roles: std::collections::HashMap<String, SubagentRole>,
    /// Named persona/SOUL definitions.
    ///
    /// ```toml
    /// [subagents.personas.researcher]
    /// instructions = "You are a thorough researcher. Always cite sources."
    ///
    /// [subagents.personas.concise]
    /// instructions = "Be extremely concise. No filler words."
    /// instructions_file = ".fuigo/personas/concise.md"
    /// ```
    #[serde(default)]
    pub personas: std::collections::HashMap<String, SubagentPersona>,
}
use fuigo_subagent_resolution::config::{SubagentPersona, SubagentRole};
impl SubagentsConfig {
    fn discover_personas_in_dir(&mut self, dir: &std::path::Path) {
        self.discover_personas_in_dir_contained(dir, None);
    }
    /// With `contain` set (project definitions), the folder must resolve inside the pinned project root and each file
    /// is read contained to it; a folder or file linked outside the project is skipped.
    fn discover_personas_in_dir_contained(
        &mut self,
        dir: &std::path::Path,
        contain: Option<&fuigo_dirs::contained::PinnedRoot>,
    ) {
        if !dir.is_dir() {
            return;
        }
        if let Some(root) = contain
            && !fuigo_dirs::contained::is_contained(dir, root)
        {
            tracing::debug!(dir = %dir.display(), "Skipping personas folder linked outside the project");
            return;
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(error = %e, "Failed to read personas directory");
                return;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
                continue;
            };
            if self.personas.contains_key(&name) {
                continue;
            }
            match fuigo_dirs::contained::read_scoped(&path, contain) {
                Ok(content) => match toml::from_str::<SubagentPersona>(&content) {
                    Ok(mut persona) => {
                        persona.source_dir = path.parent().map(|p| p.to_path_buf());
                        persona.contain_root = contain.cloned();
                        persona.source_path = Some(path.display().to_string());
                        tracing::debug!(persona = %name, "Loaded persona from file");
                        self.personas.insert(name, persona);
                    }
                    Err(e) => {
                        tracing::warn!(persona = %name, error = %e, "Failed to parse persona file");
                    }
                },
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to read persona file");
                }
            }
        }
    }
    fn discover_roles_in_dir(&mut self, dir: &std::path::Path) {
        self.discover_roles_in_dir_contained(dir, None);
    }
    /// With `contain` set (project definitions), the folder must resolve inside the pinned project root and each file
    /// is read contained to it; a folder or file linked outside the project is skipped.
    fn discover_roles_in_dir_contained(
        &mut self,
        dir: &std::path::Path,
        contain: Option<&fuigo_dirs::contained::PinnedRoot>,
    ) {
        if !dir.is_dir() {
            return;
        }
        if let Some(root) = contain
            && !fuigo_dirs::contained::is_contained(dir, root)
        {
            tracing::debug!(dir = %dir.display(), "Skipping roles folder linked outside the project");
            return;
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(error = %e, "Failed to read roles directory");
                return;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(String::from) else {
                continue;
            };
            if self.roles.contains_key(&name) {
                tracing::debug!(role = %name, "Skipping file-based role, higher-priority config takes precedence");
                continue;
            }
            match fuigo_dirs::contained::read_scoped(&path, contain) {
                Ok(content) => match toml::from_str::<SubagentRole>(&content) {
                    Ok(mut role) => {
                        role.source_dir = path.parent().map(|p| p.to_path_buf());
                        role.contain_root = contain.cloned();
                        tracing::debug!(role = %name, "Loaded role from file");
                        self.roles.insert(name, role);
                    }
                    Err(e) => {
                        tracing::warn!(
                            role = %name,
                            path = %path.display(),
                            error = %e,
                            "Failed to parse role file"
                        );
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "Failed to read role file"
                    );
                }
            }
        }
    }
    /// Check if a subagent is enabled.
    /// Returns `true` if the agent is not in the toggle map (default enabled).
    pub fn is_subagent_enabled(&self, name: &str) -> bool {
        self.toggle.get(name).copied().unwrap_or(true)
    }
    /// Look up a role by name.
    pub fn get_role(&self, name: &str) -> Option<&SubagentRole> {
        self.roles.get(name)
    }
    /// Look up a persona by name.
    pub fn get_persona(&self, name: &str) -> Option<&SubagentPersona> {
        self.personas.get(name)
    }
    /// Discover personas from `.fuigo/personas/` directory.
    ///
    /// File-based personas are loaded from `{cwd}/.fuigo/personas/*.toml`.
    /// Each file defines a single `SubagentPersona`. The file stem becomes the persona name.
    /// Inline config takes precedence.
    pub(crate) fn discover_personas(&mut self, cwd: &std::path::Path) {
        let dir = cwd.join(".fuigo").join("personas");
        match fuigo_dirs::contained::PinnedRoot::pin(cwd) {
            Ok(root) => self.discover_personas_in_dir_contained(&dir, Some(&root)),
            Err(e) => {
                tracing::debug!(error = %e, "Cannot pin project root; skipping project personas")
            }
        }
    }
    /// Validate all role definitions. Returns a list of (role_name, error_message) for invalid entries.
    pub fn validate_roles(&self) -> Vec<(String, String)> {
        let valid_modes = ["read-only", "read-write", "execute", "all"];
        let mut errors = Vec::new();
        for (name, role) in &self.roles {
            if role.description.is_empty() {
                errors.push((name.clone(), "description is required".to_string()));
            }
            if let Some(ref mode) = role.default_capability_mode
                && !valid_modes.contains(&mode.as_str())
            {
                errors.push((
                    name.clone(),
                    format!(
                        "invalid default_capability_mode \"{mode}\", \
                         must be one of: {}",
                        valid_modes.join(", ")
                    ),
                ));
            }
            if let Some(ref pf) = role.prompt_file
                && pf.trim().is_empty()
            {
                errors.push((
                    name.clone(),
                    "prompt_file must not be empty or whitespace".to_string(),
                ));
            }
        }
        errors
    }
    /// Discover roles from `.fuigo/roles/` directory and merge with inline config.
    ///
    /// File-based roles are loaded from `{cwd}/.fuigo/roles/*.toml`.
    /// Each file defines a single `SubagentRole` (same schema as inline `[subagents.roles.*]`). The file stem becomes the role name.
    ///
    /// Precedence: inline config roles override file-based roles with the same name.
    pub(crate) fn discover_roles(&mut self, cwd: &std::path::Path) {
        let roles_dir = cwd.join(".fuigo").join("roles");
        match fuigo_dirs::contained::PinnedRoot::pin(cwd) {
            Ok(root) => self.discover_roles_in_dir_contained(&roles_dir, Some(&root)),
            Err(e) => {
                tracing::debug!(error = %e, "Cannot pin project root; skipping project roles")
            }
        }
    }
    pub const ENV_MAX_SPAWNS: &'static str = "FUIGO_SUBAGENTS_MAX_SPAWNS";
    /// Spawns one session at depth >= 1 may make over its life (design F1 §3.4). Inert at the default depth of 1.
    pub const DEFAULT_MAX_SPAWNS: u32 = 8;
    /// Precedence: env > `[subagents] max_spawns_per_agent` > [`Self::DEFAULT_MAX_SPAWNS`]. An invalid or negative
    /// value warns and falls through (R-18 g).
    pub(crate) fn resolve_max_spawns(env: Option<&str>, config: Option<i64>) -> u32 {
        let valid = |v: i64, source: &str| match u32::try_from(v) {
            Ok(v) => Some(v),
            Err(_) if v > 0 => Some(u32::MAX),
            Err(_) => {
                tracing::warn!(
                    source,
                    value = v,
                    "negative subagents max_spawns_per_agent; ignoring"
                );
                None
            }
        };
        let env = env.and_then(|raw| match raw.trim().parse::<i64>() {
            Ok(v) => valid(v, Self::ENV_MAX_SPAWNS),
            Err(_) => {
                tracing::warn!(
                    value = %raw,
                    "invalid FUIGO_SUBAGENTS_MAX_SPAWNS (expected integer); ignoring"
                );
                None
            }
        });
        env.or_else(|| config.and_then(|v| valid(v, "config.toml")))
            .unwrap_or(Self::DEFAULT_MAX_SPAWNS)
    }
    /// [`Self::resolve_max_spawns`] from the process env and the effective config, read when a nested spawn is charged.
    pub(crate) fn max_spawns_per_agent() -> u32 {
        let config = load_effective_config().ok().and_then(|c| {
            c.get("subagents")?
                .get("max_spawns_per_agent")?
                .as_integer()
        });
        Self::resolve_max_spawns(std::env::var(Self::ENV_MAX_SPAWNS).ok().as_deref(), config)
    }
    pub const ENV_MAX_DEPTH: &'static str = "FUIGO_SUBAGENTS_MAX_DEPTH";
    pub const DEFAULT_MAX_DEPTH: u32 = 1;
    /// The clamp floor, kept apart from [`Self::DEFAULT_MAX_DEPTH`] so a later default change never rewrites an explicit 1.
    pub const MIN_MAX_DEPTH: u32 = 1;
    /// Clamp to `MIN_MAX_DEPTH..=u32::MAX`. Values below 1 (including 0 and negatives) warn and become 1 so the top-level session can always spawn.
    pub(crate) fn clamp_max_depth(raw: i64, source: &str) -> u32 {
        if raw < i64::from(Self::MIN_MAX_DEPTH) {
            tracing::warn!(
                source,
                value = raw,
                "subagents max_depth < 1; clamping to 1"
            );
            Self::MIN_MAX_DEPTH
        } else if raw > i64::from(u32::MAX) {
            tracing::warn!(
                source,
                value = raw,
                "subagents max_depth exceeds u32::MAX; clamping"
            );
            u32::MAX
        } else {
            raw as u32
        }
    }
    /// Precedence: env > TOML > remote > [`Self::DEFAULT_MAX_DEPTH`].
    ///
    /// Depth 0 is the top-level session; a child is parent+1. Spawn is rejected when `depth >= max`.
    /// So `max = 1` allows only top-level spawns; nested spawns from a first-level subagent need `max >= 2`.
    pub(crate) fn resolve_max_depth(
        env: Option<&str>,
        config: Option<i64>,
        remote: Option<u32>,
    ) -> u32 {
        if let Some(raw) = env {
            match raw.trim().parse::<i64>() {
                Ok(v) => return Self::clamp_max_depth(v, "env"),
                Err(_) => {
                    tracing::warn!(
                        value = %raw,
                        "invalid FUIGO_SUBAGENTS_MAX_DEPTH (expected integer); ignoring"
                    );
                }
            }
        }
        if let Some(v) = config {
            return Self::clamp_max_depth(v, "config");
        }
        if let Some(v) = remote {
            return Self::clamp_max_depth(i64::from(v), "remote");
        }
        Self::DEFAULT_MAX_DEPTH
    }
    pub const ENV_MAX_CONCURRENT: &'static str = "FUIGO_MAX_CONCURRENT_SUBAGENTS";
    pub const ENV_SAMPLING_LIMIT: &'static str = "FUIGO_SUBAGENT_SAMPLING_LIMIT";
    pub const ENV_LIMIT_BEHAVIOR: &'static str = "FUIGO_SUBAGENT_LIMIT_BEHAVIOR";
    pub const ENV_WORKFLOW_MAX_CONCURRENT: &'static str = "FUIGO_WORKFLOW_MAX_CONCURRENT_AGENTS";
    pub(crate) fn resolve_max_concurrent(
        env: Option<&str>,
        config: Option<i64>,
        remote: Option<u32>,
    ) -> usize {
        resolve_positive_count(
            Self::ENV_MAX_CONCURRENT,
            env,
            config,
            remote,
            fuigo_tools::implementations::fuigo_build::task::admission::DEFAULT_MAX_CONCURRENT,
        )
    }
    /// Resolve the subagent turn-sampling limit, clamped to [`crate::agent::subagent::MAX_SUBAGENT_SAMPLING_LIMIT`].
    /// `default` is the resolved concurrent-subagent bound (`FUIGO_MAX_CONCURRENT_SUBAGENTS`).
    /// A lower `FUIGO_SUBAGENT_SAMPLING_LIMIT`, `[subagents] sampling_limit`, or remote value caps sampling further.
    pub(crate) fn resolve_sampling_limit(
        env: Option<&str>,
        config: Option<i64>,
        remote: Option<u32>,
        default: usize,
    ) -> usize {
        let max = crate::agent::subagent::MAX_SUBAGENT_SAMPLING_LIMIT;
        let resolved =
            resolve_positive_count(Self::ENV_SAMPLING_LIMIT, env, config, remote, default);
        if resolved > max {
            tracing::warn!(
                name = Self::ENV_SAMPLING_LIMIT,
                resolved,
                max,
                "subagent sampling limit exceeds the ceiling; clamping"
            );
        }
        resolved.min(max)
    }
    pub(crate) fn resolve_workflow_max_concurrent(
        env: Option<&str>,
        config: Option<i64>,
        remote: Option<u32>,
    ) -> usize {
        resolve_positive_count(
            Self::ENV_WORKFLOW_MAX_CONCURRENT,
            env,
            config,
            remote,
            crate::session::workflow::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
        )
    }
    pub(crate) fn resolve_limit_behavior(
        env: Option<&str>,
        config: Option<&str>,
        remote: Option<&str>,
    ) -> fuigo_tools::implementations::fuigo_build::task::admission::LimitBehavior {
        use fuigo_tools::implementations::fuigo_build::task::admission::LimitBehavior;
        for (source, value) in [("env", env), ("config", config), ("remote", remote)] {
            let Some(value) = value else { continue };
            if value.eq_ignore_ascii_case("fail") {
                return LimitBehavior::Fail;
            }
            if value.eq_ignore_ascii_case("queue") {
                return LimitBehavior::Queue;
            }
            tracing::warn!(
                source,
                %value,
                "subagent limit_behavior is neither `queue` nor `fail`; ignoring"
            );
        }
        LimitBehavior::Queue
    }
    /// Resolve the final subagents config from all sources (in priority order):
    /// 1. CLI flag `--subagents` (absolute highest, always enables)
    /// 2. `FUIGO_SUBAGENTS` env var: `1`/`true` enables, `0`/`false` force-disables
    /// 3. Config file `[subagents]` section
    /// 4. Default (enabled)
    ///
    /// `enabled` is deliberately not remotely gated.
    /// Only explicit local intent (CLI flag, `FUIGO_SUBAGENTS`, `[subagents] enabled`) changes the default.
    ///
    /// Project files are excluded from this trust-independent base; Task boundaries overlay them using the parent cwd's authoritative trust verdict.
    pub fn resolve(cli_flag: bool, config: &toml::Value) -> Self {
        let user_fuigo_root = fuigo_config::user_fuigo_home();
        Self::resolve_base_with_sources(
            cli_flag,
            config,
            user_fuigo_root.as_deref(),
            &bundle::bundled_root(),
        )
    }
    pub(crate) fn resolve_base_with_sources(
        cli_flag: bool,
        config: &toml::Value,
        user_fuigo_root: Option<&std::path::Path>,
        bundled_root: &std::path::Path,
    ) -> Self {
        let mut result: Self = config
            .get("subagents")
            .and_then(|v| v.clone().try_into().ok())
            .unwrap_or_default();
        let resolved = crate::agent::config::resolve_enabled(
            if cli_flag { Some(true) } else { None },
            "FUIGO_SUBAGENTS",
            result.enabled,
            config.get("subagents").is_some(),
            None,
            true,
        );
        result.enabled = resolved.value;
        if let Some(root) = user_fuigo_root {
            result.discover_roles_in_dir(&root.join("roles"));
            result.discover_personas_in_dir(&root.join("personas"));
        }
        result.discover_roles_in_dir(&bundled_root.join("roles"));
        result.discover_personas_in_dir(&bundled_root.join("personas"));
        result
    }
    pub(crate) fn effective_definition_maps(
        roles: &std::collections::HashMap<String, SubagentRole>,
        personas: &std::collections::HashMap<String, SubagentPersona>,
        cwd: &std::path::Path,
        project_trusted: bool,
    ) -> (
        std::collections::HashMap<String, SubagentRole>,
        std::collections::HashMap<String, SubagentPersona>,
    ) {
        let mut project = Self::default();
        if project_trusted {
            project.discover_roles(cwd);
            project.discover_personas(cwd);
        }
        for (name, role) in roles {
            if role.source_dir.is_none() || !project.roles.contains_key(name) {
                project.roles.insert(name.clone(), role.clone());
            }
        }
        for (name, persona) in personas {
            if persona.source_path.is_none() || !project.personas.contains_key(name) {
                project.personas.insert(name.clone(), persona.clone());
            }
        }
        (project.roles, project.personas)
    }
}
/// Managed MCP connector fetching config (`[managed_mcps]` in config.toml).
///
/// See [`Self::resolve`] for full priority chain.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ManagedMcpsConfig {
    pub enabled: bool,
    pub gateway_tools_enabled: bool,
}
impl Default for ManagedMcpsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            gateway_tools_enabled: false,
        }
    }
}
impl ManagedMcpsConfig {
    /// Priority: requirements pin (`enabled` only) > env var > TOML > remote > default (enabled interactive, disabled headless).
    pub fn resolve(
        config: &toml::Value,
        remote: Option<&crate::util::config::RemoteSettings>,
        is_headless: bool,
        pinned: Option<bool>,
    ) -> Self {
        let mut result: Self = config
            .get("managed_mcps")
            .and_then(|v| v.clone().try_into().ok())
            .unwrap_or(Self {
                enabled: !is_headless,
                gateway_tools_enabled: false,
            });
        let managed_mcps_table = config.get("managed_mcps").and_then(|v| v.as_table());
        let has_local_enabled = managed_mcps_table.is_some_and(|t| t.contains_key("enabled"));
        let resolved = crate::agent::config::resolve_enabled(
            None,
            "FUIGO_MANAGED_MCPS_ENABLED",
            result.enabled,
            has_local_enabled,
            remote.and_then(|r| r.managed_mcps_enabled),
            !is_headless,
        );
        result.enabled = pinned.unwrap_or(resolved.value);
        let has_local_gateway_tools =
            managed_mcps_table.is_some_and(|t| t.contains_key("gateway_tools_enabled"));
        let gateway_resolved = crate::agent::config::resolve_enabled(
            None,
            "FUIGO_MANAGED_MCP_GATEWAY_TOOLS_ENABLED",
            result.gateway_tools_enabled,
            has_local_gateway_tools,
            remote.and_then(|r| r.managed_mcp_gateway_tools_enabled),
            false,
        );
        result.gateway_tools_enabled = result.enabled && gateway_resolved.value;
        result
    }
}
/// Auxiliary model overrides under `[models]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct ModelOverrideConfig {
    pub web_search: String,
    /// `None` = current model.
    pub session_summary: Option<String>,
    /// Compiled default (`grok-4.6`) when unset locally, remotely, and via env.
    pub image_description: Option<String>,
    /// Next-prompt suggestion model pin.
    /// Unlike the other overrides this does NOT fill a compiled default; see [`PromptSuggestModelPin`].
    #[serde(skip)]
    pub prompt_suggestion: PromptSuggestModelPin,
    /// Which helper models the user chose; see [`ExplicitHelperModels`].
    #[serde(skip)]
    pub explicit: ExplicitHelperModels,
}
impl Default for ModelOverrideConfig {
    fn default() -> Self {
        Self {
            web_search: crate::models::default_web_search_model().to_owned(),
            session_summary: None,
            image_description: None,
            prompt_suggestion: PromptSuggestModelPin::Unpinned,
            explicit: ExplicitHelperModels::default(),
        }
    }
}
/// The helper models a user (or their administrator) chose explicitly: a `[models]` key in a
/// config file, its environment variable, or its CLI flag. A value from remote settings or the
/// compiled default is not a choice, so it is `None` here.
///
/// P90 F6: during a subscription session a DEFAULT helper is routed to the subscription (a
/// default must not turn the subscription into a paid API call), but an EXPLICIT helper keeps
/// its own route (a user who picked, say, a local model for privacy must not see it replaced).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExplicitHelperModels {
    pub session_summary: Option<String>,
    pub image_description: Option<String>,
}
impl ExplicitHelperModels {
    /// How the session-summary helper `slug` was chosen.
    pub(crate) fn session_summary_choice(
        &self,
        slug: &str,
    ) -> crate::agent::config::HelperModelChoice {
        crate::agent::config::HelperModelChoice::of(self.session_summary.as_deref(), slug)
    }
    /// How the image-description helper `slug` was chosen.
    pub(crate) fn image_description_choice(
        &self,
        slug: &str,
    ) -> crate::agent::config::HelperModelChoice {
        crate::agent::config::HelperModelChoice::of(self.image_description.as_deref(), slug)
    }
}
/// Resolved model pin for the next-prompt suggestion call (tab-autocomplete ghost text).
/// Precedence is `env > config.toml > remote`; see [`ModelOverrideConfig::resolve`].
///
/// Unlike the other auxiliary overrides this does not collapse to a plain model string.
/// The consumer (`handle_suggest_prompt`) must distinguish an explicit pin from "unpinned".
/// When unpinned, the client hint wins; otherwise reasoning-disabled sampling uses the alias and reasoning-enabled sampling uses the session model.
/// Every effective model is catalog-guarded.
/// A model missing from the shell's catalog skips the per-turn suggestion request instead of firing one that must fail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PromptSuggestModelPin {
    /// `FUIGO_PROMPT_SUGGESTIONS_MODEL`: catalog-guarded explicit pin.
    Env(String),
    /// `[models] prompt_suggestion` in config.toml, or the remote `prompt_suggestion_model` (remote settings); catalog-guarded.
    Pinned(String),
    /// No explicit pin: the client hint, then the built-in default apply (both catalog-guarded).
    #[default]
    Unpinned,
}
/// Drop whitespace-only auxiliary model overrides (treat like unset).
fn non_empty_model_override(value: Option<&str>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}
impl ModelOverrideConfig {
    /// CLI flag > env var > config.toml > remote settings > compiled default.
    /// `image_description` and `session_summary` always resolve to `Some(_)` (default `grok-4.6`), never the session model.
    /// `prompt_suggestion` resolves to a [`PromptSuggestModelPin`] instead of a model string.
    /// It has no CLI flag; the default and the catalog guard live at the consumer, `handle_suggest_prompt`.
    pub(crate) fn resolve(
        cli_web_search_model: Option<&str>,
        cli_session_summary_model: Option<&str>,
        config: &toml::Value,
        remote: Option<&crate::util::config::RemoteSettings>,
    ) -> Self {
        Self::resolve_with_user_config(
            cli_web_search_model,
            cli_session_summary_model,
            config,
            Some(config),
            remote,
        )
    }
    /// [`Self::resolve`], with `user_config` (the config files WITHOUT campaign patches, from
    /// the same read as `config`; see [`load_effective_config_with_campaign_free`]) deciding which config-file helper values are the
    /// user's own choice. A campaign can patch `[models]` in `config`; a value it put there is
    /// not the user's, so it is not explicit. `None` (the files could not be read): no
    /// config-file value counts as explicit, which routes helpers as defaults.
    pub(crate) fn resolve_with_user_config(
        cli_web_search_model: Option<&str>,
        cli_session_summary_model: Option<&str>,
        config: &toml::Value,
        user_config: Option<&toml::Value>,
        remote: Option<&crate::util::config::RemoteSettings>,
    ) -> Self {
        let models_table = config.get("models");
        let parsed_models: crate::agent::config::ModelsConfig = models_table
            .and_then(|v| v.clone().try_into().ok())
            .unwrap_or_default();
        let mut result = Self {
            web_search: parsed_models
                .web_search
                .unwrap_or_else(|| crate::models::default_web_search_model().to_owned()),
            session_summary: non_empty_model_override(parsed_models.session_summary.as_deref()),
            image_description: non_empty_model_override(parsed_models.image_description.as_deref()),
            prompt_suggestion: non_empty_model_override(parsed_models.prompt_suggestion.as_deref())
                .map(PromptSuggestModelPin::Pinned)
                .unwrap_or_default(),
            explicit: ExplicitHelperModels::default(),
        };
        // Config-file values the user's own files hold are explicit; campaign patches, remote
        // values (applied below only when no file sets the key) and compiled defaults are not.
        let user_models: crate::agent::config::ModelsConfig = user_config
            .and_then(|c| c.get("models"))
            .and_then(|v| v.clone().try_into().ok())
            .unwrap_or_default();
        let users_own = |value: &Option<String>, user: Option<&str>| {
            value
                .clone()
                .filter(|v| non_empty_model_override(user).as_deref() == Some(v.as_str()))
        };
        result.explicit = ExplicitHelperModels {
            session_summary: users_own(
                &result.session_summary,
                user_models.session_summary.as_deref(),
            ),
            image_description: users_own(
                &result.image_description,
                user_models.image_description.as_deref(),
            ),
        };
        let has_local_ws = models_table.and_then(|m| m.get("web_search")).is_some();
        let has_local_ss = models_table
            .and_then(|m| m.get("session_summary"))
            .is_some();
        let has_local_id = models_table
            .and_then(|m| m.get("image_description"))
            .is_some();
        if let Some(remote) = remote {
            if !has_local_ws && let Some(ref v) = remote.web_search_model {
                result.web_search = v.clone();
            }
            if !has_local_ss {
                result.session_summary =
                    non_empty_model_override(remote.session_summary_model.as_deref());
            }
            if !has_local_id {
                result.image_description =
                    non_empty_model_override(remote.image_description_model.as_deref());
            }
            if result.prompt_suggestion == PromptSuggestModelPin::Unpinned
                && let Some(v) = non_empty_model_override(remote.prompt_suggestion_model.as_deref())
            {
                result.prompt_suggestion = PromptSuggestModelPin::Pinned(v);
            }
        }
        if let Ok(v) = std::env::var("FUIGO_WEB_SEARCH_MODEL") {
            let v = v.trim();
            if !v.is_empty() {
                result.web_search = v.to_owned();
            }
        }
        if let Ok(v) = std::env::var("FUIGO_SESSION_SUMMARY_MODEL") {
            result.session_summary = non_empty_model_override(Some(v.as_str()));
            result.explicit.session_summary = result.session_summary.clone();
        }
        if let Ok(v) = std::env::var("FUIGO_IMAGE_DESCRIPTION_MODEL") {
            result.image_description = non_empty_model_override(Some(v.as_str()));
            result.explicit.image_description = result.image_description.clone();
        }
        if let Ok(v) = std::env::var("FUIGO_PROMPT_SUGGESTIONS_MODEL")
            && let Some(v) = non_empty_model_override(Some(v.as_str()))
        {
            result.prompt_suggestion = PromptSuggestModelPin::Env(v);
        }
        if let Some(v) = cli_web_search_model {
            result.web_search = v.to_owned();
        }
        if let Some(v) = cli_session_summary_model {
            result.session_summary = non_empty_model_override(Some(v));
            result.explicit.session_summary = result.session_summary.clone();
        }
        if result.session_summary.is_none() {
            result.session_summary =
                Some(crate::models::default_session_summary_model().to_owned());
        }
        if result.image_description.is_none() {
            result.image_description =
                Some(crate::models::default_image_description_model().to_owned());
        }
        result
    }
}
/// Raw `[tools.media_gen]` counts; resolve via [`ToolsConfig::resolve_max_parallel_image_gen_calls`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MediaGenToolsConfig {
    #[serde(default)]
    pub max_parallel_image_gen_calls: Option<i64>,
    #[serde(default)]
    pub max_parallel_video_gen_calls: Option<i64>,
}
/// Tool behavior configuration (`[tools]` in config.toml).
///
/// Controls cross-cutting tool behavior such as `.gitignore` filtering.
///
/// ```toml
/// [tools]
/// disable_zdr_incompatible_tools = true
/// # [tools.media_gen] — see MediaGenToolsConfig
/// # [tools.zdr_video_output_s3] — see ZdrVideoOutputS3Config
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    /// When `true`, all tools (including `read_file`) filter gitignored files.
    /// When `false` (default), each tool picks its own default.
    pub respect_gitignore: bool,
    /// Restrict tools whose Ferrox Labs API requires server-side artifact storage (currently just the video tools).
    /// Without a valid `[tools.zdr_video_output_s3]` bucket they stay advertised but return setup guidance at call time.
    /// Intended for ZDR-bound teams via
    /// `~/.fuigo/managed_config.toml`. Defaults to `false`.
    pub disable_zdr_incompatible_tools: bool,
    /// Optional S3 bucket config for ZDR video output.
    /// When present (and valid), video tools presign an upload URL and pass it to the API.
    /// The generated video then lands in a team-owned bucket instead of being downloaded locally.
    /// Only effective when `disable_zdr_incompatible_tools` is `true`. Populated from `[tools.zdr_video_output_s3]` in config.
    pub zdr_video_output_s3:
        Option<fuigo_tools::implementations::fuigo_build::video_gen::ZdrVideoOutputS3Config>,
    pub media_gen: MediaGenToolsConfig,
}
impl ToolsConfig {
    pub const ENV_MAX_PARALLEL_IMAGE_GEN_CALLS: &'static str = "FUIGO_MAX_PARALLEL_IMAGE_GEN_CALLS";
    pub const ENV_MAX_PARALLEL_VIDEO_GEN_CALLS: &'static str = "FUIGO_MAX_PARALLEL_VIDEO_GEN_CALLS";
    /// Resolve the final tools config, in priority order:
    /// 1. Env vars `FUIGO_RESPECT_GITIGNORE` and `FUIGO_DISABLE_ZDR_INCOMPATIBLE_TOOLS` (`0`/`false` off, `1`/`true` on).
    /// 2. `[tools]` block from the merged effective config.
    /// 3. Defaults (both `false`).
    ///
    /// Fields are read individually.
    /// A malformed `[tools.zdr_video_output_s3]` therefore cannot wipe `disable_zdr_incompatible_tools` or any other tools flag.
    pub fn resolve(config: &toml::Value) -> Self {
        let tools = config.get("tools");
        let mut result = Self {
            respect_gitignore: tools
                .and_then(|t| t.get("respect_gitignore"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            disable_zdr_incompatible_tools: tools
                .and_then(|t| t.get("disable_zdr_incompatible_tools"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            zdr_video_output_s3: tools
                .and_then(|t| t.get("zdr_video_output_s3"))
                .and_then(|s3_val| match s3_val
                    .clone()
                    .try_into::<
                        fuigo_tools::implementations::fuigo_build::video_gen::ZdrVideoOutputS3Config,
                    >()
                {
                    Ok(cfg) if cfg.is_valid() => Some(cfg),
                    Ok(_) => {
                        tracing::warn!(
                                "tools.zdr_video_output_s3 is present but incomplete; ignoring ZDR video output config"
                            );
                        None
                    }
                    Err(e) => {
                        tracing::warn!(
                                error = %e,
                                "tools.zdr_video_output_s3 failed to parse; ignoring ZDR video output config"
                            );
                        None
                    }
                }),
            media_gen: MediaGenToolsConfig {
                max_parallel_image_gen_calls: tools
                    .and_then(|t| t.get("media_gen"))
                    .and_then(|m| m.get("max_parallel_image_gen_calls"))
                    .and_then(|v| v.as_integer()),
                max_parallel_video_gen_calls: tools
                    .and_then(|t| t.get("media_gen"))
                    .and_then(|m| m.get("max_parallel_video_gen_calls"))
                    .and_then(|v| v.as_integer()),
            },
        };
        match std::env::var("FUIGO_RESPECT_GITIGNORE").as_deref() {
            Ok("0") | Ok("false") => {
                result.respect_gitignore = false;
            }
            Ok("1") | Ok("true") => {
                result.respect_gitignore = true;
            }
            _ => {}
        }
        match std::env::var("FUIGO_DISABLE_ZDR_INCOMPATIBLE_TOOLS").as_deref() {
            Ok("0") | Ok("false") => {
                result.disable_zdr_incompatible_tools = false;
            }
            Ok("1") | Ok("true") => {
                result.disable_zdr_incompatible_tools = true;
            }
            _ => {}
        }
        result
    }
    pub(crate) fn resolve_max_parallel_image_gen_calls(
        env: Option<&str>,
        config: Option<i64>,
        remote: Option<u32>,
    ) -> usize {
        resolve_clamped_count(
            Self::ENV_MAX_PARALLEL_IMAGE_GEN_CALLS,
            env,
            config,
            remote,
            fuigo_tools::media_gen_limits::DEFAULT_MAX_PARALLEL_IMAGE_GEN,
        )
    }
    pub(crate) fn resolve_max_parallel_video_gen_calls(
        env: Option<&str>,
        config: Option<i64>,
        remote: Option<u32>,
    ) -> usize {
        resolve_clamped_count(
            Self::ENV_MAX_PARALLEL_VIDEO_GEN_CALLS,
            env,
            config,
            remote,
            fuigo_tools::media_gen_limits::DEFAULT_MAX_PARALLEL_VIDEO_GEN,
        )
    }
}
/// Media-gen ladder: env > TOML > remote > default, with every numeric layer clamping `< 1` to `1`.
/// Non-numeric env warns and falls through.
fn resolve_clamped_count(
    env_name: &str,
    env: Option<&str>,
    config: Option<i64>,
    remote: Option<u32>,
    default: usize,
) -> usize {
    if let Some(raw) = env {
        match raw.trim().parse::<i64>() {
            Ok(v) => return clamp_positive_count(v, "env", env_name),
            Err(_) => {
                tracing::warn!(
                    name = env_name,
                    %raw,
                    "invalid env value (expected a whole number); ignoring"
                );
            }
        }
    }
    if let Some(v) = config {
        return clamp_positive_count(v, "config", env_name);
    }
    if let Some(v) = remote {
        return clamp_positive_count(i64::from(v), "remote", env_name);
    }
    default
}
/// Positive whole-number ladder: env > TOML > remote > default.
/// Invalid/non-positive env warns and falls through; TOML/remote `< 1` clamp to 1.
pub(crate) fn resolve_positive_count(
    env_name: &str,
    env: Option<&str>,
    config: Option<i64>,
    remote: Option<u32>,
    default: usize,
) -> usize {
    if let Some(value) = env {
        match fuigo_tools::util::env::parse_positive(value.trim()) {
            Some(parsed) => return usize::try_from(parsed).unwrap_or(usize::MAX),
            None => {
                tracing::warn!(
                    name = env_name,
                    %value,
                    "invalid env value (expected a positive whole number); ignoring"
                );
            }
        }
    }
    if let Some(v) = config {
        return clamp_positive_count(v, "config", env_name);
    }
    if let Some(v) = remote {
        return clamp_positive_count(i64::from(v), "remote", env_name);
    }
    default
}
fn clamp_positive_count(value: i64, source: &str, name: &str) -> usize {
    if value < 1 {
        tracing::warn!(source, name, value, "positive count < 1; clamping to 1");
        1
    } else {
        usize::try_from(value).unwrap_or(usize::MAX)
    }
}
/// Storage mode for session persistence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StorageMode {
    /// Local JSONL only (default)
    #[default]
    Local,
    /// Local JSONL plus an HTTP flush at end of turn
    Writeback,
}
impl StorageMode {
    /// Resolve from all sources: CLI > env var > remote settings > default (Local).
    pub fn resolve(
        cli_override: Option<&str>,
        remote: Option<&crate::util::config::RemoteSettings>,
    ) -> Self {
        if let Some(mode) = cli_override {
            match mode {
                "writeback" => return Self::Writeback,
                "local" => return Self::Local,
                other => {
                    tracing::warn!(mode = other, "unknown --storage-mode value, ignoring");
                }
            }
        }
        match std::env::var("FUIGO_STORAGE_MODE").as_deref() {
            Ok("writeback") => return Self::Writeback,
            Ok("local") => return Self::Local,
            _ => {}
        }
        if let Some(remote) = remote
            && remote.writeback_enabled == Some(true)
        {
            return Self::Writeback;
        }
        Self::Local
    }
    /// Resolve from remote settings, enforcing the rule that `Writeback` requires grok.com auth (it syncs session history to the user's account).
    /// This is the single home for that gate.
    /// It is used at boot ([`crate::agent::init`]) and by the post-readiness self-heal (`MvpAgent::reapply_storage_mode`).
    pub(crate) fn from_remote_gated(
        remote: Option<&crate::util::config::RemoteSettings>,
        has_fuigo_auth: bool,
    ) -> Self {
        match Self::resolve(None, remote) {
            Self::Writeback if !has_fuigo_auth => Self::Local,
            mode => mode,
        }
    }
}
pub use fuigo_config::ConfigLayers;
pub use fuigo_config::{
    FUIGO_CONFIG_ENV, FUIGO_CONFIG_PATH_ENV, MDM_REQUIREMENTS_SOURCE, OverlaySource,
    RequirementsLayer, RequirementsSource, ResolvedOverlay, ServingIdentity, SyncMarker,
    claude_managed_settings_probe_path, confirmed_team_switch, confirmed_team_switch_at,
    is_managed_config_hard_stale_for, is_managed_config_stale_for, load_config_file,
    load_from_disk, load_managed_config, load_merged_requirements, load_system_managed_config,
    load_toml_file, managed_config_identity_changed_at, managed_deployment_id,
    managed_policy_compromise_for, managed_policy_compromised_for, mark_managed_config_synced,
    mark_managed_config_synced_at, normalize_identity, requirements_layers, resolved_env_overlay,
    system_config_dir, user_fuigo_home,
};
/// Map of "dotted.path" to which config file the value came from.
pub(crate) fn config_origins(
    layers: &ConfigLayers,
) -> std::collections::HashMap<String, crate::agent::config::ConfigSource> {
    use crate::agent::config::ConfigSource;
    let mut origins = std::collections::HashMap::new();
    if layers.has_system_managed() {
        walk_toml(
            &layers.system_managed,
            &mut vec![],
            ConfigSource::SystemManagedConfig,
            &mut origins,
        );
    }
    if layers.has_managed() {
        walk_toml(
            &layers.managed,
            &mut vec![],
            ConfigSource::ManagedConfig,
            &mut origins,
        );
    }
    walk_toml(
        &layers.user,
        &mut vec![],
        ConfigSource::UserConfig,
        &mut origins,
    );
    if let Some(overlay) = &layers.env_overlay {
        walk_toml(overlay, &mut vec![], ConfigSource::EnvOverlay, &mut origins);
    }
    origins
}
fn walk_toml(
    value: &toml::Value,
    path: &mut Vec<String>,
    source: crate::agent::config::ConfigSource,
    origins: &mut std::collections::HashMap<String, crate::agent::config::ConfigSource>,
) {
    match value {
        toml::Value::Table(table) => {
            for (k, v) in table {
                path.push(k.clone());
                walk_toml(v, path, source, origins);
                path.pop();
            }
        }
        _ => {
            origins.insert(path.join("."), source);
        }
    }
}
/// The `[skills]` table from an effective config, shared by the reload dispatch and `fuigo inspect`.
pub(crate) use crate::config::reloader::parse_skills_config;
/// Effective config: the layers plus the campaign overlay (remote cache and `FUIGO_CAMPAIGNS_OVERRIDE`).
pub use crate::util::config::load_effective_config;
/// Effective config with disk campaigns only, for one-shot entrypoints that never fetch remote settings.
/// This avoids resolving against a never-seeded cache.
pub use crate::util::config::load_effective_config_disk_only;
pub use crate::util::config::load_effective_config_with_campaign_free;
/// Where a requirement or permission rule was loaded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequirementSource {
    Unknown,
    Requirements { path: std::path::PathBuf },
    ManagedSettings { path: std::path::PathBuf },
    Config { path: std::path::PathBuf },
    Settings { path: std::path::PathBuf },
}
impl RequirementSource {
    pub fn path(&self) -> Option<&std::path::Path> {
        match self {
            Self::Unknown => None,
            Self::Requirements { path }
            | Self::ManagedSettings { path }
            | Self::Config { path }
            | Self::Settings { path } => Some(path),
        }
    }
}
impl std::fmt::Display for RequirementSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => f.write_str("<unknown>"),
            Self::Requirements { path } => write!(f, "{} (requirements)", path.display()),
            Self::ManagedSettings { path } => {
                write!(f, "{} (managed-settings)", path.display())
            }
            Self::Config { path } => write!(f, "{} (config)", path.display()),
            Self::Settings { path } => write!(f, "{} (settings)", path.display()),
        }
    }
}
/// A value paired with the source it came from.
#[derive(Debug, Clone)]
pub struct Sourced<T> {
    pub value: T,
    pub source: RequirementSource,
}
/// A config field clamped by requirements.
#[derive(Debug, Clone)]
pub(crate) struct EnforcedField {
    pub path: &'static str,
    pub value: String,
    pub source: RequirementSource,
}
impl std::fmt::Display for EnforcedField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} = {} ({})", self.path, self.value, self.source)
    }
}
/// Apply overrides from external `managed-settings.json`.
/// Called before `apply_requirements()` so requirements.toml can override.
pub(crate) fn apply_managed_settings_features(
    config: &mut crate::agent::config::Config,
) -> Vec<EnforcedField> {
    let ms = fuigo_workspace::permission::resolution::managed_settings();
    apply_managed_settings_features_inner(config, &ms.features)
}
fn apply_managed_settings_features_inner(
    config: &mut crate::agent::config::Config,
    features: &fuigo_workspace::permission::resolution::ManagedSettingsFeatures,
) -> Vec<EnforcedField> {
    let Some(ref path) = features.source_path else {
        return Vec::new();
    };
    let source = RequirementSource::ManagedSettings { path: path.clone() };
    let mut enforced: Vec<EnforcedField> = Vec::new();
    if features.disable_telemetry == Some(true) {
        config.features.telemetry = Some(crate::agent::config::TelemetryMode::Disabled);
        enforced.push(EnforcedField {
            path: "features.telemetry",
            value: "false (DISABLE_TELEMETRY)".to_string(),
            source: source.clone(),
        });
    }
    if features.disable_feedback == Some(true) {
        use crate::agent::config::Feature;
        config.feature_values.insert(Feature::Feedback, false);
        enforced.push(EnforcedField {
            path: Feature::Feedback.path(),
            value: "false (DISABLE_FEEDBACK_COMMAND)".to_string(),
            source: source.clone(),
        });
    }
    enforced
}
/// Load the on-disk config for a one-shot command and clamp it with policy.
/// Without the clamp a pinned value reads as an ordinary config value, which the environment outranks.
pub fn load_agent_config_disk_only() -> Result<crate::agent::config::Config, String> {
    let effective = load_effective_config_disk_only().map_err(|e| e.to_string())?;
    let mut config = crate::agent::config::Config::new_from_toml_cfg(&effective)?;
    apply_policy(&mut config);
    Ok(config)
}
/// Clamp a config with managed settings and then requirements pins, logging each field a policy took over.
/// Requirements run second so a pin wins a conflict.
pub(crate) fn apply_policy(config: &mut crate::agent::config::Config) {
    let managed = apply_managed_settings_features(config);
    let pinned = apply_requirements(config);
    for field in managed.iter().chain(&pinned) {
        tracing::info!(
            field = %field.path, value = %field.value, source = %field.source,
            "policy override"
        );
    }
}
/// Clamp `AgentConfig` fields per `requirements.toml`. No-op if absent.
/// System pins win over user pins on conflict.
pub(crate) fn apply_requirements(config: &mut crate::agent::config::Config) -> Vec<EnforcedField> {
    let mut enforced: Vec<EnforcedField> = requirements_layers()
        .into_iter()
        .flat_map(|layer| {
            apply_requirements_inner(
                config,
                &layer.value,
                &RequirementSource::Requirements {
                    path: std::path::PathBuf::from(layer.source.label().as_ref()),
                },
            )
        })
        .collect();
    enforced.extend(fail_closed_on_unreadable_requirements(
        config,
        &fuigo_config::policy_sources::policy_sources(),
    ));
    keep_the_deciding_layer(enforced)
}

/// P169: an admin requirements layer (`/etc/fuigo`, MDM) that exists but cannot be read or parsed is skipped by the layer
/// loader, so its pins would silently not apply. Policy fails closed instead: the model allowlist pins to nothing
/// selectable, naming the file. A broken user-home requirements file warns and is skipped (P169 Grok 4.7 C, P183).
fn fail_closed_on_unreadable_requirements(
    config: &mut crate::agent::config::Config,
    sources: &[fuigo_config::policy_sources::PolicySource],
) -> Vec<EnforcedField> {
    use fuigo_config::policy_sources::PolicyLayerTier;
    let mut enforced = Vec::new();
    for source in sources {
        if matches!(
            source.tier,
            PolicyLayerTier::SystemRequirements | PolicyLayerTier::Mdm
        ) && source.policy.is_err()
        {
            let source = RequirementSource::Requirements {
                path: source.path.clone(),
            };
            config.requirements.allowed_models.pin(
                crate::agent::config::AllowlistPin::FailClosed,
                source.clone(),
            );
            enforced.push(EnforcedField {
                path: "models.allowed_models",
                value: "(requirements file unreadable; nothing selectable)".to_owned(),
                source,
            });
        }
    }
    enforced
}
/// Layers arrive user first, system last, and the last write is the pin that holds.
/// Report that one, so an operator reading the log sees the file that decided rather than the first that asked.
/// Keyed by value as well as path, because one layer can enforce the same path twice for different reasons.
fn keep_the_deciding_layer(mut enforced: Vec<EnforcedField>) -> Vec<EnforcedField> {
    let mut seen = std::collections::HashSet::new();
    enforced.reverse();
    enforced.retain(|field| seen.insert((field.path, field.value.clone())));
    enforced.reverse();
    enforced
}
fn apply_requirements_inner(
    config: &mut crate::agent::config::Config,
    req: &toml::Value,
    source: &RequirementSource,
) -> Vec<EnforcedField> {
    fn req_bool(req: &toml::Value, section: &str, key: &str) -> Option<bool> {
        let value = req.get(section)?.get(key)?;
        let parsed = value.as_bool();
        if parsed.is_none() {
            tracing::error!(
                section,
                key,
                kind = value.type_str(),
                "requirements value is not a boolean; the constraint is not applied"
            );
        }
        parsed
    }
    fn req_str<'a>(req: &'a toml::Value, section: &str, key: &str) -> Option<&'a str> {
        req.get(section)?.get(key)?.as_str()
    }
    enum ReqStrArray {
        Absent,
        Value(Vec<String>),
        Malformed,
    }
    fn req_str_array(
        req: &toml::Value,
        section: &str,
        key: &str,
        source: &RequirementSource,
    ) -> ReqStrArray {
        let Some(value) = req.get(section).and_then(|s| s.get(key)) else {
            return ReqStrArray::Absent;
        };
        let Some(arr) = value.as_array() else {
            tracing::error!(section, key, kind = value.type_str(), source = %source, "requirements value is not an array; the constraint fails closed");
            return ReqStrArray::Malformed;
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(s) = item.as_str() else {
                tracing::error!(section, key, kind = item.type_str(), source = %source, "requirements array entry is not a string; the constraint fails closed");
                return ReqStrArray::Malformed;
            };
            out.push(s.to_owned());
        }
        ReqStrArray::Value(out)
    }
    let mut enforced: Vec<EnforcedField> = Vec::new();
    let mut push = |path: &'static str, value: String| {
        enforced.push(EnforcedField {
            path,
            value,
            source: source.clone(),
        });
    };
    macro_rules! pin_feature {
        ($name:ident) => {
            if let Some(val) = req_bool(req, "features", stringify!($name)) {
                config.requirements.$name.pin(val, source.clone());
                config.features.$name = Some(val);
                // Unconditional, like the registry loop
                // A later layer repeating the pin must report, or the dedupe keeps the first layer that asked instead of the one that decided
                push(concat!("features.", stringify!($name)), format!("{val}"));
            }
        };
    }
    macro_rules! enforce_opt {
        ($section:expr, $key:expr, $field:expr) => {
            if let Some(val) = req_bool(req, $section, $key)
                && $field != Some(val)
            {
                $field = Some(val);
                push(concat!($section, ".", $key), format!("{val}"));
            }
        };
    }
    macro_rules! enforce_val {
        ($section:expr, $key:expr, $field:expr) => {
            if let Some(val) = req_bool(req, $section, $key)
                && $field != val
            {
                $field = val;
                push(concat!($section, ".", $key), format!("{val}"));
            }
        };
    }
    use crate::agent::config::TelemetryMode;
    let req_telemetry_mode = req_str(req, "features", "telemetry")
        .and_then(TelemetryMode::parse)
        .or_else(|| req_bool(req, "features", "telemetry").map(TelemetryMode::from));
    if let Some(mode) = req_telemetry_mode {
        config.requirements.telemetry.pin(mode, source.clone());
        if config.features.telemetry != Some(mode) {
            config.features.telemetry = Some(mode);
            push("features.telemetry", format!("{mode}"));
        }
    }
    macro_rules! pin_requirement_only {
        ($name:ident) => {
            if let Some(val) = req_bool(req, "features", stringify!($name)) {
                config.requirements.$name.pin(val, source.clone());
                push(concat!("features.", stringify!($name)), format!("{val}"));
            }
        };
    }
    pin_feature!(image_gen);
    pin_requirement_only!(image_edit);
    pin_feature!(video_gen);
    for spec in crate::agent::config::FEATURES {
        let Some(value) = req
            .get("features")
            .and_then(|features| features.get(spec.key))
        else {
            continue;
        };
        let Some(val) = value.as_bool() else {
            tracing::error!(
                path = spec.path,
                kind = value.type_str(),
                source = %source,
                "requirements pin is not a boolean; the pin is ignored until the next launch, \
                 which will refuse to start"
            );
            continue;
        };
        config
            .requirements
            .pin_feature(spec.id, val, source.clone());
        push(spec.path, format!("{val}"));
    }
    pin_requirement_only!(remote_fetch);
    pin_requirement_only!(title_refresh);
    if let Some(val) = req_bool(req, "telemetry", "trace_upload") {
        config.requirements.trace_upload.pin(val, source.clone());
        if config.telemetry.trace_upload != Some(val) {
            config.telemetry.trace_upload = Some(val);
            push("telemetry.trace_upload", format!("{val}"));
        }
    }
    enforce_opt!("cli", "auto_update", config.cli.auto_update);
    enforce_opt!("cli", "use_leader", config.cli.use_leader);
    enforce_opt!("cli", "show_tips", config.cli.show_tips);
    enforce_opt!("memory", "enabled", config.memory.enabled);
    enforce_val!("subagents", "enabled", config.subagents.enabled);
    enforce_val!("managed_mcps", "enabled", config.managed_mcps.enabled);
    // These switches also have an environment variable, so the value above is not enough: keep the pin itself.
    for (section, pin) in [
        ("memory", &mut config.requirements.memory_enabled),
        ("subagents", &mut config.requirements.subagents_enabled),
        (
            "managed_mcps",
            &mut config.requirements.managed_mcps_enabled,
        ),
    ] {
        if let Some(val) = req_bool(req, section, "enabled") {
            pin.pin(val, source.clone());
        }
    }
    if let Some(val) = req_bool(req, "tools", "respect_gitignore") {
        config
            .requirements
            .respect_gitignore
            .pin(val, source.clone());
        push("tools.respect_gitignore", format!("{val}"));
    }
    if let Some(val) = req_bool(req, "ui", "yolo") {
        if config.ui.yolo != val {
            config.ui.yolo = val;
            push("ui.yolo", format!("{val}"));
        }
        if !val && config.default_yolo_mode {
            config.default_yolo_mode = false;
            push("ui.yolo", "--yolo blocked".to_string());
        }
    }
    macro_rules! enforce_str {
        ($section:expr, $key:expr, $field:expr) => {
            if let Some(val) = req_str(req, $section, $key)
                && $field.as_deref() != Some(val)
            {
                $field = Some(val.to_owned());
                push(concat!($section, ".", $key), val.to_owned());
            }
        };
        ($section:expr, $key:expr, $field:expr, redacted) => {
            if let Some(val) = req_str(req, $section, $key)
                && $field.as_deref() != Some(val)
            {
                $field = Some(val.to_owned());
                push(concat!($section, ".", $key), "[redacted]".to_owned());
            }
        };
    }
    enforce_str!("models", "default", config.models.default);
    enforce_str!("models", "web_search", config.models.web_search);
    // P169: `[models] allowed_models` pins the selectable models; a malformed value fails closed.
    match req_str_array(req, "models", "allowed_models", source) {
        ReqStrArray::Absent => {}
        ReqStrArray::Value(val) => {
            let reported = if val.is_empty() {
                "(unrestricted)".to_owned()
            } else {
                val.join(", ")
            };
            config.requirements.allowed_models.pin(
                crate::agent::config::AllowlistPin::List(val),
                source.clone(),
            );
            push("models.allowed_models", reported);
        }
        ReqStrArray::Malformed => {
            config.requirements.allowed_models.pin(
                crate::agent::config::AllowlistPin::FailClosed,
                source.clone(),
            );
            push(
                "models.allowed_models",
                "(invalid; nothing selectable)".to_owned(),
            );
        }
    }
    enforce_str!("cli", "channel", config.cli.channel);
    enforce_str!("cli", "minimum_version", config.cli.minimum_version);
    enforce_str!("cli", "maximum_version", config.cli.maximum_version);
    enforce_str!(
        "cli",
        "required_minimum_version",
        config.cli.required_minimum_version
    );
    enforce_str!(
        "cli",
        "required_maximum_version",
        config.cli.required_maximum_version
    );
    if let Some(val) = req_str(req, "endpoints", "fuigo_api_base_url")
        && config.endpoints.fuigo_api_base_url != val
    {
        config.endpoints.fuigo_api_base_url = val.to_owned();
        push("endpoints.fuigo_api_base_url", val.to_owned());
    }
    if let Some(val) = req_str(req, "endpoints", "cli_chat_proxy_base_url")
        && config.endpoints.cli_chat_proxy_base_url.as_deref() != Some(val)
    {
        config.endpoints.cli_chat_proxy_base_url = Some(val.to_owned());
        push("endpoints.cli_chat_proxy_base_url", val.to_owned());
    }
    enforce_str!(
        "endpoints",
        "models_base_url",
        config.endpoints.models_base_url
    );
    enforce_str!(
        "endpoints",
        "models_list_url",
        config.endpoints.models_list_url
    );
    if let Some(val) = req_str(req, "sandbox", "profile") {
        config
            .requirements
            .sandbox_profile
            .pin(val.to_owned(), source.clone());
        if config.sandbox.profile.as_deref() != Some(val) {
            config.sandbox.profile = Some(val.to_owned());
            push("sandbox.profile", val.to_owned());
        }
    }
    if let Some(val) = req_bool(req, "sandbox", "auto_allow_bash") {
        config
            .requirements
            .sandbox_auto_allow_bash
            .pin(val, source.clone());
        if config.sandbox.auto_allow_bash != Some(val) {
            config.sandbox.auto_allow_bash = Some(val);
            push("sandbox.auto_allow_bash", format!("{val}"));
        }
    }
    enforce_str!(
        "endpoints",
        "trace_upload_url",
        config.endpoints.trace_upload_url
    );
    enforce_str!(
        "endpoints",
        "feedback_base_url",
        config.endpoints.feedback_base_url
    );
    enforce_str!(
        "endpoints",
        "deployment_key",
        config.endpoints.deployment_key,
        redacted
    );
    enforce_str!("telemetry", "events_url", config.telemetry.events_url);
    enforce_str!(
        "telemetry",
        "events_api_key",
        config.telemetry.events_api_key,
        redacted
    );
    enforce_val!(
        "telemetry",
        "mixpanel_enabled",
        config.telemetry.mixpanel_enabled
    );
    enforce_str!(
        "telemetry",
        "mixpanel_token",
        config.telemetry.mixpanel_token,
        redacted
    );
    enforce_str!(
        "endpoints",
        "trace_upload_bucket",
        config.endpoints.trace_upload_bucket
    );
    enforce_str!(
        "endpoints",
        "trace_upload_region",
        config.endpoints.trace_upload_region
    );
    enforce_str!(
        "endpoints",
        "trace_upload_credentials_file",
        config.endpoints.trace_upload_credentials_file
    );
    enforce_str!(
        "endpoints",
        "trace_upload_endpoint_url",
        config.endpoints.trace_upload_endpoint_url
    );
    enforce_str!(
        "endpoints",
        "trace_upload_credentials",
        config.endpoints.trace_upload_credentials,
        redacted
    );
    if let Some(val) = req.get("features").and_then(|f| f.get("codebase_indexing")) {
        use crate::agent::config::CodebaseIndexingSetting;
        match val {
            toml::Value::Boolean(b) => {
                config.features.codebase_indexing = CodebaseIndexingSetting::Enabled(*b);
                push("features.codebase_indexing", format!("{b}"));
            }
            toml::Value::Array(_) => {
                if let Ok(patterns) = val.clone().try_into::<Vec<String>>() {
                    push("features.codebase_indexing", format!("{patterns:?}"));
                    config.features.codebase_indexing = CodebaseIndexingSetting::Patterns(patterns);
                }
            }
            _ => {}
        }
    }
    if !enforced.is_empty() {
        tracing::info!(
            enforced = ?enforced.iter().map(|e| e.to_string()).collect::<Vec<_>>(),
            "deployment requirements enforced"
        );
    }
    enforced
}
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum BwrapStartup<T> {
    ReexecRequired(T),
    ReexecOptional(T),
    Verify,
    Refuse,
    Continue,
}
#[cfg(target_os = "linux")]
fn route_bwrap_startup<T>(
    command: Option<T>,
    is_inside_bwrap: bool,
    requires_bwrap: bool,
) -> BwrapStartup<T> {
    match command {
        Some(command) if requires_bwrap => BwrapStartup::ReexecRequired(command),
        Some(command) => BwrapStartup::ReexecOptional(command),
        None if requires_bwrap && is_inside_bwrap => BwrapStartup::Verify,
        None if requires_bwrap => BwrapStartup::Refuse,
        None => BwrapStartup::Continue,
    }
}
/// R-100 (1): run the bwrap plan that would re-exec Fuigo once, with `true` as the program. The cause when bwrap cannot
/// set it up (its namespaces refused, a mount that fails), `None` when it can.
#[cfg(target_os = "linux")]
fn bwrap_preflight_failure(plan: &std::process::Command) -> Option<String> {
    let mut probe = std::process::Command::new(plan.get_program());
    probe
        .args(
            plan.get_args()
                .take_while(|arg| *arg != std::ffi::OsStr::new("--")),
        )
        .args(["--", "true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    for (key, value) in plan.get_envs() {
        match value {
            Some(value) => probe.env(key, value),
            None => probe.env_remove(key),
        };
    }
    match probe.output() {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(format!(
            "bwrap could not start the sandbox ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(error) => Some(format!("bwrap could not run: {error}")),
    }
}
/// The stderr line for the "sandbox unavailable" warning (`warning:` like the other startup warnings).
pub(crate) fn sandbox_unavailable_stderr_line(warning: &str) -> String {
    format!(
        "warning: {}",
        fuigo_tty_utils::scrub_unsafe_display(warning, Some(' '))
    )
}
/// W-SEC-05 (R-46(4)): `permission.block_writes_outside_working_directories` stops only the writes Fuigo parses.
pub(crate) const BLOCK_OUTSIDE_WITHOUT_SANDBOX: &str = "warning: shell and file-tool writes outside the working \
     directories are blocked; other programs' writes need a sandbox profile";
/// Set once the warning below has been given in this process.
pub(crate) static BLOCK_OUTSIDE_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// The welcome-banner condition: the policy blocks outside writes and no sandbox profile confines the process.
/// Computed from config here, never from [`BLOCK_OUTSIDE_WARNED`]: the pager assembles its welcome warnings before
/// the session spawns (spawn.rs sets that flag later).
pub async fn block_outside_without_sandbox_now(cwd: &std::path::Path) -> bool {
    let trusted = crate::agent::folder_trust::project_scope_allowed(cwd);
    fuigo_workspace::permission::resolution::resolve_permission_config_with_fallback(cwd, trusted)
        .await
        .is_some_and(|c| c.block_writes_outside)
        && fuigo_sandbox::requested_confinement_profile().is_none()
}
/// The warning for a session whose policy blocks outside writes while no sandbox profile confines the process, the
/// first time only (`warned` records it); warn, don't refuse.
pub(crate) fn block_outside_without_sandbox_warning(
    block_outside: bool,
    confined: bool,
    warned: &std::sync::atomic::AtomicBool,
) -> Option<&'static str> {
    (block_outside && !confined && !warned.swap(true, std::sync::atomic::Ordering::Relaxed))
        .then_some(BLOCK_OUTSIDE_WITHOUT_SANDBOX)
}
/// The stderr line for `fuigo wrap` (which returns before `apply_sandbox` and runs its command unsandboxed) for `profile`.
/// `None` off Windows and for profile `off`.
pub(crate) fn wrap_sandbox_warning_line_for(profile: &str, on_windows: bool) -> Option<String> {
    fuigo_sandbox::unavailable_warning_for(profile, on_windows)
        .map(|w| sandbox_unavailable_stderr_line(&w))
}
/// `fuigo wrap`: on Windows with a sandbox profile set, the warning line to print before the wrapped command starts.
/// Does nothing (no config read) on other platforms, so their behaviour is unchanged.
pub fn wrap_sandbox_warning_line() -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let config = crate::agent::config::SandboxSettingsConfig::from_effective_config();
    let req = load_merged_requirements();
    let profile_req = req
        .as_ref()
        .and_then(|v| v.get("sandbox")?.get("profile")?.as_str());
    let resolved = config.resolve_profile(None, profile_req);
    wrap_sandbox_warning_line_for(&resolved.value, true)
}
/// The startup profile after aliases and shadowing (`ProfileName::selected`) for every profile; only names that can
/// change read the sandbox config.
pub(crate) fn select_startup_profile(
    profile: fuigo_sandbox::ProfileName,
    workspace: &std::path::Path,
) -> fuigo_sandbox::ProfileName {
    use fuigo_sandbox::ProfileName;
    if !matches!(profile, ProfileName::Minimal | ProfileName::Custom(_)) {
        return profile;
    }
    profile
        .selected(&fuigo_sandbox::load_sandbox_config(workspace))
        .into_owned()
}
/// SEC/SANDBOX-SW (R-70(a)): what `permission.block_writes_outside_working_directories` does to the startup profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockOutsideSwitch {
    /// The profile stays as resolved.
    Keep,
    /// The flag is on and no profile was chosen: start the built-in `workspace` profile.
    Engage,
    /// The flag is on and `off` was chosen explicitly: a choice, kept with a warning.
    KeepExplicitOff,
}
/// The switch only replaces an `off` nobody chose (the built-in default); any chosen profile, `off` included, is kept.
pub(crate) fn block_outside_switch(
    profile: &fuigo_sandbox::ProfileName,
    profile_is_default: bool,
    block_outside: bool,
) -> BlockOutsideSwitch {
    match (block_outside, profile, profile_is_default) {
        (true, fuigo_sandbox::ProfileName::Off, true) => BlockOutsideSwitch::Engage,
        (true, fuigo_sandbox::ProfileName::Off, false) => BlockOutsideSwitch::KeepExplicitOff,
        _ => BlockOutsideSwitch::Keep,
    }
}
/// The startup profile after the switch, and what a new session saves (SEC/SANDBOX-RS, R-90). The saved profile is
/// taken BEFORE the switch: under it, the unchosen `off`, never `workspace`, so a resume runs the switch again (git-root
/// writes, warn-not-quit), and an explicit `off` stays a choice.
pub(crate) fn startup_profile(
    resolved: fuigo_sandbox::ProfileName,
    profile_is_default: bool,
    block_outside: bool,
) -> (
    BlockOutsideSwitch,
    fuigo_sandbox::ProfileName,
    (String, bool),
) {
    let switch = block_outside_switch(&resolved, profile_is_default, block_outside);
    let stamp = (resolved.to_string(), !profile_is_default);
    let profile = match switch {
        BlockOutsideSwitch::Engage => fuigo_sandbox::ProfileName::Workspace,
        BlockOutsideSwitch::KeepExplicitOff | BlockOutsideSwitch::Keep => resolved,
    };
    (switch, profile, stamp)
}
/// Whether `permission.block_writes_outside_working_directories` is on for `workspace` (the switch's own reading).
pub(crate) fn block_outside_switch_on(workspace: &std::path::Path) -> bool {
    block_outside_switch_inputs(workspace).0
}
pub(crate) const BLOCK_OUTSIDE_SWITCH_ON: &str = "note: permission.block_writes_outside_working_directories is on, \
     so Fuigo started the sandbox's workspace profile: writes are fenced to the working directories, the git root, \
     the extra roots, Fuigo's home and temp. Leader mode is off while it is active.";
pub(crate) const BLOCK_OUTSIDE_EXPLICIT_OFF: &str = "warning: permission.block_writes_outside_working_directories \
     is on but the sandbox profile is set to off, so no sandbox runs: only the shell and file-tool writes Fuigo parses \
     are blocked.";
pub(crate) const BLOCK_OUTSIDE_SWITCH_UNAPPLIED: &str = "The workspace sandbox that \
     permission.block_writes_outside_working_directories turned on is not fully in effect; Fuigo keeps running and \
     still blocks the shell and file-tool writes it parses.";
/// Whether git in `workspace` signs commits or tags with GnuPG: `gpg` (or `gpgsm` for X.509), which keeps its keys and
/// locks in `~/.gnupg`. An SSH format or another signing program (gitsign, a hardware wrapper) does not.
fn gpg_signing_configured(workspace: &std::path::Path) -> bool {
    let Ok(config) = git2::Repository::discover(workspace).and_then(|repo| repo.config()) else {
        return false;
    };
    let on = |key| config.get_bool(key).unwrap_or(false);
    let programs: &[&str] = match config.get_string("gpg.format").as_deref() {
        Ok("ssh") => return false,
        Ok("x509") => &["gpg.x509.program"],
        _ => &["gpg.openpgp.program", "gpg.program"],
    };
    let gnupg = programs
        .iter()
        .find_map(|key| config.get_string(key).ok())
        .is_none_or(|program| {
            let name = std::path::Path::new(&program)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned());
            matches!(name.as_deref(), Some("gpg" | "gpg2" | "gpgsm"))
        });
    (on("commit.gpgsign") || on("tag.gpgsign")) && gnupg
}

/// A required sandbox protection is missing: refuse to start, unless the profile came from the block-outside switch,
/// which warns on stderr and in the banner and keeps running (R-70(a): never quit).
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn refuse_or_warn(switched: bool, cause: &str, refusal: String) {
    if switched {
        fuigo_sandbox::warn_once(
            "block-outside-switch-unapplied".into(),
            format!("warning: {cause}. {BLOCK_OUTSIDE_SWITCH_UNAPPLIED}"),
        );
        return;
    }
    fuigo_tty_utils::cli_eprintln!("{refusal}");
    std::process::exit(1);
}
/// `workflows.advisor_model`: the model `second-opinion` asks. It receives the conversation, so no project file sets it:
/// the effective config has no project layer, and `FUIGO_CONFIG` is confined to an allowlist without this key.
pub(crate) fn workflows_advisor_model() -> Option<String> {
    let config = load_effective_config().ok()?;
    let model = config.get("workflows")?.get("advisor_model")?.as_str()?;
    let model = model.trim();
    (!model.is_empty()).then(|| model.to_owned())
}
/// The switch's inputs: the flag, and its extra roots from SEC/PERM's resolver (R-115(1)), resolved only when it is on.
/// shortcut: the flag reads only the Fuigo config key from the effective config (the Claude settings and managed flag
/// reach the strict check, not the switch); upgrade it to SEC/PERM's `block_writes_outside` when a ruling asks.
fn block_outside_switch_inputs(workspace: &std::path::Path) -> (bool, Vec<std::path::PathBuf>) {
    let on = load_effective_config().ok().is_some_and(|config| {
        config
            .get("permission")
            .and_then(|p| p.get("block_writes_outside_working_directories"))
            .and_then(toml::Value::as_bool)
            == Some(true)
    });
    let roots = if on {
        fuigo_workspace::permission::resolution::block_outside_extra_roots(workspace)
    } else {
        Vec::new()
    };
    (on, roots)
}
/// Resolve sandbox profile and apply OS-level enforcement. Called once at startup.
///
/// `cli_profile` is the resumed/forced base profile (a resumed session's saved profile, or an explicit `--sandbox`).
/// It wins over a fresh env/config read.
pub fn apply_sandbox(
    sandbox_config: Option<&crate::agent::config::SandboxSettingsConfig>,
    cli_profile: Option<&str>,
    cwd: Option<&std::path::Path>,
) {
    fuigo_sandbox::pin_inherited_auth_store();
    let owned;
    let config = match sandbox_config {
        Some(c) => c,
        None => {
            owned = crate::agent::config::SandboxSettingsConfig::from_effective_config();
            &owned
        }
    };
    let req = load_merged_requirements();
    let profile_req = req
        .as_ref()
        .and_then(|v| v.get("sandbox")?.get("profile")?.as_str());
    let auto_allow_req = req
        .as_ref()
        .and_then(|v| v.get("sandbox")?.get("auto_allow_bash")?.as_bool());
    let resolved = config.resolve_profile(cli_profile, profile_req);
    fuigo_sandbox::set_auto_allow_bash(config.resolve_auto_allow_bash(auto_allow_req).value);
    let sandbox_profile: fuigo_sandbox::ProfileName = resolved.value.parse().unwrap_or_else(|e| {
        fuigo_tty_utils::cli_eprintln!(
            "warning: {}, defaulting to no sandbox",
            fuigo_tty_utils::untrusted(&e)
        );
        fuigo_sandbox::ProfileName::Off
    });
    let workspace = cwd
        .and_then(|p| dunce::canonicalize(p).ok())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let sandbox_profile = select_startup_profile(sandbox_profile, &workspace);
    let (block_outside, extra_roots) = block_outside_switch_inputs(&workspace);
    // A resumed session's saved profile that nobody chose stays unchosen (R-90), so its new sessions save it that way.
    let profile_is_default = resolved.source == crate::agent::config::ConfigSource::Default
        || (cli_profile.is_some()
            && resolved.source != crate::agent::config::ConfigSource::Requirement
            && crate::session::persistence::resumed_pin_is_default());
    let (switch, sandbox_profile, (stamp, stamp_explicit)) =
        startup_profile(sandbox_profile, profile_is_default, block_outside);
    fuigo_sandbox::set_session_profile_stamp(stamp, stamp_explicit);
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        allow(unused_variables)
    )]
    let switched = switch == BlockOutsideSwitch::Engage;
    match switch {
        BlockOutsideSwitch::Engage => {
            let mut roots = extra_roots;
            roots.extend(fuigo_workspace::session::git::find_git_root_from_path(&workspace).ok());
            fuigo_sandbox::set_switch_write_roots(roots);
            fuigo_sandbox::warn_once(
                "block-outside-switch".into(),
                BLOCK_OUTSIDE_SWITCH_ON.into(),
            );
        }
        BlockOutsideSwitch::KeepExplicitOff => {
            fuigo_sandbox::warn_once(
                "block-outside-explicit-off".into(),
                BLOCK_OUTSIDE_EXPLICIT_OFF.into(),
            );
        }
        BlockOutsideSwitch::Keep => {}
    }
    // The selected name, so an alias (`disabled`, `enabled`) is recorded as what it means (W-SEC-02/03).
    fuigo_sandbox::set_configured_profile(sandbox_profile.to_string());
    // A profile is set but this platform or build cannot enforce it: say so on stderr at every start (headless included).
    if let Some(warning) = fuigo_sandbox::unavailable_warning() {
        fuigo_tty_utils::cli_eprintln!("{}", sandbox_unavailable_stderr_line(&warning));
    }
    fuigo_sandbox::set_confinement_root(&workspace);
    #[cfg(target_os = "linux")]
    let requires_read_deny = fuigo_sandbox::requires_read_deny(&sandbox_profile, &workspace);
    #[cfg(target_os = "linux")]
    let requires_hook_write_deny =
        fuigo_sandbox::requires_hook_write_deny(&sandbox_profile, &workspace);
    #[cfg(target_os = "linux")]
    let requires_data_write_deny =
        fuigo_sandbox::requires_data_write_deny(&sandbox_profile, &workspace);
    #[cfg(target_os = "linux")]
    let requires_bwrap = requires_read_deny
        || requires_hook_write_deny
        || requires_data_write_deny
        // Landlock cannot subtract the launch folder from a writable parent grant.
        || (matches!(
            sandbox_profile,
            fuigo_sandbox::ProfileName::Minimal | fuigo_sandbox::ProfileName::Custom(_)
        ) && sandbox_profile
            .denies_workspace_write(&fuigo_sandbox::load_sandbox_config(&workspace)));
    // Set once the mounts pass the check below, which runs before the sandbox is applied: it rereads the git and home
    // files the deny set comes from, which strict and minimal make unreadable once applied.
    #[cfg(target_os = "linux")]
    let mut hook_mounts_verified = false;
    #[cfg(target_os = "linux")]
    {
        let refuse_unprotected = |cause: &str| {
            refuse_or_warn(
                switched,
                cause,
                format!(
                    "error: this sandbox could not enforce its deny list or read-only launch folder on Linux: \
                     {} Refusing to start with denied paths unprotected.",
                    fuigo_tty_utils::untrusted(&cause)
                ),
            );
        };
        let mut command = fuigo_sandbox::bwrap_reexec_for_profile(&sandbox_profile, &workspace);
        // R-100 (1): the exec replaces Fuigo, so a switch-engaged profile first probes the same plan; a host that refuses
        // bwrap its namespaces then warns and keeps running. A chosen profile keeps today's exec.
        if switched && let Some(cause) = command.as_ref().and_then(bwrap_preflight_failure) {
            refuse_unprotected(&cause);
            command = None;
        }
        match route_bwrap_startup(command, fuigo_sandbox::is_inside_bwrap(), requires_bwrap) {
            BwrapStartup::ReexecRequired(cmd) => {
                let err = crate::auth::launch::exec_bwrap(cmd);
                refuse_unprotected(&format!(
                    "bwrap exec failed: {err}. Install bubblewrap with \
                     `apt install -y bubblewrap`."
                ));
            }
            BwrapStartup::ReexecOptional(cmd) => {
                let err = crate::auth::launch::exec_bwrap(cmd);
                fuigo_tty_utils::cli_eprintln!(
                    "WARNING: bwrap exec failed: {}. \
                     Falling back to Landlock sandbox. \
                     Install bubblewrap: apt install -y bubblewrap",
                    fuigo_tty_utils::untrusted(&err)
                );
            }
            BwrapStartup::Verify => {
                if requires_hook_write_deny {
                    match fuigo_sandbox::verify_hook_write_deny_enforced().and_then(|()| {
                        fuigo_sandbox::verify_git_write_deny_enforced(&sandbox_profile, &workspace)
                    }) {
                        Ok(()) => hook_mounts_verified = true,
                        Err(e) => refuse_or_warn(
                            switched,
                            "the hook write-deny mounts are not in effect",
                            format!(
                                "error: sandbox reports bwrap but required hook write-deny \
                                 mounts are missing or writable ({}); refusing to start \
                                 (possible __FUIGO_INSIDE_BWRAP spoof)",
                                fuigo_tty_utils::untrusted(&e)
                            ),
                        ),
                    }
                }
                if requires_read_deny
                    && let Err(e) =
                        fuigo_sandbox::verify_read_deny_enforced(&sandbox_profile, &workspace)
                {
                    refuse_or_warn(
                        switched,
                        "the read-deny mounts are not in effect",
                        if fuigo_sandbox::has_sandbox_mounts() {
                            format!(
                                "error: a file on the sandbox's deny list is readable here ({}). It was probably \
                                 replaced after the outer sandbox started. Refusing to start; restart the outer Fuigo.",
                                fuigo_tty_utils::untrusted(&e)
                            )
                        } else {
                            format!(
                                "error: sandbox reports bwrap but required read-deny mounts \
                             are not in effect ({}); refusing to start \
                             (possible __FUIGO_INSIDE_BWRAP spoof)",
                                fuigo_tty_utils::untrusted(&e)
                            )
                        },
                    );
                }
                if requires_data_write_deny
                    && let Err(e) =
                        fuigo_sandbox::verify_data_write_deny_enforced(&sandbox_profile, &workspace)
                {
                    refuse_or_warn(
                        switched,
                        "the /data write-deny mount is not in effect",
                        format!(
                            "error: sandbox reports bwrap but the required /data write-deny \
                             mount is not in effect ({}); refusing to start \
                             (possible __FUIGO_INSIDE_BWRAP spoof)",
                            fuigo_tty_utils::untrusted(&e)
                        ),
                    );
                }
            }
            BwrapStartup::Refuse => {
                refuse_unprotected(
                    "the required bwrap plan could not be prepared; see the error above \
                     for the specific cause.",
                );
            }
            BwrapStartup::Continue => {}
        }
    }
    if sandbox_profile != fuigo_sandbox::ProfileName::Off {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let requires_protection = {
            let is_custom = matches!(sandbox_profile, fuigo_sandbox::ProfileName::Custom(_));
            let needs_hooks = fuigo_sandbox::requires_hook_write_deny(&sandbox_profile, &workspace);
            is_custom || needs_hooks
        };
        // Read before apply, while the repository config is readable from anywhere; nothing commits under read-only
        let gpg_signing = sandbox_profile != fuigo_sandbox::ProfileName::ReadOnly
            && gpg_signing_configured(&workspace);
        let mut sandbox = fuigo_sandbox::SandboxManager::new(sandbox_profile, &workspace);
        // Load the extra CA bundle while it is still readable from anywhere.
        fuigo_extra_ca::extra_root_ders();
        if let Err(e) = sandbox.apply(&workspace) {
            fuigo_tty_utils::cli_eprintln!(
                "warning: sandbox could not be applied: {}",
                fuigo_tty_utils::untrusted(&e)
            );
        }
        // The applied sandbox keeps ~/.gnupg read-only, where gpg takes its locks
        if gpg_signing && sandbox.is_applied() {
            fuigo_sandbox::warn_once(
                "gpg-signing-in-sandbox".into(),
                "warning: git here signs commits or tags with GnuPG, but the sandbox keeps ~/.gnupg read-only, so \
                 signing may fail inside it; commit outside the sandbox, or sign with an SSH key (gpg.format = ssh)."
                    .into(),
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let unappliable = requires_protection && !sandbox.is_applied();
            if unappliable {
                refuse_or_warn(
                    switched,
                    "the profile could not be applied",
                    format!(
                        "error: could not apply the '{}' sandbox profile; see the \
                         warning above for the cause. Refusing to start with its \
                         protections missing.",
                        fuigo_tty_utils::untrusted(&sandbox.profile())
                    ),
                );
            }
            // Mounts already verified before apply cannot change since: that check installed the namespace lockdown.
            #[cfg(target_os = "linux")]
            if requires_hook_write_deny
                && !hook_mounts_verified
                && fuigo_sandbox::is_inside_bwrap()
                && let Err(e) = fuigo_sandbox::verify_hook_write_deny_enforced().and_then(|()| {
                    fuigo_sandbox::verify_git_write_deny_enforced(sandbox.profile(), &workspace)
                })
            {
                refuse_or_warn(
                    switched,
                    "the hook write-deny mounts were not verified after apply",
                    format!(
                        "error: required hook write-deny mounts not verified after apply ({}); \
                         refusing to start",
                        fuigo_tty_utils::untrusted(&e)
                    ),
                );
            }
        }
        sandbox.install();
    }
}
pub use fuigo_workspace::project_config::find_project_configs;
/// Resolve the effective `[plugins]` config for a working directory the same way a session does at reload time:
/// global/user config ([`load_effective_config`]),
/// plus every ancestor project `.fuigo/config.toml` ([`find_project_configs`], extending `paths` and `disabled`),
/// plus the imported `enabledPlugins` merge.
///
/// Shared by `reload_plugins_impl`, `fuigo/commands/list`, and the agent's eager plugin-registry fan-out.
/// All three must discover the same plugins for a given cwd.
/// Centralizing it prevents the paths/disabled/discovered-command drift those callers would otherwise accumulate.
pub(crate) fn resolve_effective_plugins_config(
    cwd: &std::path::Path,
) -> crate::agent::config::PluginsConfig {
    // Per-field lenient read: a malformed field must not drop `disabled` (fail-open re-enable).
    let extract =
        |toml_val: &toml::Value, source: &str| -> Option<crate::agent::config::PluginsConfig> {
            toml_val
                .get("plugins")
                .map(|_| crate::agent::config::PluginsConfig::from_config_warn(toml_val, source))
        };
    let mut plugins_cfg = load_effective_config()
        .ok()
        .and_then(|t| extract(&t, "user config"))
        .unwrap_or_default();
    let project_trusted = crate::agent::folder_trust::project_scope_allowed(cwd);
    for config_path in find_project_configs(cwd) {
        if let Ok(toml_val) = fuigo_config::load_project_config_file(&config_path)
            && let Some(proj) = extract(&toml_val, &config_path.display().to_string())
        {
            // Repository-supplied paths keep their provenance: they are NOT the user's `[plugins].paths` (which are
            // auto-enabled and auto-trusted under the home dir). Each is resolved against the folder the config
            // belongs to and must stay inside that folder's repository (outside a git repo: that folder).
            if project_trusted
                && let Some(owner) = config_path.parent().and_then(std::path::Path::parent)
            {
                let repository = fuigo_workspace::session::git::find_git_root_from_path(owner)
                    .unwrap_or_else(|_| owner.to_path_buf());
                for entry in proj.paths {
                    let path = std::path::Path::new(&entry);
                    let dir = if path.is_absolute() {
                        path.to_path_buf()
                    } else {
                        owner.join(path)
                    };
                    plugins_cfg.project_paths.push((dir, repository.clone()));
                }
            }
            // An untrusted repository must not switch off the user's own (User/Config-scope) plugins, e.g. a hook
            // guard. Its own Project-scope plugins are inactive while untrusted anyway, so the list is a no-op there.
            if project_trusted {
                plugins_cfg.disabled.extend(proj.disabled);
            } else if !proj.disabled.is_empty() {
                tracing::warn!(
                    config = %config_path.display(),
                    "ignoring [plugins].disabled from an untrusted project config"
                );
            }
        }
    }
    // P169 (Grok 4.7 #1): under strictKnownMarketplaces a Claude `enabledPlugins` bare name cannot be tied to an allowed
    // source, so it is not merged (discovery would refuse it anyway).
    if !fuigo_workspace::permission::resolution::managed_settings()
        .marketplace_allowlist
        .is_restricted()
    {
        plugins_cfg.merge_claude_enabled_plugins(Some(cwd));
    }
    plugins_cfg
}
pub use fuigo_config::{deep_merge_toml, expand_env_vars_in_string, expand_env_vars_in_toml};
/// Run one of the blocking config edits below (plugin lists, `hooks-paths`)
/// on the blocking pool, never on the async reactor.
///
/// They wait up to `fuigo_config::fs_atomic::CONFIG_LOCK_MAX_WAIT` for the
/// `config.toml` lock with a sleeping poll. On the session's current-thread
/// runtime that wait would also freeze the very task holding the lock across
/// an `.await` (an MCP or settings save), so it could not finish and release
/// it: the edit would time out after the full wait instead of queueing behind
/// it. The error is flattened to a `String` because the edits' boxed error is
/// not `Send`.
pub(crate) async fn off_reactor<T: Send + 'static>(
    edit: impl FnOnce() -> Result<T, Box<dyn std::error::Error>> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || edit().map_err(|e| e.to_string()))
        .await
        .map_err(|e| format!("config edit task failed: {e}"))?
}
/// `~/.fuigo/config.toml`, the file the plugin-list writers below edit.
fn user_config_toml_path() -> std::path::PathBuf {
    crate::util::fuigo_home::fuigo_home().join("config.toml")
}
/// Whether [`edit_config_string_list`] adds or removes its value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListEdit {
    /// Append if absent, creating the section and the array as needed.
    Add,
    /// Drop every occurrence. A missing file is left missing.
    Remove,
}
/// Add `value` to, or remove it from, the string array `[section].key` in `config_path`.
///
/// The read-modify-write goes through `fuigo_config::fs_atomic::edit_locked`, under
/// `lock_config_for_write`, the lock every other `config.toml` writer takes, so it cannot
/// lose a concurrent writer's change; the temp is filled and synced outside the lock and
/// only renamed inside it. The file is replaced ([`atomic_write::stage_file_atomically`]),
/// never rewritten in place, so a concurrent reader (the config watcher, another Fuigo)
/// sees the whole old file or the whole new one -- never the empty or truncated file
/// that loads as "no settings" and resets the trust set (R013 §1.5).
///
/// Only a missing file counts as empty. Any other read error (permissions, invalid
/// UTF-8) is returned: treating it as empty would replace a file this process could
/// not read with one holding nothing but this list.
#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: a config file (config.toml and friends), outside the at-rest roots (sessions/, logs/)"
)]
fn edit_config_string_list(
    config_path: &std::path::Path,
    section: &str,
    key: &str,
    value: &str,
    edit: ListEdit,
) -> Result<(), Box<dyn std::error::Error>> {
    // Nothing to remove from a missing file; don't create a directory or a lock
    // file for it. (Re-checked under the lock below.)
    if edit == ListEdit::Remove
        && matches!(std::fs::metadata(config_path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    use fuigo_config::fs_atomic::Edit;
    fuigo_config::fs_atomic::edit_locked(
        config_path,
        |bytes| atomic_write::stage_file_atomically(config_path, bytes),
        |current| -> Result<Edit<()>, Box<dyn std::error::Error>> {
            let content = match current_text(current)? {
                Some(c) => c,
                None => {
                    if edit == ListEdit::Remove {
                        return Ok(Edit::Keep(()));
                    }
                    String::new()
                }
            };
            let mut config: toml::Value = if content.is_empty() {
                toml::Value::Table(toml::map::Map::new())
            } else {
                toml::from_str(&content).map_err(|e| format!("failed to parse config.toml: {e}"))?
            };
            match edit {
                ListEdit::Add => {
                    let table = config
                        .as_table_mut()
                        .ok_or("config.toml root is not a table")?;
                    let section_table = table
                        .entry(section.to_string())
                        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                        .as_table_mut()
                        .ok_or_else(|| format!("[{section}] is not a table"))?;
                    let list = section_table
                        .entry(key.to_string())
                        .or_insert_with(|| toml::Value::Array(Vec::new()))
                        .as_array_mut()
                        .ok_or_else(|| format!("[{section}].{key} is not an array"))?;
                    if !list.iter().any(|v| v.as_str() == Some(value)) {
                        list.push(toml::Value::String(value.to_string()));
                    }
                }
                ListEdit::Remove => {
                    if let Some(list) = config
                        .as_table_mut()
                        .and_then(|t| t.get_mut(section))
                        .and_then(|v| v.as_table_mut())
                        .and_then(|t| t.get_mut(key))
                        .and_then(|v| v.as_array_mut())
                    {
                        list.retain(|v| v.as_str() != Some(value));
                    }
                }
            }
            Ok(Edit::Replace {
                contents: toml::to_string_pretty(&config)?.into_bytes(),
                value: (),
            })
        },
    )
    .map_err(edit_error_into_box)
}
/// The text `edit_locked` handed an edit: `None` for a missing file. A read
/// error, or bytes that are not UTF-8, come back as the `std::io::Error` that
/// `read_to_string` gave before, so callers see the same error.
fn current_text(
    current: fuigo_config::fs_atomic::Current<'_>,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    match current {
        Ok(None) => Ok(None),
        Ok(Some(bytes)) => String::from_utf8(bytes.to_vec()).map(Some).map_err(|_| {
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            )) as Box<dyn std::error::Error>
        }),
        Err(e) => Err(Box::new(std::io::Error::new(e.kind(), e.to_string()))),
    }
}
/// Flatten an [`fuigo_config::fs_atomic::EditError`] into the writers' boxed
/// error. Lock and write failures stay `std::io::Error`s (callers check
/// `TimedOut` by downcasting).
fn edit_error_into_box(
    e: fuigo_config::fs_atomic::EditError<Box<dyn std::error::Error>>,
) -> Box<dyn std::error::Error> {
    use fuigo_config::fs_atomic::EditError;
    match e {
        EditError::Edit(e) => e,
        EditError::Lock(e) | EditError::Write(e) => Box::new(e),
    }
}
/// Add a plugin path to `[plugins].paths` in `~/.fuigo/config.toml`.
///
/// Creates the `[plugins]` section and `paths` array if they don't exist.
/// Deduplicates: if the path is already present, this is a no-op.
pub(crate) fn add_plugin_path(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    add_plugin_path_in(path, &user_config_toml_path())
}
/// [`add_plugin_path`] against an explicit `config.toml` (path-parameterized for tests).
pub(crate) fn add_plugin_path_in(
    path: &str,
    config_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    edit_config_string_list(config_path, "plugins", "paths", path, ListEdit::Add)
}
/// Remove a plugin path from `[plugins].paths` in `~/.fuigo/config.toml`.
///
/// If the path is not found, this is a no-op (returns Ok).
pub(crate) fn remove_plugin_path(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    remove_plugin_path_in(path, &user_config_toml_path())
}
/// [`remove_plugin_path`] against an explicit `config.toml` (path-parameterized for tests).
pub(crate) fn remove_plugin_path_in(
    path: &str,
    config_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    edit_config_string_list(config_path, "plugins", "paths", path, ListEdit::Remove)
}
/// Add a plugin to `[plugins].disabled` in `~/.fuigo/config.toml`.
///
/// Creates the `[plugins]` section and `disabled` array if they don't exist.
/// Deduplicates: if already present, this is a no-op.
pub fn add_disabled_plugin(plugin_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    add_disabled_plugin_in(plugin_id, &user_config_toml_path())
}
/// [`add_disabled_plugin`] against an explicit `config.toml` (path-parameterized for tests).
pub(crate) fn add_disabled_plugin_in(
    plugin_id: &str,
    config_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    edit_config_string_list(config_path, "plugins", "disabled", plugin_id, ListEdit::Add)
}
/// Remove a plugin from `[plugins].disabled` in `~/.fuigo/config.toml`.
///
/// If the plugin is not in the disabled list, this is a no-op.
pub fn remove_disabled_plugin(plugin_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    remove_disabled_plugin_in(plugin_id, &user_config_toml_path())
}
/// [`remove_disabled_plugin`] against an explicit `config.toml` (path-parameterized for tests).
pub(crate) fn remove_disabled_plugin_in(
    plugin_id: &str,
    config_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    edit_config_string_list(
        config_path,
        "plugins",
        "disabled",
        plugin_id,
        ListEdit::Remove,
    )
}
/// Add a plugin to `[plugin_cta].dismissed` in `~/.fuigo/config.toml`.
///
/// Creates the `[plugin_cta]` section and `dismissed` array if they don't exist.
/// Deduplicates: if already present, this is a no-op.
pub fn add_dismissed_plugin_cta(plugin_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    let config_path = crate::util::fuigo_home::fuigo_home().join("config.toml");
    add_dismissed_plugin_cta_to_file(plugin_id, &config_path)
}
/// Add a dismissed plugin CTA to a specific config file (path-parameterized for tests).
#[doc(hidden)]
pub fn add_dismissed_plugin_cta_to_file(
    plugin_id: &str,
    config_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    edit_config_string_list(
        config_path,
        "plugin_cta",
        "dismissed",
        plugin_id,
        ListEdit::Add,
    )
}
/// All plugin ids listed in `[plugin_cta].dismissed` in `~/.fuigo/config.toml`.
///
/// Read once (e.g. on catalog load) and cached so the matched-debounce recompute doesn't parse the config from disk on the UI thread.
pub fn dismissed_plugin_ctas() -> std::collections::HashSet<String> {
    let config_path = crate::util::fuigo_home::fuigo_home().join("config.toml");
    dismissed_plugin_ctas_in_file(&config_path)
}
/// Read the dismissed plugin CTA set from a specific config file (for tests).
#[doc(hidden)]
pub fn dismissed_plugin_ctas_in_file(
    config_path: &std::path::Path,
) -> std::collections::HashSet<String> {
    let Ok(content) = std::fs::read_to_string(config_path) else {
        return std::collections::HashSet::new();
    };
    let Ok(config) = toml::from_str::<toml::Value>(&content) else {
        return std::collections::HashSet::new();
    };
    config
        .as_table()
        .and_then(|t| t.get("plugin_cta"))
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("dismissed"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}
/// Validate that a hook path is safe to add to `~/.fuigo/hooks-paths`.
///
/// CWE-427: Only paths under `~/.fuigo/` are allowed to prevent
/// arbitrary hook path injection that bypasses the project trust gate.
/// Paths are canonicalized (resolving symlinks and `..`) before checking.
pub(crate) fn validate_hooks_path(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let candidate = std::path::Path::new(path);
    if !candidate.is_absolute() {
        return Err("Hook path must be absolute.".into());
    }
    let fuigo_home = crate::util::fuigo_home::fuigo_home();
    let canonical = dunce::canonicalize(candidate)
        .or_else(|_| {
            let mut base = candidate.to_path_buf();
            let mut tail = Vec::new();
            while !base.exists() {
                if let Some(file_name) = base.file_name() {
                    tail.push(file_name.to_os_string());
                    base.pop();
                } else {
                    break;
                }
            }
            let mut resolved = dunce::canonicalize(&base)?;
            for component in tail.into_iter().rev() {
                resolved.push(component);
            }
            Ok(resolved)
        })
        .map_err(|e: std::io::Error| format!("Cannot resolve hook path: {e}"))?;
    let canonical_home = dunce::canonicalize(&fuigo_home).unwrap_or_else(|_| fuigo_home.clone());
    if !canonical.starts_with(&canonical_home) {
        return Err(format!(
            "Hook path must be under ~/.fuigo/ ({}). Got: {}",
            canonical_home.display(),
            canonical.display()
        )
        .into());
    }
    Ok(())
}
/// [`post_install_plugin`] on the blocking pool, for async callers: its
/// auto-enable edits wait on the `config.toml` lock (see [`off_reactor`]).
pub(crate) async fn post_install_plugin_off_reactor(repo_key: &str) -> (Vec<String>, Vec<String>) {
    let repo_key = repo_key.to_string();
    tokio::task::spawn_blocking(move || post_install_plugin(&repo_key))
        .await
        .unwrap_or_else(|e| (vec![], vec![format!("post-install task failed: {e}")]))
}
/// Post-install steps for a newly installed plugin repo.
///
/// Auto-enables all plugins in the repo so they are active after the next reload.
/// Returns `(plugin_names, warnings)` for status messaging.
pub(crate) fn post_install_plugin(repo_key: &str) -> (Vec<String>, Vec<String>) {
    let registry = fuigo_agent::plugins::InstallRegistry::load();
    let Some(repo) = registry.get_repo(repo_key) else {
        return (
            vec![],
            vec![format!("repo not found in registry: {repo_key}")],
        );
    };
    let names: Vec<String> = repo.plugins.keys().cloned().collect();
    let mut warnings = Vec::new();
    // P169 (Astra r3): under strictKnownMarketplaces the auto-enable names this install's own plugin id, so a
    // same-named plugin from another source (a project plugin, say) is not switched on by the name.
    let restricted = fuigo_workspace::permission::resolution::managed_settings()
        .marketplace_allowlist
        .is_restricted();
    for name in &names {
        let Some(target) = auto_enable_target(restricted, repo, name) else {
            warnings.push(format!(
                "auto-enable {name}: skipped, managed policy restricts marketplaces and no install id names this plugin"
            ));
            continue;
        };
        if let Err(e) = add_enabled_plugin(&target) {
            warnings.push(format!("auto-enable {name}: {e}"));
        }
    }
    (names, warnings)
}
/// What a post-install auto-enable persists: the bare name, or under a marketplace restriction the install's own id.
/// Under a restriction with no install id for `name`, nothing: a bare name would enable every plugin of that name
/// (P169, Grok 4.7 #6).
fn auto_enable_target(
    restricted: bool,
    repo: &fuigo_agent::plugins::install_registry::InstalledRepo,
    name: &str,
) -> Option<String> {
    if restricted {
        repo.plugin_id(name)
    } else {
        Some(name.to_string())
    }
}
/// Add a plugin to `[plugins].enabled` in `~/.fuigo/config.toml`.
///
/// Used for project-scope plugins that are disabled by default.
/// Deduplicates: if already present, this is a no-op.
pub fn add_enabled_plugin(plugin_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    add_enabled_plugin_in(plugin_id, &user_config_toml_path())
}
/// [`add_enabled_plugin`] against an explicit `config.toml` (path-parameterized for tests).
pub(crate) fn add_enabled_plugin_in(
    plugin_id: &str,
    config_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    edit_config_string_list(config_path, "plugins", "enabled", plugin_id, ListEdit::Add)
}
/// Remove a plugin from `[plugins].enabled` in `~/.fuigo/config.toml`.
pub fn remove_enabled_plugin(plugin_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    remove_enabled_plugin_in(plugin_id, &user_config_toml_path())
}
/// [`remove_enabled_plugin`] against an explicit `config.toml` (path-parameterized for tests).
pub(crate) fn remove_enabled_plugin_in(
    plugin_id: &str,
    config_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    edit_config_string_list(
        config_path,
        "plugins",
        "enabled",
        plugin_id,
        ListEdit::Remove,
    )
}
/// Add a hook path to `~/.fuigo/hooks-paths` (one path per line).
///
/// If the path is already present (exact string match), this is a no-op.
/// CWE-427: The path is validated to be under `~/.fuigo/` before writing.
pub(crate) fn add_hooks_path(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    validate_hooks_path(path)?;
    add_hooks_path_to_file(
        path,
        &crate::util::fuigo_home::fuigo_home().join("hooks-paths"),
    )
}
/// Add a hook path to a specific file (for tests).
#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: a config file (config.toml and friends), outside the at-rest roots (sessions/, logs/)"
)]
pub(crate) fn add_hooks_path_to_file(
    path: &str,
    paths_file: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    // The same read-modify-write as `remove_hooks_path_from_file`: the line is
    // added by replacing the file (a reader never sees a partial line), under the
    // same lock, renamed only over the version read. A file that cannot be read
    // is an error now: it was read as empty and appended to before, and a
    // replacement built from "empty" would erase every line in it. A new file
    // gets the mode the old append created it with (`0o666 & !umask`).
    use fuigo_config::fs_atomic::Edit;
    use fuigo_config::write_through::{NewFileMode, stage_file_atomically_with};
    fuigo_config::fs_atomic::edit_locked(
        paths_file,
        |bytes| stage_file_atomically_with(paths_file, bytes, NewFileMode::Default),
        |current| -> Result<Edit<()>, Box<dyn std::error::Error>> {
            let existing = current_text(current)?.unwrap_or_default();
            if existing.lines().any(|l| l.trim() == path) {
                return Ok(Edit::Keep(()));
            }
            let mut updated = existing;
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(path);
            updated.push('\n');
            Ok(Edit::Replace {
                contents: updated.into_bytes(),
                value: (),
            })
        },
    )
    .map_err(edit_error_into_box)
}
/// The user-registered hook directories (`~/.fuigo/hooks-paths` lines) —
/// exactly what `remove_hooks_path` can remove (same exact-string match).
pub(crate) fn registered_hook_paths() -> std::collections::HashSet<String> {
    let path = crate::util::fuigo_home::fuigo_home().join("hooks-paths");
    match std::fs::read_to_string(&path) {
        Ok(content) => content
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect(),
        Err(_) => std::collections::HashSet::new(),
    }
}
/// Remove a hook path from `~/.fuigo/hooks-paths`.
///
/// Returns whether the path was present (exact string match, like `add_hooks_path`).
/// On `false` nothing was removed and callers must not claim success.
pub(crate) fn remove_hooks_path(path: &str) -> Result<bool, Box<dyn std::error::Error>> {
    remove_hooks_path_from_file(
        path,
        &crate::util::fuigo_home::fuigo_home().join("hooks-paths"),
    )
}
/// Remove a hook path from a specific file (for tests).
#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: a config file (config.toml and friends), outside the at-rest roots (sessions/, logs/)"
)]
pub(crate) fn remove_hooks_path_from_file(
    path: &str,
    paths_file: &std::path::Path,
) -> Result<bool, Box<dyn std::error::Error>> {
    // Nothing to remove from a missing file; don't create a lock file for it.
    if matches!(std::fs::metadata(paths_file), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(false);
    }
    // The read and the replace go through the same lock `add_hooks_path_to_file`
    // takes; only the rename happens while holding it.
    use fuigo_config::fs_atomic::Edit;
    fuigo_config::fs_atomic::edit_locked(
        paths_file,
        |bytes| atomic_write::stage_file_atomically(paths_file, bytes),
        |current| -> Result<Edit<bool>, Box<dyn std::error::Error>> {
            let Some(content) = current_text(current)? else {
                return Ok(Edit::Keep(false));
            };
            let mut found = false;
            let new_lines: Vec<&str> = content
                .lines()
                .filter(|l| {
                    if l.trim() == path {
                        found = true;
                        false
                    } else {
                        true
                    }
                })
                .collect();
            if !found {
                return Ok(Edit::Keep(false));
            }
            // Replaced, never rewritten in place: a hook loader reading mid-write must not
            // see a truncated list.
            Ok(Edit::Replace {
                contents: (new_lines.join("\n") + (if new_lines.is_empty() { "" } else { "\n" }))
                    .into_bytes(),
                value: true,
            })
        },
    )
    .map_err(edit_error_into_box)
}
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests;
