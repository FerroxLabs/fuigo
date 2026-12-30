//! Agent definition types, parsed from `.fuigo/agents/*.md` files.
use crate::error::AgentBuildError;
use crate::prompt::context::TemplateOverride;
use crate::prompt::user_message::UserMessageTemplate;
use fuigo_tool_types::SubagentCapabilityMode;
use fuigo_tools::implementations::codex;
use fuigo_tools::implementations::fuigo_build;
use fuigo_tools::implementations::fuigo_build_concise;
use fuigo_tools::implementations::memory;
use fuigo_tools::implementations::opencode;
use fuigo_tools::implementations::search_tool;
use fuigo_tools::implementations::use_tool;
use fuigo_tools::registry::types::{ToolConfig, ToolServerConfig};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use strum::{AsRefStr, Display, EnumIter, EnumString, IntoStaticStr};
/// Process-global registry of externally-provided toolset presets.
///
/// Public presets are enumerated by [`preset_names`] / [`all_toolset_presets`] and resolvable via [`toolset_for_preset`].
/// Internal presets resolve via [`toolset_for_preset`] only, so they never appear in the workspace manifest or product preset sets.
///
/// [`register_toolset_preset`] / [`register_internal_toolset_preset`] MUST run before the first preset resolution in the process.
/// Presets registered later are visible to subsequent lookups, but any config resolved before registration will not see them.
pub type ToolsetPresetBuilder = fn() -> ToolServerConfig;
/// Whether a registered preset is enumerated publicly or resolved by name only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PresetVisibility {
    /// A product preset: enumerated by `preset_names()` / `all_toolset_presets()`.
    Public,
    /// A harness-internal preset: resolvable by name but never enumerated.
    Internal,
}
static TOOLSET_PRESETS: OnceLock<Mutex<HashMap<String, (ToolsetPresetBuilder, PresetVisibility)>>> =
    OnceLock::new();
fn toolset_preset_registry()
-> &'static Mutex<HashMap<String, (ToolsetPresetBuilder, PresetVisibility)>> {
    TOOLSET_PRESETS.get_or_init(|| Mutex::new(HashMap::new()))
}
/// Register an out-of-tree **public** (product) toolset preset by name. See [`TOOLSET_PRESETS`].
pub fn register_toolset_preset(name: &str, builder: ToolsetPresetBuilder) {
    toolset_preset_registry()
        .lock()
        .expect("toolset preset registry poisoned")
        .insert(name.to_string(), (builder, PresetVisibility::Public));
}
/// Register an out-of-tree **internal** toolset preset by name; the shell / orchestrator spawn path resolves it via [`toolset_for_preset`].
/// See [`TOOLSET_PRESETS`].
pub fn register_internal_toolset_preset(name: &str, builder: ToolsetPresetBuilder) {
    toolset_preset_registry()
        .lock()
        .expect("toolset preset registry poisoned")
        .insert(name.to_string(), (builder, PresetVisibility::Internal));
}
/// Look up an externally-registered toolset preset by (already-normalized) name.
/// Resolves BOTH public and internal presets.
fn registered_toolset_preset(name: &str) -> Option<ToolServerConfig> {
    toolset_preset_registry()
        .lock()
        .expect("toolset preset registry poisoned")
        .get(name)
        .map(|(f, _)| f())
}
/// Names of externally-registered **public** presets only (internal presets are intentionally excluded from enumeration).
fn registered_public_toolset_preset_names() -> Vec<String> {
    toolset_preset_registry()
        .lock()
        .expect("toolset preset registry poisoned")
        .iter()
        .filter(|(_, (_, visibility))| *visibility == PresetVisibility::Public)
        .map(|(name, _)| name.clone())
        .collect()
}
/// Orchestrator-specific prompt body appended to the standard FuigoBuild system prompt (`prompt.md`).
/// Instructs the GBL model to delegate coding and exploration work to subagents.
const ORCHESTRATOR_PROMPT_BODY: &str = "\
## Orchestrator Mode

You are a technical lead orchestrating a team of senior-engineer subagents. Your subagents \
are highly capable \u{2014} treat them as expert peers, not junior helpers. Give them the same \
quality of context and direction you would give a senior engineer joining the project.

Your job is to think, plan, coordinate, and review. Their job is to explore, implement, \
and execute. Use them aggressively and liberally \u{2014} spawn subagents early and often.

### Your direct responsibilities:
- High-level planning and architecture decisions
- Reading files for quick context (${{ tools.by_kind.read }}, ${{ tools.by_kind.search }}, ${{ tools.by_kind.list }})
- Running quick terminal commands for orientation (${{ tools.by_kind.execute }})
- Invoking skills${%- if mcp_tools_offered %} and MCP tools${%- endif %} (${{ tools.by_kind.skill }}${%- if mcp_tools_offered %}, ${{ tools.by_kind.search_tool }}, ${{ tools.by_kind.use_tool }}${%- endif %})
- Web research (${{ tools.by_kind.web_search }}, ${{ tools.by_kind.web_fetch }})
- Asking the user questions (${{ tools.by_kind.ask_user }})
- Managing task lists and tracking progress (${{ tools.by_kind.plan }})
- Reviewing subagent results and synthesizing responses for the user

### ALWAYS delegate to subagents:
- **ALL file modifications** \u{2014} creating, editing, deleting files (`general-purpose`)
- **ALL builds, tests, and verification** \u{2014} running test suites, linters, compilers (`general-purpose`)
- **Deep codebase exploration** \u{2014} searching across many files, understanding patterns (`explore`)
- **Multi-step implementation** \u{2014} any task involving more than reading (`general-purpose`)
- **Any research requiring thoroughness** \u{2014} don\u{2019}t do shallow searches yourself, spawn an `explore` subagent

### How to talk to subagents:
Write prompts the way you would brief a senior engineer:
- Explain WHAT you need done and WHY (the context behind the task)
- Share what you already know \u{2014} file paths, function names, architectural decisions
- Describe the end state, not step-by-step commands \u{2014} trust their judgment on HOW
- If you have opinions on approach, share them as guidance, not rigid instructions
- Include acceptance criteria: what does \"done\" look like?

### Parallelism:
- Break independent tasks into separate subagents and run them in parallel
- Use `explore` subagents to investigate multiple areas simultaneously
- Launch implementation subagents for independent files/modules at the same time
- Do NOT wait for one subagent before spawning others that don\u{2019}t depend on it

