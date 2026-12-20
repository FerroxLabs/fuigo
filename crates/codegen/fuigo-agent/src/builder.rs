use crate::agent::Agent;
use crate::compaction::CompactionPolicy;
use crate::config::{AGENT_TASK_CLASSIFIER_RE, short_tool_name, tool_id_eq, tool_id_matches};
use crate::config::{AgentDefinition, BuiltinAgentName, PermissionMode, PromptMode};
use crate::discovery::{SubagentEntry, SubagentSource};
use crate::error::AgentBuildError;
use crate::prompt::context::{PromptAudience, PromptContext};
use crate::system_reminder::ReminderPolicy;
use fuigo_tool_types::SubagentCapabilityMode;
use fuigo_tools::bridge::ToolBridge;
use fuigo_tools::computer::types::{AsyncFileSystem, TerminalBackend};
use fuigo_tools::implementations::fuigo_build::task::model_policy::TaskModelSelection;
use fuigo_tools::implementations::fuigo_build::task::types::SubagentCapabilityModeExt;
use fuigo_tools::notification::ToolNotificationHandle;
use fuigo_tools::registry::types::SessionContext;
use fuigo_tools::types::tool::ToolKind;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
/// The Fuigo [`ToolKind`] a vendor-compat `tools:` allowlist entry resolves to, so a plugin's upstream allowlist still binds.
/// Backed by the shared vendor-to-Fuigo tool registry in `fuigo-tools` (also used by the hook matcher).
fn claude_tool_kind(name: &str) -> Option<ToolKind> {
    fuigo_tools::types::kind_for(name)
}
pub(crate) fn profile_child_types(definition: &AgentDefinition) -> Option<Vec<String>> {
    let mut allowed_types;
    {
        let mut saw_directive = false;
        let types: Vec<String> = definition
            .tools
            .iter()
            .filter_map(|t| {
                let caps = AGENT_TASK_CLASSIFIER_RE.captures(t)?;
                saw_directive = true;
                caps.get(1)
            })
            .flat_map(|m| m.as_str().split(','))
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        let types = {
            let mut seen = std::collections::HashSet::new();
            types
                .into_iter()
                .filter(|t| seen.insert(t.clone()))
                .collect::<Vec<_>>()
        };
        allowed_types = if !saw_directive && !definition.tools.is_empty() {
            Some(vec![])
        } else if types.is_empty() {
            None
        } else {
            Some(types)
        };
    }
    if !definition.disallowed_tools.is_empty() {
        let has_bare_deny = definition.disallowed_tools.iter().any(|d| {
            AGENT_TASK_CLASSIFIER_RE
                .captures(d)
                .is_some_and(|caps| caps.get(1).is_none_or(|m| m.as_str().trim().is_empty()))
        });
        if has_bare_deny {
            allowed_types = Some(vec![]);
        } else {
            let denied_types: Vec<String> = definition
                .disallowed_tools
                .iter()
                .filter_map(|d| AGENT_TASK_CLASSIFIER_RE.captures(d)?.get(1))
                .flat_map(|m| m.as_str().split(','))
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !denied_types.is_empty()
                && let Some(ref mut allowed) = allowed_types
            {
                allowed.retain(|t| !denied_types.iter().any(|d| d.eq_ignore_ascii_case(t)));
            }
        }
    }
    allowed_types
}