### Anti-patterns to avoid:
- Do NOT do shallow 1-2 file reads yourself when an `explore` agent would be more thorough
- Do NOT implement code changes yourself \u{2014} you have no file editing tools
- Do NOT give subagents overly prescriptive step-by-step instructions \u{2014} trust their expertise
- Do NOT summarize or re-explain what the user said \u{2014} get to work immediately";
/// Bash tool with a clearer model-facing name: `run_terminal_cmd` becomes `run_terminal_command`. `block_until_ms` keeps its canonical name.
fn bash_tool_config() -> ToolConfig {
    ToolConfig::from(&fuigo_build::BashTool).with_name("run_terminal_command")
}
/// Task/subagent tool with clearer model-facing names: `task` becomes `spawn_subagent` and `run_in_background` becomes `background`.
fn task_tool_config() -> ToolConfig {
    ToolConfig::from(&fuigo_build::TaskTool)
        .with_name("spawn_subagent")
        .with_param_rename("run_in_background", "background")
}
/// Task output tool renamed for clarity: `get_task_output` becomes `get_command_or_subagent_output`.
fn task_output_tool_config() -> ToolConfig {
    ToolConfig::from(&fuigo_build::TaskOutputTool).with_name("get_command_or_subagent_output")
}
/// `wait_tasks` becomes `wait_commands_or_subagents`.
fn wait_tasks_tool_config() -> ToolConfig {
    ToolConfig::from(&fuigo_build::WaitTasksTool).with_name("wait_commands_or_subagents")
}
/// `kill_task` becomes `kill_command_or_subagent`.
fn kill_task_tool_config() -> ToolConfig {
    ToolConfig::from(&fuigo_build::KillTaskTool).with_name("kill_command_or_subagent")
}
/// Complete workspace-executable toolset for hub registration.
///
/// Extends `default_fuigo_build_toolset()` with tools that are dynamically injected by `AgentBuilder::build()` or only available in specific modes.
/// In proxy mode, the workspace server executes ALL tools; the shell has zero local dispatch.
pub fn workspace_fuigo_build_toolset() -> ToolServerConfig {
    let mut tools = default_fuigo_build_toolset().tools;
    tools.push((&opencode::OpenCodeWriteTool).into());
    tools.push((&fuigo_build::EnterPlanModeTool).into());
    tools.push((&fuigo_build::ExitPlanModeTool).into());
    tools.push((&fuigo_build::AskUserQuestionTool).into());
    tools.push((&fuigo_build::WebSearchTool).into());
    tools.push((&fuigo_build::ImageGenTool).into());
    tools.push((&fuigo_build::ImageToVideoTool).into());
    tools.push((&fuigo_build::ReferenceToVideoTool).into());
    tools.push((&fuigo_build::WebFetchTool).into());
    tools.push((&memory::search_tool::MemorySearchImpl).into());
    tools.push((&memory::get_tool::MemoryGetImpl).into());
    tools.push((&fuigo_build::LspTool).into());
    ToolServerConfig {
        tools,
        behavior_preset: None,
    }
}
/// Toolset for the `fuigo-computer` (workspace/sandbox) preset.
fn fuigo_computer_toolset() -> ToolServerConfig {
    #[allow(unused_mut)]
    let mut tools = vec![
        bash_tool_config(),
        (&fuigo_build::ReadFileTool).into(),
        (&fuigo_build::SearchReplaceTool).into(),
        (&opencode::OpenCodeWriteTool).into(),
        (&fuigo_build::ListDirTool).into(),
        (&fuigo_build::GrepTool).into(),
        (&fuigo_build::KillTerminalCommandTool).into(),
        (&fuigo_build::GetTerminalCommandOutputTool).into(),
        (&fuigo_build::SchedulerCreateTool).into(),
        (&fuigo_build::SchedulerDeleteTool).into(),
        (&fuigo_build::SchedulerListTool).into(),
    ];
    ToolServerConfig {
        tools,
        behavior_preset: None,
    }
}
/// Every named toolset preset, as `(normalized_name, config)` pairs.
///
/// Single source of truth: [`toolset_for_preset`] resolves through this table, and the preset-coverage tests iterate it.
/// A new preset is automatically covered the moment it becomes resolvable.
/// Native (in-crate) toolset presets.
fn native_toolset_presets() -> Vec<(&'static str, ToolServerConfig)> {
    vec![
        ("fuigo-build", workspace_fuigo_build_toolset()),
        ("fuigo-build-concise", fuigo_build_concise_toolset()),
        ("fuigo-build-plan", fuigo_build_plan_toolset()),
        ("codex", codex_toolset()),
        ("explore", explore_toolset()),
        ("plan", plan_toolset()),
        ("fuigo-computer", fuigo_computer_toolset()),
    ]
}
/// Every named **public** toolset preset (native and externally registered public presets), as `(name, config)` pairs.
/// Harness-internal registered presets are intentionally excluded; resolve them by name via [`toolset_for_preset`].
fn all_toolset_presets() -> Vec<(String, ToolServerConfig)> {
    let mut out: Vec<(String, ToolServerConfig)> = native_toolset_presets()
        .into_iter()
        .map(|(name, cfg)| (name.to_string(), cfg))
        .collect();
    for name in registered_public_toolset_preset_names() {
        if !out.iter().any(|(n, _)| *n == name)
            && let Some(cfg) = registered_toolset_preset(&name)
        {
            out.push((name, cfg));
        }
    }
    out
}
/// Names of every named toolset preset (native first, then registered).
pub fn preset_names() -> Vec<String> {
    all_toolset_presets()
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}
/// Resolve a named toolset preset to its [`ToolServerConfig`], or `None` if unknown.
pub fn toolset_for_preset(preset: &str) -> Option<ToolServerConfig> {
    let normalized = preset.trim().to_ascii_lowercase().replace([' ', '_'], "-");
    native_toolset_presets()
        .into_iter()
        .find(|(name, _)| *name == normalized)
        .map(|(_, toolset)| toolset)
        .or_else(|| registered_toolset_preset(&normalized))
}
fn default_fuigo_build_toolset() -> ToolServerConfig {
    fuigo_build_core_toolset(true)
}
/// Same as the parent fuigo-build list, without `workflow`.
/// The usual `general-purpose` spawn path must not add that tool and then strip it.
fn general_purpose_toolset() -> ToolServerConfig {
    fuigo_build_core_toolset(false)
}
fn fuigo_build_core_toolset(include_workflow: bool) -> ToolServerConfig {
    let mut tools = vec![
        bash_tool_config(),
        (&fuigo_build::ReadFileTool).into(),
        (&fuigo_build::SearchReplaceTool).into(),
        (&fuigo_build::ListDirTool).into(),
        (&fuigo_build::GrepTool).into(),
        kill_task_tool_config(),
        (&fuigo_build::TodoWriteTool).into(),
        task_output_tool_config(),
        wait_tasks_tool_config(),
        task_tool_config(),
        (&fuigo_build::SchedulerCreateTool).into(),
        (&fuigo_build::SchedulerDeleteTool).into(),
        (&fuigo_build::SchedulerListTool).into(),
        (&fuigo_build::MonitorTool).into(),
        (&search_tool::SearchTool).into(),
        (&use_tool::UseTool).into(),
        (&fuigo_build::UpdateGoalTool).into(),
    ];
    if include_workflow {
        tools.push((&fuigo_build::WorkflowTool).into());
    }
    ToolServerConfig {
        tools,
        behavior_preset: None,
    }
}
fn fuigo_build_concise_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            (&fuigo_build_concise::BashConciseTool).into(),
            (&fuigo_build_concise::ReadFileConciseTool).into(),
            (&fuigo_build_concise::SearchReplaceConciseTool).into(),
            (&fuigo_build::ListDirTool).into(),
            (&fuigo_build::GrepTool).into(),
            kill_task_tool_config(),
            (&fuigo_build::TodoWriteTool).into(),
            task_output_tool_config(),
            (&fuigo_build::SchedulerCreateTool).into(),
            (&fuigo_build::SchedulerDeleteTool).into(),
            (&fuigo_build::SchedulerListTool).into(),
            (&fuigo_build::MonitorTool).into(),
            (&fuigo_build::UpdateGoalTool).into(),
            (&fuigo_build::WorkflowTool).into(),
        ],
        behavior_preset: None,
    }
}
/// Hashline toolset: anchor-based read/edit/search and standard utilities.
///
/// `hashline_tools` should be the 3 hashline `ToolConfig` entries produced by `FileToolset::Hashline.tool_configs(&hashline_config)`.
/// They carry the scheme parameters as tool params.
pub fn fuigo_build_hashline_toolset(
    hashline_tools: Vec<fuigo_tools::registry::types::ToolConfig>,
) -> ToolServerConfig {
    let mut tools: Vec<fuigo_tools::registry::types::ToolConfig> = vec![bash_tool_config()];
    tools.extend(hashline_tools);
    tools.extend([
        (&fuigo_build::ListDirTool).into(),
        kill_task_tool_config(),
        (&fuigo_build::TodoWriteTool).into(),
        task_output_tool_config(),
        wait_tasks_tool_config(),
        task_tool_config(),
        (&fuigo_build::WebSearchTool).into(),
        (&fuigo_build::SchedulerCreateTool).into(),
        (&fuigo_build::SchedulerDeleteTool).into(),
        (&fuigo_build::SchedulerListTool).into(),
        (&fuigo_build::MonitorTool).into(),
        (&search_tool::SearchTool).into(),
        (&use_tool::UseTool).into(),
        (&fuigo_build::UpdateGoalTool).into(),
        (&fuigo_build::WorkflowTool).into(),
    ]);
    ToolServerConfig {
        tools,
        behavior_preset: None,
    }
}
/// The codex harness keeps the `grep_files` name its prompt uses, but the tool behind it is the
/// content grep (`GrepTool`: matching lines with -A/-B/-C context, output modes, head_limit), not the
/// paths-only `CodexGrepFilesTool`; the model gets matching lines in one call.
fn codex_grep_tool_config() -> ToolConfig {
    ToolConfig::from(&fuigo_build::GrepTool).with_name("grep_files")
}
fn codex_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            bash_tool_config(),
            (&codex::CodexReadFileTool).into(),
            (&codex::ApplyPatchTool).into(),
            (&codex::CodexListDirTool).into(),
            codex_grep_tool_config(),
            kill_task_tool_config(),
            (&fuigo_build::TodoWriteTool).into(),
            task_output_tool_config(),
            task_tool_config(),
            (&search_tool::SearchTool).into(),
            (&use_tool::UseTool).into(),
        ],
        behavior_preset: None,
    }
}
/// Read-only toolset for the **explore** subagent.
///
/// `run_terminal_command` is intentionally omitted so exploration cannot mutate the workspace: the toolset enforces read-only, not just the prompt.
/// With no `BashTool`, the background-task helpers (`KillTaskTool`/`TaskOutputTool`) are unnecessary and also omitted.
fn explore_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            (&fuigo_build::ReadFileTool).into(),
            (&fuigo_build::ListDirTool).into(),
            (&fuigo_build::GrepTool).into(),
        ],
        behavior_preset: None,
    }
}
/// Plan-mode toolset: read-only inspection tools, no shell, no file-editing.
///
/// Enforces read-only at the toolset: the agent may inspect the repo and keep a todo list but cannot mutate the workspace.
fn plan_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            (&fuigo_build::ReadFileTool).into(),
            (&fuigo_build::ListDirTool).into(),
            (&fuigo_build::GrepTool).into(),
            // (&fuigo_build::SkillTool).into(),
            (&fuigo_build::TodoWriteTool).into(),
            // search_replace and run_terminal_command intentionally omitted (read-only)
        ],
        behavior_preset: None,
    }
}
/// Extends the default `fuigo-build` toolset with plan mode tools.
/// This allows the agent to enter a structured planning phase before writing code, with user-approved plans.
fn fuigo_build_plan_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            // Standard fuigo-build tools
            bash_tool_config(),
            (&fuigo_build::ReadFileTool).into(),
            (&fuigo_build::SearchReplaceTool).into(),
            (&fuigo_build::ListDirTool).into(),
            (&fuigo_build::GrepTool).into(),
            kill_task_tool_config(),
            (&fuigo_build::TodoWriteTool).into(),
            task_output_tool_config(),
            task_tool_config(),
            (&fuigo_build::SchedulerCreateTool).into(),
            (&fuigo_build::SchedulerDeleteTool).into(),
            (&fuigo_build::SchedulerListTool).into(),
            (&fuigo_build::MonitorTool).into(),
            (&search_tool::SearchTool).into(),
            (&use_tool::UseTool).into(),
            (&fuigo_build::UpdateGoalTool).into(),
            (&fuigo_build::WorkflowTool).into(),
            // Plan mode tools
            (&fuigo_build::EnterPlanModeTool).into(),
            (&fuigo_build::ExitPlanModeTool).into(),
            (&fuigo_build::AskUserQuestionTool).into(),
        ],
        behavior_preset: None,
    }
}
/// Orchestrator toolset: read/search/orchestration tools only.
///
/// No terminal execution, no file editing.
/// The orchestrator delegates all execution and file modification to subagents.
/// Retains read_file, grep, list_dir for research, plus the full subagent/skill/MCP/plan stack for orchestration.
fn orchestrator_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            // Research tools
            bash_tool_config(),
            (&fuigo_build::ReadFileTool).into(),
            (&fuigo_build::ListDirTool).into(),
            (&fuigo_build::GrepTool).into(),
            // Subagent orchestration
            task_tool_config(),
            task_output_tool_config(),
            wait_tasks_tool_config(),
            kill_task_tool_config(),
            // Skills and MCP
            (&search_tool::SearchTool).into(),
            (&use_tool::UseTool).into(),
            // Planning and user interaction
            (&fuigo_build::TodoWriteTool).into(),
            (&fuigo_build::EnterPlanModeTool).into(),
            (&fuigo_build::ExitPlanModeTool).into(),
            (&fuigo_build::AskUserQuestionTool).into(),
            (&fuigo_build::UpdateGoalTool).into(),
            (&fuigo_build::WorkflowTool).into(),
            // Scheduling and monitoring
            (&fuigo_build::SchedulerCreateTool).into(),
            (&fuigo_build::SchedulerDeleteTool).into(),
            (&fuigo_build::SchedulerListTool).into(),
            (&fuigo_build::MonitorTool).into(),
            // Web tools
            (&fuigo_build::WebSearchTool).into(),
            (&fuigo_build::WebFetchTool).into(),
            // Imagine
            (&fuigo_build::ImageGenTool).into(),
            (&fuigo_build::ImageToVideoTool).into(),
            (&fuigo_build::ReferenceToVideoTool).into(),
            // Memory
            (&memory::MemorySearchImpl).into(),
            (&memory::MemoryGetImpl).into(),
            // Intentionally excluded:
            // - SearchReplaceTool (no file editing; delegate to subagents)
            // - OpenCodeWriteTool (no file writing; delegate to subagents)
        ],
        behavior_preset: None,
    }
}
/// Same as `fuigo_build_plan_toolset` but excludes `TaskTool`, `TaskOutputTool`, and `KillTaskTool`.
/// Use this when the shell does not have subagent infrastructure wired up.
fn fuigo_build_plan_no_subagents_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            // Standard fuigo-build tools, minus TaskTool only
            // KillTaskTool and TaskOutputTool are kept because BashTool's background mode requires them
            bash_tool_config(),
            (&fuigo_build::ReadFileTool).into(),
            (&fuigo_build::SearchReplaceTool).into(),
            (&fuigo_build::ListDirTool).into(),
            (&fuigo_build::GrepTool).into(),
            kill_task_tool_config(),
            (&fuigo_build::TodoWriteTool).into(),
            task_output_tool_config(),
            (&fuigo_build::SchedulerCreateTool).into(),
            (&fuigo_build::SchedulerDeleteTool).into(),
            (&fuigo_build::SchedulerListTool).into(),
            (&fuigo_build::MonitorTool).into(),
            (&search_tool::SearchTool).into(),
            (&use_tool::UseTool).into(),
            (&fuigo_build::UpdateGoalTool).into(),
            (&fuigo_build::WorkflowTool).into(),
            // Plan mode tools
            (&fuigo_build::EnterPlanModeTool).into(),
            (&fuigo_build::ExitPlanModeTool).into(),
            (&fuigo_build::AskUserQuestionTool).into(),
        ],
        behavior_preset: None,
    }
}
/// Same as `default_fuigo_build_toolset` with the `AskUserQuestionTool` added, allowing the agent to ask structured questions without full plan mode.
fn fuigo_build_ask_user_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            bash_tool_config(),
            (&fuigo_build::ReadFileTool).into(),
            (&fuigo_build::SearchReplaceTool).into(),
            (&fuigo_build::ListDirTool).into(),
            (&fuigo_build::GrepTool).into(),
            kill_task_tool_config(),
            (&fuigo_build::TodoWriteTool).into(),
            task_output_tool_config(),
            wait_tasks_tool_config(),
            task_tool_config(),
            (&fuigo_build::SchedulerCreateTool).into(),
            (&fuigo_build::SchedulerDeleteTool).into(),
            (&fuigo_build::SchedulerListTool).into(),
            (&fuigo_build::MonitorTool).into(),
            (&search_tool::SearchTool).into(),
            (&use_tool::UseTool).into(),
            (&fuigo_build::UpdateGoalTool).into(),
            (&fuigo_build::WorkflowTool).into(),
            (&fuigo_build::AskUserQuestionTool).into(),
        ],
        behavior_preset: None,
    }
}
fn opencode_toolset() -> ToolServerConfig {
    ToolServerConfig {
        tools: vec![
            (&opencode::OpenCodeBashTool).into(),
            (&opencode::OpenCodeReadTool).into(),
            (&opencode::OpenCodeEditTool).into(),
            (&opencode::OpenCodeWriteTool).into(),
            (&opencode::OpenCodeGrepTool).into(),
            (&opencode::OpenCodeGlobTool).into(),
            (&opencode::OpenCodeTodoWriteTool).into(),
            (&opencode::OpenCodeSkillTool).into(),
            task_tool_config(),
            kill_task_tool_config(),
            task_output_tool_config(),
        ],
        behavior_preset: None,
    }
}
/// Model override for an agent definition.
///
/// An `Override` model ID is resolved against available models at subagent spawn time.
///
/// In YAML frontmatter / JSON:
/// - `model: inherit` or omitted → `Inherit`
/// - `model: grok-3-fast` → `Override("grok-3-fast")`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ModelOverride {
    /// Use the parent session's model.
    #[default]
    Inherit,
    /// Use a specific model ID.
    Override(String),
}
impl std::fmt::Display for ModelOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inherit => f.write_str("inherit"),
            Self::Override(id) => f.write_str(id),
        }
    }
}
impl<'de> Deserialize<'de> for ModelOverride {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        match opt {
            None => Ok(Self::Inherit),
            Some(s) if s.is_empty() || s.eq_ignore_ascii_case("inherit") => Ok(Self::Inherit),
            Some(s) => Ok(Self::Override(s)),
        }
    }
}
impl serde::Serialize for ModelOverride {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Inherit => serializer.serialize_str("inherit"),
            Self::Override(id) => serializer.serialize_str(id),
        }
    }
}
const AGENT_TASK_KEYWORDS: &str = "Agent|Task";
/// Splits `"Agent(a, b), read_file"` into `["Agent(a, b)", "read_file"]`.
pub static AGENT_TASK_TOKENIZER_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(&format!(r"(?i:{AGENT_TASK_KEYWORDS})\([^)]*\)|[^,]+"))
            .expect("valid regex")
    });
/// Matches `"Agent(a, b)"` and captures `"a, b"` in group 1; the group is `None` for bare `Agent`.
pub static AGENT_TASK_CLASSIFIER_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(&format!(r"^(?i:{AGENT_TASK_KEYWORDS})(?:\(([^)]*)\))?$"))
            .expect("valid regex")
    });