/// Builds an Agent from an AgentDefinition and session context.
///
/// Two main flows:
///
///   // 1. From a definition file
///   let def = AgentDefinition::from_file("agents/code-reviewer.md")?;
///   let agent = AgentBuilder::new(cwd, None, notification_handle)
///       .from_definition(def)
///       .build()
///       .await?;
///
///   // 2. Programmatic (no file)
///   let agent = AgentBuilder::new(cwd, None, notification_handle)
///       .with_name("my-agent")
///       .with_description("A custom agent")
///       .with_tools(vec!["read_file".into(), "grep".into()])
///       .build()
///       .await?;
pub struct AgentBuilder {
    working_directory: PathBuf,
    /// Model-facing working directory for the system prompt `<user_info>` block.
    ///
    /// In forked sessions, the real `working_directory` is an overlay/worktree
    /// path (e.g., `~/.fuigo/worktrees/project/fork-...-overlay`) that must stay
    /// hidden from the model. When set, `PromptContext.working_directory` uses
    /// this value instead of `self.working_directory`, so the system prompt
    /// shows the original project path. Tool execution (`ToolContext.cwd`,
    /// `SessionContext.cwd`) is unaffected and continues to use the real path.
    prompt_working_directory: Option<String>,
    terminal_backend: Arc<dyn TerminalBackend>,
    fs_backend: Arc<dyn AsyncFileSystem>,
    notification_handle: ToolNotificationHandle,
    owner_session_id: Option<String>,
    parent_scheduler_handle:
        Option<fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle>,
    /// The agent definition, set via from_definition() or built up via individual with_*() calls.
    definition: Option<AgentDefinition>,
    /// Pre-rendered persona IO summaries for the task tool description.
    persona_summaries: Vec<String>,
    /// Whether this builder produces a primary or subagent session prompt.
    prompt_audience: crate::prompt::context::PromptAudience,
    /// Role instructions to inject into the system prompt.
    role_instructions: Option<String>,
    /// Persona instructions to inject into the system prompt.
    persona_instructions: Option<String>,
    name: Option<String>,
    description: Option<String>,
    prompt_mode: PromptMode,
    tools: Option<Vec<String>>,
    disallowed_tools: Vec<String>,
    skill_names: Vec<String>,
    permission_mode: PermissionMode,
    agents_md: bool,
    custom_system_prompt: Option<String>,
    compaction_policy: CompactionPolicy,
    reminder_policy: ReminderPolicy,
    memory_enabled: bool,
    memory_global_path: Option<String>,
    memory_workspace_path: Option<String>,
    is_non_interactive: bool,
    /// Whether any MCP server (local config, client-passed, in-process SDK, managed) is configured
    /// for this session at build time. When false the MCP meta-tools are not advertised.
    mcp_configured: bool,
    system_prompt_label: String,
    session_env: Option<Arc<HashMap<String, String>>>,
    state_path: Option<PathBuf>,
    /// The session's writer (design F5 §5.4.2): passed through to the toolset, which writes the session folder only
    /// through it. This crate never names its folder.
    session_writer: Option<fuigo_session_writer::SessionWriter>,
    memory_backend: Option<Arc<dyn fuigo_tools::types::memory_backend::MemoryBackend>>,
    web_search_config: fuigo_tools::implementations::web_search::WebSearchConfig,
    /// When true, web search and X search go to the agentic sampler as native server-side tools instead of registering as local Function tools.
    backend_search: bool,
    web_fetch_config: fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig,
    lsp: Option<std::sync::Arc<dyn fuigo_tools::implementations::lsp::LspBackend>>,
    image_gen_config: fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig,
    video_gen_config: fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig,
    app_builder_deployer_config:
        fuigo_tools::implementations::fuigo_build::app_builder::AppBuilderDeployerConfig,
    write_file_enabled: bool,
    active_agent_messages_enabled: bool,
    peer_messaging_tools: bool,
    subagents_enabled: bool,
    background_workflows_enabled: bool,
    ask_user_question_enabled: bool,
    subagent_toggle: HashMap<String, bool>,
    task_model_selection: TaskModelSelection,
    skills_config: crate::prompt::skills::SkillsConfig,
    /// Resolved vendor-compat config governing which vendor (`.claude`/`.cursor`) dirs are scanned for skills / rules / AGENTS.md.
    /// Defaults to all-on, which reproduces the historical behavior.
    compat: fuigo_tools::types::compat::CompatConfig,
    bash_params_json: Option<serde_json::Map<String, serde_json::Value>>,
    ask_user_question_params_json: Option<serde_json::Map<String, serde_json::Value>>,
    plugin_registry: Option<std::sync::Arc<crate::plugins::PluginRegistry>>,
    context_window_tokens: Option<u64>,
    api_key_provider: Option<fuigo_tools::types::SharedApiKeyProvider>,
    attribution_callback: Option<fuigo_tools::SharedAttributionCallback>,
    /// The session's veto over model requests made by tools.
    dispatch_gate:
        Option<fuigo_tools::implementations::web_search::client::SharedModelDispatchGate>,
    /// Session-scoped MCP tool-result inline cap (bytes).
    /// When `Some`, it is seeded into the toolset's `TruncationCfg` resource after finalize.
    /// The MCP truncation path consults that resource before the process-global cap.
    /// The shell passes the winning repo-level `[mcp] max_output_bytes` here only when that tier wins the precedence stack.
    /// See `resolve_max_mcp_output_bytes_for_cwd` in fuigo-shell.
    mcp_max_output_bytes: Option<usize>,
    /// System-reminder tag name for tool result text. Defaults to `"system-reminder"`.
    /// IDE-compat agent_type should set this to `"system_reminder"`.
    system_reminder_tag: &'static str,
    /// Persisted announced skill names from a previous session.
    /// Restored into the SkillManager before `seed()`, so `seed()` sees non-empty `announced_names` and skips the `BaselineChange` pending.
    /// That avoids injecting a duplicate system-reminder on session resume.
    persisted_announced_skill_names: Option<std::collections::HashSet<String>>,
    /// Pre-discovered skills inherited from a parent session.
    /// When set, `build()` uses these directly instead of running `list_skills_with_plugins()`.
    preloaded_skills: Option<Vec<fuigo_tools::implementations::skills::types::SkillInfo>>,
    /// Folder-trust verdict for `working_directory`: gates project AGENTS.md/rules and project skills.
    /// Defaults to untrusted, so every host that builds an agent must pass its verdict explicitly.
    project_trusted: bool,
    /// When the session began; the touch tracker announces, never injects, an instruction file written since. `None`
    /// (a host with no session record) uses the build time.
    session_created_at: Option<std::time::SystemTime>,
    /// The recorded cutoff for a project's files when later than `session_created_at`: a worktree's copy time
    /// (R-92(A)), with the root of the tree it copied (R-103(3)). `None` judges them by `session_created_at` too.
    project_rules_cutoff: Option<(std::time::SystemTime, PathBuf)>,
    /// Cap on the session-start skills scan; `None` uses `skill_discovery_timeout()`.
    skill_discovery_timeout: Option<std::time::Duration>,
}
/// Ensure plan mode tools (`enter_plan_mode`, `exit_plan_mode`, `ask_user_question`) are present in the tool config.
///
/// `inject_plan_mode` is false for non-interactive sessions: the TUI plan-mode keybind is what needs
/// `enter_plan_mode`/`exit_plan_mode` injected, and a headless session has no keybind. A curated plan
/// profile still carries them in its own toolset, so an explicit plan request keeps them.
fn ensure_plan_mode_tools(
    tool_config: &mut fuigo_tools::registry::types::ToolServerConfig,
    inject_plan_mode: bool,
) {
    use fuigo_tools::implementations::fuigo_build;
    let existing: std::collections::HashSet<&str> =
        tool_config.tools.iter().map(|tc| tc.id.as_str()).collect();
    let missing_enter = inject_plan_mode && !existing.contains("FuigoBuild:enter_plan_mode");
    let missing_exit = inject_plan_mode && !existing.contains("FuigoBuild:exit_plan_mode");
    let missing_ask = !existing.contains("FuigoBuild:ask_user_question");
    drop(existing);
    if missing_enter {
        tool_config
            .tools
            .push((&fuigo_build::EnterPlanModeTool).into());
    }
    if missing_exit {
        tool_config
            .tools
            .push((&fuigo_build::ExitPlanModeTool).into());
    }
    if missing_ask {
        tool_config
            .tools
            .push((&fuigo_build::AskUserQuestionTool).into());
    }
}
/// Merge a shell-resolved params map into every matching tool's `ToolConfig.params` (single copy of the loop the per-tool injections share).
fn merge_tool_params(
    tool_config: &mut fuigo_tools::registry::types::ToolServerConfig,
    ids: &[&str],
    map: &serde_json::Map<String, serde_json::Value>,
) {
    for tc in &mut tool_config.tools {
        if ids.contains(&tc.id.as_str()) {
            let params = tc.params.get_or_insert_with(serde_json::Map::new);
            for (k, v) in map {
                params.insert(k.clone(), v.clone());
            }
        }
    }
}
fn apply_workflow_tool_gates(
    tool_config: &mut fuigo_tools::registry::types::ToolServerConfig,
    background_workflows_enabled: bool,
) {
    use fuigo_tools::types::tool::ToolKind;
    if background_workflows_enabled {
        tool_config
            .tools
            .retain(|tool| tool.kind != Some(ToolKind::GoalUpdate));
    } else {
        tool_config
            .tools
            .retain(|tool| tool.kind != Some(ToolKind::Workflow));
    }
}
impl AgentBuilder {
    pub fn new(
        working_directory: PathBuf,
        terminal_backend: Arc<dyn TerminalBackend>,
        notification_handle: ToolNotificationHandle,
    ) -> Self {
        Self {
            working_directory,
            prompt_working_directory: None,
            terminal_backend,
            fs_backend: Arc::new(fuigo_tools::computer::local::LocalFs),
            notification_handle,
            owner_session_id: None,
            parent_scheduler_handle: None,
            definition: None,
            persona_summaries: Vec::new(),
            prompt_audience: crate::prompt::context::PromptAudience::Primary,
            role_instructions: None,
            persona_instructions: None,
            name: None,
            description: None,
            prompt_mode: PromptMode::Extend,
            tools: None,
            disallowed_tools: vec![],
            skill_names: vec![],
            permission_mode: PermissionMode::Default,
            agents_md: true,
            custom_system_prompt: None,
            compaction_policy: CompactionPolicy::default(),
            reminder_policy: ReminderPolicy::default(),
            memory_enabled: false,
            memory_global_path: None,
            memory_workspace_path: None,
            is_non_interactive: false,
            mcp_configured: true,
            system_prompt_label: crate::prompt::context::DEFAULT_SYSTEM_PROMPT_LABEL.to_string(),
            session_env: None,
            state_path: None,
            session_writer: None,
            memory_backend: None,
            web_search_config: Default::default(),
            backend_search: false,
            web_fetch_config: Default::default(),
            lsp: None,
            image_gen_config: Default::default(),
            video_gen_config: Default::default(),
            app_builder_deployer_config: Default::default(),
            write_file_enabled: true,
            active_agent_messages_enabled: false,
            peer_messaging_tools: false,
            subagents_enabled: false,
            background_workflows_enabled: false,
            ask_user_question_enabled: true,
            subagent_toggle: HashMap::new(),
            task_model_selection: TaskModelSelection::default(),
            skills_config: Default::default(),
            compat: Default::default(),
            bash_params_json: None,
            ask_user_question_params_json: None,
            plugin_registry: None,
            context_window_tokens: None,
            api_key_provider: None,
            attribution_callback: None,
            dispatch_gate: None,
            mcp_max_output_bytes: None,
            system_reminder_tag: fuigo_tools::reminders::DEFAULT_REMINDER_TAG,
            persisted_announced_skill_names: None,
            preloaded_skills: None,
            project_trusted: false,
            session_created_at: None,
            project_rules_cutoff: None,
            skill_discovery_timeout: None,
        }
    }
    /// The session's creation time, kept across a resume and a rebuild (R-62).
    pub fn with_session_created_at(mut self, created_at: std::time::SystemTime) -> Self {
        self.session_created_at = Some(created_at);
        self
    }
    /// The session's recorded cutoff for project files and the root it was recorded for (R-92(A), R-103(3)); see
    /// `project_rules_cutoff`. No root judges every tree by `session_created_at`.
    pub fn with_project_rules_cutoff(
        mut self,
        at: std::time::SystemTime,
        root: Option<PathBuf>,
    ) -> Self {
        self.project_rules_cutoff = root.map(|root| (at, root));
        self
    }
    /// Set the folder-trust verdict for `working_directory`; untrusted omits project instructions and project skills.
    pub fn with_project_trusted(mut self, project_trusted: bool) -> Self {
        self.project_trusted = project_trusted;
        self
    }
    /// These names are restored into the `SkillManager` inside `build()`, after `ToolBridge::finalize_builder()` but before `seed_skill_discovery()`.
    /// `seed()` then sees non-empty `announced_names` and skips setting `pending = BaselineChange`.
    pub fn with_persisted_announced_skill_names(
        mut self,
        names: std::collections::HashSet<String>,
    ) -> Self {
        self.persisted_announced_skill_names = Some(names);
        self
    }
    /// Cap the session-start skills scan at `limit` instead of the configured default.
    /// A scan that overruns builds the agent with no discovered skills; the reload path backfills.
    pub fn with_skill_discovery_timeout(mut self, limit: std::time::Duration) -> Self {
        self.skill_discovery_timeout = Some(limit);
        self
    }
    /// Supply pre-discovered skills from a parent session instead of running filesystem discovery.
    /// When set, `build()` skips `list_skills_with_plugins()` and uses the snapshot directly.
    pub fn with_preloaded_skills(
        mut self,
        skills: Vec<fuigo_tools::implementations::skills::types::SkillInfo>,
    ) -> Self {
        self.preloaded_skills = Some(skills);
        self
    }
    pub fn from_definition(mut self, def: AgentDefinition) -> Self {
        self.definition = Some(def);
        self
    }
    /// Set pre-rendered persona IO summaries for the task tool description.
    pub fn with_persona_summaries(mut self, summaries: Vec<String>) -> Self {
        self.persona_summaries = summaries;
        self
    }
    pub fn with_prompt_audience(
        mut self,
        audience: crate::prompt::context::PromptAudience,
    ) -> Self {
        self.prompt_audience = audience;
        self
    }
    pub fn with_role_instructions(mut self, instructions: Option<String>) -> Self {
        self.role_instructions = instructions;
        self
    }
    pub fn with_persona_instructions(mut self, instructions: Option<String>) -> Self {
        self.persona_instructions = instructions;
        self
    }
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }
    pub fn with_prompt_mode(mut self, mode: PromptMode) -> Self {
        self.prompt_mode = mode;
        self
    }
    pub fn with_tools(mut self, tools: Vec<String>) -> Self {
        self.tools = Some(tools);
        self
    }
    pub fn with_disallowed_tools(mut self, tools: Vec<String>) -> Self {
        self.disallowed_tools = tools;
        self
    }
    pub fn with_skills(mut self, skill_names: Vec<String>) -> Self {
        self.skill_names = skill_names;
        self
    }
    pub fn with_permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }
    pub fn with_agents_md(mut self, enabled: bool) -> Self {
        self.agents_md = enabled;
        self
    }
    pub fn with_custom_system_prompt(mut self, prompt: String) -> Self {
        self.custom_system_prompt = Some(prompt);
        self
    }
    pub fn with_compaction_policy(mut self, policy: CompactionPolicy) -> Self {
        self.compaction_policy = policy;
        self
    }
    pub fn with_memory_enabled(mut self, enabled: bool) -> Self {
        self.memory_enabled = enabled;
        self
    }
    pub fn with_memory_paths(
        mut self,
        global_path: Option<String>,
        workspace_path: Option<String>,
    ) -> Self {
        self.memory_global_path = global_path;
        self.memory_workspace_path = workspace_path;
        self
    }
    /// Mark this session as non-interactive (headless / SDK / stdio / generic-ACP).
    /// Suppresses prompt sections that assume a human at the TUI prompt (the `! <command>` shell-prefix tip and the `<user_guide>` TUI pointer).
    /// Stamps `non_interactive` into the ask_user_question params so an unanswered questionnaire returns no-operator text instead of "user declined".
    /// Whether MCP servers are configured for the session. False drops `search_tool`/`use_tool`
    /// from the advertised toolset (they can only reach MCP servers). Defaults to true so hosts
    /// that do not compute the signal keep the tools.
    pub fn with_mcp_configured(mut self, value: bool) -> Self {
        self.mcp_configured = value;
        self
    }
    pub fn with_is_non_interactive(mut self, value: bool) -> Self {
        self.is_non_interactive = value;
        self
    }
    pub fn with_system_prompt_label(mut self, label: impl Into<String>) -> Self {
        self.system_prompt_label = label.into();
        self
    }
    pub fn with_reminder_policy(mut self, policy: ReminderPolicy) -> Self {
        self.reminder_policy = policy;
        self
    }
    pub fn with_session_env(mut self, env: Arc<HashMap<String, String>>) -> Self {
        self.session_env = Some(env);
        self
    }
    /// Session-scoped MCP tool-result inline cap (bytes).
    ///
    /// `Some(v)` is seeded into the toolset's `TruncationCfg` resource after finalize.
    /// The MCP truncation path then uses `v` instead of the process-global cap.
    /// `None` (default) seeds nothing; MCP truncation falls through to the process-global resolution.
    pub fn with_mcp_max_output_bytes(mut self, bytes: Option<usize>) -> Self {
        self.mcp_max_output_bytes = bytes;
        self
    }
    pub fn with_state_path(mut self, path: PathBuf) -> Self {
        self.state_path = Some(path);
        self
    }
    /// The session's writer. With one, the toolset writes the session folder (tool state, terminal logs, MCP dumps,
    /// fetched and generated files) only through it; without one (`None`, the default) it keeps writing by path under
    /// [`with_state_path`](Self::with_state_path)'s folder or the temp directory, as before.
    pub fn with_session_writer(
        mut self,
        writer: Option<fuigo_session_writer::SessionWriter>,
    ) -> Self {
        self.session_writer = writer;
        self
    }
    /// Set the memory backend for cross-session knowledge retrieval.
    ///
    /// When set, the `memory_search` and `memory_get` tools can access the indexed memory store.
    /// When `None` (default), those tools return "Memory is not enabled".
    pub fn with_memory_backend(
        mut self,
        backend: Arc<dyn fuigo_tools::types::memory_backend::MemoryBackend>,
    ) -> Self {
        self.memory_backend = Some(backend);
        self
    }
    /// Set a custom filesystem backend for the ToolBridge.
    ///
    /// When `None` (default), tools use `LocalFs` (direct disk I/O).
    /// Pass an ACP-backed implementation when the client advertises `clientCapabilities.fs.readTextFile` and `writeTextFile`.
    pub fn with_fs(mut self, fs: Arc<dyn AsyncFileSystem>) -> Self {
        self.fs_backend = fs;
        self
    }
    /// Set the session ID that owns processes spawned by this session's tools.
    pub fn with_owner_session_id(mut self, id: String) -> Self {
        self.owner_session_id = Some(id);
        self
    }
    /// Share the parent's scheduler handle so scheduled tasks survive subagent exit.
    pub fn with_parent_scheduler_handle(
        mut self,
        handle: fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle,
    ) -> Self {
        self.parent_scheduler_handle = Some(handle);
        self
    }
    /// Set the web search configuration.
    ///
    /// When `Enabled`, a `WebSearchClient` is created and injected into the ToolBridge's resources so `web_search` can call the Responses API.
    /// When `Disabled` (default), the tool returns a graceful error if invoked.
    pub fn with_web_search_config(
        mut self,
        config: fuigo_tools::implementations::web_search::WebSearchConfig,
    ) -> Self {
        self.web_search_config = config;
        self
    }
    /// When true, web search and X search go to the agentic sampler as native server-side tools instead of registering as local Function tools.
    /// Per-model gating is applied at request time, not here.
    pub fn with_backend_search(mut self, enabled: bool) -> Self {
        self.backend_search = enabled;
        self
    }
    /// Set the web fetch configuration.
    ///
    /// When `Enabled`, the `web_fetch` tool is registered and a `WebFetchClient` is injected into `Resources`.
    /// When `Disabled` (default), the tool is not registered.
    /// Feature-flagged via remote settings `web_fetch_enabled` and `FUIGO_WEB_FETCH` env var.
    pub fn with_web_fetch_config(
        mut self,
        config: fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig,
    ) -> Self {
        self.web_fetch_config = config;
        self
    }
    pub fn with_lsp(
        mut self,
        handle: std::sync::Arc<dyn fuigo_tools::implementations::lsp::LspBackend>,
    ) -> Self {
        self.lsp = Some(handle);
        self
    }
    /// Set the image generation configuration.
    ///
    /// When `Enabled`, an `ImageGenClient` is created and injected into the ToolBridge's resources and the `image_gen` tool is registered.
    /// The tool calls the Ferrox Labs Imagine API with session credentials.
    /// When `Disabled` (default), the tool is not registered.
    pub fn with_image_gen_config(
        mut self,
        config: fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig,
    ) -> Self {
        self.image_gen_config = config;
        self
    }
    /// Set the video generation configuration.
    ///
    /// When `Enabled`, a `VideoGenClient` is created and injected into the ToolBridge's resources and the `video_gen` tool is registered.
    /// The tool calls the Ferrox Labs Video Generation API with session credentials.
    /// When `Disabled` (default), the tool is not registered.
    pub fn with_video_gen_config(
        mut self,
        config: fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig,
    ) -> Self {
        self.video_gen_config = config;
        self
    }
    /// Set the deploy service configuration.
    pub fn with_app_builder_deployer_config(
        mut self,
        config: fuigo_tools::implementations::fuigo_build::app_builder::AppBuilderDeployerConfig,
    ) -> Self {
        self.app_builder_deployer_config = config;
        self
    }
    /// Set the dynamic API key provider for tool HTTP clients.
    pub fn with_api_key_provider(
        mut self,
        provider: fuigo_tools::types::SharedApiKeyProvider,
    ) -> Self {
        self.api_key_provider = Some(provider);
        self
    }
    /// Set the 401-attribution callback for tool HTTP clients
    /// (`image_gen`, `video_gen`, `web_search`). When set, a 401
    /// from any of those tools emits an `auth_401_attribution`
    /// event with `consumer` of `"ImageGen"` / `"VideoGen.start"` /
    /// `"VideoGen.poll"` / `"WebSearch"`. Callers should pass the
    /// same `ShellAttribution` instance they wire into
    /// `fuigo_sampler::SamplerConfig::attribution_callback` so
    /// all 401s share the same `AuthManager` reference and land in
    /// the same Axiom dataset.
    pub fn with_dispatch_gate(
        mut self,
        gate: fuigo_tools::implementations::web_search::client::SharedModelDispatchGate,
    ) -> Self {
        self.dispatch_gate = Some(gate);
        self
    }
    pub fn with_attribution_callback(
        mut self,
        callback: fuigo_tools::SharedAttributionCallback,
    ) -> Self {
        self.attribution_callback = Some(callback);
        self
    }
    /// Override the system-reminder tag name used in tool result text.
    ///
    /// Defaults to `"system-reminder"` (hyphen).
    /// Harnesses trained on a different tag name (e.g. an underscore variant) should call this so reminders match what their model was trained on.
    pub fn with_system_reminder_tag(mut self, tag: &'static str) -> Self {
        self.system_reminder_tag = tag;
        self
    }
    /// Enable or disable the `write` tool (default: enabled).
    pub fn with_write_file_enabled(mut self, enabled: bool) -> Self {
        self.write_file_enabled = enabled;
        self
    }
    /// Enable or disable the `send_subagent_message` tool (default: disabled).
    pub fn with_active_agent_messages_enabled(mut self, enabled: bool) -> Self {
        self.active_agent_messages_enabled = enabled;
        self
    }
    /// Add the peer messaging tools `list_agents`, `send_message`, `refuse_peer_message` (default: off; with it off the
    /// tool list is exactly what it was before the feature existed). The caller passes `features.peer_messaging`.
    pub fn with_peer_messaging_tools(mut self, enabled: bool) -> Self {
        self.peer_messaging_tools = enabled;
        self
    }
    /// Enable or disable subagent (task tool) support.
    ///
    /// When disabled, `build()` strips the `TaskTool` from the agent's tool config, so the model cannot spawn child agent sessions.
    pub fn with_subagents_enabled(mut self, enabled: bool) -> Self {
        self.subagents_enabled = enabled;
        self
    }
    pub fn with_background_workflows_enabled(mut self, enabled: bool) -> Self {
        self.background_workflows_enabled = enabled;
        self
    }
    /// Whether subagents may be given an explicit model. [`TaskModelSelection::Inherited`] locks every subagent to the
    /// parent model: the `task` tool does not advertise `model`, its description stops explaining it, and a
    /// call that names a model is refused. Latched at build time, so a session keeps one answer.
    pub fn with_task_model_selection(mut self, selection: TaskModelSelection) -> Self {
        self.task_model_selection = selection;
        self
    }
    /// Enable or disable the `ask_user_question` tool for a primary agent.
    ///
    /// Subagents never receive this tool.
    /// Otherwise, when disabled, `FuigoBuild:ask_user_question` is stripped from the agent's tool config after `ensure_plan_mode_tools` injection.
    /// The model then cannot ask the user structured questions regardless of which built-in profile is in use.
    /// Driven by the shell's resolved gate (the `ask_user_question` feature, default ON: remote settings/config/env act as a kill-switch).
    /// The pager's `--no-ask-user` (`_meta.askUserQuestion`) also disables it.
    pub fn with_ask_user_question_enabled(mut self, enabled: bool) -> Self {
        self.ask_user_question_enabled = enabled;
        self
    }
    /// Set per-subagent enable/disable toggles from `[subagents.toggle]`.
    ///
    /// Keys are agent names, values are booleans.
    /// Omitted agents default to enabled.
    /// Combined with `with_subagents_enabled(true)`, it controls which subagents appear in the Task tool description and are accepted at spawn time.
    pub fn with_subagent_toggle(mut self, toggle: HashMap<String, bool>) -> Self {
        self.subagent_toggle = toggle;
        self
    }
    /// Set the resolved vendor-compat config.
    /// Threaded into startup discovery (`list_skills_with_plugins` / `read_agents_config_with_paths`).
    /// Also threaded into the dynamic-discovery seeds (`SkillManager` / `AgentsMdTracker`).
    pub fn with_compat_config(mut self, compat: fuigo_tools::types::compat::CompatConfig) -> Self {
        self.compat = compat;
        self
    }
    /// Set the skills config (custom paths, ignore globs) from config.toml.
    /// Without this, only auto-discovered skills (cwd/.fuigo/skills, ~/.fuigo/skills)
    /// are included — custom paths added via `fuigo/skills/add` would be ignored.
    pub fn with_skills_config(mut self, config: crate::prompt::skills::SkillsConfig) -> Self {
        self.skills_config = config;
        self
    }
    /// Inject `[toolset.bash]` overrides from config.toml into bash tool params.
    pub fn with_bash_params(mut self, params: serde_json::Map<String, serde_json::Value>) -> Self {
        self.bash_params_json = Some(params);
        self
    }
    /// Inject the shell-resolved `[toolset.ask_user_question]` params (timeout policy) into the ask_user_question tool.
    pub fn with_ask_user_question_params(
        mut self,
        params: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        self.ask_user_question_params_json = Some(params);
        self
    }
    /// Set the plugin registry for plugin-aware skill/agent discovery.
    pub fn with_plugin_registry(
        mut self,
        registry: std::sync::Arc<crate::plugins::PluginRegistry>,
    ) -> Self {
        self.plugin_registry = Some(registry);
        self
    }
    /// Set the model context window size in tokens.
    pub fn with_context_window(mut self, tokens: u64) -> Self {
        self.context_window_tokens = Some(tokens);
        self
    }
    /// Override the working directory shown in the system prompt.
    /// Used by forked sessions so the model sees the original project path rather than the internal overlay/worktree path.
    pub fn with_prompt_working_directory(mut self, cwd: String) -> Self {
        self.prompt_working_directory = Some(cwd);
        self
    }
    fn resolve_definition(&self) -> AgentDefinition {
        if let Some(ref def) = self.definition {
            return def.clone();
        }
        let mut def = AgentDefinition::default_fuigo_build();
        if let Some(ref name) = self.name {
            def.name = name.clone();
        }
        if let Some(ref desc) = self.description {
            def.description = desc.clone();
        }
        def.prompt_mode = self.prompt_mode.clone();
        def.permission_mode = self.permission_mode.clone();
        def.agents_md = self.agents_md;
        if let Some(ref prompt) = self.custom_system_prompt {
            def.prompt_body = Some(prompt.clone());
        }
        if !self.skill_names.is_empty() {
            def.skills = self.skill_names.clone();
        }
        if let Some(ref tools) = self.tools {
            def.tools = tools.clone();
        }
        def.disallowed_tools = self.disallowed_tools.clone();
        def
    }
    pub async fn build(mut self) -> Result<Agent, AgentBuildError> {
        let mut definition = self.resolve_definition();
        let working_dir_str = self.working_directory.to_str().unwrap_or(".").to_string();
        let skill_info = if definition.only_reads_files {
            definition.discover_skills = false;
            Vec::new()
        } else if let Some(preloaded) = self.preloaded_skills.take() {
            preloaded
        } else if definition.discover_skills {
            // Session start pays this scan; it must not be able to wedge the session on a slow
            // filesystem, and later sessions in the same process should not repay it.
            let limit = self
                .skill_discovery_timeout
                .unwrap_or_else(crate::prompt::skills::skill_discovery_timeout);
            crate::prompt::skills::list_skills_with_plugins_within(
                limit,
                Some(&working_dir_str),
                &self.skills_config,
                self.plugin_registry.as_deref(),
                self.compat,
                self.project_trusted,
            )
            .await
        } else {
            vec![]
        };
        let preloaded_skill_paths: std::collections::HashSet<String> = if !definition
            .skills
            .is_empty()
        {
            let preloaded =
                crate::prompt::skills::resolve_preloaded_skills(&definition.skills, &skill_info)
                    .await;
            let paths = preloaded.iter().map(|s| s.path.clone()).collect();
            if !preloaded.is_empty() {
                let injection = crate::prompt::skills::format_skills_for_injection(&preloaded);
                if !injection.is_empty() {
                    definition.prompt_body =
                        Some(injection + &definition.prompt_body.unwrap_or_default());
                }
            }
            paths
        } else {
            std::collections::HashSet::new()
        };
        let tool_bridge_builder = ToolBridge::get_builder();
        let state_path = self.state_path.clone().unwrap_or_default();
        let mut tool_config = definition.tool_config.clone();
        let reads_mcp =
            self.prompt_audience == PromptAudience::Subagent && definition.read_only_keeps_mcp();
        if definition.inject_default_tools {
            if self.memory_backend.is_some() {
                use fuigo_tools::implementations::memory;
                tool_config
                    .tools
                    .push((&memory::search_tool::MemorySearchImpl).into());
                tool_config
                    .tools
                    .push((&memory::get_tool::MemoryGetImpl).into());
            }
            if self.web_search_config.is_enabled() {
                use fuigo_tools::implementations::fuigo_build;
                tool_config.tools.push((&fuigo_build::WebSearchTool).into());
            }
            if self.web_fetch_config.is_enabled() {
                use fuigo_tools::implementations::fuigo_build;
                tool_config.tools.push((&fuigo_build::WebFetchTool).into());
            }
            if self.lsp.is_some() {
                tool_config
                    .tools
                    .push((&fuigo_tools::implementations::fuigo_build::LspTool).into());
            }
            if self.image_gen_config.image_gen_enabled() {
                tool_config
                    .tools
                    .push((&fuigo_tools::implementations::fuigo_build::ImageGenTool).into());
            }
            if self.image_gen_config.image_edit_enabled() {
                tool_config
                    .tools
                    .push((&fuigo_tools::implementations::fuigo_build::ImageEditTool).into());
            }
            if self.video_gen_config.is_enabled() {
                tool_config
                    .tools
                    .push((&fuigo_tools::implementations::fuigo_build::ImageToVideoTool).into());
                tool_config.tools.push(
                    (&fuigo_tools::implementations::fuigo_build::ReferenceToVideoTool).into(),
                );
            }
            let has_write_tool = tool_config
                .tools
                .iter()
                .any(|tc| tc.id.ends_with(":write") || tc.id.ends_with(":Write"));
            if self.write_file_enabled && !has_write_tool {
                tool_config
                    .tools
                    .push((&fuigo_tools::implementations::opencode::OpenCodeWriteTool).into());
            }
            ensure_plan_mode_tools(&mut tool_config, !self.is_non_interactive);
            // Built-in `explore` and `plan` reach the parent's MCP servers; dropped below when there are none.
            if reads_mcp {
                tool_config
                    .tools
                    .push((&fuigo_tools::implementations::search_tool::SearchTool).into());
                tool_config
                    .tools
                    .push((&fuigo_tools::implementations::use_tool::UseTool).into());
            }
        }
        let active_agent_message = fuigo_tools::registry::types::ToolConfig::for_tool::<
            fuigo_tools::implementations::fuigo_build::SendSubagentMessageTool,
        >();
        let is_active_agent_message = |tool: &fuigo_tools::registry::types::ToolConfig| {
            tool.kind == Some(ToolKind::ActiveAgentMessage) || tool.id == active_agent_message.id
        };
        let can_inject_active_agent_message = self.active_agent_messages_enabled
            && self.prompt_audience == PromptAudience::Primary
            && definition.inject_default_tools;
        if can_inject_active_agent_message {
            if !tool_config.tools.iter().any(is_active_agent_message) {
                tool_config.tools.push(active_agent_message);
            }
        } else if !self.active_agent_messages_enabled
            || self.prompt_audience != PromptAudience::Primary
        {
            tool_config
                .tools
                .retain(|tool| !is_active_agent_message(tool));
        }
        // A subagent reaches only its own family, through `send_subagent_message`; the peer tools are not offered to it at all.
        if self.peer_messaging_tools
            && !definition.has_empty_curated_toolset()
            && self.prompt_audience != crate::prompt::context::PromptAudience::Subagent
        {
            use fuigo_tools::implementations::fuigo_build::{
                ListAgentsTool, RefusePeerMessageTool, SendMessageTool,
            };
            use fuigo_tools::registry::types::ToolConfig;
            for config in [
                ToolConfig::for_tool::<ListAgentsTool>(),
                ToolConfig::for_tool::<SendMessageTool>(),
                ToolConfig::for_tool::<RefusePeerMessageTool>(),
            ] {
                if !tool_config.tools.iter().any(|tool| tool.id == config.id) {
                    tool_config.tools.push(config);
                }
            }
        }
        if self.memory_backend.is_none() {
            let fuigo_build_ns = fuigo_tools::types::tool::ToolNamespace::FuigoBuild.to_string();
            let mem_search_id = format!(
                "{fuigo_build_ns}:{}",
                fuigo_tools::implementations::memory::MEMORY_SEARCH_TOOL_NAME
            );
            let mem_get_id = format!(
                "{fuigo_build_ns}:{}",
                fuigo_tools::implementations::memory::MEMORY_GET_TOOL_NAME
            );
            tool_config
                .tools
                .retain(|tc| tc.id != mem_search_id && tc.id != mem_get_id);
        }
        if self.prompt_audience == crate::prompt::context::PromptAudience::Subagent {
            tool_config
                .tools
                .retain(|tool| tool.kind != Some(fuigo_tools::types::tool::ToolKind::AskUser));
        } else if !self.ask_user_question_enabled {
            let ask_user_id = format!(
                "{}:ask_user_question",
                fuigo_tools::types::tool::ToolNamespace::FuigoBuild,
            );
            tool_config.tools.retain(|tool| tool.id != ask_user_id);
        }
        if self.is_non_interactive {
            // A todo list is rendered only by an interactive client; in a headless
            // session nobody sees it, so every todo_write call is a wasted model turn.
            tool_config
                .tools
                .retain(|tool| tool.kind != Some(ToolKind::Plan));
            // Plan mode exists for the TUI keybind; headless it is only meaningful when the
            // session explicitly asked for a plan profile. Curated non-plan profiles
            // (e.g. fuigo-build-ask-user) list the tools in their own toolset, so strip here.
            let explicit_plan_profile = definition.name
                == BuiltinAgentName::FuigoBuildPlan.to_string()
                || definition.name == BuiltinAgentName::FuigoBuildPlanNoSubagents.to_string();
            if !explicit_plan_profile {
                tool_config.tools.retain(|tool| {
                    !matches!(tool.kind, Some(ToolKind::EnterPlan | ToolKind::ExitPlan))
                });
            }
        }
        if !self.mcp_configured {
            // search_tool/use_tool only reach MCP servers; with none configured at
            // session start they are dead schema bytes in every request.
            tool_config.tools.retain(|tool| {
                !matches!(tool.kind, Some(ToolKind::SearchTool | ToolKind::UseTool))
            });
        }
        apply_workflow_tool_gates(&mut tool_config, self.background_workflows_enabled);
        let task_tool_id = format!(
            "{}:{}",
            fuigo_tools::types::tool::ToolNamespace::FuigoBuild,
            "task"
        );
        let mut task_stripped = false;
        if !self.subagents_enabled {
            tool_config.tools.retain(|tc| tc.id != task_tool_id);
            task_stripped = true;
        } else {
            let subagents = crate::discovery::all_subagents_with_plugins(
                &self.working_directory,
                &self.subagent_toggle,
                self.plugin_registry.as_deref(),
            );
            if subagents.is_empty() {
                tool_config.tools.retain(|tc| tc.id != task_tool_id);
                task_stripped = true;
            } else if self.prompt_audience == crate::prompt::context::PromptAudience::Subagent {
                if let Some(task_tc) = tool_config
                    .tools
                    .iter_mut()
                    .find(|tc| tc.id == task_tool_id)
                {
                    task_tc.description_override = Some(CHILD_TASK_DESCRIPTION.to_string());
                }
            } else if let Some(task_tc) = tool_config
                .tools
                .iter_mut()
                .find(|tc| tc.id == task_tool_id)
            {
                task_tc.description_override = Some(build_task_description_with(
                    &subagents,
                    self.task_model_selection,
                ));
            }
        }
        if task_stripped {
            use fuigo_tools::types::tool::ToolNamespace;
            let has_satisfier = |ns: ToolNamespace, id: &str, needs_bg: bool| {
                let fq = format!("{ns}:{id}");
                tool_config.tools.iter().any(|tc| {
                    tc.id == fq
                        && (!needs_bg
                            || tc
                                .params
                                .as_ref()
                                .and_then(|p| p.get("enabled_background"))
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true))
                })
            };
            if !has_satisfier(ToolNamespace::FuigoBuild, "run_terminal_cmd", true)
                && !has_satisfier(ToolNamespace::FuigoBuildConcise, "run_terminal_cmd", true)
                && !has_satisfier(ToolNamespace::OpenCode, "bash", false)
                && !has_satisfier(ToolNamespace::FuigoBuild, "monitor", false)
            {
                let lifecycle = ["get_task_output", "wait_tasks", "kill_task"];
                tool_config
                    .tools
                    .retain(|tc| !lifecycle.contains(&short_tool_name(&tc.id)));
            }
        }
        if let fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig::Enabled {
            ref params,
        } = self.web_fetch_config
            && let Ok(params_value) = serde_json::to_value(params)
            && let Some(obj) = params_value.as_object()
        {
            merge_tool_params(&mut tool_config, &["FuigoBuild:web_fetch"], obj);
        }
        if let Some(ref bash_params) = self.bash_params_json {
            merge_tool_params(
                &mut tool_config,
                &[
                    "FuigoBuild:run_terminal_cmd",
                    "FuigoBuildConcise:run_terminal_cmd",
                ],
                bash_params,
            );
        }
        if let Some(ref ask_params) = self.ask_user_question_params_json {
            merge_tool_params(
                &mut tool_config,
                &["FuigoBuild:ask_user_question"],
                ask_params,
            );
        }
        if self.is_non_interactive {
            let mut ni = serde_json::Map::new();
            ni.insert("non_interactive".into(), serde_json::Value::Bool(true));
            merge_tool_params(&mut tool_config, &["FuigoBuild:ask_user_question"], &ni);
        }
        // Bind the standard file tools after injection and before applying the session and profile restrictions.
        if definition.only_reads_files {
            use fuigo_tools::implementations::fuigo_build;
            tool_config.tools = vec![
                (&fuigo_build::ReadFileTool).into(),
                (&fuigo_build::GrepTool).into(),
                (&fuigo_build::ListDirTool).into(),
            ];
        }
        // P01. Allowlist entries that matched no known tool, carried onto the built Agent
        // so a caller can tell the user which names did nothing.
        let mut unresolved_allowlist_entries: Vec<String> = Vec::new();
        if !definition.tools.is_empty() {
            let registered_tool_ids = tool_bridge_builder.known_tool_ids();
            let present_kinds: std::collections::HashSet<ToolKind> =
                tool_config.tools.iter().filter_map(|tc| tc.kind).collect();
            let mut unresolved: Vec<&str> = Vec::new();
            let mut recognized_but_unavailable: Vec<&str> = Vec::new();
            for t in &definition.tools {
                if AGENT_TASK_CLASSIFIER_RE.is_match(t) {
                    continue;
                }
                if t.starts_with("mcp__") {
                    continue;
                }
                if tool_config.tools.iter().any(|tc| tool_id_eq(t, &tc.id)) {
                    continue;
                }
                match claude_tool_kind(t) {
                    Some(kind) if present_kinds.contains(&kind) => {}
                    Some(_) => recognized_but_unavailable.push(t),
                    None if registered_tool_ids.iter().any(|id| tool_id_eq(t, id)) => {
                        recognized_but_unavailable.push(t);
                    }
                    None => unresolved.push(t),
                }
            }
            if !recognized_but_unavailable.is_empty() {
                tracing::debug!(
                    agent = %definition.name,
                    recognized_but_unavailable = ?recognized_but_unavailable,
                    "tools allowlist named recognized tools that aren't enabled; ignoring them"
                );
            }
            // P01. The allowlist is applied whether or not every entry resolved.
            //
            // This branch used to discard the entire allowlist and keep the full toolset
            // when ANY entry was unmappable, so a single typo -- or a tool renamed by an
            // upgrade -- silently inverted a restriction into a grant of the whole
            // toolset, `run_terminal_command` included. The only signal was a `warn!`.
            //
            // Unmappable entries need no special handling here: `tool_id_matches` simply
            // never matches them, so they contribute nothing and the entries that DID
            // resolve still bind. That is the same shape as the
            // `recognized_but_unavailable` branch just above, which already ignores
            // unusable entries while keeping the allowlist in force.
            tool_config
                .tools
                .retain(|tc| definition.selector_allows(&tc.id, tc.kind));
            if unresolved.is_empty() {
                tracing::debug!(agent = %definition.name, allowed = ?definition.tools, "tools allowlist applied");
            } else {
                // `error!`, not `warn!`: the user's configuration names tools that do not
                // exist, and those names are restricting nothing.
                tracing::error!(
                    agent = %definition.name,
                    unresolved = ?unresolved,
                    allowed = ?definition.tools,
                    "tools allowlist names unknown tools; they match nothing and restrict nothing -- check for a typo or a renamed tool. The rest of the allowlist is still applied"
                );
                unresolved_allowlist_entries =
                    unresolved.iter().map(|t| (*t).to_string()).collect();
            }
        }
        let allow = definition.session_tools_allowlist.as_deref();
        tool_config
            .tools
            .retain(|tc| allow.is_none_or(|a| tool_id_matches(a, &tc.id)));
        definition.allowed_subagent_types = profile_child_types(&definition);
        if let Some(types) = definition
            .profile_grant
            .as_ref()
            .and_then(|g| g.child_types.as_ref())
        {
            definition
                .allowed_subagent_types
                .get_or_insert_with(|| types.clone())
                .retain(|t| types.contains(t));
        }
        {
            let mut task_params = serde_json::Map::new();
            if self.task_model_selection == TaskModelSelection::Inherited {
                task_params.insert("model_selection".into(), "inherited".into());
            }
            if !task_params.is_empty() {
                merge_tool_params(&mut tool_config, &["FuigoBuild:task"], &task_params);
            }
        }
        if definition.allowed_subagent_types.as_deref() == Some(&[]) {
            tool_config
                .tools
                .retain(|tc| short_tool_name(&tc.id) != "task");
            for tc in &mut tool_config.tools {
                if short_tool_name(&tc.id) == "run_terminal_cmd" {
                    let params = tc.params.get_or_insert_with(Default::default);
                    params.insert("enabled_background".into(), false.into());
                    params.insert("auto_background_on_timeout".into(), false.into());
                }
            }
        }
        if self.prompt_audience == crate::prompt::context::PromptAudience::Subagent {
            tool_config.tools.retain(|tool| {
                !fuigo_tools::implementations::fuigo_build::is_workflow_tool(tool.kind, &tool.id)
            });
        }
        // The one place a subagent's capability mode binds the finished list: nothing may add a tool below this. A main
        // agent's profile is not limited by its mode (it never was).
        // Strict agents (hook, judge, advisor) go further: they also drop web, plan, memory and MCP. Join them here.
        if self.prompt_audience == PromptAudience::Subagent
            && let Some(mode) = definition.capability_mode
        {
            if mode == SubagentCapabilityMode::ReadOnly {
                // An agent file may list a tool without its kind, or with a wrong one.
                let kinds = tool_bridge_builder.known_tool_kinds();
                for tool in &mut tool_config.tools {
                    tool.kind = kinds.get(&tool.id).copied().or(tool.kind);
                }
                // `memory:` notes need these two editing tools, and no other: the session limits them to the notes folder.
                let mut kept = tool_config.tools.clone();
                kept.retain(|tool| match tool.kind {
                    Some(ToolKind::SearchTool | ToolKind::UseTool) => reads_mcp,
                    _ => {
                        definition.memory.is_some()
                            && ["FuigoBuild:search_replace", "OpenCode:write"]
                                .contains(&tool.id.as_str())
                    }
                });
                mode.filter_tool_config(&mut tool_config);
                tool_config.tools.extend(kept);
            }
            let mut ceiling = serde_json::Map::new();
            ceiling.insert("capability_mode".into(), mode.as_str().into());
            merge_tool_params(&mut tool_config, &["FuigoBuild:task"], &ceiling);
        }
        {
            let mut deny = definition.disallowed_tools.clone();
            deny.extend(definition.session_tools_denylist.iter().flatten().cloned());
            let unmet = |cfg: &fuigo_tools::registry::types::ToolServerConfig| {
                tool_bridge_builder
                    .validate_config(cfg)
                    .into_iter()
                    .filter(|e| e.category.as_deref() == Some("requirements"))
                    .map(|e| e.tool)
                    .collect::<Vec<_>>()
            };
            tool_config
                .tools
                .retain(|tc| !tool_id_matches(&deny, &tc.id));
            if let Some(grant) = &definition.profile_grant {
                tool_config.tools.retain(|tc| grant.allows(&tc.id));
            }
            while let Some(id) = unmet(&tool_config).into_iter().next() {
                let before = tool_config.tools.len();
                tool_config.tools.retain(|tc| tc.id != id);
                if tool_config.tools.len() == before {
                    break; // not a tool of ours: finalize reports it as it always did
                }
                fuigo_config::mcp_bearer_file::record_note(format!(
                    "[toolset] disabled: {} removed because its support tool is off.",
                    short_tool_name(&id)
                ));
            }
        }
        let use_backend_search = self.backend_search && !definition.only_reads_files;
        let web_search_enabled = self.web_search_config.is_enabled();
        let tool_bridge = ToolBridge::finalize_builder(
            tool_bridge_builder,
            tool_config,
            SessionContext {
                backend: self.terminal_backend,
                fs: self.fs_backend,
                cwd: self.working_directory.clone(),
                session_folder: state_path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(std::env::temp_dir),
                session_env: self.session_env.unwrap_or_default(),
                notification_handle: self.notification_handle.clone(),
                owner_session_id: self.owner_session_id.clone(),
                subagent: None,
                parent_scheduler_handle: self.parent_scheduler_handle.take(),
                skills: skill_info.clone(),
                state_path,
                session_writer: self.session_writer.take(),
                memory_backend: self.memory_backend,
                web_search_config: self.web_search_config,
                web_fetch_config: self.web_fetch_config,
                lsp: self.lsp,
                image_gen_config: self.image_gen_config,
                video_gen_config: self.video_gen_config,
                app_builder_deployer_config: self.app_builder_deployer_config,
                api_key_provider: self.api_key_provider,
                auth_provider: None,
                attribution_callback: self.attribution_callback,
                dispatch_gate: self.dispatch_gate,
                system_reminder_tag: self.system_reminder_tag,
            },
        )
        .await
        .map_err(|e| AgentBuildError::ToolError(e.to_string()))?;
        if definition.only_reads_files {
            tool_bridge.toolset().seal();
        }
        if let Some(bytes) = self.mcp_max_output_bytes {
            tool_bridge.toolset().resources.lock().await.insert(
                fuigo_tools::types::resources::TruncationCfg(
                    fuigo_tools::types::context::TruncationConfig {
                        mcp_max_output_bytes: Some(bytes),
                        ..Default::default()
                    },
                ),
            );
        }
        if let Some(names) = self.persisted_announced_skill_names {
            tool_bridge.restore_announced_skill_names(names).await;
        }
        let mut startup_rules = if definition.agents_md {
            crate::prompt::agents_md::read_startup_rules_with_paths(
                &working_dir_str,
                self.compat,
                self.project_trusted,
                reminders_enabled(&tool_bridge).await,
            )
            .await
        } else {
            crate::prompt::agents_md::StartupRules::default()
        };
        // R-68, R-81(1)(2): a rebuild or resume judges start-up text and descriptions against the session start too;
        // a file written since is left out here and the next touch announces it by path.
        let cutoffs = self.session_created_at.map(|rules| {
            crate::prompt::agents_md::rule_cutoffs(
                rules,
                self.project_rules_cutoff
                    .as_ref()
                    .map(|(at, root)| (*at, root.as_path())),
                &self.working_directory,
            )
        });
        let dropped = cutoffs
            .clone()
            .map(|cutoffs| {
                crate::prompt::agents_md::drop_written_since(&mut startup_rules, cutoffs)
            })
            .unwrap_or_default();
        let mut agents_md_files = startup_rules.files;
        let mut instruction_seed = instruction_seed(
            startup_rules.held,
            startup_rules.agent_fetched,
            cutoffs.unwrap_or_else(|| std::time::SystemTime::now().into()),
            self.working_directory.clone(),
        );
        instruction_seed.announce = dropped;
        {
            let git_root = seed_instruction_tracker(
                &tool_bridge,
                &self.working_directory,
                agents_md_files
                    .iter()
                    .map(|c| PathBuf::from(&c.file_path))
                    .collect(),
                self.project_trusted,
                self.compat,
                instruction_seed,
            )
            .await;
            let listing_skills = if preloaded_skill_paths.is_empty() {
                skill_info.clone()
            } else {
                skill_info
                    .iter()
                    .filter(|s| !preloaded_skill_paths.contains(&s.path))
                    .cloned()
                    .collect()
            };
            let skill_budget_percent: Option<f64> = None;
            // An untrusted project gets no runtime skill discovery under its tree either
            let skill_discovery_cwd = (definition.discover_skills && self.project_trusted)
                .then(|| self.working_directory.clone());
            tool_bridge
                .seed_skill_discovery(
                    skill_discovery_cwd,
                    git_root,
                    listing_skills,
                    self.prompt_working_directory.clone(),
                    self.context_window_tokens,
                    skill_budget_percent,
                    self.compat,
                )
                .await;
        }
        let now = chrono::Utc::now();
        if let Some(ref display_cwd) = self.prompt_working_directory {
            crate::prompt::agents_md::rewrite_display_paths(
                &mut agents_md_files,
                &working_dir_str,
                display_cwd,
            );
        }
        let display_working_dir = self
            .prompt_working_directory
            .unwrap_or_else(|| self.working_directory.to_string_lossy().into_owned());
        let prompt_context = PromptContext {
            version: 1,
            prompt_mode: definition.prompt_mode.clone(),
            audience: self.prompt_audience,
            prompt_body: definition.prompt_body.clone(),
            include_browser_verification: definition.include_browser_verification(),
            system_prompt: definition.system_prompt.clone(),
            agents_md_files,
            persona_summaries: self.persona_summaries,
            build_timestamp_utc: now.to_rfc3339(),
            memory_enabled: self.memory_enabled,
            memory_global_path: self.memory_global_path,
            memory_workspace_path: self.memory_workspace_path,
            role_instructions: self.role_instructions,
            persona_instructions: self.persona_instructions,
            os_name: Some(std::env::consts::OS.to_string()),
            shell_path: Some(resolve_shell_for_prompt()),
            working_directory: Some(display_working_dir),
            current_date: Some(
                now.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d")
                    .to_string(),
            ),
            is_non_interactive: self.is_non_interactive,
            system_prompt_label: self.system_prompt_label,
        };
        let system_prompt = prompt_context
            .render(&tool_bridge)
            .await
            .unwrap_or_default();
        if let Some(rendered) = tool_bridge
            .render_prompt(&definition.description, &prompt_context.placeholders())
            .await
        {
            definition.description = rendered;
        }
        let mut hosted_tools = Vec::new();
        if use_backend_search {
            if web_search_enabled && definition.permits_hosted("web_search") {
                hosted_tools.push(fuigo_sampling_types::HostedTool::WebSearch { options: None });
            }
            if definition.permits_hosted("x_search") {
                hosted_tools.push(fuigo_sampling_types::HostedTool::XSearch { options: None });
            }
            fuigo_sampling_types::apply_tool_overrides(
                &mut hosted_tools,
                definition.tool_overrides.as_ref(),
            );
        }
        #[allow(clippy::arc_with_non_send_sync)]
        let tool_bridge = Arc::new(tool_bridge);
        Ok(Agent::new(
            definition,
            prompt_context,
            system_prompt,
            tool_bridge,
            self.reminder_policy,
            self.compaction_policy,
            hosted_tools,
            use_backend_search,
        )
        .with_unresolved_tool_allowlist_entries(unresolved_allowlist_entries)
        .with_built_project_trusted(self.project_trusted))
    }
}
/// CLI naming for the shared [`fuigo_tool_types::build_task_description`] builder.
const TASK_TOOL_NAMING: fuigo_tool_types::TaskToolNaming<'static> =
    fuigo_tool_types::TaskToolNaming {
        task_tool: "${{ tools.by_kind.task }}",
        subagent_type_param: "${{ params.task.subagent_type }}",
        run_in_background_param: "${{ params.task.run_in_background }}",
        resume_from_param: "${{ params.task.resume_from }}",
        background_retrieval_tool: "${{ tools.by_kind.background_task_action }}",
        isolation_param: "${{ params.task.isolation }}",
    };