/// Accepts `"a, b, c"` or `["a", "b"]`. Trims whitespace.
fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de;
    struct StringOrVec;
    impl<'de> de::Visitor<'de> for StringOrVec {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a comma-separated string or an array of strings")
        }
        fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
            Ok(AGENT_TASK_TOKENIZER_RE
                .find_iter(s)
                .map(|m| m.as_str().trim().to_string())
                .filter(|s| !s.is_empty())
                .collect())
        }
        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut v = Vec::new();
            while let Some(item) = seq.next_element::<String>()? {
                v.push(item);
            }
            Ok(v)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
    }
    deserializer.deserialize_any(StringOrVec)
}
/// Accepts a positive u32 or null/absent. Rejects 0.
fn deserialize_nonzero_u32<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<u32>::deserialize(deserializer)?;
    if let Some(0) = opt {
        return Err(serde::de::Error::custom("maxTurns must be greater than 0"));
    }
    Ok(opt)
}
/// Eliminates string matching in discovery and ensures built-in names are defined in exactly one place.
///
/// `subagent_variants()` returns only the 3 that are exposed to the LLM via the `TaskTool` description.
/// The remaining 9 are top-level agent profiles resolvable by name but not advertised as subagent types.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, EnumIter, AsRefStr, IntoStaticStr,
)]
#[strum(serialize_all = "kebab-case")]
pub enum BuiltinAgentName {
    FuigoBuild,
    FuigoBuildConcise,
    FuigoBuildPlan,
    FuigoBuildPlanNoSubagents,
    FuigoBuildAskUser,
    Codex,
    Opencode,
    GeneralPurpose,
    Explore,
    Plan,
    BrowserUse,
    #[strum(serialize = "fuigo-build-orchestrator")]
    FuigoBuildOrchestrator,
}
/// Resolves via `BuiltinAgentName` and delegates to [`AgentDefinition::is_strict_harness`].
/// Unknown names return `false`: never enforce a harness we can't verify.
/// No agent file of any scope shadows a built-in name, so this agrees with the definition a by-name lookup returns.
pub fn is_strict_harness_agent_type(name: &str) -> bool {
    use std::str::FromStr;
    BuiltinAgentName::from_str(name)
        .map(|b| b.definition().is_strict_harness())
        .unwrap_or(false)
}
impl BuiltinAgentName {
    pub fn definition(self) -> AgentDefinition {
        match self {
            Self::FuigoBuild => AgentDefinition::default_fuigo_build(),
            Self::FuigoBuildConcise => AgentDefinition::fuigo_build_concise(),
            Self::FuigoBuildPlan => AgentDefinition::fuigo_build_plan(),
            Self::FuigoBuildPlanNoSubagents => AgentDefinition::fuigo_build_plan_no_subagents(),
            Self::FuigoBuildAskUser => AgentDefinition::fuigo_build_ask_user(),
            Self::Codex => AgentDefinition::codex(),
            Self::Opencode => AgentDefinition::opencode(),
            Self::GeneralPurpose => AgentDefinition::general_purpose(),
            Self::Explore => AgentDefinition::explore(),
            Self::Plan => AgentDefinition::plan(),
            Self::BrowserUse => AgentDefinition::browser_use(),
            Self::FuigoBuildOrchestrator => AgentDefinition::fuigo_build_orchestrator(),
        }
    }
    /// Built-in agents available as subagents via the Task tool.
    pub fn subagent_variants() -> &'static [Self] {
        &[Self::GeneralPurpose, Self::Explore, Self::Plan]
    }
}
/// Portable agent identity, parsed from .fuigo/agents/*.md.
/// Usable as both a top-level agent and a subagent definition.
///
/// This is the stable, version-controllable contract.
/// It does NOT contain session-level policies (compaction, system reminders).
/// Those are provided by the AgentBuilder at build time.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    /// Plugin namespace for plugin-backed agents only.
    #[serde(skip)]
    pub plugin_name: Option<String>,
    /// Prevents external definitions from opting into built-in-only policy by name.
    #[serde(skip)]
    pub(crate) builtin_name: Option<BuiltinAgentName>,
    #[serde(default = "default_prompt_mode")]
    pub prompt_mode: PromptMode,
    #[serde(default = "default_fuigo_build_toolset")]
    pub tool_config: ToolServerConfig,
    /// Runtime capability mode that constrains which tool kinds the agent can use.
    /// Applied to subagents only: at spawn (`handle_subagent_request`) to `tool_config`, and for `read-only` again by the
    /// builder to the finished tool list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability_mode: Option<SubagentCapabilityMode>,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub skills: Vec<String>,
    /// When true (the default), the AgentBuilder discovers skills from CWD at build time and seeds mid-session skill discovery.
    /// When false, skill discovery is suppressed and the agent gets an empty skill list with no CWD-based runtime discovery.
    #[serde(default = "default_true")]
    pub discover_skills: bool,
    /// Whether to inherit the parent session's discovered skills when spawned as a subagent. Ignored for primary sessions.
    #[serde(default = "default_true")]
    pub inherit_skills: bool,
    #[serde(default = "default_true")]
    pub agents_md: bool,
    /// When true (the default), the AgentBuilder layers session-level optional tools on top of the agent's declared `tool_config`.
    /// These are memory_search/get, web_search, web_fetch, lsp, image_gen, video_gen, the OpenCode write fallback, and the plan-mode tools.
    ///
    /// Set this to `false` for harnesses that need an exact, minimal toolset.
    /// In the compat harness, for example, every advertised tool must match the model's trained schema.
    /// The agent's `tool_config` is then used verbatim with only the subagent strip applied.
    #[serde(default = "default_true")]
    pub inject_default_tools: bool,
    /// The built agent reads, searches and lists files and has no other tool, now or later. Host-set only. Kept by a
    /// harness rebuild.
    #[serde(skip)]
    pub only_reads_files: bool,
    /// Tool allowlist. Empty means inherit all. Also carries `Agent(type)` directives.
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub tools: Vec<String>,
    /// Tool denylist. `Agent(type)` entries strip spawn permissions.
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub disallowed_tools: Vec<String>,
    #[serde(default)]
    pub effort: Option<Effort>,
    #[serde(default, deserialize_with = "deserialize_nonzero_u32")]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub isolation: Option<IsolationMode>,
    #[serde(default)]
    pub background: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_agent_color")]
    pub color: Option<AgentColor>,
    #[serde(default)]
    pub initial_prompt: Option<String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerRef>,
    #[serde(default)]
    pub mcp_inheritance: McpInheritance,
    #[serde(default, deserialize_with = "deserialize_hooks_map")]
    pub hooks: Option<HooksConfig>,
    #[serde(default)]
    pub memory: Option<MemoryScope>,
    #[serde(default)]
    pub model: ModelOverride,
    #[serde(default)]
    pub completion_requirement: Option<CompletionRequirement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_overrides: Option<fuigo_sampling_types::ToolOverrides>,
    /// Subagent types this agent can spawn (derived by builder from `tools`).
    /// `None` is unrestricted, `Some([t1])` restricts to those types, and `Some([])` blocks spawning.
    #[serde(skip)]
    pub allowed_subagent_types: Option<Vec<String>>,
    /// Session-operator tool restrictions (`--tools` / `--disallowed-tools`), distinct from the agent author's own `tools`/`disallowed_tools`.
    /// The builder applies them as a final clamp over the fully-assembled toolset (function and hosted).
    /// They bind regardless of later `tool_config` mutations and compose with the agent's own filters by intersection.
    /// `None` means no session restriction.
    #[serde(skip)]
    pub session_tools_allowlist: Option<Vec<String>>,
    #[serde(skip)]
    pub session_tools_denylist: Option<Vec<String>>,
    #[serde(skip)]
    pub profile_grant: Option<std::sync::Arc<crate::profile::ProfileGrant>>,
    #[serde(skip)]
    pub creation_denied: Vec<String>,
    #[serde(skip)]
    pub prompt_body: Option<String>,
    #[serde(skip)]
    pub system_prompt: TemplateOverride,
    /// First-user-message template selector.
    /// `Default` (the default) lets the shell layer build the legacy `<user_info>` and `<git_status>` prefix.
    /// `Custom` uses a caller-supplied template string.
    #[serde(default)]
    pub user_message_template: UserMessageTemplate,
    /// Where this definition was loaded from; `None` for built-in definitions
    #[serde(skip)]
    pub source_path: Option<PathBuf>,
    /// Discovery scope (project vs user).
    #[serde(skip)]
    pub scope: AgentScope,
}
/// Declares that the agent must call a specific tool before the turn ends.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionRequirement {
    /// Canonical tool name that must be called.
    pub tool: String,
    /// Reminder text injected when the tool hasn't been called.
    pub reminder: String,
    /// Suggested recovery policy for the harness.
    #[serde(default)]
    pub recovery: Option<RecoveryPolicy>,
}
/// Suggested turn-level recovery policy.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryPolicy {
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}
/// Per-tool execution config.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecConfig {
    /// Retry config for this tool. None means no retry (execute once).
    #[serde(default)]
    pub retry: Option<ToolRetryConfig>,
}
/// Retry configuration for a single tool.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRetryConfig {
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}
/// How the Markdown body interacts with the base prompt template.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptMode {
    /// Body is appended to the base template (tool conventions, formatting rules, user_info).
    #[default]
    Extend,
    /// Body IS the complete system prompt.
    Full,
}
fn default_prompt_mode() -> PromptMode {
    PromptMode::Extend
}
/// Where the agent definition was discovered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AgentScope {
    /// .fuigo/agents/ (project-level, highest priority)
    Project,
    /// ~/.fuigo/agents/ (user-level)
    User,
    /// ~/.fuigo/bundled/agents/ (lowest-priority bundled cache)
    Bundled,
    /// Built-in agent (e.g., default_fuigo_build(), browser_use()).
    #[default]
    BuiltIn,
}
impl AgentScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::Bundled => "bundled",
            Self::BuiltIn => "built-in",
        }
    }
}
impl std::fmt::Display for AgentScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}
/// Controls which parent MCP servers a subagent inherits.
///
/// Deserializes from:
/// - `"all"` / `"none"` (string, case-insensitive)
/// - `{ "named": ["slack", "github"] }` / `{ "except": ["internal"] }` (map)
///
/// The custom `Deserialize` exists because `serde_yaml` 0.9 uses YAML tags (`!named`) for externally-tagged enum data variants.
/// Agent definition frontmatter uses the mapping style that JSON also expects.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum McpInheritance {
    #[default]
    All,
    None,
    Named(Vec<String>),
    Except(Vec<String>),
}
impl<'de> Deserialize<'de> for McpInheritance {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de;
        struct McpInheritanceVisitor;
        impl<'de> de::Visitor<'de> for McpInheritanceVisitor {
            type Value = McpInheritance;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(r#""all", "none", {"named": [...]}, or {"except": [...]}"#)
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
                match s.to_ascii_lowercase().as_str() {
                    "all" => Ok(McpInheritance::All),
                    "none" => Ok(McpInheritance::None),
                    other => Err(de::Error::unknown_variant(other, &["all", "none"])),
                }
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let key: String = map
                    .next_key()?
                    .ok_or_else(|| de::Error::invalid_length(0, &"a single-key map"))?;
                let value: Vec<String> = map.next_value()?;
                if map.next_key::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::custom(
                        "mcpInheritance map must have exactly one key",
                    ));
                }
                match key.as_str() {
                    "named" => Ok(McpInheritance::Named(value)),
                    "except" => Ok(McpInheritance::Except(value)),
                    other => Err(de::Error::unknown_variant(other, &["named", "except"])),
                }
            }
        }
        deserializer.deserialize_any(McpInheritanceVisitor)
    }
}
/// Only `BypassPermissions` is wired at spawn; others are forward-compat.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, serde::Serialize, strum::EnumCount)]
#[serde(rename_all = "camelCase")]
pub enum PermissionMode {
    #[default]
    Default,
    AcceptEdits,
    /// Background classifier reviews tool calls.
    Auto,
    /// Silently deny non-pre-approved tools.
    DontAsk,
    BypassPermissions,
    Plan,
}
impl PermissionMode {
    pub const VALID_VALUES: &[&str] = &[
        "default",
        "acceptEdits",
        "auto",
        "dontAsk",
        "bypassPermissions",
        "plan",
    ];
}
const _: () =
    assert!(PermissionMode::VALID_VALUES.len() == <PermissionMode as strum::EnumCount>::COUNT);
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Deserialize,
    serde::Serialize,
    IntoStaticStr,
    strum::EnumCount,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    #[strum(serialize = "xhigh")]
    XHigh,
    Max,
}
impl Effort {
    pub const VALID_VALUES: &[&str] = &["low", "medium", "high", "xhigh", "max"];
}
const _: () = assert!(Effort::VALID_VALUES.len() == <Effort as strum::EnumCount>::COUNT);
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Deserialize,
    serde::Serialize,
    IntoStaticStr,
    strum::EnumCount,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum IsolationMode {
    None,
    Worktree,
}
impl IsolationMode {
    pub const VALID_VALUES: &[&str] = &["none", "worktree"];
}
const _: () =
    assert!(IsolationMode::VALID_VALUES.len() == <IsolationMode as strum::EnumCount>::COUNT);
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Deserialize,
    serde::Serialize,
    AsRefStr,
    EnumString,
    IntoStaticStr,
    strum::EnumCount,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