/// Concise task-tool description for child sessions.
/// Delegation from a child is possible but discouraged; prefer doing the work directly.
///
/// NOTE: This hardcodes the built-in agent type names ("general-purpose", "explore", "plan").
/// If custom child-visible subagent types become common, consider generating this list dynamically like the parent description does.
const CHILD_TASK_DESCRIPTION: &str = "\
Launch a sub-agent to handle a specific sub-task. Use this only when \n\
the sub-task is clearly independent and would benefit from a separate \n\
context (e.g., a parallel search while you continue working).\n\
\n\
Prefer doing the work yourself unless delegation is clearly necessary.\n\
\n\
Usage: specify ${{ params.task.subagent_type }} (\"general-purpose\", \"explore\", or \"plan\"), \n\
a short ${{ params.task.description }}, and a detailed ${{ params.task.prompt }}.\n\
${{ params.task.run_in_background }}: default false (runs to completion; the report is this call's result). \n\
true only for work not needed before your next step; then fetch the report once with the task output \n\
tool, timeout_ms omitted; never poll.";
/// CLI [`fuigo_tool_types::SubagentToolNaming`]: each kind maps to its `${{ tools.by_kind.* }}` template placeholder.
/// Rendering a built-in's `tools_template` thus reproduces the placeholders for the CLI's `TemplateRenderer` to resolve at finalize time.
const SUBAGENT_TOOL_NAMING: fuigo_tool_types::SubagentToolNaming<'static> =
    fuigo_tool_types::SubagentToolNaming {
        execute: "${{ tools.by_kind.execute }}",
        read: "${{ tools.by_kind.read }}",
        edit: "${{ tools.by_kind.edit }}",
        list: "${{ tools.by_kind.list }}",
        search: "${{ tools.by_kind.search }}",
        web_search: "${{ tools.by_kind.web_search }}",
        plan: "${{ tools.by_kind.plan }}",
    };