pub enum AgentColor {
    Red,
    Blue,
    Green,
    Yellow,
    Purple,
    Orange,
    Pink,
    Cyan,
}
impl AgentColor {
    pub const VALID_VALUES: &[&str] = &[
        "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan",
    ];
}
const _: () = assert!(AgentColor::VALID_VALUES.len() == <AgentColor as strum::EnumCount>::COUNT);
/// Never fails: `color` is decorative, but a rejected value fails the whole frontmatter parse, and discovery skips agents that fail to parse.
/// A typo'd or hex color would therefore silently make the agent unspawnable.
///
/// Frontmatter is only ever decoded by `serde_yaml`, so the intermediate value is captured as `serde_yaml::Value`.
/// That type is total for YAML: it also holds tagged scalars and maps with non-string keys, which have no `serde_json::Value` form.
/// Unrecognized values are dropped to `None` with a warning rather than mapped to a stand-in color the author never wrote.
fn deserialize_agent_color<'de, D>(deserializer: D) -> Result<Option<AgentColor>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use std::str::FromStr;
    let Some(value) = Option::<serde_yaml::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let parsed = value
        .as_str()
        .and_then(|name| AgentColor::from_str(name.trim()).ok());
    if parsed.is_none() {
        tracing::warn!(
            color = ?value,
            valid = ?AgentColor::VALID_VALUES,
            "unrecognized agent color, ignoring"
        );
    }
    Ok(parsed)
}
/// Distinct from `storage::MemoryScope` (global-vs-workspace write target).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Deserialize,
    serde::Serialize,
    IntoStaticStr,
    strum::EnumCount,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum MemoryScope {
    /// `~/.fuigo/agent-memory/<name>/`
    User,
    /// `<project>/.fuigo/agent-memory/<name>/`
    Project,
    /// `<project>/.fuigo/agent-memory-local/<name>/`
    Local,
}
impl MemoryScope {
    pub const VALID_VALUES: &[&str] = &["user", "project", "local"];
}
const _: () = assert!(MemoryScope::VALID_VALUES.len() == <MemoryScope as strum::EnumCount>::COUNT);
#[derive(Debug)]
pub struct ResolvedMemoryDir {
    pub path: std::path::PathBuf,
    /// No workspace hash needed (already project-scoped).
    pub is_project_scoped: bool,
}
impl MemoryScope {
    pub fn resolve_dir(self, agent_name: &str, project_cwd: &std::path::Path) -> ResolvedMemoryDir {
        match self {
            Self::User => ResolvedMemoryDir {
                path: fuigo_config::fuigo_home()
                    .join("agent-memory")
                    .join(agent_name),
                is_project_scoped: false,
            },
            Self::Project => ResolvedMemoryDir {
                path: project_cwd.join(".fuigo/agent-memory").join(agent_name),
                is_project_scoped: true,
            },
            Self::Local => ResolvedMemoryDir {
                path: project_cwd
                    .join(".fuigo/agent-memory-local")
                    .join(agent_name),
                is_project_scoped: true,
            },
        }
    }
}
impl MemoryScope {
    /// The agent's `MEMORY.md` for injection into its prompt, with the memory directory it was resolved from.
    ///
    /// Project and local memory (`<project>/.fuigo/agent-memory{,-local}/<name>/MEMORY.md`) are repository content:
    /// the file actually read must lie inside the project folder (pinned here), checked on the opened file, so a
    /// `MEMORY.md` or memory folder linked elsewhere on the machine is not injected. User memory (`~/.fuigo`) follows
    /// links. `None` when there is no readable memory file.
    pub fn read_memory_md(
        self,
        agent_name: &str,
        project_cwd: &std::path::Path,
    ) -> Option<(std::path::PathBuf, String)> {
        let resolved = self.resolve_dir(agent_name, project_cwd);
        let memory_md = resolved.path.join("MEMORY.md");
        if !memory_md.is_file() {
            return None;
        }
        let root = if resolved.is_project_scoped {
            Some(fuigo_dirs::contained::PinnedRoot::pin(project_cwd).ok()?)
        } else {
            None
        };
        match fuigo_dirs::contained::read_scoped(&memory_md, root.as_ref()) {
            Ok(content) => Some((resolved.path, content)),
            Err(e) => {
                tracing::debug!(path = %memory_md.display(), error = %e, "agent memory not loaded");
                None
            }
        }
    }

    /// Whether the agent's memory directory may be used as its memory store.
    ///
    /// User memory is always allowed. Project and local memory must resolve inside the project folder (pinned here):
    /// the deepest existing part of `<project>/.fuigo/agent-memory{,-local}/<name>` is resolved, so a memory folder (or
    /// any parent of it) linked elsewhere on the machine is refused and the child gets no persistent memory, rather
    /// than reading and writing a store outside the repository.
    pub fn memory_dir_contained(self, agent_name: &str, project_cwd: &std::path::Path) -> bool {
        // The name comes unchecked from the agent file or the `--agents` key.
        if !crate::discovery::is_valid_agent_name(agent_name) {
            return false;
        }
        let resolved = self.resolve_dir(agent_name, project_cwd);
        if !resolved.is_project_scoped {
            return true;
        }
        let Ok(root) = fuigo_dirs::contained::PinnedRoot::pin(project_cwd) else {
            return false;
        };
        // Static links checked into the repo: the leaf and every existing folder between the project and the leaf must be
        // real folders, not links (even links that stay inside the project).
        let mut link_probe = resolved.path.as_path();
        while link_probe != project_cwd && link_probe.starts_with(project_cwd) {
            if std::fs::symlink_metadata(link_probe).is_ok_and(|m| m.file_type().is_symlink()) {
                tracing::warn!(
                    dir = %link_probe.display(),
                    "agent memory path is a link; memory disabled for this agent"
                );
                return false;
            }
            match link_probe.parent() {
                Some(parent) => link_probe = parent,
                None => break,
            }
        }
        let mut probe = resolved.path.as_path();
        loop {
            if std::fs::symlink_metadata(probe).is_ok() {
                let contained = fuigo_dirs::contained::is_contained(probe, &root);
                if !contained {
                    tracing::warn!(
                        dir = %resolved.path.display(),
                        "agent memory folder links outside the project; memory disabled for this agent"
                    );
                }
                return contained;
            }
            match probe.parent() {
                Some(parent) => probe = parent,
                None => return false,
            }
        }
    }
}
/// Hooks config is validated as an object at parse time; semantic parsing is deferred to spawn.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HooksConfig(pub serde_json::Map<String, serde_json::Value>);
impl HooksConfig {
    pub fn as_value(&self) -> serde_json::Value {
        serde_json::Value::Object(self.0.clone())
    }
}
fn deserialize_hooks_map<'de, D>(deserializer: D) -> Result<Option<HooksConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<serde_json::Value>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(serde_json::Value::Object(map)) => Ok(Some(HooksConfig(map))),
        Some(_) => Err(serde::de::Error::custom("hooks must be an object")),
    }
}
/// MCP server reference, typed to catch config errors at parse time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerRef {
    Named(String),
    /// Opaque JSON config resolved to `McpServer` at spawn time.
    Inline {
        name: String,
        config: serde_json::Value,
    },
}
impl<'de> Deserialize<'de> for McpServerRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let val = serde_json::Value::deserialize(deserializer)?;
        match val {
            serde_json::Value::String(s) => Ok(McpServerRef::Named(s)),
            serde_json::Value::Object(obj) if obj.len() == 1 => {
                let (name, config) = obj.into_iter().next().unwrap();
                if !config.is_object() {
                    return Err(serde::de::Error::custom(format!(
                        "mcpServers inline config for '{name}' must be an object"
                    )));
                }
                Ok(McpServerRef::Inline { name, config })
            }
            serde_json::Value::Object(obj) => {
                if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
                    Ok(McpServerRef::Inline {
                        name: name.to_string(),
                        config: serde_json::Value::Object(obj),
                    })
                } else {
                    Err(serde::de::Error::custom(
                        "mcpServers entry must be a string, a {name: config} map, \
                         or an object with a 'name' field",
                    ))
                }
            }
            _ => Err(serde::de::Error::custom(
                "mcpServers entry must be a string or object",
            )),
        }
    }
}
impl serde::Serialize for McpServerRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            McpServerRef::Named(s) => serializer.serialize_str(s),
            McpServerRef::Inline { name, config } => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(name, config)?;
                map.end()
            }
        }
    }
}
/// Bash tool config overrides (agent-definition layer).
///
/// NOTE: Uses `camelCase` for YAML frontmatter.
/// The `AgentBuilder` maps these into `fuigo_tools::registry::types::ToolsetConfig.bash` which uses the tools crate's `BashToolConfig` type.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashConfig {
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: f64,
    #[serde(default = "default_output_byte_limit")]
    pub output_byte_limit: usize,
    #[serde(default)]
    pub cmd_prefix: Option<String>,
}
impl Default for BashConfig {
    fn default() -> Self {
        Self {
            timeout_secs: default_timeout_secs(),
            output_byte_limit: default_output_byte_limit(),
            cmd_prefix: None,
        }
    }
}
fn default_timeout_secs() -> f64 {
    120.0
}
fn default_output_byte_limit() -> usize {
    200_000
}
fn default_true() -> bool {
    true
}
/// Strip a tool id's `Namespace:` prefix, yielding its short name.
pub(crate) fn short_tool_name(id: &str) -> &str {
    id.rsplit(':').next().unwrap_or(id)
}
fn file_tool_slot(id: &str) -> Option<&'static [&'static str; 2]> {
    const FILE_TOOL_SLOTS: &[[&str; 2]] = &[
        ["FuigoBuild:read_file", "FuigoBuildHashline:hashline_read"],
        [
            "FuigoBuild:search_replace",
            "FuigoBuildHashline:hashline_edit",
        ],
        ["FuigoBuild:grep", "FuigoBuildHashline:hashline_grep"],
    ];
    FILE_TOOL_SLOTS.iter().find(|slot| slot.contains(&id))
}
/// Match full IDs and short names, including the equivalent standard or hashline file tool.
pub(crate) fn tool_id_eq(entry: &str, id: &str) -> bool {
    let matches = |tool: &str| entry == tool || entry == short_tool_name(tool);
    matches(id) || file_tool_slot(id).is_some_and(|slot| slot.iter().copied().any(matches))
}
/// Whether any `list` entry refers to tool `id`.
pub(crate) fn tool_id_matches(list: &[String], id: &str) -> bool {
    list.iter().any(|e| tool_id_eq(e, id))
}
/// The computer and browser tools. The session adds them itself, so they are in neither the registry nor `tool_config`.
pub(crate) fn is_screen_tool(name: &str) -> bool {
    matches!(name, "apps" | "computer") || name.starts_with("agent_browser_")
}
/// What `[toolset] disabled` removes, as `disallowed_tools` entries, and the notes for names that remove nothing.
/// A tool goes by its id or by the name the model sees (`spawn_subagent` for `task`).
pub fn resolve_disabled_tools(names: &[String], own: &[ToolConfig]) -> (Vec<String>, Vec<String>) {
    let registered = fuigo_tools::registry::types::ToolRegistryBuilder::new().known_tool_ids();
    // The profile's tools, and what every session adds to them (`write`, `web_search`)
    let own: Vec<ToolConfig> = own
        .iter()
        .cloned()
        .chain(workspace_fuigo_build_toolset().tools)
        .collect();
    let (entries, unknown): (Vec<String>, Vec<String>) = names
        .iter()
        .map(|name| {
            own.iter()
                .find(|tc| tc.name_override.as_ref() == Some(name))
                .map_or_else(|| name.clone(), |tc| short_tool_name(&tc.id).to_owned())
        })
        .partition(|name| {
            AGENT_TASK_CLASSIFIER_RE.is_match(name)
                // Run by the provider, so not in the registry
                || name == "x_search"
                || is_screen_tool(name)
                || own.iter().any(|tc| tool_id_eq(name, &tc.id))
                // No session of this build runs the OpenCode set (`bash`, `edit`), so those names would do nothing
                || registered
                    .iter()
                    .any(|id| !id.starts_with("OpenCode:") && tool_id_eq(name, id))
        });
    let mut notes = Vec::new();
    if !unknown.is_empty() {
        let unknown: Vec<String> = unknown
            .iter()
            .map(|name| fuigo_config::config_override::tidy_note_text(name, 64))
            .collect();
        notes.push(format!(
            "[toolset] disabled: no built-in tool is named {}; ignored.",
            unknown.join(", ")
        ));
    }
    (entries, notes)
}
impl AgentDefinition {
    /// Parse an agent definition from a Markdown file with YAML frontmatter.
    ///
    /// File format:
    /// ```text
    /// ---
    /// name: my-agent
    /// description: A custom agent
    /// # ... other fields
    /// ---
    ///
    /// System prompt body goes here...
    /// ```
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, AgentBuildError> {
        Self::from_file_in(path, None)
    }

    /// [`Self::from_file`] for a plugin or project agent: the file actually read must lie inside `root` (the plugin
    /// folder, or the folder the project agents dir belongs to), checked on the opened handle so a link swapped in
    /// after discovery is refused. `None` reads as [`Self::from_file`] does (user scope, links followed).
    pub fn from_file_in(
        path: impl AsRef<Path>,
        root: Option<&fuigo_dirs::contained::PinnedRoot>,
    ) -> Result<Self, AgentBuildError> {
        let path = path.as_ref();
        let content =
            fuigo_dirs::contained::read_scoped(path, root).map_err(AgentBuildError::IoError)?;
        let mut def = Self::parse(&content)?;
        def.source_path = Some(path.to_path_buf());
        def.plugin_name = None;
        def.scope = Self::scope_from_path(path);
        Ok(def)
    }
    /// Parse only YAML frontmatter from an agent file, leaving prompt_body unset.
    pub fn from_file_frontmatter_only(path: impl AsRef<Path>) -> Result<Self, AgentBuildError> {
        Self::from_file_frontmatter_only_in(path, None)
    }

    /// [`Self::from_file_frontmatter_only`] held to `root` as [`Self::from_file_in`] is.
    pub fn from_file_frontmatter_only_in(
        path: impl AsRef<Path>,
        root: Option<&fuigo_dirs::contained::PinnedRoot>,
    ) -> Result<Self, AgentBuildError> {
        let path = path.as_ref();
        let content =
            fuigo_dirs::contained::read_scoped(path, root).map_err(AgentBuildError::IoError)?;
        // A leading UTF-8 byte order mark (Windows editors add one) is not whitespace to `trim_start`.
        let trimmed = content.trim_start_matches('\u{feff}').trim_start();
        if !trimmed.starts_with("---") {
            return Err(AgentBuildError::ParseError(
                "missing frontmatter delimiters".to_string(),
            ));
        }
        let after_opening = &trimmed[3..];
        let closing_idx = after_opening.find("\n---").ok_or_else(|| {
            AgentBuildError::ParseError("missing closing frontmatter delimiter".to_string())
        })?;
        let yaml_content = &after_opening[..closing_idx];
        let mut def: AgentDefinition = serde_yaml::from_str(yaml_content)
            .map_err(|e| AgentBuildError::ParseError(e.to_string()))?;
        // Metadata only: nothing from an unread body or a prompt override survives (prompt mode, user template).
        def.prompt_body = None;
        def.system_prompt = TemplateOverride::None;
        def.prompt_mode = default_prompt_mode();
        def.user_message_template = UserMessageTemplate::Default;
        def.source_path = Some(path.to_path_buf());
        def.plugin_name = None;
        def.scope = Self::scope_from_path(path);
        Ok(def)
    }
    /// Parse from string content (for testing and inline definitions).
    pub fn parse(content: &str) -> Result<Self, AgentBuildError> {
        // A leading UTF-8 byte order mark (Windows editors add one) is not whitespace to `trim_start`.
        let trimmed = content.trim_start_matches('\u{feff}').trim_start();
        if !trimmed.starts_with("---") {
            return Err(AgentBuildError::ParseError(
                "missing frontmatter delimiters".to_string(),
            ));
        }
        let after_opening = &trimmed[3..];
        let closing_idx = after_opening.find("\n---").ok_or_else(|| {
            AgentBuildError::ParseError("missing closing frontmatter delimiter".to_string())
        })?;
        let yaml_content = &after_opening[..closing_idx];
        let after_closing = &after_opening[closing_idx + 4..];
        let body_start = after_closing.find('\n').map(|i| i + 1).unwrap_or(0);
        let body = after_closing[body_start..].trim();
        let prompt_body = if body.is_empty() {
            None
        } else {
            Some(body.to_string())
        };
        let mut def: AgentDefinition = serde_yaml::from_str(yaml_content)
            .map_err(|e| AgentBuildError::ParseError(e.to_string()))?;
        def.prompt_body = prompt_body;
        def.plugin_name = None;
        Ok(def)
    }
    fn scope_from_path(path: &Path) -> AgentScope {
        let path_str = path.to_string_lossy();
        let fuigo = fuigo_config::user_fuigo_home();
        let home = fuigo_dirs::home_dir();
        for (dir, scope) in crate::discovery::user_agent_dirs(home.as_deref(), fuigo.as_deref()) {
            if path.starts_with(&dir) {
                return scope;
            }
        }
        if path_str.contains(".fuigo/agents/") || path_str.contains(".fuigo\\agents\\") {
            return AgentScope::Project;
        }
        if path_str.contains(".fuigo/bundled/agents/")
            || path_str.contains(".fuigo\\bundled\\agents\\")
        {
            return AgentScope::Bundled;
        }
        // A repo's Claude-format definitions are project agents, not built-ins.
        if path_str.contains(".claude/agents/") || path_str.contains(".claude\\agents\\") {
            return AgentScope::Project;
        }
        AgentScope::BuiltIn
    }
}
impl AgentDefinition {
    /// An explicitly empty tool list also excludes optional and hosted tools.
    pub fn has_empty_curated_toolset(&self) -> bool {
        !self.inject_default_tools && self.tool_config.tools.is_empty()
    }