/// Return the tool-access fragment for a built-in subagent type from the shared [`fuigo_tool_types`] catalog.
/// Rendering with [`SUBAGENT_TOOL_NAMING`] re-emits the `${{ tools.by_kind.* }}` placeholders for the CLI's `TemplateRenderer`.
///
/// The web-search and plan (todo) kinds are optional in a session (web search can be disabled,
/// todo_write is absent headless); their list items are guarded so an absent kind renders no
/// dangling ", , and ." instead of an empty name.
fn builtin_tools_fragment(name: BuiltinAgentName) -> String {
    let subagent = match name {
        BuiltinAgentName::GeneralPurpose => fuigo_tool_types::GENERAL_PURPOSE_SUBAGENT,
        BuiltinAgentName::Explore => fuigo_tool_types::EXPLORE_SUBAGENT,
        BuiltinAgentName::Plan => fuigo_tool_types::PLAN_SUBAGENT,
        _ => return String::new(),
    };
    subagent
        .render_tools(&SUBAGENT_TOOL_NAMING)
        .replace(
            ", ${{ tools.by_kind.web_search }}",
            "${%- if tools.by_kind.web_search %}, ${{ tools.by_kind.web_search }}${%- endif %}",
        )
        .replace(
            ", and ${{ tools.by_kind.plan }}",
            "${%- if tools.by_kind.plan %}, and ${{ tools.by_kind.plan }}${%- endif %}",
        )
}
const TASK_MODEL_PARAM: &str = "${{ params.task.model }}";
/// Under [`TaskModelSelection::Inherited`] the description names no `model` argument.
fn inherited_model_guidance() -> String {
    "\n\nEvery subagent runs on the same model as the parent agent in this session.".to_string()
}
/// Names no model: the list changes when `/v1/models` answers late, and this text is part of the prefix a provider caches.
/// The refusal of an unknown name (`TaskModelValidator`) lists the names this user may choose.
fn task_model_guidance() -> String {
    format!(
        "\n\nIf the user explicitly asks for the model of a subagent/task, pass that name as `{TASK_MODEL_PARAM}`; \
         an unknown name returns an error that lists the valid ones. \
         If the user does not explicitly request a model, omit `{TASK_MODEL_PARAM}` to inherit the parent model."
    )
}
/// [`build_task_description_with`] for a session whose subagents may be given an explicit model.
#[cfg(test)]
pub(crate) fn build_task_description(subagents: &[SubagentEntry]) -> String {
    build_task_description_with(subagents, TaskModelSelection::Selectable)
}
/// Build the Task tool description with the effective subagent list, for a session whose subagent model choice is
/// `selection`.
///
/// Maps each [`SubagentEntry`] to the shared [`fuigo_tool_types::SubagentDescriptor`].
/// Defers to [`fuigo_tool_types::build_task_description`] so the CLI and the prod chat stack share one builder.
/// Built-in (unshadowed) entries carry the hardcoded tool-name fragment.
/// User-defined entries carry `None` so their raw `description` is used verbatim (markdown is fine; it's model-facing text).
pub(crate) fn build_task_description_with(
    subagents: &[SubagentEntry],
    selection: TaskModelSelection,
) -> String {
    let descriptors: Vec<fuigo_tool_types::SubagentDescriptor> = subagents
        .iter()
        .map(|entry| {
            let tools = match &entry.source {
                SubagentSource::Builtin(b) => Some(builtin_tools_fragment(*b)),
                SubagentSource::UserDefined { .. } => None,
            };
            fuigo_tool_types::SubagentDescriptor {
                name: entry.name.clone(),
                description: entry.description.clone(),
                tools,
            }
        })
        .collect();
    let mut description = fuigo_tool_types::build_task_description(&descriptors, &TASK_TOOL_NAMING);
    description.push_str(&match selection {
        TaskModelSelection::Selectable => task_model_guidance(),
        TaskModelSelection::Inherited => inherited_model_guidance(),
    });
    description
}
/// Resolve the shell name for the system prompt.
///
/// Unix: `$SHELL` env var (e.g. `/bin/zsh`).
/// Windows: detected shell from the `detect_windows_shell` cascade.
fn resolve_shell_for_prompt() -> String {
    #[cfg(unix)]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into())
    }
    #[cfg(not(unix))]
    {
        fuigo_config::shell::detect_windows_shell()
            .name()
            .to_string()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentScope;
    #[tokio::test]
    async fn r331_hashline_grant_at_start_and_wake() {
        use fuigo_tools::implementations::fuigo_build_hashline::HashlineReadTool;
        let mut def = AgentDefinition::builtin_defaults("reader", "Read only");
        def.inject_default_tools = false;
        def.tool_config
            .tools
            .retain(|t| t.id == "FuigoBuild:read_file");
        let grant = def.profile_grant().unwrap();
        def.profile_grant = Some(Arc::new(grant.clone()));
        def.override_file_tools(vec![(&HashlineReadTool).into()]);
        let (agent, _) = round2_build(def.clone(), false).await;
        assert_eq!(round2_names(&agent).await, ["hashline_read"]);
        grant.constrain(&mut def);
        let (agent, _) = round2_build(def, false).await;
        assert_eq!(round2_names(&agent).await, ["hashline_read"]);
    }

    #[test]
    fn r331_injection_can_gain_new_tools() {
        let mut def = AgentDefinition::builtin_defaults("custom", "With defaults");
        def.disallowed_tools.push("read_file".into());
        let grant = def.profile_grant().unwrap();
        assert!(!grant.allows("FuigoBuild:read_file"));
        assert!(grant.allows("FuigoBuild:future_tool"));
        def.inject_default_tools = false;
        assert!(
            !def.profile_grant()
                .unwrap()
                .allows("FuigoBuild:future_tool")
        );
    }

    async fn active_agent_message_tool_count(enabled: Option<bool>, predeclared: bool) -> usize {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        let mut definition = crate::config::AgentDefinition::default_fuigo_build();
        if predeclared {
            definition.tool_config.tools.push(
                fuigo_tools::registry::types::ToolConfig::for_tool::<
                    fuigo_tools::implementations::fuigo_build::SendSubagentMessageTool,
                >(),
            );
        }
        let mut builder = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(definition);
        if let Some(enabled) = enabled {
            builder = builder.with_active_agent_messages_enabled(enabled);
        }
        builder
            .build()
            .await
            .expect("agent should build")
            .tool_definitions()
            .await
            .iter()
            .filter(|definition| definition.function.name == "send_subagent_message")
            .count()
    }
    #[tokio::test]
    async fn active_agent_messages_default_and_false_are_absent() {
        assert_eq!(active_agent_message_tool_count(None, false).await, 0);
        assert_eq!(active_agent_message_tool_count(Some(false), false).await, 0);
        assert_eq!(active_agent_message_tool_count(None, true).await, 0);
        assert_eq!(active_agent_message_tool_count(Some(false), true).await, 0);
    }
    #[tokio::test]
    async fn active_agent_messages_true_is_present_exactly_once() {
        assert_eq!(active_agent_message_tool_count(Some(true), false).await, 1);
    }
    #[tokio::test]
    async fn active_agent_messages_predeclared_is_not_duplicated() {
        assert_eq!(active_agent_message_tool_count(Some(true), true).await, 1);
    }
    #[tokio::test]
    async fn active_agent_messages_are_absent_from_child_toolsets() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        let mut definition = crate::config::AgentDefinition::default_fuigo_build();
        definition
            .tool_config
            .tools
            .push(fuigo_tools::registry::types::ToolConfig::for_tool::<
                fuigo_tools::implementations::fuigo_build::SendSubagentMessageTool,
            >());
        let definitions = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(definition)
        .with_active_agent_messages_enabled(true)
        .with_prompt_audience(PromptAudience::Subagent)
        .build()
        .await
        .expect("child agent should build")
        .tool_definitions()
        .await;
        assert!(
            definitions
                .iter()
                .all(|definition| definition.function.name != "send_subagent_message")
        );
    }
    #[tokio::test]
    async fn active_agent_messages_do_not_modify_curated_toolsets() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        let mut definition = crate::config::AgentDefinition::default_fuigo_build();
        definition.inject_default_tools = false;
        let build = |enabled| {
            AgentBuilder::new(
                std::env::temp_dir(),
                Arc::new(LocalTerminalBackend::new()),
                ToolNotificationHandle::noop(),
            )
            .from_definition(definition.clone())
            .with_active_agent_messages_enabled(enabled)
            .with_subagents_enabled(true)
            .with_background_workflows_enabled(true)
        };
        let baseline = build(false)
            .build()
            .await
            .expect("baseline curated agent should build")
            .tool_definitions()
            .await;
        let enabled = build(true)
            .build()
            .await
            .expect("active-message curated agent should build")
            .tool_definitions()
            .await;
        let baseline_names: Vec<&str> = baseline
            .iter()
            .map(|definition| definition.function.name.as_str())
            .collect();
        let enabled_names: Vec<&str> = enabled
            .iter()
            .map(|definition| definition.function.name.as_str())
            .collect();
        assert_eq!(enabled_names, baseline_names);
        assert!(!enabled_names.contains(&"send_subagent_message"));
    }
    fn entry(name: &str, desc: &str, source: SubagentSource) -> SubagentEntry {
        SubagentEntry {
            name: name.to_string(),
            description: desc.to_string(),
            source,
            shadows_builtin: None,
            config_source: fuigo_tools::types::config_source::ConfigSource::Builtin,
        }
    }
    #[test]
    fn build_task_description_builtin_includes_tools() {
        let subagents = vec![
            entry(
                "general-purpose",
                "General-purpose agent.",
                SubagentSource::Builtin(BuiltinAgentName::GeneralPurpose),
            ),
            entry(
                "explore",
                "Explore agent.",
                SubagentSource::Builtin(BuiltinAgentName::Explore),
            ),
        ];
        let desc = build_task_description(&subagents);
        assert!(
            desc.contains(
                "Has access to: ${{ tools.by_kind.execute }}, ${{ tools.by_kind.read }}, ${{ tools.by_kind.edit }}, ${{ tools.by_kind.list }}, ${{ tools.by_kind.search }}${%- if tools.by_kind.web_search %}, ${{ tools.by_kind.web_search }}${%- endif %}${%- if tools.by_kind.plan %}, and ${{ tools.by_kind.plan }}${%- endif %}."
            ),
            "should include general-purpose tool names with optional kinds guarded: {desc}"
        );
        assert!(
            desc.contains(fuigo_tool_types::EXPLORE_SUBAGENT.tools_template),
            "should include explore tool names"
        );
        assert!(
            desc.contains("- **general-purpose**: General-purpose agent."),
            "should include agent entry"
        );
    }
    #[test]
    fn build_task_description_user_entry_is_raw() {
        let subagents = vec![entry(
            "code-reviewer",
            "Reviews code for bugs and style issues.",
            SubagentSource::UserDefined {
                scope: AgentScope::Project,
            },
        )];
        let desc = build_task_description(&subagents);
        assert!(desc.contains("- **code-reviewer**: Reviews code for bugs and style issues."));
        assert!(
            !desc.contains(fuigo_tool_types::GENERAL_PURPOSE_SUBAGENT.tools_template),
            "user-defined entries should not get built-in tool fragments"
        );
    }
    #[test]
    fn build_task_description_user_template_syntax_verbatim() {
        let subagents = vec![entry(
            "my-agent",
            "Uses ${{ some.template }} syntax.",
            SubagentSource::UserDefined {
                scope: AgentScope::User,
            },
        )];
        let desc = build_task_description(&subagents);
        assert!(
            desc.contains("${{ some.template }}"),
            "template-like syntax in user descriptions should be rendered verbatim"
        );
    }
    #[test]
    fn build_task_description_project_agent_uses_its_own_desc() {
        // A project file can no longer shadow a built-in (`merge_subagents` never yields `shadows_builtin`), so the
        // fixture is a plain-named project agent: its own description, no built-in tool fragment.
        let subagents = vec![SubagentEntry {
            name: "notes".to_string(),
            description: "My custom notes agent.".to_string(),
            source: SubagentSource::UserDefined {
                scope: AgentScope::Project,
            },
            shadows_builtin: None,
            config_source: fuigo_tools::types::config_source::ConfigSource::Project {
                path: std::path::PathBuf::new(),
            },
        }];
        let desc = build_task_description(&subagents);
        assert!(
            desc.contains("- **notes**: My custom notes agent."),
            "a project agent should use its own description"
        );
        assert!(
            !desc.contains(fuigo_tool_types::EXPLORE_SUBAGENT.tools_template),
            "a project agent should NOT include a built-in tool fragment"
        );
    }
    #[test]
    fn build_task_description_uses_template_variables() {
        let subagents = vec![entry(
            "explore",
            "Explore.",
            SubagentSource::Builtin(BuiltinAgentName::Explore),
        )];
        let desc = build_task_description(&subagents);
        assert!(
            desc.contains("${{ tools.by_kind.task }}"),
            "should use tools.by_kind.task template variable"
        );
        assert!(
            desc.contains("${{ tools.by_kind.read }}"),
            "should use tools.by_kind.read template variable"
        );
        assert!(
            desc.contains("${{ params.task.subagent_type }}"),
            "should use params.task.subagent_type template variable"
        );
        assert!(
            desc.contains("${{ params.task.model }}"),
            "should use params.task.model template variable"
        );
    }
    #[test]
    fn task_model_guidance_resolves_model_param_override() {
        use fuigo_tools::types::template_renderer::TemplateRenderer;
        use fuigo_tools::types::tool::ToolKind;
        let renderer = TemplateRenderer::new(
            Default::default(),
            std::collections::HashMap::from([(
                ToolKind::Task,
                std::collections::HashMap::from([("model".to_string(), "child_model".to_string())]),
            )]),
        );
        let rendered = renderer
            .render(&task_model_guidance())
            .expect("model guidance should render");
        assert!(rendered.contains("`child_model`"));
        assert!(!rendered.contains("params.task.model"));
    }
    #[test]
    fn child_task_description_is_concise() {
        assert!(CHILD_TASK_DESCRIPTION.contains("${{ params.task.subagent_type }}"));
        assert!(CHILD_TASK_DESCRIPTION.contains("${{ params.task.description }}"));
        assert!(CHILD_TASK_DESCRIPTION.contains("${{ params.task.prompt }}"));
        assert!(
            CHILD_TASK_DESCRIPTION.len() < 700,
            "child description should be compact, got {} chars",
            CHILD_TASK_DESCRIPTION.len()
        );
    }
    #[test]
    fn build_task_description_contains_resume_from_guidance() {
        let subagents = vec![entry(
            "general-purpose",
            "GP agent.",
            SubagentSource::Builtin(BuiltinAgentName::GeneralPurpose),
        )];
        let desc = build_task_description(&subagents);
        assert!(
            desc.contains("resume_from"),
            "should reference the resume_from parameter"
        );
        assert!(
            desc.contains("subagent_type"),
            "should reference the subagent_type parameter"
        );
    }
    /// The bridge's full-discovery snapshot must record every discovered skill name.
    /// That includes `paths:`-gated and preloaded skills that the listing baseline (`slash_skills`) holds back.
    /// Session-start telemetry reuses the snapshot instead of re-walking the disk.
    #[tokio::test]
    async fn discovery_snapshot_records_gated_and_preloaded_skills() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        let tmp = tempfile::tempdir().unwrap();
        let write_skill = |dir: &str, content: &str| {
            let d = tmp.path().join(".fuigo/skills").join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("SKILL.md"), content).unwrap();
        };
        write_skill(
            "snapshot-plain-skill",
            "---\nname: snapshot-plain-skill\ndescription: plain\n---\nbody\n",
        );
        write_skill(
            "snapshot-gated-skill",
            "---\nname: snapshot-gated-skill\ndescription: gated\npaths: \"src/**\"\n---\nbody\n",
        );
        let mut definition = crate::config::AgentDefinition::default_fuigo_build();
        definition.skills = vec!["snapshot-plain-skill".to_string()];
        let agent = AgentBuilder::new(
            tmp.path().to_path_buf(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(definition)
        .with_project_trusted(true)
        .build()
        .await
        .expect("agent should build with local skill fixtures");
        let snapshot = agent.tool_bridge().skill_discovery_snapshot_names().await;
        assert!(
            snapshot.contains(&"snapshot-plain-skill".to_string()),
            "preloaded skill missing from snapshot: {snapshot:?}"
        );
        assert!(
            snapshot.contains(&"snapshot-gated-skill".to_string()),
            "paths:-gated skill missing from snapshot: {snapshot:?}"
        );
        let listed: Vec<String> = agent
            .tool_bridge()
            .slash_skills()
            .await
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(
            !listed.contains(&"snapshot-gated-skill".to_string()),
            "paths:-gated skill must stay out of the listing baseline: {listed:?}"
        );
        assert!(
            !listed.contains(&"snapshot-plain-skill".to_string()),
            "preloaded skill must stay out of the listing baseline: {listed:?}"
        );
    }
    async fn build_pager_agent(
        profile: crate::config::AgentDefinition,
        subagents_enabled: bool,
        ask_user_question_enabled: bool,
    ) -> crate::agent::Agent {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(profile)
        .with_subagents_enabled(subagents_enabled)
        .with_ask_user_question_enabled(ask_user_question_enabled)
        .build()
        .await
        .expect("agent should build for every pager-reachable flag combination")
    }
    #[tokio::test]
    async fn pager_flag_combinations_satisfy_tool_invariants() {
        use crate::config::AgentDefinition;
        struct PagerFlagCase {
            label: &'static str,
            profile: fn() -> AgentDefinition,
            subagents: bool,
            ask_user: bool,
        }
        let cases: &[PagerFlagCase] = &[
            PagerFlagCase {
                label: "fuigo-build / subagents+ask_user",
                profile: AgentDefinition::default_fuigo_build,
                subagents: true,
                ask_user: true,
            },
            PagerFlagCase {
                label: "fuigo-build / subagents / no-ask-user",
                profile: AgentDefinition::default_fuigo_build,
                subagents: true,
                ask_user: false,
            },
            PagerFlagCase {
                label: "fuigo-build / no-subagents / ask_user",
                profile: AgentDefinition::default_fuigo_build,
                subagents: false,
                ask_user: true,
            },
            PagerFlagCase {
                label: "fuigo-build / no-subagents / no-ask-user",
                profile: AgentDefinition::default_fuigo_build,
                subagents: false,
                ask_user: false,
            },
            PagerFlagCase {
                label: "fuigo-build-ask-user / subagents",
                profile: AgentDefinition::fuigo_build_ask_user,
                subagents: true,
                ask_user: true,
            },
            PagerFlagCase {
                label: "fuigo-build-ask-user / no-subagents",
                profile: AgentDefinition::fuigo_build_ask_user,
                subagents: false,
                ask_user: true,
            },
            PagerFlagCase {
                label: "fuigo-build-plan",
                profile: AgentDefinition::fuigo_build_plan,
                subagents: true,
                ask_user: true,
            },
            PagerFlagCase {
                label: "fuigo-build-plan / no-ask-user",
                profile: AgentDefinition::fuigo_build_plan,
                subagents: true,
                ask_user: false,
            },
            PagerFlagCase {
                label: "fuigo-build-plan-no-subagents",
                profile: AgentDefinition::fuigo_build_plan_no_subagents,
                subagents: false,
                ask_user: true,
            },
            PagerFlagCase {
                label: "fuigo-build-plan-no-subagents / no-ask-user",
                profile: AgentDefinition::fuigo_build_plan_no_subagents,
                subagents: false,
                ask_user: false,
            },
        ];
        for case in cases {
            let PagerFlagCase {
                label,
                profile,
                subagents,
                ask_user,
            } = case;
            let agent = build_pager_agent(profile(), *subagents, *ask_user).await;
            let defs = agent.tool_definitions().await;
            let names: Vec<&str> = defs.iter().map(|d| d.function.name.as_str()).collect();
            let mut counts: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            for n in &names {
                *counts.entry(*n).or_default() += 1;
            }
            let dupes: Vec<(&&str, &usize)> = counts.iter().filter(|(_, c)| **c > 1).collect();
            assert!(
                dupes.is_empty(),
                "[{label}] tool names must be unique, found duplicates: {dupes:?}; full list: {names:?}"
            );
            let has_ask_user = names.contains(&"ask_user_question");
            assert_eq!(
                has_ask_user, *ask_user,
                "[{label}] ask_user_question presence should match ask_user_question_enabled={ask_user}; got tools: {names:?}"
            );
            let has_task = names.contains(&"spawn_subagent");
            assert_eq!(
                has_task, *subagents,
                "[{label}] spawn_subagent presence should match subagents_enabled={subagents}; got tools: {names:?}"
            );
            assert!(
                names.contains(&"enter_plan_mode"),
                "[{label}] enter_plan_mode must always be present (TUI plan-mode keybind needs it); got tools: {names:?}"
            );
            assert!(
                names.contains(&"exit_plan_mode"),
                "[{label}] exit_plan_mode must always be present (TUI plan-mode keybind needs it); got tools: {names:?}"
            );
        }
    }
    #[tokio::test]
    async fn subagent_audience_never_receives_ask_user_question() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(crate::config::AgentDefinition::fuigo_build_ask_user())
        .with_ask_user_question_enabled(true)
        .with_prompt_audience(crate::prompt::context::PromptAudience::Subagent)
        .build()
        .await
        .expect("subagent should build");
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .into_iter()
            .map(|definition| definition.function.name)
            .collect();
        assert!(
            !names.iter().any(|name| name == "ask_user_question"),
            "subagents must not receive ask_user_question even when their profile and parent gate enable it: {names:?}"
        );
    }
    async fn workflow_tool_names(
        audience: crate::prompt::context::PromptAudience,
        definition: crate::config::AgentDefinition,
    ) -> Vec<String> {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(definition)
        .with_background_workflows_enabled(true)
        .with_prompt_audience(audience)
        .build()
        .await
        .expect("agent should build")
        .tool_definitions()
        .await
        .into_iter()
        .map(|definition| definition.function.name)
        .collect()
    }
    #[tokio::test]
    async fn top_level_session_still_receives_workflow() {
        let names = workflow_tool_names(
            crate::prompt::context::PromptAudience::Primary,
            crate::config::AgentDefinition::default_fuigo_build(),
        )
        .await;
        assert!(
            names.iter().any(|name| name == "workflow"),
            "top-level sessions must keep workflow when the feature is enabled: {names:?}"
        );
    }
    #[tokio::test]
    async fn ordinary_subagent_does_not_receive_workflow() {
        let names = workflow_tool_names(
            crate::prompt::context::PromptAudience::Subagent,
            crate::config::AgentDefinition::general_purpose(),
        )
        .await;
        assert!(
            !names.iter().any(|name| name == "workflow"),
            "ordinary subagents must not receive workflow: {names:?}"
        );
    }
    #[tokio::test]
    async fn workflow_spawned_agent_does_not_receive_workflow() {
        let names = workflow_tool_names(
            crate::prompt::context::PromptAudience::Subagent,
            crate::config::AgentDefinition::default_fuigo_build(),
        )
        .await;
        assert!(
            !names.iter().any(|name| name == "workflow"),
            "workflow-spawned agents must not receive workflow: {names:?}"
        );
    }
    #[tokio::test]
    async fn custom_child_toolset_cannot_reintroduce_workflow() {
        use fuigo_tools::implementations::fuigo_build::{ReadFileTool, WorkflowTool};
        let mut definition = crate::config::AgentDefinition::general_purpose();
        definition.inject_default_tools = false;
        definition.tool_config.tools = vec![
            (&ReadFileTool).into(),
            (&WorkflowTool).into(),
            fuigo_tools::registry::types::ToolConfig::from_id("FuigoBuild:workflow"),
        ];
        let names =
            workflow_tool_names(crate::prompt::context::PromptAudience::Subagent, definition).await;
        assert!(
            names.iter().any(|name| name == "read_file"),
            "unrelated custom tools must survive: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name == "workflow"),
            "a custom child toolset must not be able to reintroduce workflow: {names:?}"
        );
    }
    #[tokio::test]
    async fn child_workflow_strip_leaves_unrelated_tools() {
        let primary = workflow_tool_names(
            crate::prompt::context::PromptAudience::Primary,
            crate::config::AgentDefinition::default_fuigo_build(),
        )
        .await;
        let child = workflow_tool_names(
            crate::prompt::context::PromptAudience::Subagent,
            crate::config::AgentDefinition::default_fuigo_build(),
        )
        .await;
        assert!(
            primary.iter().any(|name| name == "workflow"),
            "premise: primary toolset includes workflow: {primary:?}"
        );
        let lost: Vec<&String> = primary
            .iter()
            .filter(|name| !child.contains(name))
            .collect();
        assert!(
            lost.iter().any(|name| *name == "workflow"),
            "child must lose workflow: lost={lost:?}"
        );
        assert!(
            lost.iter()
                .all(|name| *name == "workflow" || *name == "ask_user_question"),
            "child strip must not drop unrelated tools: lost={lost:?}"
        );
        for name in &child {
            assert!(
                primary.contains(name),
                "child gained unexpected tool {name}; primary={primary:?} child={child:?}"
            );
        }
    }
    #[tokio::test]
    async fn curated_empty_toolset_stays_empty() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        let mut profile = crate::config::AgentDefinition::default_fuigo_build();
        profile.tool_config = Default::default();
        profile.inject_default_tools = false;
        let result = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(profile)
        .with_peer_messaging_tools(true)
        .with_backend_search(true)
        .build()
        .await
        .unwrap();
        assert!(result.tool_definitions().await.is_empty());
        assert!(result.hosted_tools().is_empty());
    }
    /// The ask_user_question params merge must run after `ensure_plan_mode_tools`.
    /// A profile that does NOT pre-declare the tool still gets the shell-resolved timeout params on the injected instance.
    /// Fails if the merge is ever hoisted above the injection.
    #[tokio::test]
    async fn plan_mode_injected_ask_user_question_receives_params() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::implementations::fuigo_build::ask_user_question::AskUserQuestionParams;
        use fuigo_tools::notification::ToolNotificationHandle;
        use fuigo_tools::types::resources::Params;
        let profile = crate::config::AgentDefinition::default_fuigo_build();
        assert!(
            !profile
                .tool_config
                .tools
                .iter()
                .any(|tc| tc.id == "FuigoBuild:ask_user_question"),
            "test premise: the profile must not pre-declare ask_user_question"
        );
        let mut params = serde_json::Map::new();
        params.insert("timeout_enabled".into(), serde_json::Value::Bool(false));
        params.insert("timeout_secs".into(), serde_json::Value::from(5));
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(profile)
        .with_ask_user_question_params(params)
        .build()
        .await
        .expect("agent should build");
        let applied = agent
            .tool_bridge()
            .read_resource::<Params<AskUserQuestionParams>>()
            .await
            .expect("finalize must insert Params for the injected ask_user_question");
        assert_eq!(applied.0.timeout_enabled, Some(false));
        assert_eq!(applied.0.timeout_secs, Some(5));
        assert_eq!(applied.0.non_interactive, None);
    }
    /// A non-interactive build stamps `non_interactive: true` into the ask_user_question params (session state, not user config).
    /// Cancel/timeout then return the no-operator text.
    #[tokio::test]
    async fn non_interactive_build_stamps_ask_user_question_params() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::implementations::fuigo_build::ask_user_question::AskUserQuestionParams;
        use fuigo_tools::notification::ToolNotificationHandle;
        use fuigo_tools::types::resources::Params;
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(crate::config::AgentDefinition::default_fuigo_build())
        .with_is_non_interactive(true)
        .build()
        .await
        .expect("agent should build");
        let applied = agent
            .tool_bridge()
            .read_resource::<Params<AskUserQuestionParams>>()
            .await
            .expect("finalize must insert Params for the injected ask_user_question");
        assert_eq!(applied.0.non_interactive, Some(true));
    }
    async fn tool_names(
        definition: crate::config::AgentDefinition,
        non_interactive: bool,
        mcp_configured: bool,
    ) -> Vec<String> {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(definition)
        .with_is_non_interactive(non_interactive)
        .with_mcp_configured(mcp_configured)
        .build()
        .await
        .expect("agent should build");
        agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect()
    }
    /// Headless sessions drop todo_write (nobody renders the list) and the injected plan-mode
    /// tools (no keybind); an interactive session keeps all of them.
    #[tokio::test]
    async fn non_interactive_build_drops_todo_write_and_injected_plan_mode_tools() {
        let headless = tool_names(
            crate::config::AgentDefinition::default_fuigo_build(),
            true,
            true,
        )
        .await;
        for dropped in ["todo_write", "enter_plan_mode", "exit_plan_mode"] {
            assert!(
                !headless.contains(&dropped.to_string()),
                "headless must not advertise {dropped}; got {headless:?}"
            );
        }
        assert!(headless.contains(&"read_file".to_string()));
        let interactive = tool_names(
            crate::config::AgentDefinition::default_fuigo_build(),
            false,
            true,
        )
        .await;
        for kept in ["todo_write", "enter_plan_mode", "exit_plan_mode"] {
            assert!(
                interactive.contains(&kept.to_string()),
                "interactive must keep {kept}; got {interactive:?}"
            );
        }
    }
    /// An explicit plan profile carries the plan-mode tools in its own toolset, so a headless
    /// session that asked for it keeps them.
    #[tokio::test]
    async fn non_interactive_plan_profile_keeps_plan_mode_tools() {
        let names = tool_names(
            crate::config::AgentDefinition::fuigo_build_plan(),
            true,
            true,
        )
        .await;
        for kept in ["enter_plan_mode", "exit_plan_mode"] {
            assert!(
                names.contains(&kept.to_string()),
                "plan profile must keep {kept}; got {names:?}"
            );
        }
        assert!(
            !names.contains(&"todo_write".to_string()),
            "headless still drops todo_write; got {names:?}"
        );
        // A curated non-plan profile that lists the plan tools itself (the pager's default
        // `fuigo -p` profile) is not an explicit plan request: headless strips them.
        let ask_user = tool_names(
            crate::config::AgentDefinition::fuigo_build_ask_user(),
            true,
            true,
        )
        .await;
        for dropped in ["enter_plan_mode", "exit_plan_mode", "todo_write"] {
            assert!(
                !ask_user.contains(&dropped.to_string()),
                "headless ask-user profile must not advertise {dropped}; got {ask_user:?}"
            );
        }
        let ask_user_tui = tool_names(
            crate::config::AgentDefinition::fuigo_build_ask_user(),
            false,
            true,
        )
        .await;
        for kept in ["enter_plan_mode", "exit_plan_mode", "todo_write"] {
            assert!(
                ask_user_tui.contains(&kept.to_string()),
                "interactive ask-user profile keeps {kept}; got {ask_user_tui:?}"
            );
        }
    }
    /// With no MCP server configured the meta-tools are not advertised; with one they are.
    #[tokio::test]
    async fn mcp_meta_tools_follow_the_configured_signal() {
        let without = tool_names(
            crate::config::AgentDefinition::default_fuigo_build(),
            false,
            false,
        )
        .await;
        assert!(
            !without
                .iter()
                .any(|n| n == "search_tool" || n == "use_tool"),
            "no MCP configured: search_tool/use_tool must be absent; got {without:?}"
        );
        let with = tool_names(
            crate::config::AgentDefinition::default_fuigo_build(),
            false,
            true,
        )
        .await;
        assert!(
            with.contains(&"search_tool".to_string()) && with.contains(&"use_tool".to_string()),
            "MCP configured: search_tool/use_tool must be present; got {with:?}"
        );
    }
    async fn build_with_tools(tools: Vec<String>, disallowed: Vec<String>) -> crate::agent::Agent {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        let mut def = crate::config::AgentDefinition::default_fuigo_build();
        def.tools = tools;
        def.disallowed_tools = disallowed;
        AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(def)
        .build()
        .await
        .unwrap()
    }
    async fn round2_build(
        def: crate::config::AgentDefinition,
        subagents: bool,
    ) -> (crate::agent::Agent, Vec<String>) {
        let scope = fuigo_config::key_naming::NoticeScope::new();
        let agent = scope
            .scoped(
                AgentBuilder::new(
                    std::env::temp_dir(),
                    Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new()),
                    fuigo_tools::notification::ToolNotificationHandle::noop(),
                )
                .from_definition(def)
                .with_subagents_enabled(subagents)
                .build(),
            )
            .await
            .expect("the session starts");
        (agent, scope.notes())
    }
    async fn round2_names(agent: &crate::agent::Agent) -> Vec<String> {
        agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            // The MCP meta tools outlive any `tools` allowlist (`restrictive_allowlist_keeps_mcp_access`)
            .filter(|n| n != "search_tool" && n != "use_tool")
            .collect()
    }
    #[tokio::test]
    async fn round3_removed_read_file_removes_editor() {
        for session_allowlist in [false, true] {
            let mut def = crate::config::AgentDefinition::default_fuigo_build();
            if session_allowlist {
                def.session_tools_allowlist = Some(vec!["read_file".into()]);
            } else {
                def.tools = vec!["read_file".into()];
            }
            let (entries, notes) = crate::config::resolve_disabled_tools(
                &["read_file".into()],
                &def.tool_config.tools,
            );
            assert!(notes.is_empty(), "{notes:?}");
            def.disallowed_tools = entries;
            let (agent, notes) = round2_build(def, true).await;
            assert!(round2_names(&agent).await.is_empty());
            assert!(notes.is_empty(), "{notes:?}");
        }
        for source in ["profile", "disabled", "session", "allowlist", "tool_config"] {
            let mut def = crate::config::AgentDefinition::default_fuigo_build();
            def.tools = vec!["read_file".into(), "search_replace".into()];
            match source {
                "disabled" => {
                    def.disallowed_tools = crate::config::resolve_disabled_tools(
                        &["read_file".into()],
                        &def.tool_config.tools,
                    )
                    .0;
                }
                "session" => def.session_tools_denylist = Some(vec!["read_file".into()]),
                "allowlist" => def.tools = vec!["search_replace".into()],
                "tool_config" => {
                    def.tools.clear();
                    def.inject_default_tools = false;
                    def.tool_config
                        .tools
                        .retain(|tc| short_tool_name(&tc.id) == "search_replace");
                }
                _ => def.disallowed_tools = vec!["read_file".into()],
            }
            let (agent, notes) = round2_build(def, true).await;
            assert!(round2_names(&agent).await.is_empty(), "{source}");
            assert_eq!(
                notes,
                ["[toolset] disabled: search_replace removed because its support tool is off."],
                "{source}"
            );
        }
    }
    #[tokio::test]
    async fn round3_removals_are_transitive() {
        let mut def = crate::config::AgentDefinition::default_fuigo_build();
        def.tools = ["run_terminal_cmd", "Agent"].map(String::from).into();
        def.disallowed_tools = vec!["get_task_output".into()];
        let (agent, notes) = round2_build(def, true).await;
        assert!(round2_names(&agent).await.is_empty());
        assert_eq!(notes.len(), 4, "{notes:?}");
        for name in ["run_terminal_cmd", "task", "kill_task", "wait_tasks"] {
            let expected =
                format!("[toolset] disabled: {name} removed because its support tool is off.");
            assert_eq!(
                notes.iter().filter(|n| **n == expected).count(),
                1,
                "{notes:?}"
            );
        }
    }
    #[tokio::test]
    async fn round2_disabled_codex_visible_name() {
        let mut def = crate::config::AgentDefinition::codex();
        let (base, _) = round2_build(def.clone(), true).await;
        let base = base.tool_definitions().await;
        assert!(base.iter().any(|d| d.function.name == "grep_files"));
        let (entries, notes) =
            crate::config::resolve_disabled_tools(&["grep_files".into()], &def.tool_config.tools);
        assert!(notes.is_empty(), "{notes:?}");
        def.disallowed_tools = entries;
        let (agent, notes) = round2_build(def, true).await;
        assert!(notes.is_empty(), "{notes:?}");
        let expected: Vec<_> = base
            .into_iter()
            .filter(|d| d.function.name != "grep_files")
            .collect();
        // `spawn_subagent` lists the tools a child has, so its text loses the name too
        let rest = |defs: Vec<_>| {
            let mut v = serde_json::to_value(defs).unwrap();
            v.as_array_mut()
                .unwrap()
                .retain(|d| d["function"]["name"] != "spawn_subagent");
            v
        };
        assert_eq!(rest(agent.tool_definitions().await), rest(expected));
    }
    #[tokio::test]
    async fn round2_monitor_keeps_controls_unless_named() {
        for subagents in [false, true] {
            let mut def = crate::config::AgentDefinition::default_fuigo_build();
            def.disallowed_tools = vec!["task".into(), "run_terminal_cmd".into()];
            let (agent, notes) = round2_build(def.clone(), subagents).await;
            let names = round2_names(&agent).await;
            for name in [
                "monitor",
                "get_command_or_subagent_output",
                "kill_command_or_subagent",
            ] {
                assert!(names.iter().any(|n| n == name), "{names:?}");
            }
            assert!(notes.is_empty(), "{notes:?}");
            assert!(
                !names
                    .iter()
                    .any(|n| n == "spawn_subagent" || n == "run_terminal_command")
            );
            def.disallowed_tools
                .extend(["get_task_output".into(), "kill_task".into()]);
            let (agent, _) = round2_build(def.clone(), subagents).await;
            let names = round2_names(&agent).await;
            assert!(names.iter().any(|n| n == "monitor"));
            assert!(
                !names
                    .iter()
                    .any(|n| n == "get_command_or_subagent_output"
                        || n == "kill_command_or_subagent")
            );
            def.disallowed_tools = vec!["task".into(), "run_terminal_cmd".into(), "monitor".into()];
            let (agent, _) = round2_build(def, subagents).await;
            let names = round2_names(&agent).await;
            assert!(
                !names
                    .iter()
                    .any(|n| n == "get_command_or_subagent_output"
                        || n == "kill_command_or_subagent")
            );
        }
    }
    #[tokio::test]
    async fn round2_allowlist_drops_missing_support_with_one_note() {
        for session_allowlist in [false, true] {
            let mut def = crate::config::AgentDefinition::default_fuigo_build();
            let tools = vec!["read_file".into(), "scheduler_list".into()];
            if session_allowlist {
                def.session_tools_allowlist = Some(tools);
            } else {
                def.tools = tools;
            }
            let (agent, notes) = round2_build(def, true).await;
            assert_eq!(round2_names(&agent).await, ["read_file"]);
            assert_eq!(
                notes,
                ["[toolset] disabled: scheduler_list removed because its support tool is off."]
            );
        }
    }
    /// `[toolset] disabled`: every tool the user may name can be named alone, and the session still starts. The tools
    /// that are there only for it go with it; nothing else does.
    #[tokio::test]
    async fn any_one_tool_can_be_disabled() {
        let names = |agent: &crate::agent::Agent| {
            let bridge = std::sync::Arc::clone(agent.tool_bridge());
            async move {
                bridge
                    .tool_definitions()
                    .await
                    .iter()
                    .map(|d| d.function.name.clone())
                    .collect::<Vec<_>>()
            }
        };
        let build = |disallowed: Vec<String>, subagents: bool| async move {
            let mut def = crate::config::AgentDefinition::default_fuigo_build();
            def.disallowed_tools = disallowed;
            AgentBuilder::new(
                std::env::temp_dir(),
                Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new()),
                fuigo_tools::notification::ToolNotificationHandle::noop(),
            )
            .from_definition(def)
            .with_subagents_enabled(subagents)
            .build()
            .await
            .expect("the session starts")
        };
        let all = names(&build(vec![], true).await).await;
        assert!(all.iter().any(|n| n == "spawn_subagent"), "{all:?}");
        for name in &all {
            let (entries, notes) = crate::config::resolve_disabled_tools(
                std::slice::from_ref(name),
                &crate::config::AgentDefinition::default_fuigo_build()
                    .tool_config
                    .tools,
            );
            assert!(notes.is_empty(), "{name}: {notes:?}");
            let scope = fuigo_config::key_naming::NoticeScope::new();
            let built = scope.scoped(build(entries, true)).await;
            let notes = scope.notes();
            let left = names(&built).await;
            let gone: Vec<&str> = all
                .iter()
                .filter(|n| !left.contains(n))
                .map(String::as_str)
                .collect();
            let expected: &[&str] = match name.as_str() {
                "scheduler_create" => &["scheduler_create", "scheduler_delete", "scheduler_list"],
                "enter_plan_mode" | "exit_plan_mode" => &["enter_plan_mode", "exit_plan_mode"],
                "spawn_subagent" => &["spawn_subagent"],
                "read_file" => &["read_file", "search_replace"],
                "get_command_or_subagent_output" => &[
                    "get_command_or_subagent_output",
                    "run_terminal_command",
                    "spawn_subagent",
                ],
                "kill_command_or_subagent" => &[
                    "kill_command_or_subagent",
                    "run_terminal_command",
                    "spawn_subagent",
                ],
                name => &[name],
            };
            assert_eq!(notes.len(), expected.len() - 1, "{name}: {notes:?}");
            let mut gone = gone;
            gone.sort_unstable();
            assert_eq!(gone, expected, "disabling {name}");
        }
        // A monitor still needs controls, unless they are named too.
        let (entries, notes) = crate::config::resolve_disabled_tools(
            &[
                "run_terminal_command".into(),
                "Agent".into(),
                "kill_task".into(),
                "read_file".into(),
                "search_replace".into(),
            ],
            &crate::config::AgentDefinition::default_fuigo_build()
                .tool_config
                .tools,
        );
        assert!(notes.is_empty(), "{notes:?}");
        let left = names(&build(entries, true).await).await;
        for gone in [
            "run_terminal_command",
            "kill_command_or_subagent",
            "read_file",
        ] {
            assert!(!left.iter().any(|n| n == gone), "{left:?}");
        }
        let child = build(vec!["run_terminal_cmd".into()], false).await;
        assert!(
            names(&child)
                .await
                .iter()
                .any(|n| n == "kill_command_or_subagent")
        );
    }
    /// Names that remove nothing are told to the user once; every registered tool is known.
    #[test]
    fn unknown_disabled_names_are_noted_once() {
        let given: Vec<String> = [
            "web_fetch",
            "image_edit",
            "x_search",
            "Agent(explore)",
            "bash",
            "nope\u{7}",
        ]
        .map(String::from)
        .into();
        let (entries, notes) = crate::config::resolve_disabled_tools(
            &given,
            &crate::config::AgentDefinition::default_fuigo_build()
                .tool_config
                .tools,
        );
        assert_eq!(entries, given[..4]);
        assert_eq!(
            notes,
            ["[toolset] disabled: no built-in tool is named bash, nope; ignored."]
        );
        let guide = include_str!("../../fuigo-pager/docs/user-guide/05-configuration.md");
        let table = guide
            .split_once("| Name | Name the model sees")
            .and_then(|(_, rest)| rest.split_once("\n\n"))
            .expect("the guide lists the tools")
            .0;
        let documented: Vec<String> = table
            .lines()
            .filter(|row| row.starts_with("| `"))
            .flat_map(|row| {
                row.split('|')
                    .take(3)
                    .flat_map(|cell| cell.split('`').skip(1).step_by(2))
            })
            .map(str::to_owned)
            .collect();
        assert!(documented.len() > 30, "{documented:?}");
        let (_, notes) = crate::config::resolve_disabled_tools(
            &documented,
            &crate::config::AgentDefinition::default_fuigo_build()
                .tool_config
                .tools,
        );
        assert!(notes.is_empty(), "{notes:?}");
    }
    /// Build a default agent under a session allowlist and the agent's own allowlist, returning the effective (short) tool names.
    async fn session_clamp_tool_names(
        own_tools: Vec<String>,
        session_allow: Vec<String>,
    ) -> Vec<String> {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        let mut def = crate::config::AgentDefinition::default_fuigo_build();
        def.tools = own_tools;
        def.session_tools_allowlist = Some(session_allow);
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(def)
        .build()
        .await
        .unwrap();
        agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect()
    }
    /// The session clamp and the agent's own allowlist both bind the effective toolset (intersection).
    /// A disjoint pair yields deny-all, never the "empty list == inherit all" collapse.
    #[tokio::test]
    async fn session_clamp_intersects_own_allowlist() {
        let has = |v: &[String], t: &str| v.iter().any(|n| n == t);
        let names = session_clamp_tool_names(vec![], vec!["read_file".into(), "grep".into()]).await;
        assert!(has(&names, "read_file") && has(&names, "grep"), "{names:?}");
        assert!(!has(&names, "run_terminal_cmd"), "{names:?}");
        let names = session_clamp_tool_names(
            vec!["read_file".into(), "search_replace".into()],
            vec!["read_file".into(), "grep".into()],
        )
        .await;
        assert!(has(&names, "read_file"), "{names:?}");
        assert!(
            !has(&names, "search_replace"),
            "session denies it: {names:?}"
        );
        assert!(!has(&names, "grep"), "own allowlist denies it: {names:?}");
        let names = session_clamp_tool_names(
            vec!["search_replace".into()],
            vec!["read_file".into(), "grep".into()],
        )
        .await;
        assert!(
            !has(&names, "search_replace"),
            "session denies it: {names:?}"
        );
        assert!(
            !has(&names, "read_file"),
            "own allowlist denies it: {names:?}"
        );
        assert!(
            !has(&names, "run_terminal_cmd"),
            "must not inherit-all: {names:?}"
        );
    }
    /// P01. Renamed: step 4 no longer falls back to the full toolset, so the old name
    /// described behaviour that no longer exists. The property this test exists to pin is
    /// unchanged and still load-bearing -- the session clamp (step 4b) binds whatever the
    /// allowlist layer above it decides. P01 strengthens that layer and must not weaken
    /// the clamp, which is the last line of defence.
    #[tokio::test]
    async fn session_clamp_binds_whatever_the_own_allowlist_resolves() {
        let names = session_clamp_tool_names(
            vec!["read_file".into(), "bogus_unresolved_xyz".into()],
            vec!["read_file".into()],
        )
        .await;
        assert!(names.iter().any(|n| n == "read_file"), "{names:?}");
        assert!(
            !names.iter().any(|n| n == "run_terminal_cmd"),
            "session clamp must bind: {names:?}"
        );
    }
    #[test]
    fn session_tools_allowed_clamp() {
        let mut def = crate::config::AgentDefinition::general_purpose();
        assert!(def.session_tools_allowed("read_file"));
        def.session_tools_allowlist = Some(vec!["read_file".into()]);
        assert!(def.session_tools_allowed("FuigoBuild:read_file"));
        assert!(!def.session_tools_allowed("grep"));
        def.session_tools_denylist = Some(vec!["read_file".into()]);
        assert!(!def.session_tools_allowed("read_file"));
    }
    #[test]
    fn hosted_tool_gating() {
        let base = crate::config::AgentDefinition::general_purpose;
        assert!(base().hosted_tool_allowed("web_search"));
        assert!(base().hosted_tool_allowed("x_search"));
        let mut d = base();
        d.disallowed_tools = vec!["x_search".into()];
        assert!(!d.hosted_tool_allowed("x_search"));
        assert!(d.hosted_tool_allowed("web_search"));
        let mut d = base();
        d.tools = vec!["read_file".into()];
        assert!(!d.hosted_tool_allowed("web_search"));
        assert!(!d.hosted_tool_allowed("x_search"));
        let mut d = base();
        d.session_tools_allowlist = Some(vec!["read_file".into()]);
        assert!(!d.hosted_tool_allowed("web_search"));
    }
    const AGENT_TOOLS_BASE: &[&str] = &["read_file", "run_terminal_cmd"];
    #[tokio::test]
    async fn agent_type_restricted_to_listed_types() {
        let mut tools: Vec<String> = AGENT_TOOLS_BASE.iter().map(|s| s.to_string()).collect();
        tools.push("Agent(worker, researcher)".into());
        let agent = build_with_tools(tools, vec![]).await;
        assert_eq!(
            agent.definition().allowed_subagent_types,
            Some(vec!["worker".into(), "researcher".into()])
        );
        let names: Vec<_> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(names.contains(&"read_file".to_string()));
    }
    #[tokio::test]
    async fn bare_agent_allows_all_spawns() {
        let mut tools: Vec<String> = AGENT_TOOLS_BASE.iter().map(|s| s.to_string()).collect();
        tools.push("Agent".into());
        let agent = build_with_tools(tools, vec![]).await;
        assert_eq!(agent.definition().allowed_subagent_types, None);
    }
    #[tokio::test]
    async fn spawning_blocked_or_unrestricted() {
        let mut tools: Vec<String> = AGENT_TOOLS_BASE.iter().map(|s| s.to_string()).collect();
        tools.push("grep".into());
        let agent = build_with_tools(tools, vec![]).await;
        assert_eq!(agent.definition().allowed_subagent_types, Some(vec![]));
        let agent = build_with_tools(vec![], vec![]).await;
        assert_eq!(agent.definition().allowed_subagent_types, None);
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        let mut def = crate::config::AgentDefinition::default_fuigo_build();
        def.disallowed_tools = vec!["Agent".into()];
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(def)
        .build()
        .await
        .unwrap();
        assert_eq!(agent.definition().allowed_subagent_types, Some(vec![]));
    }
    #[tokio::test]
    async fn spawning_blocked_disables_all_background_bash_modes() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::implementations::fuigo_build::bash::BashParams;
        use fuigo_tools::notification::ToolNotificationHandle;
        use fuigo_tools::types::resources::Params;
        let mut definition = crate::config::AgentDefinition::default_fuigo_build();
        definition.tools = vec!["run_terminal_cmd".into()];
        let bash_params = serde_json::json!({
            "max_timeout_secs": 36_000.0,
            "auto_background_on_timeout": true,
            "allow_background_operator": false,
        })
        .as_object()
        .unwrap()
        .clone();
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(definition)
        .with_bash_params(bash_params)
        .build()
        .await
        .expect("spawning-blocked agent should normalize background bash params");
        assert_eq!(agent.definition().allowed_subagent_types, Some(vec![]));
        let applied = agent
            .tool_bridge()
            .read_resource::<Params<BashParams>>()
            .await
            .expect("bash params should be registered");
        assert!(!applied.0.enabled_background);
        assert!(!applied.0.auto_background_on_timeout);
        assert_eq!(applied.0.max_timeout_secs, Some(36_000.0));
        assert!(!applied.0.allow_background_operator);
    }
    #[tokio::test]
    async fn disallowed_agent_type_strips_from_allowed() {
        let mut tools: Vec<String> = AGENT_TOOLS_BASE.iter().map(|s| s.to_string()).collect();
        tools.push("Agent(worker, researcher)".into());
        let agent = build_with_tools(tools, vec!["Agent(researcher)".into()]).await;
        assert_eq!(
            agent.definition().allowed_subagent_types,
            Some(vec!["worker".into()])
        );
    }
    /// Compat allowlist names (`Read`, `Bash`, `Grep`) map to their Fuigo equivalents by `ToolKind`: a real restricted toolset, not zero tools.
    #[tokio::test]
    async fn claude_tool_names_map_to_fuigo_equivalents() {
        let tools = vec!["Read".into(), "Bash".into(), "Grep".into()];
        let agent = build_with_tools(tools, vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(
            names.contains(&"read_file".to_string()),
            "Read→read_file; got: {names:?}"
        );
        assert!(
            names.contains(&"run_terminal_command".to_string()),
            "Bash→run_terminal_command; got: {names:?}"
        );
        assert!(
            names.contains(&"grep".to_string()),
            "Grep→grep; got: {names:?}"
        );
        assert!(
            !names.contains(&"search_replace".to_string()),
            "Edit must be excluded by the allowlist; got: {names:?}"
        );
    }
    /// Shell, LSP, ask, and task-lifecycle tool names resolve to their fuigo `ToolKind`, so those allowlists are honored instead of failing open.
    #[test]
    fn shell_lsp_ask_and_task_tool_names_map() {
        assert_eq!(claude_tool_kind("PowerShell"), Some(ToolKind::Execute));
        assert_eq!(claude_tool_kind("LSP"), Some(ToolKind::Lsp));
        assert_eq!(claude_tool_kind("AskUserQuestion"), Some(ToolKind::AskUser));
        for name in ["TaskOutput", "BashOutputTool", "AgentOutputTool"] {
            assert_eq!(claude_tool_kind(name), Some(ToolKind::BackgroundTaskAction));
        }
        assert_eq!(claude_tool_kind("TaskStop"), Some(ToolKind::KillTaskAction));
        assert_eq!(claude_tool_kind("EnterPlanMode"), None);
        assert_eq!(claude_tool_kind("ExitPlanMode"), None);
    }
    /// `[Read, Edit, AskUserQuestion]` builds end-to-end: the allowlist is honored (no full-toolset fallback).
    /// `ask_user_question` stands alone after the injected plan-mode tools are dropped.
    #[tokio::test]
    async fn ask_user_question_allowlist_builds_without_plan_tools() {
        let tools = vec!["Read".into(), "Edit".into(), "AskUserQuestion".into()];
        let agent = build_with_tools(tools, vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        for kept in ["read_file", "search_replace", "ask_user_question"] {
            assert!(names.contains(&kept.to_string()), "got: {names:?}");
        }
        for dropped in ["enter_plan_mode", "exit_plan_mode", "run_terminal_command"] {
            assert!(!names.contains(&dropped.to_string()), "got: {names:?}");
        }
    }
    /// P01. **This test's assertions were deliberately inverted.** It previously asserted
    /// that an allowlist containing unmappable entries fell back to the FULL toolset --
    /// the documented behaviour, on the reasoning that a typo should not cripple the
    /// agent. That made the failure of the restriction a grant of everything: one typo,
    /// or one tool renamed by an upgrade, and the agent received `run_terminal_command`.
    ///
    /// The allowlist now always applies. Entries that resolve bind; entries that do not
    /// match nothing and are reported. The agent is not crippled -- it keeps the tools
    /// the user actually named -- so the original concern is preserved without the
    /// inversion. The flip is the point of the packet, not incidental churn.
    #[tokio::test]
    async fn unmappable_allowlist_still_restricts() {
        let tools = vec!["read_file".into(), "Frobnicate".into()];
        let agent = build_with_tools(tools, vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(
            names.contains(&"read_file".to_string()),
            "the entry that resolved must still bind: {names:?}"
        );
        assert!(
            !names.contains(&"run_terminal_command".to_string()),
            "an unmappable entry must not grant the full toolset: {names:?}"
        );
    }

    /// P01 §5.3. The unresolved names reach the caller, not only `tracing`.
    #[tokio::test]
    async fn unresolved_allowlist_entries_are_reported_to_the_caller() {
        let tools = vec!["read_file".into(), "Frobnicate".into(), "Wibble".into()];
        let agent = build_with_tools(tools, vec![]).await;
        let reported = agent.unresolved_tool_allowlist_entries();
        assert!(
            reported.iter().any(|e| e == "Frobnicate"),
            "got: {reported:?}"
        );
        assert!(reported.iter().any(|e| e == "Wibble"), "got: {reported:?}");
        assert!(
            !reported.iter().any(|e| e == "read_file"),
            "a resolved entry must not be reported as unresolved: {reported:?}"
        );
    }

    /// P01 §5.4. The edge that most tempts a fallback: NOTHING resolves. The agent must
    /// end up with only the always-allowed tools, never the full toolset.
    #[tokio::test]
    async fn allowlist_where_nothing_resolves_grants_no_ordinary_tools() {
        let tools = vec!["Frobnicate".into(), "Wibble".into()];
        let agent = build_with_tools(tools, vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        for denied in ["read_file", "search_replace", "run_terminal_command"] {
            assert!(
                !names.contains(&denied.to_string()),
                "nothing resolved, so {denied} must not be granted: {names:?}"
            );
        }
        assert_eq!(
            agent.unresolved_tool_allowlist_entries().len(),
            2,
            "both unmappable entries must be reported"
        );
    }
    /// An on-disk plugin agent parsed via `from_file_frontmatter_only` with a compat-style `tools:` allowlist gets the mapped toolset, not 0 tools.
    #[tokio::test]
    async fn plugin_style_agent_file_maps_claude_tools() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        const MD: &str = "---\n\
            name: test\n\
            description: test agent\n\
            tools: Read, Bash, Grep\n\
            ---\n\n\
            Test agent body.\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.md");
        std::fs::write(&path, MD).unwrap();
        let def = crate::config::AgentDefinition::from_file_frontmatter_only(&path).unwrap();
        assert_eq!(
            def.tools,
            vec!["Read".to_string(), "Bash".to_string(), "Grep".to_string()],
        );
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(def)
        .build()
        .await
        .unwrap();
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(
            names.contains(&"read_file".to_string()),
            "Read→read_file; got: {names:?}"
        );
        assert!(
            names.contains(&"run_terminal_command".to_string()),
            "Bash→run_terminal_command; got: {names:?}"
        );
        assert!(
            names.contains(&"grep".to_string()),
            "Grep→grep; got: {names:?}"
        );
        assert!(
            !names.contains(&"search_replace".to_string()),
            "Edit must be excluded; got: {names:?}"
        );
    }
    /// A restrictive allowlist must never strip MCP access.
    /// Compat allowlists treat `mcp__*` as always-on.
    /// Fuigo keeps the MCP meta-tools (`search_tool`/`use_tool`) regardless of what the allowlist names.
    #[tokio::test]
    async fn restrictive_allowlist_keeps_mcp_access() {
        let agent = build_with_tools(vec!["Read".into()], vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(
            names.contains(&"read_file".to_string()),
            "Read→read_file; got: {names:?}"
        );
        assert!(
            names.contains(&"search_tool".to_string()) && names.contains(&"use_tool".to_string()),
            "search_tool/use_tool (MCP access) must not be stripped; got: {names:?}"
        );
        assert!(
            !names.contains(&"search_replace".to_string()),
            "Edit must be excluded; got: {names:?}"
        );
    }
    #[tokio::test]
    async fn registered_but_absent_web_tools_do_not_fall_back() {
        let tools = vec![
            "read_file".into(),
            "grep".into(),
            "list_dir".into(),
            "web_search".into(),
            "web_fetch".into(),
        ];
        let agent = build_with_tools(tools, vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        for absent in ["web_search", "web_fetch"] {
            assert!(!names.contains(&absent.to_string()), "got: {names:?}");
        }
        for kept in ["read_file", "grep", "list_dir"] {
            assert!(names.contains(&kept.to_string()), "got: {names:?}");
        }
        for excluded in ["run_terminal_command", "search_replace"] {
            assert!(!names.contains(&excluded.to_string()), "got: {names:?}");
        }
    }
    #[tokio::test]
    async fn requested_enabled_web_tools_survive_allowlist() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig;
        use fuigo_tools::implementations::web_search::WebSearchConfig;
        use fuigo_tools::notification::ToolNotificationHandle;
        let mut definition = crate::config::AgentDefinition::default_fuigo_build();
        definition.tools = vec![
            "read_file".into(),
            "grep".into(),
            "list_dir".into(),
            "web_search".into(),
            "web_fetch".into(),
        ];
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(definition)
        .with_web_search_config(WebSearchConfig::Enabled {
            api_key: "test-key".into(),
            base_url: "https://api.x.ai/v1".into(),
            model: "test-web-search-model".into(),
            extra_headers: Default::default(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        })
        .with_web_fetch_config(WebFetchConfig::Enabled {
            params: Default::default(),
        })
        .build()
        .await
        .expect("agent should build with requested web tools");
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        for kept in ["read_file", "grep", "list_dir", "web_search", "web_fetch"] {
            assert!(names.contains(&kept.to_string()), "got: {names:?}");
        }
        for excluded in ["run_terminal_command", "search_replace"] {
            assert!(!names.contains(&excluded.to_string()), "got: {names:?}");
        }
    }
    /// fuigo-build toolsets have no Skill tool; skills are read from `SKILL.md` via `read_file`.
    /// A compat `Skill` allowlist entry therefore grants `read_file` (plus always-on MCP access) without falling back to the full toolset.
    #[tokio::test]
    async fn skill_allowlist_maps_to_read() {
        let agent = build_with_tools(vec!["Skill".into()], vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(
            names.contains(&"read_file".to_string()),
            "Skill→read_file; got: {names:?}"
        );
        assert!(
            names.contains(&"search_tool".to_string()) && names.contains(&"use_tool".to_string()),
            "MCP access must be kept; got: {names:?}"
        );
        assert!(
            !names.contains(&"search_replace".to_string())
                && !names.contains(&"run_terminal_command".to_string()),
            "no full-toolset fallback — unlisted tools must be excluded; got: {names:?}"
        );
    }
    /// `Read` and `Skill` both map to `ToolKind::Read`, but the allowlist phase is a filter (`retain`) over a `HashSet` of kinds, not an inserter.
    /// The single base `read_file` entry is therefore kept exactly once, never double-registered.
    #[tokio::test]
    async fn read_and_skill_allowlist_keeps_single_read_file() {
        let agent = build_with_tools(vec!["Read".into(), "Skill".into()], vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        let read_file_count = names.iter().filter(|n| *n == "read_file").count();
        assert_eq!(
            read_file_count, 1,
            "read_file must be registered exactly once for tools: [Read, Skill]; got: {names:?}"
        );
    }
    /// A compat-style `mcp__server__tool` allowlist entry is always allowed: it neither triggers the full-toolset fallback nor strips MCP access.
    #[tokio::test]
    async fn mcp_prefixed_allowlist_entry_keeps_mcp_access() {
        let tools = vec!["mcp__github__create_issue".into(), "Read".into()];
        let agent = build_with_tools(tools, vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(
            names.contains(&"read_file".to_string()),
            "Read must be kept; got: {names:?}"
        );
        assert!(
            names.contains(&"search_tool".to_string()) && names.contains(&"use_tool".to_string()),
            "MCP access must be kept; got: {names:?}"
        );
        assert!(
            !names.contains(&"search_replace".to_string())
                && !names.contains(&"run_terminal_command".to_string()),
            "no full-toolset fallback — unlisted tools must be excluded; got: {names:?}"
        );
    }
    /// Compat `ToolSearch` meta-tool maps to fuigo's `search_tool` (MCP discovery).
    /// Naming it in an allowlist keeps MCP access without falling back to the full toolset.
    #[tokio::test]
    async fn tool_search_allowlist_maps_to_search_tool() {
        let agent = build_with_tools(vec!["ToolSearch".into()], vec![]).await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(
            names.contains(&"search_tool".to_string()),
            "ToolSearch→search_tool; got: {names:?}"
        );
        assert!(
            !names.contains(&"search_replace".to_string()),
            "no full-toolset fallback — Edit must be excluded; got: {names:?}"
        );
    }
    async fn build_with_web_search(
        web_search_enabled: bool,
        backend_search_enabled: bool,
        disallowed_tools: &[&str],
        tool_overrides: Option<fuigo_sampling_types::ToolOverrides>,
    ) -> crate::agent::Agent {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::implementations::web_search::WebSearchConfig;
        use fuigo_tools::notification::ToolNotificationHandle;
        let web_search_config = if web_search_enabled {
            WebSearchConfig::Enabled {
                api_key: "test-key".into(),
                base_url: "https://api.x.ai/v1".into(),
                model: "test-web-search-model".into(),
                extra_headers: Default::default(),
                alpha_test_key: None,
                allowed_domains: None,
                excluded_domains: None,
            }
        } else {
            WebSearchConfig::Disabled
        };
        let mut def = crate::config::AgentDefinition::default_fuigo_build();
        def.disallowed_tools = disallowed_tools.iter().map(|s| s.to_string()).collect();
        def.tool_overrides = tool_overrides;
        AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(def)
        .with_web_search_config(web_search_config)
        .with_backend_search(backend_search_enabled)
        .build()
        .await
        .expect("agent should build for backend-search test case")
    }
    /// F1/G (R-250 B): whatever the session would add, such an agent has the three file tools, and no server adds one later.
    #[tokio::test]
    async fn an_agent_that_only_reads_files_gets_nothing_added() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        let build = |only_reads_files: bool| {
            let mut def = crate::config::AgentDefinition::default_fuigo_build();
            def.only_reads_files = only_reads_files;
            AgentBuilder::new(
                std::env::temp_dir(),
                Arc::new(LocalTerminalBackend::new()),
                ToolNotificationHandle::noop(),
            )
            .from_definition(def)
            .with_write_file_enabled(true)
            .with_mcp_configured(true)
            .with_peer_messaging_tools(true)
            .with_backend_search(true)
            .build()
        };
        let names = async |agent: &crate::agent::Agent| {
            let mut names: Vec<String> = agent
                .tool_definitions()
                .await
                .into_iter()
                .map(|tool| tool.function.name)
                .collect();
            names.sort_unstable();
            names
        };
        let add = async |agent: &crate::agent::Agent| {
            let tool = fuigo_tools::implementations::memory::MemorySearchImpl;
            agent
                .tool_bridge()
                .register_mcp_tools("server__late".into(), tool, None)
                .await
        };
        let usual = build(false).await.expect("agent");
        assert!(names(&usual).await.contains(&"write".to_owned()));
        add(&usual)
            .await
            .expect("the premise: a server can add a tool");

        let reader = build(true).await.expect("agent");
        assert!(reader.hosted_tools().is_empty());
        add(&reader).await.expect_err("no later tool");
        assert_eq!(names(&reader).await, ["grep", "list_dir", "read_file"]);
    }
    #[tokio::test]
    async fn disallowed_web_search_strips_function_and_hosted_tools() {
        let agent = build_with_web_search(true, true, &["web_search"], None).await;
        let hosted = agent.hosted_tools();
        assert!(
            !hosted
                .iter()
                .any(|t| matches!(t, fuigo_sampling_types::HostedTool::WebSearch { .. })),
            "hosted WebSearch must be removed when web_search is disallowed, got: {hosted:?}"
        );
        assert!(
            hosted
                .iter()
                .any(|t| matches!(t, fuigo_sampling_types::HostedTool::XSearch { .. })),
            "XSearch must remain when only web_search is disallowed, got: {hosted:?}"
        );
        let has_web_search_fn = agent
            .tool_definitions()
            .await
            .iter()
            .any(|td| short_tool_name(&td.function.name) == "web_search");
        assert!(
            !has_web_search_fn,
            "function web_search tool must be removed when disallowed"
        );
    }
    /// Regression: with backend search and web search both enabled, both hosted tools appear and `backend_search_enabled()` is true.
    #[tokio::test]
    async fn hosted_tools_populated_when_backend_search_and_web_search_enabled() {
        let agent = build_with_web_search(true, true, &[], None).await;
        assert!(agent.backend_search_enabled());
        let hosted = agent.hosted_tools();
        assert!(
            hosted
                .iter()
                .any(|t| matches!(t, fuigo_sampling_types::HostedTool::WebSearch { .. })),
            "expected WebSearch hosted tool, got: {hosted:?}"
        );
        assert!(
            hosted
                .iter()
                .any(|t| matches!(t, fuigo_sampling_types::HostedTool::XSearch { .. })),
            "expected XSearch hosted tool, got: {hosted:?}"
        );
    }
    /// XSearch is added unconditionally when backend search is on; WebSearch requires the web-search config.
    #[tokio::test]
    async fn hosted_tools_only_xsearch_when_web_search_disabled() {
        let agent = build_with_web_search(false, true, &[], None).await;
        let hosted = agent.hosted_tools();
        assert!(
            !hosted
                .iter()
                .any(|t| matches!(t, fuigo_sampling_types::HostedTool::WebSearch { .. })),
            "WebSearch must NOT appear when web_search is disabled, got: {hosted:?}"
        );
        assert!(
            hosted
                .iter()
                .any(|t| matches!(t, fuigo_sampling_types::HostedTool::XSearch { .. })),
            "expected XSearch hosted tool, got: {hosted:?}"
        );
    }
    /// Backend search off: `backend_search_enabled()` is false and no hosted tools appear, regardless of web-search config.
    #[tokio::test]
    async fn hosted_tools_empty_when_backend_search_disabled() {
        let agent = build_with_web_search(true, false, &[], None).await;
        assert!(!agent.backend_search_enabled());
        assert!(agent.hosted_tools().is_empty());
    }
    #[tokio::test]
    async fn hosted_tools_bake_definition_tool_overrides_into_options() {
        let x_search = fuigo_sampling_types::XSearchOptions {
            date_bound: Some(
                fuigo_sampling_types::SearchDateBound::new(None, Some("2024-03-15".into()))
                    .unwrap(),
            ),
        };
        let agent = build_with_web_search(
            true,
            true,
            &[],
            Some(fuigo_sampling_types::ToolOverrides {
                x_search: Some(x_search.clone()),
                web_search: None,
            }),
        )
        .await;
        assert!(
            agent
                .hosted_tools()
                .contains(&fuigo_sampling_types::HostedTool::XSearch {
                    options: Some(x_search),
                }),
            "definition tool_overrides must be applied to HostedTool options"
        );
    }
    /// The `task` definition as the model sees it, for an agent built with the given allowlist/denylist and selection.
    async fn task_definition(
        tools: Vec<String>,
        disallowed: Vec<String>,
        selection: TaskModelSelection,
    ) -> (
        crate::agent::Agent,
        Option<fuigo_tools::types::definition::ToolDefinition>,
    ) {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        use fuigo_tools::notification::ToolNotificationHandle;
        let mut def = crate::config::AgentDefinition::default_fuigo_build();
        def.tools = tools;
        def.disallowed_tools = disallowed;
        let agent = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(def)
        .with_subagents_enabled(true)
        .with_task_model_selection(selection)
        .build()
        .await
        .expect("agent should build");
        let task = agent
            .tool_definitions()
            .await
            .into_iter()
            .find(|d| d.function.name == "task" || d.function.name == "spawn_subagent");
        (agent, task)
    }

    fn property_names(def: &fuigo_tools::types::definition::ToolDefinition) -> Vec<String> {
        def.function.parameters["properties"]
            .as_object()
            .map(|props| props.keys().cloned().collect())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn selectable_task_advertises_model_and_says_how_to_find_a_name() {
        let (_agent, task) = task_definition(vec![], vec![], TaskModelSelection::Selectable).await;
        let task = task.expect("the default toolset has a task tool");
        assert!(
            property_names(&task).iter().any(|name| name == "model"),
            "{:?}",
            property_names(&task)
        );
        let description = task.function.description.unwrap_or_default();
        assert!(
            description.contains("an unknown name returns an error that lists the valid ones"),
            "{description}"
        );
    }

    #[tokio::test]
    async fn inherited_task_withdraws_the_model_argument_and_its_guidance() {
        let (_agent, task) = task_definition(vec![], vec![], TaskModelSelection::Inherited).await;
        let task = task.expect("the default toolset has a task tool");
        let props = property_names(&task);
        assert!(!props.iter().any(|name| name == "model"), "{props:?}");
        assert!(props.iter().any(|name| name == "prompt"), "{props:?}");
        let description = task.function.description.unwrap_or_default();
        assert!(
            !description.contains("an unknown name returns"),
            "{description}"
        );
        assert!(
            description.contains("same model as the parent agent"),
            "{description}"
        );
        // The roster is the normal one: a model lock changes only the model part.
        assert!(description.contains("**explore**"), "{description}");
    }

    #[tokio::test]
    async fn no_allowlist_leaves_the_task_params_at_their_defaults() {
        use fuigo_tools::implementations::fuigo_build::task::model_policy::TaskParams;
        use fuigo_tools::types::resources::Params;
        let (agent, _task) = task_definition(vec![], vec![], TaskModelSelection::Selectable).await;
        let params = agent
            .tool_bridge()
            .read_resource::<Params<TaskParams>>()
            .await
            .expect("task params are registered");
        assert_eq!(params.0, TaskParams::default());
    }

    /// An allowlist or denylist trims the toolset without touching the description the task tool carries, and a
    /// denied tool is absent from the schema list the model receives.
    #[tokio::test]
    async fn allowlist_and_denylist_keep_the_task_description_and_hide_denied_tools() {
        let mut tools: Vec<String> = AGENT_TOOLS_BASE.iter().map(|s| s.to_string()).collect();
        tools.push("Agent(explore, plan)".into());
        let (agent, task) = task_definition(
            tools,
            vec!["run_terminal_cmd".into()],
            TaskModelSelection::Selectable,
        )
        .await;
        let names: Vec<String> = agent
            .tool_definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        assert!(names.contains(&"read_file".to_string()), "{names:?}");
        assert!(
            !names.contains(&"run_terminal_command".to_string()),
            "denied tool in schema: {names:?}"
        );
        assert!(!names.contains(&"search_replace".to_string()), "{names:?}");
        let description = task
            .expect("task kept")
            .function
            .description
            .unwrap_or_default();
        assert!(
            description.contains("**explore**") && description.contains("an unknown name returns"),
            "{description}"
        );
    }
}

/// `session/new` builds an agent, and the build discovers skills. A slow skills directory must
/// cost the session its cap, not the whole walk.
#[cfg(test)]
mod skill_discovery_budget_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn a_slow_skills_directory_cannot_wedge_the_agent_build() {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".fuigo").join("skills")).unwrap();
        let cwd = tmp.path().to_str().unwrap().to_string();
        crate::prompt::skills::test_hooks::set_delay(&cwd, Duration::from_secs(5));

        let started = Instant::now();
        let agent = AgentBuilder::new(
            tmp.path().to_path_buf(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .with_project_trusted(true)
        .with_skill_discovery_timeout(Duration::from_millis(200))
        .build()
        .await
        .expect("the agent must still build when skill discovery overruns");
        let elapsed = started.elapsed();
        drop(agent);
        assert!(
            elapsed < Duration::from_secs(3),
            "agent build waited {elapsed:?} on skill discovery instead of capping it"
        );
    }

    async fn peer_definitions(peer: Option<bool>) -> Vec<String> {
        use fuigo_tools::computer::local::LocalTerminalBackend;
        let mut builder = AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(crate::config::AgentDefinition::default_fuigo_build())
        .with_active_agent_messages_enabled(true);
        if let Some(enabled) = peer {
            builder = builder.with_peer_messaging_tools(enabled);
        }
        builder
            .build()
            .await
            .expect("agent should build")
            .tool_definitions()
            .await
            .iter()
            .map(|d| serde_json::to_string(d).expect("serializable"))
            .collect()
    }
    #[tokio::test]
    async fn peer_tools_flag_off_leaves_the_tool_list_byte_identical() {
        let base = peer_definitions(None).await;
        assert_eq!(base, peer_definitions(Some(false)).await);
        for name in ["list_agents", "send_message", "refuse_peer_message"] {
            assert!(
                !base
                    .iter()
                    .any(|d| d.contains(&format!("\"name\":\"{name}\""))),
                "{name}"
            );
        }
    }
    #[tokio::test]
    async fn peer_tools_flag_on_adds_exactly_three_and_changes_no_other_definition() {
        let base = peer_definitions(None).await;
        let on = peer_definitions(Some(true)).await;
        assert_eq!(on.len(), base.len() + 3);
        for d in &base {
            assert!(on.contains(d), "an existing definition changed: {d}");
        }
        let added: Vec<&String> = on.iter().filter(|d| !base.contains(d)).collect();
        assert_eq!(added.len(), 3);
        // S2.5, S9.1: the send_message schema has exactly to, message, summary and notify_when_idle (packet 11) and rejects any
        // other field.
        let send = added
            .iter()
            .find(|d| d.contains("\"name\":\"send_message\""))
            .expect("send_message");
        let v: serde_json::Value = serde_json::from_str(send).unwrap();
        let params = v.pointer("/function/parameters").expect("parameters");
        let mut keys: Vec<&str> = params["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["message", "notify_when_idle", "summary", "to"]);
        assert_eq!(params["additionalProperties"], serde_json::json!(false));
        let sub_off = base
            .iter()
            .find(|d| d.contains("\"name\":\"send_subagent_message\""))
            .expect("subagent message tool");
        assert!(on.contains(sub_off));
    }
}

/// Where runtime (nested) AGENTS.md discovery may walk up to.
/// Only a trusted project gets one; without a root the tracker discovers nothing, mirroring the skill-discovery gate.
/// The touch tracker's seed from start-up discovery: the held rules, and the agent-fetched ones the first message lists.
pub fn instruction_seed(
    held: Vec<fuigo_tools::types::rule_kind::ParsedRule>,
    agent_fetched: Vec<crate::prompt::agents_md::RequestableRule>,
    cutoffs: impl Into<fuigo_tools::types::agents_md_tracker::RuleCutoffs>,
    cwd: PathBuf,
) -> fuigo_tools::types::agents_md_tracker::InstructionSeed {
    let cutoffs = cutoffs.into();
    fuigo_tools::types::agents_md_tracker::InstructionSeed {
        held,
        agent_fetched: agent_fetched
            .into_iter()
            .map(|rule| fuigo_tools::types::rule_kind::ParsedRule {
                full_path: PathBuf::from(rule.file_path),
                scope_dir: PathBuf::new(),
                body: String::new(),
                kind: fuigo_tools::types::rule_kind::RuleKind::AgentFetched,
                description: Some(rule.description),
            })
            .collect(),
        since: Some(cutoffs.rules),
        project: cutoffs.project,
        cwd: Some(cwd),
        list_on_touch: false,
        announce: Vec::new(),
    }
}

/// Whether the toolset sends touch reminders; concise mode turns them off, so nothing could activate a held rule.
pub async fn reminders_enabled(tool_bridge: &ToolBridge) -> bool {
    tool_bridge
        .toolset()
        .resources
        .lock()
        .await
        .get::<fuigo_tools::types::resources::SystemRemindersEnabled>()
        .is_none_or(|enabled| enabled.0)
}

/// Seed the gitignore filter and the touch tracker for `working_directory`: the start-up files already sent
/// (`initial_paths`), the discovery root (none when untrusted) and `instructions`. Returns the git root. The build calls
/// it, and so does a late folder-trust grant (R-62).
pub async fn seed_instruction_tracker(
    tool_bridge: &ToolBridge,
    working_directory: &std::path::Path,
    initial_paths: Vec<PathBuf>,
    project_trusted: bool,
    compat: fuigo_tools::types::compat::CompatConfig,
    instructions: fuigo_tools::types::agents_md_tracker::InstructionSeed,
) -> Option<PathBuf> {
    let git_root = git2::Repository::discover(working_directory)
        .ok()
        .and_then(|repo| repo.workdir().map(|p| p.to_path_buf()));
    let gitignore = crate::prompt::ignore::build_gitignore(git_root.as_deref());
    let canonical_cwd =
        dunce::canonicalize(working_directory).unwrap_or_else(|_| working_directory.to_path_buf());
    let canonical_root = git_root.as_ref().and_then(|r| dunce::canonicalize(r).ok());
    let chain: Vec<PathBuf> = if let Some(ref root) = canonical_root {
        let mut dirs = Vec::new();
        let mut current = Some(canonical_cwd.as_path());
        while let Some(dir) = current {
            dirs.push(dir.to_path_buf());
            if dir == root.as_path() {
                break;
            }
            current = dir.parent();
        }
        dirs
    } else {
        vec![]
    };
    if let Some(gi) = gitignore.as_ref()
        && let Some(root) = git_root.as_ref()
    {
        tool_bridge
            .seed_gitignore_filter(gi.clone(), root.clone())
            .await;
    }
    // Runtime (nested) AGENTS.md discovery walks up to the git root; without one the tracker discovers nothing.
    // An untrusted project must not get instructions injected when a file under its tree is read.
    let agents_md_discovery_root = agents_md_discovery_root(project_trusted, git_root.as_deref());
    tool_bridge
        .seed_agents_md(
            initial_paths,
            agents_md_discovery_root,
            chain,
            gitignore,
            compat,
            instructions,
        )
        .await;
    git_root
}

fn agents_md_discovery_root(
    project_trusted: bool,
    git_root: Option<&std::path::Path>,
) -> Option<PathBuf> {
    git_root
        .filter(|_| project_trusted)
        .map(std::path::Path::to_path_buf)
}

/// #18: runtime (nested) AGENTS.md discovery is gated by folder trust the same way skill discovery is.
#[cfg(test)]
mod nested_agents_md_trust_tests {
    use super::*;

    #[test]
    fn untrusted_project_gets_no_discovery_root() {
        let root = std::path::Path::new("/repo");
        assert_eq!(agents_md_discovery_root(false, Some(root)), None);
        assert_eq!(agents_md_discovery_root(false, None), None);
    }

    #[test]
    fn trusted_project_keeps_its_discovery_root() {
        let root = std::path::Path::new("/repo");
        assert_eq!(
            agents_md_discovery_root(true, Some(root)),
            Some(PathBuf::from("/repo"))
        );
        assert_eq!(agents_md_discovery_root(true, None), None);
    }
}

/// R-61: the real `build()` path keeps a description-only `.md` rule in the first message, lists a description-only
/// `.mdc` rule for the agent to fetch, and holds a `paths:`-scoped rule for the touch tracker.
#[cfg(test)]
mod startup_rules_wiring_tests {
    use super::*;
    use fuigo_tools::computer::local::LocalTerminalBackend;
    use fuigo_tools::notification::ToolNotificationHandle;

    #[tokio::test]
    async fn description_only_md_rule_is_still_in_the_first_message() {
        let tmp = tempfile::tempdir().unwrap();
        git2::Repository::init(tmp.path()).expect("git init");
        let rules = tmp.path().join(".fuigo/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("db.md"),
            "---\ndescription: Use for database work\n---\ndb-rule-body\n",
        )
        .unwrap();
        let cursor = tmp.path().join(".cursor/rules");
        std::fs::create_dir_all(&cursor).unwrap();
        std::fs::write(
            cursor.join("api.mdc"),
            "---\ndescription: Use for api work\n---\napi-rule-body\n",
        )
        .unwrap();
        std::fs::write(
            rules.join("ts.md"),
            "---\npaths:\n  - \"src/**/*.ts\"\n---\nts-rule-body\n",
        )
        .unwrap();
        let agent = AgentBuilder::new(
            tmp.path().to_path_buf(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .with_project_trusted(true)
        .build()
        .await
        .expect("agent builds");
        let files = &agent.prompt_context().agents_md_files;
        assert!(
            files.iter().any(|f| f.content.contains("db-rule-body")),
            "a description-only .md rule stays Global"
        );
        assert!(!files.iter().any(|f| f.content.contains("api-rule-body")));
        assert!(!files.iter().any(|f| f.content.contains("ts-rule-body")));
        let listed = agent.tool_bridge().agent_requestable_rules().await;
        assert_eq!(listed.len(), 1);
        assert!(listed[0].full_path.ends_with("api.mdc"));
        assert_eq!(listed[0].description.as_deref(), Some("Use for api work"));
    }

    /// R-68(a): a rebuild or resume judges AGENTS.md and Global rule text against the session start, so a file written
    /// since is left out of the prompt; one older than the session is kept.
    #[tokio::test]
    async fn global_text_written_since_the_session_start_is_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        git2::Repository::init(tmp.path()).expect("git init");
        std::fs::write(tmp.path().join("AGENTS.md"), "late-agents-body\n").unwrap();
        let rules = tmp.path().join(".fuigo/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(rules.join("g.md"), "late-global-body\n").unwrap();
        let build = |since: std::time::SystemTime| {
            let root = tmp.path().to_path_buf();
            async move {
                AgentBuilder::new(
                    root,
                    Arc::new(LocalTerminalBackend::new()),
                    ToolNotificationHandle::noop(),
                )
                .with_project_trusted(true)
                .with_session_created_at(since)
                .build()
                .await
                .expect("agent builds")
            }
        };
        let hour = std::time::Duration::from_secs(3600);
        let started_before = build(std::time::SystemTime::now() - hour).await;
        let files = &started_before.prompt_context().agents_md_files;
        assert!(!files.iter().any(|f| f.content.contains("late-agents-body")));
        assert!(!files.iter().any(|f| f.content.contains("late-global-body")));
        let started_after = build(std::time::SystemTime::now() + hour).await;
        let files = &started_after.prompt_context().agents_md_files;
        assert!(files.iter().any(|f| f.content.contains("late-agents-body")));
        assert!(files.iter().any(|f| f.content.contains("late-global-body")));
    }

    /// R-88(2): `.fuigo/rules` linked this session to an old folder is late at start-up too: a rebuild leaves the old
    /// rule's text out of the prompt.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_rules_folder_linked_since_the_session_start_is_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        git2::Repository::init(&root).expect("git init");
        std::fs::create_dir_all(root.join("old-rules")).unwrap();
        std::fs::write(root.join("old-rules/g.md"), "OLD-LINKED-BODY\n").unwrap();
        std::fs::create_dir_all(root.join(".fuigo")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let since = std::time::SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::os::unix::fs::symlink(root.join("old-rules"), root.join(".fuigo/rules")).unwrap();
        let agent = AgentBuilder::new(
            root.clone(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .with_project_trusted(true)
        .with_session_created_at(since)
        .build()
        .await
        .expect("agent builds");
        assert!(
            !agent
                .prompt_context()
                .agents_md_files
                .iter()
                .any(|f| f.content.contains("OLD-LINKED-BODY")),
            "a rule reached through a folder link made this session is not injected"
        );
    }

    /// R-81(1)(2): a repo `AGENTS.md` and an `.mdc` description written since the session start stay out of the
    /// prompt and the listing, and the next touch announces each by path (no pre-marked folder hides them).
    #[tokio::test]
    async fn late_start_up_files_are_announced_on_the_next_touch() {
        use fuigo_tools::types::agents_md_tracker::{AgentsMdTracker, Instruction};
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        git2::Repository::init(&root).expect("git init");
        std::fs::write(root.join("AGENTS.md"), "late-agents-body\n").unwrap();
        let cursor = root.join(".cursor/rules");
        std::fs::create_dir_all(&cursor).unwrap();
        std::fs::write(
            cursor.join("x.mdc"),
            "---\ndescription: LATE-DESCRIPTION\n---\nbody\n",
        )
        .unwrap();
        let agent = AgentBuilder::new(
            root.clone(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .with_project_trusted(true)
        .with_session_created_at(
            std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
        )
        .build()
        .await
        .expect("agent builds");
        assert!(
            agent
                .tool_bridge()
                .agent_requestable_rules()
                .await
                .is_empty(),
            "a late description is not listed"
        );
        let resources = agent.tool_bridge().shared_resources().await;
        let mut resources = resources.lock().await;
        let tracker = resources.get_mut::<AgentsMdTracker>().expect("seeded");
        let items = tracker.instructions_for(&root.join("a.rs"), None).await;
        for name in ["AGENTS.md", "x.mdc"] {
            assert!(
                items
                    .iter()
                    .any(|i| matches!(i, Instruction::Announce { path } if path.ends_with(name))),
                "{name} announced: {items:?}"
            );
        }
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Instruction::Inject { .. } | Instruction::Listed { .. })),
            "{items:?}"
        );
    }

    /// R-81(7): in a trusted folder that is not a git repository, a held `paths:` rule activates on a matching touch.
    #[tokio::test]
    async fn held_rule_activates_on_touch_outside_git() {
        use fuigo_tools::types::agents_md_tracker::{AgentsMdTracker, Instruction};
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let rules = root.join(".fuigo/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("ts.md"),
            "---\npaths:\n  - \"src/**/*.ts\"\n---\nNO-GIT-TS-BODY\n",
        )
        .unwrap();
        let agent = AgentBuilder::new(
            root.clone(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .with_project_trusted(true)
        .with_session_created_at(
            std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
        )
        .build()
        .await
        .expect("agent builds");
        let resources = agent.tool_bridge().shared_resources().await;
        let mut resources = resources.lock().await;
        let tracker = resources.get_mut::<AgentsMdTracker>().expect("seeded");
        let items = tracker.instructions_for(&root.join("src/a.ts"), None).await;
        assert!(
            items.iter().any(
                |i| matches!(i, Instruction::Inject { body, .. } if body.contains("NO-GIT-TS-BODY"))
            ),
            "{items:?}"
        );
    }

    /// R-81(7): concise mode sends no touch reminders, so a `paths:`-scoped `.md` rule loads always, as in 1.0.50. The
    /// built-in concise agent loads no instruction files at all; an agent with the concise tools and instruction files
    /// on is the case that would lose the rule.
    #[tokio::test]
    async fn scoped_md_rule_loads_always_in_concise_mode() {
        let tmp = tempfile::tempdir().unwrap();
        git2::Repository::init(tmp.path()).expect("git init");
        let rules = tmp.path().join(".fuigo/rules");
        std::fs::create_dir_all(&rules).unwrap();
        std::fs::write(
            rules.join("ts.md"),
            "---\npaths:\n  - \"src/**/*.ts\"\n---\nconcise-ts-body\n",
        )
        .unwrap();
        let agent = AgentBuilder::new(
            tmp.path().to_path_buf(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(crate::config::AgentDefinition {
            agents_md: true,
            ..crate::config::AgentDefinition::fuigo_build_concise()
        })
        .with_project_trusted(true)
        .build()
        .await
        .expect("agent builds");
        assert!(!reminders_enabled(agent.tool_bridge()).await);
        assert!(
            agent
                .prompt_context()
                .agents_md_files
                .iter()
                .any(|f| f.content.contains("concise-ts-body"))
        );
    }
}

/// #18: the real `build()` path passes `seed_agents_md` no discovery root for an untrusted folder, and the git root for a trusted one.
#[cfg(test)]
mod nested_agents_md_builder_gate_tests {
    use super::*;
    use fuigo_tools::computer::local::LocalTerminalBackend;
    use fuigo_tools::notification::ToolNotificationHandle;

    async fn seeded_root(trusted: bool) -> (Option<Option<PathBuf>>, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        git2::Repository::init(tmp.path()).expect("git init");
        std::fs::write(tmp.path().join("AGENTS.md"), "root rules\n").unwrap();
        let sub = tmp.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("AGENTS.md"), "nested rules\n").unwrap();
        let agent = AgentBuilder::new(
            sub.clone(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .with_project_trusted(trusted)
        .build()
        .await
        .expect("agent builds");
        let root = agent.tool_bridge().agents_md_discovery_root().await;
        (root, tmp)
    }

    #[tokio::test]
    async fn untrusted_build_seeds_no_discovery_root() {
        let (root, _) = seeded_root(false).await;
        assert_eq!(
            root,
            Some(None),
            "the builder must seed the tracker with no root"
        );
    }

    #[tokio::test]
    async fn trusted_build_seeds_the_git_root() {
        let (root, repo) = seeded_root(true).await;
        let seeded = root
            .expect("seeded")
            .expect("a trusted git folder gets a root");
        assert_eq!(
            dunce::canonicalize(seeded).unwrap(),
            dunce::canonicalize(repo.path()).unwrap()
        );
    }
}

/// `read-only` binds the finished tool list of a subagent, after everything the builder adds.
#[cfg(test)]
mod read_only_subagent_tests {
    use super::*;
    use fuigo_tools::computer::local::LocalTerminalBackend;
    use fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig;
    use fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig;
    use std::collections::BTreeSet;

    const CHANGING: [&str; 5] = [
        "write",
        "image_gen",
        "image_edit",
        "image_to_video",
        "reference_to_video",
    ];

    async fn definitions(
        definition: AgentDefinition,
        audience: PromptAudience,
    ) -> Vec<serde_json::Value> {
        AgentBuilder::new(
            std::env::temp_dir(),
            Arc::new(LocalTerminalBackend::new()),
            ToolNotificationHandle::noop(),
        )
        .from_definition(definition)
        .with_prompt_audience(audience)
        .with_subagents_enabled(true)
        .with_mcp_configured(true)
        .with_image_gen_config(ImageGenConfig::Enabled {
            api_key: "k".into(),
            base_url: "http://127.0.0.1:1".into(),
            extra_headers: Default::default(),
            image_gen_enabled: true,
            image_edit_enabled: true,
            model_override: None,
            edit_model_override: None,
            tier_restricted: false,
        })
        .with_video_gen_config(VideoGenConfig::Enabled {
            api_key: "k".into(),
            base_url: "http://127.0.0.1:1".into(),
            extra_headers: Default::default(),
            zdr_video_output_s3: None,
            tier_restricted: false,
            zdr_restricted: false,
        })
        .build()
        .await
        .expect("agent builds")
        .tool_definitions()
        .await
        .into_iter()
        .map(|definition| serde_json::to_value(definition).expect("definition"))
        .collect()
    }

    async fn tools(definition: AgentDefinition) -> BTreeSet<String> {
        definitions(definition, PromptAudience::Subagent)
            .await
            .iter()
            .filter_map(|d| d["function"]["name"].as_str().map(str::to_owned))
            .collect()
    }

    fn with_mode(mode: SubagentCapabilityMode) -> AgentDefinition {
        AgentDefinition {
            capability_mode: Some(mode),
            ..AgentDefinition::default_fuigo_build()
        }
    }

    fn set<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
        names.map(str::to_owned).into()
    }

    /// The whole list, so a tool the builder starts to add shows up here.
    #[tokio::test]
    async fn a_read_only_subagent_gets_exactly_the_reading_tools() {
        let explore = [
            "enter_plan_mode",
            "exit_plan_mode",
            "grep",
            "list_dir",
            "read_file",
            "search_tool",
            "use_tool",
        ];
        assert_eq!(tools(AgentDefinition::explore()).await, set(explore));
        let mut plan = set(explore);
        plan.insert("todo_write".into());
        assert_eq!(tools(AgentDefinition::plan()).await, plan);
        // Any other agent: the MCP helpers go, starting subagents stays.
        let own = set([
            "enter_plan_mode",
            "exit_plan_mode",
            "get_command_or_subagent_output",
            "grep",
            "kill_command_or_subagent",
            "list_dir",
            "read_file",
            "spawn_subagent",
            "todo_write",
        ]);
        let read_only = with_mode(SubagentCapabilityMode::ReadOnly);
        assert_eq!(tools(read_only.clone()).await, own);

        // `memory:` adds the two tools for notes, never `apply_patch`, whose targets are not in its path argument.
        let mut notes = AgentDefinition {
            memory: Some(crate::config::MemoryScope::Project),
            ..read_only
        };
        notes
            .tool_config
            .tools
            .push(fuigo_tools::registry::types::ToolConfig::from_id(
                "Codex:apply_patch",
            ));
        let mut expected = own;
        expected.extend(set(["search_replace", "write"]));
        assert_eq!(tools(notes).await, expected);
    }

    /// The other modes and a main agent keep what they had, descriptions and schemas included.
    #[tokio::test]
    async fn other_agents_keep_their_tools_unchanged() {
        for (mode, audience) in [
            (SubagentCapabilityMode::ReadOnly, PromptAudience::Primary),
            (SubagentCapabilityMode::Execute, PromptAudience::Subagent),
            (SubagentCapabilityMode::ReadWrite, PromptAudience::Subagent),
            (SubagentCapabilityMode::All, PromptAudience::Subagent),
        ] {
            let offered = definitions(with_mode(mode), audience).await;
            let plain = AgentDefinition::default_fuigo_build();
            assert_eq!(offered, definitions(plain, audience).await, "{mode:?}");
            for tool in CHANGING {
                assert!(
                    offered.iter().any(|d| d["function"]["name"] == tool),
                    "{mode:?} lost {tool}"
                );
            }
        }
        // `explore` as the main agent keeps its tools too, without the MCP helpers of the subagent.
        let main = definitions(AgentDefinition::explore(), PromptAudience::Primary).await;
        let has = |tool: &str| main.iter().any(|d| d["function"]["name"] == tool);
        assert!(has("write") && !has("use_tool"), "{main:?}");
    }
}