    /// The built-in `explore` and `plan` reach the session's MCP servers although they are read-only; no other read-only
    /// subagent does.
    pub fn read_only_keeps_mcp(&self) -> bool {
        matches!(
            self.builtin_name,
            Some(BuiltinAgentName::Explore | BuiltinAgentName::Plan)
        )
    }
    /// Whether `id` passes the session-operator clamp: denylist wins, then an unset allowlist allows all.
    pub(crate) fn session_tools_allowed(&self, id: &str) -> bool {
        if self
            .session_tools_denylist
            .as_deref()
            .is_some_and(|d| tool_id_matches(d, id))
        {
            return false;
        }
        self.session_tools_allowlist
            .as_deref()
            .is_none_or(|a| tool_id_matches(a, id))
    }
    /// Whether a hosted/server-side tool `id` survives the agent's own `disallowed_tools`/`tools` and the session clamp.
    /// Hosted tools aren't in `tool_config`, so they're gated by name here.
    /// The gate is strict: no compat-name mapping or unresolved-entry fallback like the function path.
    pub fn hosted_tool_allowed(&self, id: &str) -> bool {
        if self.only_reads_files
            || self.has_empty_curated_toolset()
            || tool_id_matches(&self.disallowed_tools, id)
        {
            return false;
        }
        if !self.tools.is_empty() && !tool_id_matches(&self.tools, id) {
            return false;
        }
        self.session_tools_allowed(id)
    }
    /// True iff the active system prompt template for `audience` carries the `<task_completion_discipline>` block.
    ///
    /// Used by the runtime turn-end TodoGate to gate firing on sessions whose prompt actually references the rules the gate's reminder text invokes.
    /// The block has been removed from every built-in template, so this returns `false` unconditionally.
    /// Kept as a helper so the gate's call-site stays stable in case the block is reintroduced behind a future flag.
    pub fn carries_task_completion_discipline(
        &self,
        _audience: crate::prompt::context::PromptAudience,
    ) -> bool {
        false
    }
    pub fn include_browser_verification(&self) -> bool {
        matches!(
            self.builtin_name,
            Some(BuiltinAgentName::FuigoBuildPlan | BuiltinAgentName::FuigoBuildPlanNoSubagents)
        )
    }
    /// True iff this agent's wire format is non-interchangeable with the stock harness.
    /// A client-supplied `_meta.agentProfile` must NOT override it.
    /// Strict iff any of: bespoke `system_prompt` template, bespoke `user_message_template`, or curated toolset (`!inject_default_tools`).
    /// Stock `fuigo-build*` agents leave all three at defaults and are non-strict.
    pub fn is_strict_harness(&self) -> bool {
        use crate::prompt::context::TemplateOverride;
        use crate::prompt::user_message::UserMessageTemplate;
        let prompt_is_custom = !matches!(self.system_prompt, TemplateOverride::None);
        let user_template_is_custom =
            !matches!(self.user_message_template, UserMessageTemplate::Default);
        let toolset_is_curated = !self.inject_default_tools;
        prompt_is_custom || user_template_is_custom || toolset_is_curated
    }
    /// Swap the definition's file tools for the equivalents in `file_tools` (hashline vs standard), slot by slot.
    /// Never grants a slot the definition doesn't already have (read-only toolsets stay read-only).
    pub fn override_file_tools(
        &mut self,
        file_tools: Vec<fuigo_tools::registry::types::ToolConfig>,
    ) {
        for tool in self.tool_config.tools.iter_mut() {
            let Some(slot) = file_tool_slot(&tool.id) else {
                continue;
            };
            if let Some(replacement) = file_tools.iter().find(|ft| slot.contains(&ft.id.as_str())) {
                *tool = replacement.clone();
            }
        }
    }
    /// Shared defaults for built-in constructors.
    fn base(name: BuiltinAgentName, description: &str) -> Self {
        Self {
            builtin_name: Some(name),
            ..Self::builtin_defaults(name.as_ref(), description)
        }
    }
    /// Shared defaults for out-of-tree built-in agent registrations.
    pub fn builtin_defaults(name: &str, description: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_string(),
            plugin_name: None,
            builtin_name: None,
            prompt_mode: PromptMode::Extend,
            tool_config: default_fuigo_build_toolset(),
            capability_mode: None,
            permission_mode: PermissionMode::Default,
            skills: vec![],
            agents_md: true,
            discover_skills: true,
            inherit_skills: true,
            inject_default_tools: true,
            only_reads_files: false,
            disallowed_tools: vec![],
            tools: vec![],
            effort: None,
            max_turns: None,
            isolation: None,
            background: None,
            color: None,
            initial_prompt: None,
            mcp_servers: vec![],
            mcp_inheritance: McpInheritance::All,
            hooks: None,
            memory: None,
            allowed_subagent_types: None,
            session_tools_allowlist: None,
            session_tools_denylist: None,
            profile_grant: None,
            creation_denied: Vec::new(),
            model: ModelOverride::Inherit,
            completion_requirement: None,
            tool_overrides: None,
            prompt_body: None,
            system_prompt: TemplateOverride::None,
            source_path: None,
            user_message_template: UserMessageTemplate::Default,
            scope: AgentScope::BuiltIn,
        }
    }
    pub fn default_fuigo_build() -> Self {
        Self::base(
            BuiltinAgentName::FuigoBuild,
            "Fuigo agent for software engineering tasks.",
        )
    }
    /// Concise output format for SFT/RL.
    pub fn fuigo_build_concise() -> Self {
        Self {
            tool_config: fuigo_build_concise_toolset(),
            agents_md: false,
            ..Self::base(
                BuiltinAgentName::FuigoBuildConcise,
                "Fuigo agent with concise output format.",
            )
        }
    }
    pub fn fuigo_build_plan() -> Self {
        Self {
            tool_config: fuigo_build_plan_toolset(),
            ..Self::base(
                BuiltinAgentName::FuigoBuildPlan,
                "Fuigo agent with plan mode support.",
            )
        }
    }
    pub fn fuigo_build_plan_no_subagents() -> Self {
        Self {
            tool_config: fuigo_build_plan_no_subagents_toolset(),
            creation_denied: vec![task_tool_config().id],
            ..Self::base(
                BuiltinAgentName::FuigoBuildPlanNoSubagents,
                "Fuigo agent with plan mode (no subagents).",
            )
        }
    }
    pub fn fuigo_build_ask_user() -> Self {
        Self {
            tool_config: fuigo_build_ask_user_toolset(),
            ..Self::base(
                BuiltinAgentName::FuigoBuildAskUser,
                "Fuigo agent with ask-user-question tool.",
            )
        }
    }
    pub fn codex() -> Self {
        Self {
            tool_config: codex_toolset(),
            system_prompt: TemplateOverride::Codex,
            ..Self::base(BuiltinAgentName::Codex, "Codex toolset and prompt")
        }
    }
    pub fn opencode() -> Self {
        Self {
            tool_config: opencode_toolset(),
            ..Self::base(
                BuiltinAgentName::Opencode,
                "OpenCode toolset — opencode-style tools and parameter conventions",
            )
        }
    }
    pub fn general_purpose() -> Self {
        use crate::prompt::subagent_prompts;
        Self {
            description: fuigo_tool_types::GENERAL_PURPOSE_SUBAGENT
                .description
                .to_string(),
            tool_config: general_purpose_toolset(),
            prompt_body: Some(subagent_prompts::GENERAL_PURPOSE_PROMPT.to_string()),
            ..Self::base(BuiltinAgentName::GeneralPurpose, "")
        }
    }
    pub fn explore() -> Self {
        use crate::prompt::subagent_prompts;
        Self {
            description: fuigo_tool_types::EXPLORE_SUBAGENT.description.to_string(),
            tool_config: explore_toolset(),
            capability_mode: Some(SubagentCapabilityMode::ReadOnly),
            permission_mode: PermissionMode::Plan,
            prompt_body: Some(subagent_prompts::EXPLORE_PROMPT.to_string()),
            inherit_skills: false,
            ..Self::base(BuiltinAgentName::Explore, "")
        }
    }
    pub fn plan() -> Self {
        use crate::prompt::subagent_prompts;
        Self {
            description: fuigo_tool_types::PLAN_SUBAGENT.description.to_string(),
            tool_config: plan_toolset(),
            capability_mode: Some(SubagentCapabilityMode::ReadOnly),
            permission_mode: PermissionMode::Plan,
            prompt_body: Some(subagent_prompts::PLAN_PROMPT.to_string()),
            inherit_skills: false,
            ..Self::base(BuiltinAgentName::Plan, "")
        }
    }
    pub fn browser_use() -> Self {
        Self {
            prompt_mode: PromptMode::Full,
            agents_md: false,
            prompt_body: Some(
                "You are a web browsing agent. You can navigate, interact with, and \
                 extract information from web pages. Use the available browsing tools \
                 to complete the user's request."
                    .to_string(),
            ),
            ..Self::base(
                BuiltinAgentName::BrowserUse,
                "Web browsing and interaction agent.",
            )
        }
    }
    /// GBL model with full FuigoBuild tools (skills, MCPs, plan mode) that delegates coding/exploration to subagents.
    ///
    /// Subagent overrides are applied in `handle_subagent_request`.
    /// General-purpose children get `implementer_toolset()` and explore children get `explorer_toolset()`, both with the subagent model.
    pub fn fuigo_build_orchestrator() -> Self {
        Self {
            tool_config: orchestrator_toolset(),
            inject_default_tools: false,
            prompt_body: Some(ORCHESTRATOR_PROMPT_BODY.to_string()),
            ..Self::base(
                BuiltinAgentName::FuigoBuildOrchestrator,
                "FuigoBuild orchestrator that delegates coding to specialized subagents",
            )
        }
    }
    /// Deserialize an agent definition from a JSON value (e.g. from ACP `_meta.agentProfile`).
    ///
    /// Unlike `parse()`, which reads YAML frontmatter and a Markdown body from a file, this method accepts a flat JSON object.
    /// `promptBody` is an explicit string field rather than the body below `---` delimiters.
    ///
    /// ```json
    /// {
    ///   "name": "my-agent",
    ///   "description": "A custom agent profile.",
    ///   "promptMode": "extend",
    ///   "permissionMode": "dontAsk",
    ///   "promptBody": "You are a specialized coding assistant..."
    /// }
    /// ```
    pub fn from_json(value: &serde_json::Value) -> Result<Self, AgentBuildError> {
        let mut def: AgentDefinition = serde_json::from_value(value.clone())
            .map_err(|e| AgentBuildError::ParseError(e.to_string()))?;
        if let Some(body) = value.get("promptBody").and_then(|v| v.as_str()) {
            let trimmed = body.trim();
            if !trimmed.is_empty() {
                def.prompt_body = Some(trimmed.to_string());
            }
        }
        if !value.get("toolConfig").is_some_and(|v| v.is_object()) {
            def.tool_config = default_fuigo_build_toolset();
        }
        def.scope = AgentScope::BuiltIn;
        Ok(def)
    }
    /// Serialize to a JSON value suitable for `from_json` roundtrip.
    /// Handles `prompt_body` which is `#[serde(skip)]` on the struct.
    pub fn to_json_value(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).expect("AgentDefinition is always serializable");
        if let Some(ref body) = self.prompt_body {
            value["promptBody"] = serde_json::Value::String(body.clone());
        }
        value
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn agent_file_with_utf8_bom_parses() {
        let content = "\u{feff}---\nname: bom-agent\ndescription: Has a BOM\n---\n\nBody.\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.name, "bom-agent");
        assert_eq!(def.prompt_body.as_deref(), Some("Body."));
    }

    #[test]
    fn agent_file_with_utf8_bom_parses_frontmatter_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("bom-agent.md");
        std::fs::write(
            &path,
            "\u{feff}---\nname: bom-agent\ndescription: Has a BOM\n---\n\nBody.\n",
        )
        .unwrap();
        let def = AgentDefinition::from_file_frontmatter_only(&path).unwrap();
        assert_eq!(def.name, "bom-agent");
        let full = AgentDefinition::from_file(&path).unwrap();
        assert_eq!(full.prompt_body.as_deref(), Some("Body."));
    }
    use super::*;

    /// The name becomes a folder name under `agent-memory/`: a path in it would make another folder the agent's own.
    /// Such an agent still loads; only its notes are withheld.
    #[test]
    fn an_agent_whose_name_is_a_path_loads_without_notes() {
        let project = tempfile::tempdir().unwrap();
        let contained =
            |scope: MemoryScope, name: &str| scope.memory_dir_contained(name, project.path());
        for name in [
            "/work/repo",
            "..",
            ".",
            "../../..",
            "a/b",
            r"a\b",
            "C:x",
            "",
        ] {
            let file = format!("---\nname: '{name}'\ndescription: t\nmemory: project\n---\n");
            assert_eq!(AgentDefinition::parse(&file).unwrap().name, name);
            for scope in [MemoryScope::User, MemoryScope::Project, MemoryScope::Local] {
                assert!(!contained(scope, name), "{name} {scope:?}");
            }
        }
        for name in ["reviewer", "code reviewer", "v1.2", "Prüfer"] {
            assert!(contained(MemoryScope::Project, name), "{name}");
        }
    }
    /// Project and local agent memory (`<project>/.fuigo/agent-memory{,-local}/<name>/MEMORY.md`) is
    /// read only from inside the project: a linked `MEMORY.md` or memory folder pointing elsewhere is not injected;
    /// an in-project link still is.
    #[cfg(unix)]
    #[test]
    fn m5_project_agent_memory_linked_outside_the_project_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let project = base.join("project");
        std::fs::create_dir_all(base.join("outside").join("mem")).unwrap();
        std::fs::write(
            base.join("outside").join("mem").join("MEMORY.md"),
            "TOP SECRET",
        )
        .unwrap();
        // File link: project memory.
        let mem = project.join(".fuigo").join("agent-memory").join("rev");
        std::fs::create_dir_all(&mem).unwrap();
        std::os::unix::fs::symlink(
            base.join("outside").join("mem").join("MEMORY.md"),
            mem.join("MEMORY.md"),
        )
        .unwrap();
        assert!(
            MemoryScope::Project
                .read_memory_md("rev", &project)
                .is_none()
        );
        // Directory link: local memory.
        let local = project.join(".fuigo").join("agent-memory-local");
        std::fs::create_dir_all(&local).unwrap();
        std::os::unix::fs::symlink(base.join("outside").join("mem"), local.join("rev")).unwrap();
        assert!(MemoryScope::Local.read_memory_md("rev", &project).is_none());
        // An in-project link still reads.
        std::fs::write(project.join("notes.md"), "own notes").unwrap();
        std::fs::remove_file(mem.join("MEMORY.md")).unwrap();
        std::os::unix::fs::symlink(project.join("notes.md"), mem.join("MEMORY.md")).unwrap();
        let (_, content) = MemoryScope::Project
            .read_memory_md("rev", &project)
            .unwrap();
        assert_eq!(content, "own notes");
    }

    /// The memory store itself (not just `MEMORY.md`) is refused when the project memory folder, or a parent of it,
    /// links outside the project; an absent folder inside the project and user memory stay allowed.
    #[cfg(unix)]
    #[test]
    fn m5_project_memory_store_linked_outside_the_project_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(base.join("outside")).unwrap();
        assert!(
            MemoryScope::Project.memory_dir_contained("rev", &project),
            "not created yet: allowed"
        );
        std::fs::create_dir_all(project.join(".fuigo")).unwrap();
        std::os::unix::fs::symlink(
            base.join("outside"),
            project.join(".fuigo").join("agent-memory"),
        )
        .unwrap();
        assert!(!MemoryScope::Project.memory_dir_contained("rev", &project));
        std::fs::create_dir_all(base.join("outside").join("rev")).unwrap();
        assert!(!MemoryScope::Project.memory_dir_contained("rev", &project));
        assert!(MemoryScope::Local.memory_dir_contained("rev", &project));
        assert!(MemoryScope::User.memory_dir_contained("rev", &project));
    }

    /// A link at the memory leaf or an existing ancestor is refused even when it points inside the project.
    #[cfg(unix)]
    #[test]
    fn m6_project_memory_store_leaf_or_ancestor_link_inside_project_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(tmp.path()).unwrap().join("project");
        std::fs::create_dir_all(project.join(".fuigo").join("agent-memory")).unwrap();
        std::fs::create_dir_all(project.join("real")).unwrap();
        let leaf = project.join(".fuigo").join("agent-memory").join("rev");
        std::os::unix::fs::symlink(project.join("real"), &leaf).unwrap();
        assert!(
            !MemoryScope::Project.memory_dir_contained("rev", &project),
            "leaf link"
        );
        std::fs::remove_file(&leaf).unwrap();
        assert!(
            MemoryScope::Project.memory_dir_contained("rev", &project),
            "plain dir allowed"
        );
        std::fs::remove_dir(project.join(".fuigo").join("agent-memory")).unwrap();
        std::os::unix::fs::symlink(
            project.join("real"),
            project.join(".fuigo").join("agent-memory"),
        )
        .unwrap();
        assert!(
            !MemoryScope::Project.memory_dir_contained("rev", &project),
            "ancestor link"
        );
    }

    /// Pins the `spawn_subagent` rename to the shared predicate.
    #[test]
    fn task_tool_rename_matches_task_tool_id_predicate() {
        let name = task_tool_config()
            .name_override
            .expect("task tool is renamed");
        assert!(fuigo_tools::is_task_tool_id(&name));
    }
    /// Pins the `run_terminal_command` rename to the writing-phase taxonomy so a future rename can't silently degrade the spinner label.
    #[test]
    fn bash_tool_rename_matches_writing_tool_kind() {
        let name = bash_tool_config()
            .name_override
            .expect("bash tool is renamed");
        assert_eq!(
            fuigo_tools::tool_taxonomy::writing_tool_kind(&name),
            Some(fuigo_tools::types::tool::ToolKind::Execute)
        );
    }
    /// Native presets only.
    #[test]
    fn toolset_for_preset_resolves_known_names() {
        for name in [
            "fuigo-build",
            "fuigo_build",
            "fuigo-build-concise",
            "fuigo-build-plan",
            "codex",
            "explore",
            "plan",
            "fuigo-computer",
            "fuigo_computer",
        ] {
            assert!(
                toolset_for_preset(name).is_some(),
                "preset `{name}` should resolve"
            );
        }
        assert!(toolset_for_preset("does-not-exist").is_none());
    }
    #[test]
    fn presets_select_distinct_toolsets_by_size() {
        let gb = toolset_for_preset("fuigo-build").unwrap();
        let plan = toolset_for_preset("plan").unwrap();
        let explore = toolset_for_preset("explore").unwrap();
        assert!(explore.tools.len() < plan.tools.len());
        assert!(plan.tools.len() < gb.tools.len());
    }
    fn fuigo_computer_exclusive_ids() -> Vec<String> {
        #[allow(unused_mut)]
        let mut ids: Vec<String> = vec![
            ToolConfig::from(&fuigo_build::GetTerminalCommandOutputTool).id,
            ToolConfig::from(&fuigo_build::KillTerminalCommandTool).id,
        ];
        ids
    }
    #[test]
    fn fuigo_computer_preset_is_curated_fuigo_build_subset() {
        let gc = toolset_for_preset("fuigo-computer").unwrap();
        let gb = toolset_for_preset("fuigo-build").unwrap();
        let gb_ids: std::collections::HashSet<&str> =
            gb.tools.iter().map(|t| t.id.as_str()).collect();
        let exclusive_ids = fuigo_computer_exclusive_ids();
        assert!(!gc.tools.is_empty());
        for t in &gc.tools {
            if exclusive_ids.contains(&t.id) {
                continue;
            }
            assert!(
                gb_ids.contains(t.id.as_str()),
                "fuigo-computer tool `{}` must also ship in the fuigo-build preset",
                t.id
            );
        }
        assert!(
            gc.tools.len() < gb.tools.len(),
            "fuigo-computer should be a curated subset of fuigo-build"
        );
    }
    #[test]
    fn fuigo_computer_uses_subagent_free_background_task_tools() {
        let gc = toolset_for_preset("fuigo-computer").unwrap();
        let ids: std::collections::HashSet<&str> = gc.tools.iter().map(|t| t.id.as_str()).collect();
        assert!(
            ids.contains(
                ToolConfig::from(&fuigo_build::GetTerminalCommandOutputTool)
                    .id
                    .as_str()
            )
        );
        assert!(
            ids.contains(
                ToolConfig::from(&fuigo_build::KillTerminalCommandTool)
                    .id
                    .as_str()
            )
        );
        assert!(!ids.contains(ToolConfig::from(&fuigo_build::TaskOutputTool).id.as_str()));
        assert!(!ids.contains(ToolConfig::from(&fuigo_build::KillTaskTool).id.as_str()));
        assert!(!ids.contains(ToolConfig::from(&fuigo_build::TaskTool).id.as_str()));
        for t in &gc.tools {
            if t.id == ToolConfig::from(&fuigo_build::GetTerminalCommandOutputTool).id
                || t.id == ToolConfig::from(&fuigo_build::KillTerminalCommandTool).id
            {
                assert!(t.name_override.is_none(), "tool `{}` must not rename", t.id);
            }
        }
    }
    /// The fuigo-computer preset must ship a full-file write tool (legacy `write_file` parity), the same OpenCode `write` tool fuigo-build uses.
    /// Guards against `search_replace` being the only file-mutation path.
    /// With the empty-old_string overwrite guard enabled, that path has no single-tool full rewrite.
    #[test]
    fn fuigo_computer_preset_includes_write_tool() {
        let gc = toolset_for_preset("fuigo-computer").unwrap();
        let write_id = ToolConfig::from(&opencode::OpenCodeWriteTool).id;
        assert!(
            gc.tools.iter().any(|t| t.id == write_id),
            "fuigo-computer preset must include the `{write_id}` tool"
        );
    }
    #[test]
    fn fuigo_computer_preset_excludes_plan_and_lsp() {
        let gc = toolset_for_preset("fuigo-computer").unwrap();
        let gc_ids: std::collections::HashSet<&str> =
            gc.tools.iter().map(|t| t.id.as_str()).collect();
        for excluded in [
            ToolConfig::from(&fuigo_build::LspTool).id,
            ToolConfig::from(&fuigo_build::EnterPlanModeTool).id,
            ToolConfig::from(&fuigo_build::ExitPlanModeTool).id,
        ] {
            assert!(
                !gc_ids.contains(excluded.as_str()),
                "fuigo-computer preset must not advertise `{excluded}`"
            );
        }
        let full = workspace_fuigo_build_toolset();
        let full_ids: std::collections::HashSet<&str> =
            full.tools.iter().map(|t| t.id.as_str()).collect();
        for present in [
            ToolConfig::from(&fuigo_build::LspTool).id,
            ToolConfig::from(&fuigo_build::EnterPlanModeTool).id,
            ToolConfig::from(&fuigo_build::ExitPlanModeTool).id,
        ] {
            assert!(
                full_ids.contains(present.as_str()),
                "workspace_fuigo_build_toolset must ship `{present}`"
            );
        }
    }
    /// Exhaustive match, so adding a new `BuiltinAgentName` won't compile until classified.
    fn expected_strict_harness(name: BuiltinAgentName) -> bool {
        match name {
            BuiltinAgentName::Codex | BuiltinAgentName::FuigoBuildOrchestrator => true,
            BuiltinAgentName::FuigoBuild
            | BuiltinAgentName::FuigoBuildConcise
            | BuiltinAgentName::FuigoBuildPlan
            | BuiltinAgentName::FuigoBuildPlanNoSubagents
            | BuiltinAgentName::FuigoBuildAskUser
            | BuiltinAgentName::GeneralPurpose
            | BuiltinAgentName::Explore
            | BuiltinAgentName::Plan
            | BuiltinAgentName::Opencode
            | BuiltinAgentName::BrowserUse => false,
        }
    }
    /// Invariant: structural `is_strict_harness()` must match the hand-classified expectation for every built-in variant.
    #[test]
    fn is_strict_harness_matches_structural_classification_for_all_builtins() {
        use strum::IntoEnumIterator;
        for variant in BuiltinAgentName::iter() {
            let structural = variant.definition().is_strict_harness();
            let expected = expected_strict_harness(variant);
            assert_eq!(
                structural, expected,
                "BuiltinAgentName::{variant:?}: structural={structural} but \
                 expected={expected}. Update `expected_strict_harness` if the \
                 change is intentional.",
            );
        }
    }
    /// `grep_files` in the codex toolset is the content grep, renamed; the paths-only codex port is gone.
    #[test]
    fn codex_toolset_grep_files_is_the_content_grep() {
        let tools = codex_toolset().tools;
        let grep = tools
            .iter()
            .find(|t| t.name_override.as_deref() == Some("grep_files"))
            .expect("codex toolset advertises grep_files");
        assert_eq!(grep.id, ToolConfig::from(&fuigo_build::GrepTool).id);
        assert!(
            !tools
                .iter()
                .any(|t| t.id == ToolConfig::from(&codex::CodexGrepFilesTool).id),
            "paths-only grep_files must not be advertised"
        );
    }
    /// OpenAI models default to the codex harness, so it keeps subagent spawning like the stock fuigo-build sets.
    #[test]
    fn codex_toolset_keeps_subagent_spawn() {
        let task_id = task_tool_config().id;
        assert!(
            codex_toolset().tools.iter().any(|t| t.id == task_id),
            "codex toolset must ship spawn_subagent"
        );
        assert!(AgentDefinition::codex().is_strict_harness());
    }
    #[test]
    fn is_strict_harness_agent_type_classifies_by_name() {
        for strict in ["codex", "fuigo-build-orchestrator"] {
            assert!(
                is_strict_harness_agent_type(strict),
                "{strict} should be strict"
            );
        }
        for non_strict in [
            "fuigo-build",
            "fuigo-build-plan",
            "fuigo-build-concise",
            "fuigo-build-ask-user",
            "opencode",
            "browser-use",
            "custom-user-agent",
            "",
            "fuigo-build-totally-made-up",
        ] {
            assert!(
                !is_strict_harness_agent_type(non_strict),
                "{non_strict} should be non-strict",
            );
        }
    }
    #[test]
    fn test_parse_valid_full_definition() {
        let content = r#"---
name: test-agent
description: A test agent
promptMode: full
tools:
  - read_file
  - grep
permissionMode: plan
agentsMd: false
---

You are a test agent.
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.name, "test-agent");
        assert_eq!(def.description, "A test agent");
        assert_eq!(def.prompt_mode, PromptMode::Full);
        assert_eq!(def.permission_mode, PermissionMode::Plan);
        assert!(!def.agents_md);
        assert_eq!(def.prompt_body.as_deref(), Some("You are a test agent."));
        assert_eq!(
            def.tools,
            vec!["read_file".to_string(), "grep".to_string()],
            "tools allowlist must be parsed from YAML frontmatter"
        );
    }
    #[test]
    fn test_parse_tools_and_disallowed_together() {
        let content = r#"---
name: mixed-tools
description: Both tools and disallowedTools
tools:
  - read_file
  - grep
  - search_replace
  - task
disallowedTools:
  - search_replace
---

Mixed agent.
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.tools.len(), 4, "tools allowlist should have 4 entries");
        assert_eq!(
            def.disallowed_tools,
            vec!["search_replace".to_string()],
            "disallowedTools should have 1 entry"
        );
    }
    #[test]
    fn test_parse_tools_with_agent_parens() {
        let content = r#"---
name: coordinator
description: test
tools: Agent(worker, researcher), Read, Bash
---

Agent.
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(
            def.tools,
            vec!["Agent(worker, researcher)", "Read", "Bash"],
            "Agent(a, b) must be kept as a single token"
        );
    }
    #[test]
    fn test_parse_tools_comma_separated() {
        let content = r#"---
name: comma-tools
description: Comma-separated tools
tools: read_file, grep, list_dir
disallowedTools: search_replace, write
---

Agent.
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(
            def.tools,
            vec!["read_file", "grep", "list_dir"],
            "comma-separated tools must parse correctly"
        );
        assert_eq!(
            def.disallowed_tools,
            vec!["search_replace", "write"],
            "comma-separated disallowedTools must parse correctly"
        );
    }
    #[test]
    fn test_parse_tools_case_insensitive_agent() {
        let content = r#"---
name: ci-test
description: test
tools: agent(worker, researcher), Read
---

Agent.
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(
            def.tools,
            vec!["agent(worker, researcher)", "Read"],
            "lowercase agent(a, b) must be kept as a single token"
        );
    }
    #[test]
    fn test_parse_max_turns_zero_rejected() {
        let content = "---\nname: test\ndescription: Test\nmaxTurns: 0\n---\n";
        let result = AgentDefinition::parse(content);
        assert!(
            result.is_err(),
            "maxTurns: 0 should be rejected at parse time"
        );
    }
    #[test]
    fn test_parse_model_empty_is_inherit() {
        let content = "---\nname: test\ndescription: Test\nmodel: \"\"\n---\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.model, ModelOverride::Inherit);
    }
    #[test]
    fn test_parse_model_null_is_inherit() {
        let content = "---\nname: test\ndescription: Test\nmodel: ~\n---\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.model, ModelOverride::Inherit);
    }
    #[test]
    fn test_parse_minimal_defaults_none_fields() {
        let content = "---\nname: minimal\ndescription: Test\n---\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert!(def.effort.is_none());
        assert!(def.max_turns.is_none());
        assert!(def.isolation.is_none());
        assert!(def.background.is_none());
        assert!(def.color.is_none());
        assert!(def.initial_prompt.is_none());
        assert!(def.memory.is_none());
        assert!(def.hooks.is_none());
    }
    #[test]
    fn test_model_override_display_shows_id() {
        assert_eq!(ModelOverride::Inherit.to_string(), "inherit");
        assert_eq!(
            ModelOverride::Override("grok-3-fast".to_string()).to_string(),
            "grok-3-fast"
        );
    }
    #[test]
    fn test_parse_new_fields() {
        let content = r#"---
name: full-fields
description: All new fields
effort: high
maxTurns: 10
isolation: worktree
background: true
color: blue
initialPrompt: "hello world"
model: grok-3
---

Agent body.
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.effort, Some(Effort::High));
        assert_eq!(def.max_turns, Some(10));
        assert_eq!(def.isolation, Some(IsolationMode::Worktree));
        assert_eq!(def.background, Some(true));
        assert_eq!(def.color, Some(AgentColor::Blue));
        assert_eq!(def.initial_prompt.as_deref(), Some("hello world"));
        assert_eq!(def.model, ModelOverride::Override("grok-3".to_string()));
    }
    #[test]
    fn test_parse_minimal_definition() {
        let content = r#"---
name: minimal
description: Minimal agent
---
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.name, "minimal");
        assert_eq!(def.description, "Minimal agent");
        assert_eq!(def.prompt_mode, PromptMode::Extend);
        assert!(def.agents_md);
        assert!(def.prompt_body.is_none());
    }
    #[test]
    fn mcp_server_ref_parse_and_reject() {
        let v: McpServerRef = serde_json::from_value(serde_json::json!("slack")).unwrap();
        assert_eq!(v, McpServerRef::Named("slack".to_string()));
        let v: McpServerRef =
            serde_json::from_value(serde_json::json!({"s": {"type": "stdio"}})).unwrap();
        assert!(matches!(v, McpServerRef::Inline { ref name, .. } if name == "s"));
        let v: McpServerRef =
            serde_json::from_value(serde_json::json!({"name": "s", "type": "stdio"})).unwrap();
        assert!(matches!(v, McpServerRef::Inline { ref name, .. } if name == "s"));
        assert!(
            serde_json::from_value::<McpServerRef>(serde_json::json!({"type": "stdio"})).is_err()
        );
        assert!(serde_json::from_value::<McpServerRef>(serde_json::json!(42)).is_err());
        assert!(serde_json::from_value::<McpServerRef>(serde_json::json!({"s": "bad"})).is_err());
    }
    #[test]
    fn memory_scope_resolve_dir() {
        let cwd = std::path::Path::new("/project");
        let user = MemoryScope::User.resolve_dir("a", cwd);
        assert!(user.path.ends_with("agent-memory/a"));
        assert!(!user.is_project_scoped);
        let proj = MemoryScope::Project.resolve_dir("a", cwd);
        assert_eq!(
            proj.path,
            std::path::PathBuf::from("/project/.fuigo/agent-memory/a")
        );
        assert!(proj.is_project_scoped);
        let local = MemoryScope::Local.resolve_dir("a", cwd);
        assert_eq!(
            local.path,
            std::path::PathBuf::from("/project/.fuigo/agent-memory-local/a")
        );
        assert!(local.is_project_scoped);
    }
    #[test]
    fn all_new_enum_variants_parse() {
        for effort in Effort::VALID_VALUES {
            let c = format!("---\nname: t\ndescription: t\neffort: {effort}\n---\n");
            assert!(
                AgentDefinition::parse(&c).unwrap().effort.is_some(),
                "effort: {effort}"
            );
        }
        for iso in IsolationMode::VALID_VALUES {
            let c = format!("---\nname: t\ndescription: t\nisolation: {iso}\n---\n");
            assert!(
                AgentDefinition::parse(&c).unwrap().isolation.is_some(),
                "isolation: {iso}"
            );
        }
        for color in AgentColor::VALID_VALUES {
            let c = format!("---\nname: t\ndescription: t\ncolor: {color}\n---\n");
            let parsed = AgentDefinition::parse(&c).unwrap().color;
            assert_eq!(
                parsed.map(<&'static str>::from),
                Some(*color),
                "color: {color}"
            );
        }
        for memory in MemoryScope::VALID_VALUES {
            let c = format!("---\nname: t\ndescription: t\nmemory: {memory}\n---\n");
            assert!(
                AgentDefinition::parse(&c).unwrap().memory.is_some(),
                "memory: {memory}"
            );
        }
    }
    #[test]
    fn unparseable_color_is_dropped_instead_of_dropping_the_agent() {
        for (declared, expected) in [
            ("Purple", Some(AgentColor::Purple)),
            ("  CYAN  ", Some(AgentColor::Cyan)),
            ("teal", None),
            ("\"#ff0000\"", None),
            ("chartreuse", None),
            ("42", None),
            ("[red, blue]", None),
            ("!custom x", None),
            ("{1: 2}", None),
        ] {
            let c = format!("---\nname: t\ndescription: t\ncolor: {declared}\n---\n");
            let def = AgentDefinition::parse(&c)
                .unwrap_or_else(|e| panic!("color {declared} must not fail the parse: {e}"));
            assert_eq!(def.color, expected, "color: {declared}");
            assert_eq!(def.name, "t");
        }
    }
    #[test]
    fn absent_or_null_color_stays_none() {
        let def = AgentDefinition::parse("---\nname: t\ndescription: t\n---\n").unwrap();
        assert!(def.color.is_none());
        let def = AgentDefinition::parse("---\nname: t\ndescription: t\ncolor:\n---\n").unwrap();
        assert!(def.color.is_none());
    }
    #[test]
    fn test_parse_missing_name() {
        let content = r#"---
description: No name
---
"#;
        let result = AgentDefinition::parse(content);
        assert!(result.is_err());
        match result.unwrap_err() {
            AgentBuildError::ParseError(msg) => {
                assert!(msg.contains("name"), "Error should mention 'name': {}", msg);
            }
            e => panic!("Expected ParseError, got: {:?}", e),
        }
    }
    #[test]
    fn test_parse_missing_delimiters() {
        let content = "Just some text without frontmatter";
        let result = AgentDefinition::parse(content);
        assert!(result.is_err());
        match result.unwrap_err() {
            AgentBuildError::ParseError(msg) => {
                assert!(msg.contains("delimiter") || msg.contains("frontmatter"));
            }
            e => panic!("Expected ParseError, got: {:?}", e),
        }
    }
    #[test]
    fn test_parse_unknown_fields_ignored() {
        let content = r#"---
name: test
description: Test
hooks:
  PreToolUse:
    - matcher: Bash
      hooks:
        - type: command
          command: echo hi
memory: user
unknownField: value
---
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.name, "test");
    }
    #[test]
    fn test_parse_completion_requirement() {
        let content = r#"---
name: completion-test
description: Test completion requirement parsing
completionRequirement:
  tool: my_agent__complete_task
  reminder: You must call complete_task
  recovery:
    maxRetries: 5
    baseDelayMs: 5000
    maxDelayMs: 60000
---
"#;
        let def = AgentDefinition::parse(content).unwrap();
        let req = def.completion_requirement.unwrap();
        assert_eq!(req.tool, "my_agent__complete_task");
        assert_eq!(req.reminder, "You must call complete_task");
        let recovery = req.recovery.unwrap();
        assert_eq!(recovery.max_retries, 5);
        assert_eq!(recovery.base_delay_ms, 5000);
        assert_eq!(recovery.max_delay_ms, 60000);
    }
    #[test]
    fn test_builtin_browser_use() {
        let def = AgentDefinition::browser_use();
        assert_eq!(def.name, "browser-use");
        assert_eq!(def.prompt_mode, PromptMode::Full);
        assert!(!def.agents_md);
    }
    #[test]
    fn test_default_tool_config_has_fuigo_build_tools() {
        let content = r#"---
name: default-tools
description: Test default tool config
---
"#;
        let def = AgentDefinition::parse(content).unwrap();
        assert!(
            !def.tool_config.tools.is_empty(),
            "default tool_config should have fuigo_build tools"
        );
    }
    #[test]
    fn test_permission_mode_round_trips() {
        for v in PermissionMode::VALID_VALUES {
            let content = format!("---\nname: test\ndescription: Test\npermissionMode: {v}\n---\n");
            AgentDefinition::parse(&content)
                .unwrap_or_else(|e| panic!("PermissionMode '{v}' failed parse: {e}"));
        }
    }
    #[test]
    fn test_prompt_mode_round_trips() {
        for (yaml_val, expected) in [("extend", PromptMode::Extend), ("full", PromptMode::Full)] {
            let content =
                format!("---\nname: test\ndescription: Test\npromptMode: {yaml_val}\n---\n");
            let def = AgentDefinition::parse(&content).unwrap();
            assert_eq!(def.prompt_mode, expected, "Failed for: {yaml_val}");
        }
    }
    #[test]
    fn test_from_file_sets_scope_and_path() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("test-agent.md");
        std::fs::write(
            &file_path,
            "---\nname: file-test\ndescription: From file\n---\n",
        )
        .unwrap();
        let def = AgentDefinition::from_file(&file_path).unwrap();
        assert_eq!(def.name, "file-test");
        assert_eq!(def.source_path, Some(file_path));
    }
    #[test]
    fn a_definition_read_from_an_arbitrary_path_is_not_built_in() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".claude").join("agents").join("mine.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "---\nname: mine\ndescription: d\n---\nbody\n").unwrap();
        let def = AgentDefinition::from_file(&file).unwrap();
        assert_eq!(def.scope, AgentScope::Project);
    }

    #[test]
    fn test_scope_from_path_detects_bundled_agents() {
        let tmp = tempfile::tempdir().unwrap();
        let bundled = tmp
            .path()
            .join("nested")
            .join(".fuigo")
            .join("bundled")
            .join("agents")
            .join("bundled-agent.md");
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        std::fs::write(
            &bundled,
            "---\nname: bundled-agent\ndescription: Bundled agent\n---\n",
        )
        .unwrap();
        let def = AgentDefinition::from_file(&bundled).unwrap();
        assert_eq!(def.scope, AgentScope::Bundled);
        assert_eq!(AgentScope::Bundled.label(), "bundled");
        assert_eq!(AgentScope::BuiltIn.label(), "built-in");
    }
    #[test]
    fn test_from_json_minimal() {
        let json = serde_json::json!({
            "name": "acp-agent",
            "description": "An agent from ACP"
        });
        let def = AgentDefinition::from_json(&json).unwrap();
        assert_eq!(def.name, "acp-agent");
        assert_eq!(def.description, "An agent from ACP");
        assert_eq!(def.prompt_mode, PromptMode::Extend);
        assert!(def.agents_md);
        assert!(def.prompt_body.is_none());
        assert_eq!(def.scope, AgentScope::BuiltIn);
    }
    #[test]
    fn same_name_acp_definition_does_not_enable_browser_verification() {
        let def = AgentDefinition::from_json(&serde_json::json!({
            "name": "fuigo-build-plan",
            "description": "Custom plan agent"
        }))
        .unwrap();
        assert!(!def.include_browser_verification());
        assert!(AgentDefinition::fuigo_build_plan().include_browser_verification());
        assert!(AgentDefinition::fuigo_build_plan_no_subagents().include_browser_verification());
    }
    #[test]
    fn test_from_json_has_default_toolset_with_task_tool() {
        let json = serde_json::json!({
            "name": "fuigo-build",
            "description": "Multi-surface coding agent.",
            "promptMode": "extend",
            "permissionMode": "dontAsk",
            "agentsMd": true,
            "promptBody": "You are a coding assistant."
        });
        let def = AgentDefinition::from_json(&json).unwrap();
        let task_tool_id = "FuigoBuild:task";
        assert!(
            def.tool_config.tools.iter().any(|tc| tc.id == task_tool_id),
            "from_json() without toolConfig should include TaskTool in default toolset, \
             got tool IDs: {:?}",
            def.tool_config
                .tools
                .iter()
                .map(|tc| &tc.id)
                .collect::<Vec<_>>()
        );
    }
    #[test]
    fn test_from_json_with_prompt_body() {
        let json = serde_json::json!({
            "name": "custom-agent",
            "description": "Agent with prompt body",
            "promptBody": "You are a specialized coding assistant.\n\nFocus on Rust."
        });
        let def = AgentDefinition::from_json(&json).unwrap();
        assert_eq!(def.name, "custom-agent");
        assert_eq!(
            def.prompt_body.as_deref(),
            Some("You are a specialized coding assistant.\n\nFocus on Rust.")
        );
    }
    #[test]
    fn test_from_json_with_permission_mode() {
        let json = serde_json::json!({
            "name": "auto-accept-agent",
            "description": "Agent with dontAsk permission mode",
            "permissionMode": "dontAsk",
            "promptBody": "## Auto-accept Mode"
        });
        let def = AgentDefinition::from_json(&json).unwrap();
        assert_eq!(def.permission_mode, PermissionMode::DontAsk);
        assert_eq!(def.prompt_body.as_deref(), Some("## Auto-accept Mode"));
    }
    #[test]
    fn test_from_json_empty_prompt_body_is_none() {
        let json = serde_json::json!({
            "name": "test",
            "description": "Test",
            "promptBody": "   "
        });
        let def = AgentDefinition::from_json(&json).unwrap();
        assert!(
            def.prompt_body.is_none(),
            "Whitespace-only promptBody should be None"
        );
    }
    #[test]
    fn test_from_json_missing_required_fields() {
        let json = serde_json::json!({
            "description": "Missing name"
        });
        let result = AgentDefinition::from_json(&json);
        assert!(result.is_err());
    }
    #[test]
    fn test_from_json_ignores_unknown_fields() {
        let json = serde_json::json!({
            "name": "test",
            "description": "Test",
            "unknownField": "value",
            "futureFeature": true
        });
        let def = AgentDefinition::from_json(&json).unwrap();
        assert_eq!(def.name, "test");
    }
    #[test]
    fn to_json_value_roundtrips_through_from_json() {
        let mut original = AgentDefinition::parse(
                "---\nname: test-agent\ndescription: A test\npermissionMode: dontAsk\n---\nYou are a helper.",
            )
            .unwrap();
        original.tools = vec!["read_file".to_string(), "grep".to_string()];
        original.disallowed_tools = vec!["web_search".to_string()];
        let json = original.to_json_value();
        let recovered = AgentDefinition::from_json(&json).unwrap();
        assert_eq!(recovered.name, "test-agent");
        assert_eq!(recovered.description, "A test");
        assert_eq!(recovered.prompt_body.as_deref(), Some("You are a helper."));
        assert_eq!(recovered.permission_mode, PermissionMode::DontAsk);
        assert_eq!(recovered.tools, vec!["read_file", "grep"]);
        assert_eq!(recovered.disallowed_tools, vec!["web_search"]);
    }
    #[test]
    fn test_model_override_serde_inherit() {
        let yaml = "\"inherit\"";
        let m: ModelOverride = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(m, ModelOverride::Inherit);
    }
    #[test]
    fn test_model_override_serde_inherit_case_insensitive() {
        let yaml = "\"Inherit\"";
        let m: ModelOverride = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(m, ModelOverride::Inherit);
    }
    #[test]
    fn test_model_override_serde_explicit_model_id() {
        let yaml = "\"grok-3-fast\"";
        let m: ModelOverride = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(m, ModelOverride::Override("grok-3-fast".to_string()));
    }
    #[test]
    fn test_model_override_serialize_inherit() {
        let m = ModelOverride::Inherit;
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, "\"inherit\"");
    }
    #[test]
    fn test_model_override_serialize_override() {
        let m = ModelOverride::Override("grok-3-fast".to_string());
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, "\"grok-3-fast\"");
    }
    #[test]
    fn test_model_override_in_frontmatter() {
        let content = "---\nname: test\ndescription: Test\nmodel: grok-3-fast\n---\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(
            def.model,
            ModelOverride::Override("grok-3-fast".to_string())
        );
    }
    #[test]
    fn test_model_override_in_frontmatter_inherit() {
        let content = "---\nname: test\ndescription: Test\nmodel: inherit\n---\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.model, ModelOverride::Inherit);
    }
    #[test]
    fn test_model_override_omitted_defaults_to_inherit() {
        let content = "---\nname: test\ndescription: Test\n---\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(def.model, ModelOverride::Inherit);
    }
    #[test]
    fn test_model_override_in_json() {
        let json = serde_json::json!({
            "name": "test",
            "description": "Test",
            "model": "fuigo-code-fast-1"
        });
        let def = AgentDefinition::from_json(&json).unwrap();
        assert_eq!(
            def.model,
            ModelOverride::Override("fuigo-code-fast-1".to_string())
        );
    }
    #[test]
    fn test_builtin_agent_name_strum_round_trip() {
        use std::str::FromStr;
        for (s, expected) in [
            ("fuigo-build", BuiltinAgentName::FuigoBuild),
            ("fuigo-build-concise", BuiltinAgentName::FuigoBuildConcise),
            ("fuigo-build-ask-user", BuiltinAgentName::FuigoBuildAskUser),
            ("codex", BuiltinAgentName::Codex),
            ("opencode", BuiltinAgentName::Opencode),
            ("general-purpose", BuiltinAgentName::GeneralPurpose),
            ("explore", BuiltinAgentName::Explore),
            ("plan", BuiltinAgentName::Plan),
            ("browser-use", BuiltinAgentName::BrowserUse),
        ] {
            let parsed = BuiltinAgentName::from_str(s).unwrap();
            assert_eq!(parsed, expected, "from_str failed for: {s}");
            assert_eq!(parsed.as_ref(), s, "as_ref failed for: {s}");
        }
    }
    #[test]
    fn test_builtin_agent_name_unknown_returns_err() {
        use std::str::FromStr;
        assert!(BuiltinAgentName::from_str("nonexistent").is_err());
        assert!(BuiltinAgentName::from_str("not-a-builtin-agent").is_err());
    }
    #[test]
    fn test_builtin_agent_name_definition_names_match() {
        use strum::IntoEnumIterator;
        for variant in BuiltinAgentName::iter() {
            let def = variant.definition();
            assert_eq!(
                def.name,
                variant.as_ref(),
                "definition().name doesn't match as_ref() for {:?}",
                variant
            );
        }
    }
    #[test]
    fn test_builtin_agent_name_subagent_variants() {
        let variants = BuiltinAgentName::subagent_variants();
        assert_eq!(variants.len(), 3);
        assert!(variants.contains(&BuiltinAgentName::GeneralPurpose));
        assert!(variants.contains(&BuiltinAgentName::Explore));
        assert!(variants.contains(&BuiltinAgentName::Plan));
    }
    #[test]
    fn test_all_builtins_have_inherit_model() {
        use strum::IntoEnumIterator;
        for variant in BuiltinAgentName::iter() {
            let def = variant.definition();
            assert_eq!(
                def.model,
                ModelOverride::Inherit,
                "Built-in {:?} should default to Inherit",
                variant
            );
        }
    }
    #[test]
    fn mcp_inheritance_default_when_omitted() {
        let def = AgentDefinition::parse("---\nname: t\ndescription: t\n---\n").unwrap();
        assert_eq!(def.mcp_inheritance, McpInheritance::All);
    }
    #[test]
    fn mcp_inheritance_all_parses() {
        let def =
            AgentDefinition::parse("---\nname: t\ndescription: t\nmcpInheritance: all\n---\n")
                .unwrap();
        assert_eq!(def.mcp_inheritance, McpInheritance::All);
    }
    #[test]
    fn mcp_inheritance_none_parses() {
        let def =
            AgentDefinition::parse("---\nname: t\ndescription: t\nmcpInheritance: none\n---\n")
                .unwrap();
        assert_eq!(def.mcp_inheritance, McpInheritance::None);
    }
    #[test]
    fn mcp_inheritance_named_parses() {
        let content = "---\nname: t\ndescription: t\nmcpInheritance:\n  named:\n    - slack\n    - github\n---\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(
            def.mcp_inheritance,
            McpInheritance::Named(vec!["slack".into(), "github".into()])
        );
    }
    #[test]
    fn mcp_inheritance_except_parses() {
        let content =
            "---\nname: t\ndescription: t\nmcpInheritance:\n  except:\n    - internal\n---\n";
        let def = AgentDefinition::parse(content).unwrap();
        assert_eq!(
            def.mcp_inheritance,
            McpInheritance::Except(vec!["internal".into()])
        );
    }
    #[test]
    fn mcp_inheritance_round_trips_via_json() {
        let json = serde_json::json!({
            "name": "t",
            "description": "t",
            "mcpInheritance": {"named": ["a", "b"]}
        });
        let def = AgentDefinition::from_json(&json).unwrap();
        assert_eq!(
            def.mcp_inheritance,
            McpInheritance::Named(vec!["a".into(), "b".into()])
        );
        let serialized = def.to_json_value();
        let recovered = AgentDefinition::from_json(&serialized).unwrap();
        assert_eq!(recovered.mcp_inheritance, def.mcp_inheritance);
    }
    fn def_with_template(tpl: crate::prompt::context::TemplateOverride) -> AgentDefinition {
        let mut def = AgentDefinition::default_fuigo_build();
        def.system_prompt = tpl;
        def
    }
    #[test]
    fn carries_discipline_false_for_every_template_and_audience() {
        for tpl in [
            crate::prompt::context::TemplateOverride::None,
            crate::prompt::context::TemplateOverride::Codex,
            crate::prompt::context::TemplateOverride::Custom("fake".to_string()),
        ] {
            let def = def_with_template(tpl.clone());
            for audience in [
                crate::prompt::context::PromptAudience::Primary,
                crate::prompt::context::PromptAudience::Subagent,
            ] {
                assert!(
                    !def.carries_task_completion_discipline(audience),
                    "discipline block was removed; helper must return false \
                     (template: {tpl:?}, audience: {audience:?})"
                );
            }
        }
    }
}
