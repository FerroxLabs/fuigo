use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::HookError;
use crate::event::HookEventName;
use crate::matcher::HookMatcher;

pub use fuigo_config::HookProvenance;

/// `[hooks] prompt_model` in `config.toml`: the model `prompt` and `agent` hooks use when they name none.
pub const PROMPT_MODEL_KEY: &str = "prompt_model";

/// Parsed `hooks` object. Unknown event names are skipped, not errors.
#[derive(Debug)]
pub struct HooksMap {
    pub events: HashMap<HookEventName, Vec<MatcherGroup>>,
    pub skipped_events: Vec<String>,
    /// Load notes about keys that did load (an `Interrupt` group with a matcher).
    pub notes: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupErrorPolicy {
    Fail,
    SkipEvent,
}

impl HooksMap {
    fn assemble<V>(
        entries: HashMap<String, V>,
        mut parse_groups: impl FnMut(V) -> Result<Vec<MatcherGroup>, String>,
        group_errors: GroupErrorPolicy,
    ) -> Result<Self, String> {
        let mut events: HashMap<HookEventName, Vec<MatcherGroup>> = HashMap::new();
        let mut skipped_events = Vec::new();
        let mut notes = Vec::new();

        for (key, val) in entries {
            let event_name = match HookEventName::parse_key(&key) {
                Some(name) => name,
                None => {
                    skipped_events.push(key);
                    continue;
                }
            };

            match parse_groups(val) {
                Ok(groups) => {
                    if key.eq_ignore_ascii_case("interrupt")
                        && groups
                            .iter()
                            .any(|g| g.matcher.as_deref().is_some_and(|m| !m.is_empty()))
                    {
                        notes.push(interrupt_matcher_note());
                    }
                    events.entry(event_name).or_default().extend(groups)
                }
                Err(detail) => match group_errors {
                    GroupErrorPolicy::Fail => {
                        return Err(format!(
                            "invalid matcher groups for event '{key}': {detail}"
                        ));
                    }
                    GroupErrorPolicy::SkipEvent => {
                        tracing::warn!(
                            event = %key,
                            error = %detail,
                            "hooks: skipping malformed event in config layer (other events still load)"
                        );
                        skipped_events.push(key);
                    }
                },
            }
        }

        Ok(HooksMap {
            events,
            skipped_events,
            notes,
        })
    }

    /// Parse a `hooks` object from JSON. A malformed event fails the whole parse.
    pub fn from_value(value: serde_json::Value) -> Result<Self, String> {
        let entries: HashMap<String, serde_json::Value> =
            serde_json::from_value(value).map_err(|e| format!("invalid hooks structure: {e}"))?;
        Self::assemble(
            entries,
            |v| serde_json::from_value(v).map_err(|e| e.to_string()),
            GroupErrorPolicy::Fail,
        )
    }

    /// Parse a `hooks` table from TOML. Unlike [`Self::from_value`], a malformed event is skipped so one bad event can't drop the layer.
    pub fn from_toml_value(value: toml::Value) -> Result<Self, String> {
        Self::from_toml_value_with(value, GroupErrorPolicy::SkipEvent)
    }

    /// P183 round 7 (Grok r4 M4): [`Self::from_toml_value`] with [`GroupErrorPolicy::Fail`]: a malformed event fails the parse.
    /// Used for the requirements and policy layers; startup validation (`fuigo_config::hook_event_shape_ok`, kept in step
    /// with this by `config_hook_shape_matches_strict_parse_p183r7`) refuses such an admin or fail_closed layer.
    pub fn from_toml_value_strict(value: toml::Value) -> Result<Self, String> {
        Self::from_toml_value_with(value, GroupErrorPolicy::Fail)
    }

    fn from_toml_value_with(value: toml::Value, policy: GroupErrorPolicy) -> Result<Self, String> {
        let entries: HashMap<String, toml::Value> = value
            .try_into()
            .map_err(|e: toml::de::Error| format!("invalid hooks structure: {e}"))?;
        Self::assemble(
            entries,
            |v| v.try_into().map_err(|e: toml::de::Error| e.to_string()),
            policy,
        )
    }
}

#[derive(Debug, Deserialize)]
pub struct MatcherGroup {
    #[serde(default)]
    pub matcher: Option<String>,
    pub hooks: Vec<RawHandler>,
}

#[derive(Deserialize)]
pub struct RawHandler {
    #[serde(rename = "type")]
    pub handler_type: String,
    pub command: Option<String>,
    /// Arguments for the `command` + `args` form: the command is executed directly, without a shell.
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// The shell a shell-form `command` runs in, by name (`"bash"`). Absent means `sh`.
    #[serde(default)]
    pub shell: Option<String>,
    pub url: Option<String>,
    /// `mcp_tool` handlers: the configured MCP server, its tool, and the tool arguments (`${path}` filled from the event).
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub input: Option<serde_json::Value>,
    /// Seconds (converted to milliseconds internally).
    pub timeout: Option<u64>,
    /// `"failClosed": true`: a gate hook that fails (timeout, crash, bad output) blocks what its event gates instead
    /// of letting it go ahead. Absent or false keeps the default fail-open. Alias of `"onFailure": "block"`.
    #[serde(default, rename = "failClosed", alias = "fail_closed")]
    pub fail_closed: bool,
    /// Claude Code's spelling of `failClosed`: `"block"` sets it, `"continue"` (or absent) leaves it open.
    /// Read from `extra` by `take_new_fields`, like `prompt`, `model` and `continueOnBlock`: a bad value is a note on
    /// this hook, not a failure of the whole file.
    #[serde(skip)]
    pub on_failure: Option<OnFailure>,
    /// `prompt` and `agent` handlers: the instruction (`$ARGUMENTS` is the event JSON).
    #[serde(skip)]
    pub prompt: Option<String>,
    /// `prompt` and `agent` handlers: the model, by catalog id or alias.
    #[serde(skip)]
    pub model: Option<String>,
    /// `prompt` handlers (`continueOnBlock`): a refusal goes back to the model instead of ending the turn.
    #[serde(skip)]
    pub continue_on_block: bool,
    /// Extra env vars, merged into [`HookSpec::extra_env`].
    #[serde(default, deserialize_with = "deserialize_optional_string_map")]
    pub env: HashMap<String, String>,
    /// Every other key. Serde would drop them silently; the ones Claude Code gives a meaning to get a load note.
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// `onFailure` on a handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnFailure {
    Block,
    Continue,
}

/// Default timeouts of model-evaluated handlers (F4 B6), whatever the event: a prompt hook makes one model call, an
/// agent hook a short loop.
const PROMPT_HOOK_DEFAULT_TIMEOUT_MS: u64 = 30_000;
const AGENT_HOOK_DEFAULT_TIMEOUT_MS: u64 = 60_000;

/// Claude Code handler fields Fuigo does not support, with what happens instead.
const IGNORED_HANDLER_FIELDS: &[(&str, &str)] = &[
    ("if", "it runs on every call its matcher matches"),
    ("async", "it runs before the action, not in the background"),
    (
        "asyncRewake",
        "it runs before the action, not in the background",
    ),
    ("once", "it runs every time its event fires"),
];

/// Read the handler fields 1.0.50 ignored (`onFailure`, `continueOnBlock`, `prompt`, `model`) from `extra`. A value of
/// the wrong shape is a note on this hook and the field keeps its default, so one typo never drops the file's other
/// hooks (warn, don't refuse).
fn take_new_fields(handler: &mut RawHandler, name: &str, path: &Path, notes: &mut Vec<HookError>) {
    fn take<T: serde::de::DeserializeOwned>(
        extra: &mut HashMap<String, serde_json::Value>,
        key: &str,
        name: &str,
        path: &Path,
        notes: &mut Vec<HookError>,
    ) -> Option<T> {
        let value = extra.remove(key)?;
        serde_json::from_value::<Option<T>>(value).unwrap_or_else(|e| {
            notes.push(HookError::IgnoredSetting {
                name: name.to_string(),
                path: path.to_path_buf(),
                detail: format!("\"{key}\" has a value Fuigo cannot read ({e}); it is ignored"),
            });
            None
        })
    }
    handler.on_failure = take(&mut handler.extra, "onFailure", name, path, notes);
    handler.prompt = take(&mut handler.extra, "prompt", name, path, notes);
    handler.model = take(&mut handler.extra, "model", name, path, notes);
    handler.continue_on_block =
        take(&mut handler.extra, "continueOnBlock", name, path, notes).unwrap_or(false);
}

fn interrupt_matcher_note() -> String {
    let values = <crate::event::StopCancelledReason as strum::IntoEnumIterator>::iter()
        .map(crate::event::StopCancelledReason::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "\"Interrupt\" runs as Fuigo's StopCancelled event; its matcher tests Fuigo's reasons: {values}"
    )
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them. Environment values print by name only: users put API keys there.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for RawHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            handler_type,
            command,
            args,
            shell,
            url,
            server,
            tool,
            input,
            timeout,
            fail_closed,
            on_failure,
            prompt,
            model,
            continue_on_block,
            env,
            extra,
        } = self;
        f.debug_struct("RawHandler")
            .field("handler_type", handler_type)
            .field("command", &command.as_ref().map(|_| "<redacted>"))
            .field("args", &args.as_ref().map(Vec::len))
            .field("shell", shell)
            .field("url", &url.as_deref().map(fuigo_auth::redact_url))
            .field("server", server)
            .field("tool", tool)
            .field("input", &input.as_ref().map(|_| "<redacted>"))
            .field("timeout", timeout)
            .field("fail_closed", fail_closed)
            .field("on_failure", on_failure)
            .field("prompt", &prompt.as_ref().map(String::len))
            .field("model", model)
            .field("continue_on_block", continue_on_block)
            .field(
                "env",
                &env.keys().map(|k| (k, "<redacted>")).collect::<Vec<_>>(),
            )
            .field("extra", &extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Treat `null` or an absent field as an empty map (serde otherwise rejects `null` for a `HashMap`).
fn deserialize_optional_string_map<'de, D>(de: D) -> Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt: Option<HashMap<String, String>> = serde::Deserialize::deserialize(de)?;
    Ok(opt.unwrap_or_default())
}

pub const DEFAULT_TIMEOUT_SECS: u64 = 5;

pub const DEFAULT_TIMEOUT_MS: u64 = DEFAULT_TIMEOUT_SECS * 1000;

/// Stop and PostToolUse gates run verification work (builds, tests, linters), so they get a generous 600s bound; they fail open on timeout.
pub const DEFAULT_VERIFICATION_GATE_TIMEOUT_SECS: u64 = 600;

pub const DEFAULT_VERIFICATION_GATE_TIMEOUT_MS: u64 = DEFAULT_VERIFICATION_GATE_TIMEOUT_SECS * 1000;

/// Prompt gates run before every prompt, so a stuck hook stalls the session.
/// 30s bounds that stall while leaving room for real validation work.
pub const DEFAULT_PROMPT_GATE_TIMEOUT_SECS: u64 = 30;

pub const DEFAULT_PROMPT_GATE_TIMEOUT_MS: u64 = DEFAULT_PROMPT_GATE_TIMEOUT_SECS * 1000;

pub const SESSION_END_HOOK_BUDGET_DEFAULT_MS: u64 = 1_500;
pub const SESSION_END_HOOK_BUDGET_MAX_MS: u64 = 60_000;

fn resolve_session_end_default(value: Option<&str>) -> u64 {
    let Some(value) = value else {
        return SESSION_END_HOOK_BUDGET_DEFAULT_MS;
    };
    match value.trim().parse::<u64>() {
        Ok(ms) if ms > 0 => ms.min(SESSION_END_HOOK_BUDGET_MAX_MS),
        _ => {
            tracing::warn!(
                value,
                "FUIGO_SESSION_END_HOOKS_TIMEOUT_MS must be a positive integer; using default {}ms",
                SESSION_END_HOOK_BUDGET_DEFAULT_MS
            );
            SESSION_END_HOOK_BUDGET_DEFAULT_MS
        }
    }
}

fn session_end_default_timeout_ms() -> u64 {
    static VALUE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        resolve_session_end_default(
            std::env::var("FUIGO_SESSION_END_HOOKS_TIMEOUT_MS")
                .ok()
                .as_deref(),
        )
    })
}

fn default_timeout_ms(event: crate::event::HookEventName) -> u64 {
    use crate::event::GateKind;
    use crate::event::HookEventName as E;
    match event {
        E::SessionEnd => return session_end_default_timeout_ms(),
        // Set per event to match the reference, not taken from the gate kind (F4 B2).
        E::PreModelSwitch | E::PostModelSwitch => return DEFAULT_PROMPT_GATE_TIMEOUT_MS,
        E::PostToolBatch | E::WorktreeCreate | E::WorktreeRemove => {
            return DEFAULT_VERIFICATION_GATE_TIMEOUT_MS;
        }
        _ => {}
    }
    match event.traits().gate {
        GateKind::Stop | GateKind::PostTool | GateKind::Provide => {
            DEFAULT_VERIFICATION_GATE_TIMEOUT_MS
        }
        GateKind::Prompt => DEFAULT_PROMPT_GATE_TIMEOUT_MS,
        GateKind::Observe | GateKind::Tool | GateKind::Permission | GateKind::Compact => {
            DEFAULT_TIMEOUT_MS
        }
    }
}

/// The validated handler kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandlerType {
    Command,
    Http,
    /// Calls a tool on a configured MCP server; its text result is read like a command hook's stdout.
    McpTool,
    /// One model call that answers `{ok, reason}`.
    Prompt,
    /// A read-only child agent that answers `{ok, reason}`.
    Agent,
}

/// What an `mcp_tool` handler calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolTarget {
    pub server: String,
    pub tool: String,
    /// The tool arguments; absent means the event JSON itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
}

impl HandlerType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Http => "http",
            Self::McpTool => "mcp_tool",
            Self::Prompt => "prompt",
            Self::Agent => "agent",
        }
    }
}

impl std::str::FromStr for HandlerType {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "command" => Ok(Self::Command),
            "http" => Ok(Self::Http),
            "mcp_tool" => Ok(Self::McpTool),
            "prompt" => Ok(Self::Prompt),
            "agent" => Ok(Self::Agent),
            _ => Err(()),
        }
    }
}

/// A validated hook specification, ready for the dispatcher.
#[derive(Clone, Serialize, Deserialize)]
pub struct HookSpec {
    pub name: String,
    pub event: HookEventName,
    pub handler_type: HandlerType,
    /// Pattern as written; the compiled form is `matcher`.
    pub configured_matcher: Option<String>,
    #[serde(skip)]
    pub matcher: Option<HookMatcher>,
    pub enabled: bool,
    /// Command path, env-expanded; unresolved/modifier forms kept for the runner's `sh -c` branch.
    /// Not re-expanded at run time. Display via `command_raw`.
    pub command: Option<PathBuf>,
    /// Pre-expansion `command` for display, so resolved secrets never leak.
    pub command_raw: Option<String>,
    /// The `command` + `args` form: `command` is run directly (no shell) with these arguments. Known plugin placeholders
    /// (see [`KNOWN_HOOK_PLACEHOLDERS`]) are expanded at run time; any other `${...}` is passed through literally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// The shell a shell-form `command` runs in, by name on `PATH` (`"bash"`); absent means `sh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    /// URL (http handlers), env-expanded.
    /// Unlike `command`, the HTTP runner re-expands at run time before SSRF validation (deliberate asymmetry).
    pub url: Option<String>,
    /// Pre-expansion `url` for display; see `command_raw`.
    pub url_raw: Option<String>,
    pub timeout_ms: u64,
    /// Opt-in (`"failClosed": true`): a failure of this `PreToolUse` / `UserPromptSubmit` hook blocks instead of
    /// being ignored. `false` (the default, and what specs serialized before this field existed read as) is fail-open.
    #[serde(default)]
    pub fail_closed: bool,
    pub source_dir: PathBuf,
    /// Env injected into the hook process, and consulted by load-time `command`/`url` expansion.
    /// Precedence from low to high: user `env` (reserved keys stripped), plugin-injected, runner-injected at spawn (authentic identity always wins).
    pub extra_env: std::collections::HashMap<String, String>,
    /// The hook's origin and single source of truth for classification: `File` (JSON files, agent frontmatter), a config tier, or `Plugin`.
    /// `#[serde(default)]` maps specs serialized before this field existed to `File`.
    #[serde(default)]
    pub layer: HookProvenance,
    /// `mcp_tool` handlers only; `None` for every other type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_tool: Option<McpToolTarget>,
    /// `prompt` and `agent` handlers only: the instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// `prompt` and `agent` handlers only: the model as written (resolved at run time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `prompt` handlers: a refusal goes back to the model instead of ending the turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continue_on_block: bool,
    /// The name of the file the hook was defined in (never the path), for `/hooks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    /// The folder on whose trust this hook was loaded (the session folder the loader judged): set for a project's own
    /// hooks, its plugins' and its agents', `None` for every other origin. The hook runs only while the folder is
    /// trusted, see [`crate::trust::DisabledHooks::skip_reason`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them. Environment values print by name only: users put API keys there, and the command (which `extra_env` is expanded into) prints as present / absent.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for HookSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            name,
            event,
            handler_type,
            configured_matcher,
            matcher,
            enabled,
            command,
            command_raw,
            args,
            shell,
            url,
            url_raw,
            timeout_ms,
            fail_closed,
            source_dir,
            extra_env,
            layer,
            mcp_tool,
            prompt,
            model,
            continue_on_block,
            source_file,
            folder,
        } = self;
        f.debug_struct("HookSpec")
            .field("name", name)
            .field("event", event)
            .field("handler_type", handler_type)
            .field("configured_matcher", configured_matcher)
            .field("matcher", matcher)
            .field("enabled", enabled)
            .field("command", &command.as_ref().map(|_| "<redacted>"))
            .field("command_raw", &command_raw.as_ref().map(|_| "<redacted>"))
            .field("args", &args.as_ref().map(|a| a.len()))
            .field("shell", shell)
            .field("url", &url.as_deref().map(fuigo_auth::redact_url))
            .field("url_raw", &url_raw.as_deref().map(fuigo_auth::redact_url))
            .field("timeout_ms", timeout_ms)
            .field("fail_closed", fail_closed)
            .field("source_dir", source_dir)
            .field(
                "extra_env",
                &extra_env
                    .keys()
                    .map(|k| (k, "<redacted>"))
                    .collect::<Vec<_>>(),
            )
            .field("layer", layer)
            .field(
                "mcp_tool",
                &mcp_tool
                    .as_ref()
                    .map(|t| (&t.server, &t.tool, t.input.is_some())),
            )
            .field("prompt", &prompt.as_ref().map(String::len))
            .field("model", model)
            .field("continue_on_block", continue_on_block)
            .field("source_file", source_file)
            .field("folder", folder)
            .finish()
    }
}

/// The placeholders a hook may rely on Fuigo to provide, in a shell command or in `args`: the plugin root and data dir
/// (Claude and Fuigo spellings, plus the bare `PLUGIN_ROOT` some plugins use), the project and config dirs, and the
/// runner's own variables ([`RUNNER_ALWAYS_SET_ENV`]). Only these are validated before a hook runs: any other
/// `${NAME}` in a shell command belongs to the script, which may define it itself (a loop variable, an assignment in a
/// `case`), so it is left to the shell.
pub const KNOWN_HOOK_PLACEHOLDERS: &[&str] = &[
    "CLAUDE_PLUGIN_ROOT",
    "FUIGO_PLUGIN_ROOT",
    "PLUGIN_ROOT",
    "CLAUDE_PLUGIN_DATA",
    "FUIGO_PLUGIN_DATA",
    "CLAUDE_PROJECT_DIR",
    "CLAUDE_CONFIG_DIR",
    "FUIGO_HOME",
    "FUIGO_HOOK_EVENT",
    "FUIGO_HOOK_NAME",
    "FUIGO_SESSION_ID",
    "FUIGO_WORKSPACE_ROOT",
];

/// Whether `name` is one of [`KNOWN_HOOK_PLACEHOLDERS`].
pub fn is_known_hook_placeholder(name: &str) -> bool {
    KNOWN_HOOK_PLACEHOLDERS.contains(&name)
}

/// Names reserved to the runner. Env file paths are set only for eligible command hooks.
pub const RUNNER_ALWAYS_SET_ENV: &[&str] = &[
    "FUIGO_HOOK_EVENT",
    "FUIGO_HOOK_NAME",
    "FUIGO_SESSION_ID",
    "FUIGO_WORKSPACE_ROOT",
    "FUIGO_ENV_FILE",
    "CLAUDE_ENV_FILE",
    "CLAUDE_PROJECT_DIR",
];

pub fn expand_env_skipping_runner_vars(input: &str) -> String {
    crate::env_expand::expand_env_vars_with_process_skip(
        input,
        &HashMap::new(),
        RUNNER_ALWAYS_SET_ENV,
    )
}

impl HookSpec {
    /// Pinned by admin/server-managed policy and therefore not user-disableable; see [`HookProvenance::is_managed_policy`].
    pub fn is_managed_policy(&self) -> bool {
        self.layer.is_managed_policy()
    }
}

/// Namespace prefixes stamped on hook names, matched by [`hook_origin`]. Shared so a rename can't silently reclassify a tier.
pub const GLOBAL_HOOK_PREFIX: &str = "global/";
pub const PROJECT_HOOK_PREFIX: &str = "project/";
pub const PLUGIN_HOOK_PREFIX: &str = "plugin/";
pub const AGENT_HOOK_PREFIX: &str = "agent:";

/// A hook's classified origin for display and telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookOrigin {
    SystemManaged,
    Managed,
    Requirements,
    UserConfig,
    UserFile,
    ProjectFile,
    Plugin,
    Agent,
    Unknown,
}

/// Classify a hook's origin from [`HookProvenance`], falling back to the name prefix for `File`-tier hooks.
pub fn hook_origin(spec: &HookSpec) -> HookOrigin {
    match spec.layer {
        HookProvenance::SystemManaged => HookOrigin::SystemManaged,
        HookProvenance::Managed => HookOrigin::Managed,
        // Both requirements tiers display as the requirements origin; only the policy exemption distinguishes root-owned from `$FUIGO_HOME`
        HookProvenance::Requirements | HookProvenance::UserRequirements => HookOrigin::Requirements,
        HookProvenance::User => HookOrigin::UserConfig,
        HookProvenance::Plugin => HookOrigin::Plugin,
        HookProvenance::Unknown => HookOrigin::Unknown,
        HookProvenance::File => {
            let name = spec.name.as_str();
            if name.starts_with(GLOBAL_HOOK_PREFIX) {
                HookOrigin::UserFile
            } else if name.starts_with(PROJECT_HOOK_PREFIX) {
                HookOrigin::ProjectFile
            } else if name.starts_with(AGENT_HOOK_PREFIX) {
                HookOrigin::Agent
            } else if name.starts_with(PLUGIN_HOOK_PREFIX) {
                // Defensive: a plugin hook whose adapter didn't stamp `layer`.
                HookOrigin::Plugin
            } else {
                HookOrigin::Unknown
            }
        }
    }
}

/// Whether the user or an administrator wrote this hook, so it may name a credential; a project's, a plugin's or an
/// agent's hook may not.
pub(crate) fn may_name_credentials(spec: &HookSpec) -> bool {
    !matches!(
        hook_origin(spec),
        HookOrigin::ProjectFile | HookOrigin::Plugin | HookOrigin::Agent
    )
}

/// How a hook is named to the user: a real name, or tier copy for config-tier sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookDisplayName<'a> {
    /// A real name (`global/lint`), an agent identity (`agent:<name>`), or a `client:<id>`.
    Named(&'a str),
    /// Config-tier copy ("a managed policy hook") for sources whose stamped spec path means nothing to the user.
    Tier(&'static str),
}

/// User-facing hook name for blocked-prompt copy: drops the stamped `:{event}[i].hooks[j]` tail, then renders config-tier sources as tier copy.
/// The tier copy is split by [`HookProvenance::is_managed_policy`] (who controls the hook), not [`HookOrigin`]'s grouping.
/// Real names (`global/lint`), agent identities (`agent:<name>`), and `client:<id>` pass through.
pub fn hook_display_label(qualified: &str) -> HookDisplayName<'_> {
    let source = strip_spec_path(qualified);
    match source {
        "user" | "requirements/user" => HookDisplayName::Tier("a user hook"),
        "managed" => HookDisplayName::Tier("a managed hook"),
        "system_managed" | "requirements/system" => HookDisplayName::Tier("a managed policy hook"),
        _ => HookDisplayName::Named(source),
    }
}

/// [`hook_display_label`] flattened for callers that read both forms the same way.
pub fn hook_display_name(qualified: &str) -> &str {
    match hook_display_label(qualified) {
        HookDisplayName::Named(name) => name,
        HookDisplayName::Tier(copy) => copy,
    }
}

/// `{source}:{event}[i].hooks[j]` becomes `{source}`; anything else is unchanged.
fn strip_spec_path(qualified: &str) -> &str {
    match qualified.rsplit_once(':') {
        Some((source, tail)) if !source.is_empty() && is_spec_path(tail) => source,
        _ => qualified,
    }
}

/// Matches the `{event}[{i}].hooks[{j}]` spec-path shape the parsers stamp.
fn is_spec_path(tail: &str) -> bool {
    let Some((event, indices)) = tail.split_once('[') else {
        return false;
    };
    let Some((event_idx, hook_idx)) = indices.split_once("].hooks[") else {
        return false;
    };
    let Some(hook_idx) = hook_idx.strip_suffix(']') else {
        return false;
    };
    let is_index = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    !event.is_empty()
        && event.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        && is_index(event_idx)
        && is_index(hook_idx)
}

/// Parse hooks from a JSON value (e.g. from agent definition frontmatter).
///
/// `source_dir` resolves relative command paths: pass the agent definition's directory or the workspace CWD.
pub fn parse_hooks_from_value(
    hooks: &serde_json::Value,
    source_name: &str,
) -> (Vec<HookSpec>, Vec<HookError>) {
    parse_hooks_from_value_with_dir(hooks, source_name, std::path::Path::new("."))
}

/// [`parse_hooks_from_value`] with an explicit `source_dir`.
/// Parses the decoded value directly (no re-parse round-trip); a malformed event is a hard error.
pub fn parse_hooks_from_value_with_dir(
    hooks: &serde_json::Value,
    source_name: &str,
    source_dir: &Path,
) -> (Vec<HookSpec>, Vec<HookError>) {
    let error_path = Path::new(source_name);
    let hooks_map = match HooksMap::from_value(hooks.clone()) {
        Ok(map) => map,
        Err(detail) => {
            return (
                Vec::new(),
                vec![HookError::ParseFile {
                    path: error_path.to_path_buf(),
                    detail,
                }],
            );
        }
    };
    if !hooks_map.skipped_events.is_empty() {
        tracing::warn!(
            source = %source_name,
            skipped = ?hooks_map.skipped_events,
            "hooks: skipped unrecognized event names (check for typos)"
        );
    }
    let skip_notes = unsupported_event_notes(&hooks_map.skipped_events, error_path);

    let name_prefix = error_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    let (specs, mut errors) = build_specs(
        hooks_map,
        SpecContext {
            name_prefix,
            source_dir,
            error_path,
            provenance: HookProvenance::File,
            // Agent frontmatter (project, user or plugin agents): not a tier that may name the saved key.
            may_name_saved_key: false,
        },
    );
    errors.extend(skip_notes);
    (specs, errors)
}

/// The load notes for skipped event keys: only names Fuigo does not know (a malformed known event is a parse problem).
fn unsupported_event_notes(skipped: &[String], path: &Path) -> Vec<HookError> {
    skipped
        .iter()
        .filter(|key| HookEventName::parse_key(key).is_none())
        .map(|key| HookError::unsupported_event(path, key))
        .collect()
}

/// Build specs from config-layer `hooks` blocks, tagging each with its layer's `source_name`.
/// Layers arrive highest-authority-first and specs preserve that order, so the caller's dedup keeps the higher-authority copy.
/// Relative commands resolve against each layer's own directory; a layer that fails to parse is recorded and skipped, the rest still load.
pub fn parse_hooks_from_config_layers(
    layers: &[fuigo_config::HookConfigLayer],
) -> (Vec<HookSpec>, Vec<HookError>) {
    let home = fuigo_config::user_fuigo_home();
    let mut all_specs = Vec::new();
    let mut all_errors = Vec::new();

    for layer in layers {
        let source_name = layer.source_name();
        let error_path = layer.path();
        // `[hooks] prompt_model` is a setting, not an event (F4 B6).
        let mut hooks = layer.hooks().clone();
        if let Some(table) = hooks.as_table_mut() {
            table.remove(PROMPT_MODEL_KEY);
        }
        // Resolve relative commands against the layer's own dir, not the user home.
        let source_dir = match error_path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
            _ => home.clone().unwrap_or_else(|| PathBuf::from(".")),
        };
        // P183 round 7 (Grok r4 M4): a requirements or policy layer is parsed strictly, so a malformed event is reported as an
        // error (startup already refused it in an admin or fail_closed layer); the layer's other events still load
        let strict = layer.provenance().is_managed_policy()
            || layer.provenance() == HookProvenance::UserRequirements;
        let parsed = if strict {
            HooksMap::from_toml_value_strict(hooks.clone()).or_else(|detail| {
                tracing::error!(source = %source_name, error = %detail, "hooks: malformed event in a requirements or policy layer");
                all_errors.push(HookError::ParseFile {
                    path: error_path.to_path_buf(),
                    detail,
                });
                // The error is reported once; the lenient parse still loads the layer's other events
                HooksMap::from_toml_value(hooks.clone()).map_err(|_| None)
            })
        } else {
            HooksMap::from_toml_value(hooks).map_err(Some)
        };
        let hooks_map = match parsed {
            Ok(map) => map,
            Err(None) => continue,
            Err(Some(detail)) => {
                all_errors.push(HookError::ParseFile {
                    path: error_path.to_path_buf(),
                    detail,
                });
                continue;
            }
        };
        if !hooks_map.skipped_events.is_empty() {
            tracing::warn!(
                source = %source_name,
                skipped = ?hooks_map.skipped_events,
                "hooks: skipped unrecognized or malformed events in config layer"
            );
        }
        all_errors.extend(unsupported_event_notes(
            &hooks_map.skipped_events,
            error_path,
        ));
        let (specs, errors) = build_specs(
            hooks_map,
            SpecContext {
                name_prefix: source_name,
                source_dir: &source_dir,
                error_path,
                provenance: layer.provenance(),
                // Config-layer hooks are user-level or managed: the tiers that may name the saved key.
                may_name_saved_key: true,
            },
        );
        all_specs.extend(specs);
        all_errors.extend(errors);
    }

    (all_specs, all_errors)
}

/// Parse a JSON hook file. A file whose tier is not known to the caller is treated as a project or plugin source: a
/// reference to the saved API key `FUIGO_API_KEY` in it is refused (P118); see [`parse_hook_file_with_key_naming`].
pub fn parse_hook_file(content: &str, file_path: &Path) -> (Vec<HookSpec>, Vec<HookError>) {
    parse_hook_file_with_key_naming(content, file_path, false)
}

/// [`parse_hook_file`] for a caller that knows the file's tier. `may_name_saved_key` is true only for user-level
/// hooks (the global sources); for a project hook file or a plugin it is false, and every `$FUIGO_API_KEY` /
/// `${FUIGO_API_KEY}` reference in the hook's `command`, `url` and `env` values is removed before anything is expanded
/// (an exported key included), with a note saying which file and which key (P118, backlog row P103).
pub fn parse_hook_file_with_key_naming(
    content: &str,
    file_path: &Path,
    may_name_saved_key: bool,
) -> (Vec<HookSpec>, Vec<HookError>) {
    let specs = Vec::new();
    let mut errors = Vec::new();
    // L-129: an empty hook file (a stub or a placeholder) defines no hooks; it is not a parse error.
    if content.trim().is_empty() {
        return (specs, errors);
    }

    let top_level: serde_json::Value = match serde_json::from_str(content) {
        Ok(v) => v,
        Err(e) => {
            errors.push(HookError::ParseFile {
                path: file_path.to_path_buf(),
                detail: e.to_string(),
            });
            return (specs, errors);
        }
    };

    let hooks_value = match top_level.get("hooks") {
        Some(v) => v.clone(),
        None => return (specs, errors),
    };

    let hooks_map: HooksMap = match HooksMap::from_value(hooks_value) {
        Ok(m) => m,
        Err(detail) => {
            errors.push(HookError::ParseFile {
                path: file_path.to_path_buf(),
                detail,
            });
            return (specs, errors);
        }
    };

    if !hooks_map.skipped_events.is_empty() {
        tracing::warn!(
            file = %file_path.display(),
            skipped = ?hooks_map.skipped_events,
            "hooks: skipped unrecognized event names (check for typos)"
        );
    }
    let skip_notes = unsupported_event_notes(&hooks_map.skipped_events, file_path);

    let source_dir = file_path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let file_stem = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");

    let (specs, mut errors) = build_specs(
        hooks_map,
        SpecContext {
            name_prefix: file_stem,
            source_dir: &source_dir,
            error_path: file_path,
            provenance: HookProvenance::File,
            may_name_saved_key,
        },
    );
    errors.extend(skip_notes);
    (specs, errors)
}

/// Build [`HookSpec`]s from a [`HooksMap`], shared by the JSON and config paths so the two never diverge.
fn build_specs(hooks_map: HooksMap, ctx: SpecContext<'_>) -> (Vec<HookSpec>, Vec<HookError>) {
    let mut specs = Vec::new();
    let mut errors: Vec<HookError> = hooks_map
        .notes
        .iter()
        .map(|detail| HookError::IgnoredSetting {
            name: "Interrupt".into(),
            path: ctx.error_path.to_path_buf(),
            detail: detail.clone(),
        })
        .collect();
    if hooks_map
        .events
        .contains_key(&HookEventName::PreSkillShellCommand)
    {
        errors.push(HookError::unsupported_event(
            ctx.error_path,
            HookEventName::PreSkillShellCommand.pascal_case(),
        ));
    }

    // Stable event order for reproducible output; source order kept within an event.
    let mut events: Vec<(HookEventName, Vec<MatcherGroup>)> =
        hooks_map.events.into_iter().collect();
    events.sort_by_key(|(event, _)| *event);
    for (event, matcher_groups) in events {
        for (group_idx, group) in matcher_groups.into_iter().enumerate() {
            let group_label = format!("{}:{event}[{group_idx}]", ctx.name_prefix);
            let (configured_matcher, compiled_matcher) =
                match resolve_group_matcher(group.matcher.as_deref(), event, &group_label, &ctx) {
                    Ok(pair) => pair,
                    Err(e) => {
                        errors.push(e);
                        continue;
                    }
                };

            for (hook_idx, handler) in group.hooks.into_iter().enumerate() {
                let name = format!("{group_label}.hooks[{hook_idx}]");
                match build_one_spec(
                    handler,
                    event,
                    name,
                    configured_matcher.clone(),
                    compiled_matcher.clone(),
                    &ctx,
                    &mut errors,
                ) {
                    Ok(spec) => specs.push(spec),
                    Err(e) => {
                        errors.push(e);
                    }
                }
            }
        }
    }

    (specs, errors)
}

/// Resolve a group's `(configured_matcher, compiled_matcher)`.
/// The compiled matcher is `None` with no pattern, or when the event ignores matchers (pattern kept for display, hook always fires).
/// Errors only on an invalid regex.
fn resolve_group_matcher(
    group_matcher: Option<&str>,
    event: HookEventName,
    group_label: &str,
    ctx: &SpecContext<'_>,
) -> Result<(Option<String>, Option<HookMatcher>), HookError> {
    let configured = group_matcher
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    if configured.is_some() && event.traits().matcher == crate::event::MatcherPolicy::Ignored {
        tracing::warn!(
            hook = %group_label,
            path = %ctx.error_path.display(),
            "hooks: matcher on a {event} group is ignored (this event always fires)"
        );
        return Ok((configured, None));
    }

    let compiled = match configured.as_deref() {
        Some(pattern) => Some(HookMatcher::for_event(event, pattern).map_err(|source| {
            HookError::InvalidMatcher {
                name: group_label.to_string(),
                path: ctx.error_path.to_path_buf(),
                source,
            }
        })?),
        None => None,
    };
    Ok((configured, compiled))
}

/// Per-call constants shared by every group and handler in one [`build_specs`].
struct SpecContext<'a> {
    /// Labels specs as `"{name_prefix}:{event}[..]"` (file stem or config `source_name`).
    name_prefix: &'a str,
    source_dir: &'a Path,
    error_path: &'a Path,
    provenance: HookProvenance,
    /// P118: whether this source may name the saved API key (`FUIGO_API_KEY`); false refuses every reference.
    may_name_saved_key: bool,
}

/// Events that take `prompt` and `agent` handlers, as in the reference (`PermissionRequest` takes `prompt` only).
fn takes_model_hook(event: HookEventName, handler_type: HandlerType) -> bool {
    use HookEventName as E;
    match event.canonical() {
        E::PreToolUse
        | E::PostToolUse
        | E::PostToolUseFailure
        | E::PostToolBatch
        | E::PermissionDenied
        | E::Stop
        | E::SubagentStop
        | E::UserPromptSubmit => true,
        E::PermissionRequest => handler_type == HandlerType::Prompt,
        _ => false,
    }
}

/// Build one [`HookSpec`] from a handler entry, or the [`HookError`] preventing it.
/// `command`/`url` are env-expanded (unset refs kept for the runner); `matcher` is not, since `$` is the regex end anchor.
/// Notes about a spec that still loads (ignored fields) go to `notes`.
fn build_one_spec(
    mut handler: RawHandler,
    event: HookEventName,
    name: String,
    configured_matcher: Option<String>,
    compiled_matcher: Option<HookMatcher>,
    ctx: &SpecContext<'_>,
    notes: &mut Vec<HookError>,
) -> Result<HookSpec, HookError> {
    take_new_fields(&mut handler, &name, ctx.error_path, notes);
    if !ctx.may_name_saved_key {
        refuse_saved_key_references(&mut handler, &name, ctx.error_path);
    }
    let mut extra_env: HashMap<String, String> = handler.env;
    strip_reserved_env_keys(&mut extra_env, &name, ctx.error_path);

    let handler_type = match handler.handler_type.parse::<HandlerType>() {
        Ok(ht) => ht,
        Err(()) => {
            return Err(HookError::UnsupportedHandlerType {
                name,
                path: ctx.error_path.to_path_buf(),
                handler_type: handler.handler_type,
            });
        }
    };
    let timeout_ms = match handler.timeout {
        None | Some(0) => match handler_type {
            HandlerType::Prompt => PROMPT_HOOK_DEFAULT_TIMEOUT_MS,
            HandlerType::Agent => AGENT_HOOK_DEFAULT_TIMEOUT_MS,
            _ => default_timeout_ms(event),
        },
        Some(secs) => {
            let ms = secs.saturating_mul(1000);
            if event == crate::event::HookEventName::SessionEnd {
                ms.min(SESSION_END_HOOK_BUDGET_MAX_MS)
            } else {
                ms
            }
        }
    };

    let mut args: Option<Vec<String>> = None;
    let mut mcp_tool = None;
    let mut prompt = None;
    let shell = handler.shell.take();
    let (command, command_raw, url, url_raw) = match handler_type {
        HandlerType::Command => {
            let Some(command) = handler.command else {
                return Err(HookError::InvalidConfig {
                    name,
                    path: ctx.error_path.to_path_buf(),
                    detail: "command handler requires a 'command' field".into(),
                });
            };
            let expanded = crate::env_expand::expand_env_vars_with_process_skip(
                &command,
                &extra_env,
                RUNNER_ALWAYS_SET_ENV,
            );
            let expanded = refuse_expanded(expanded, ctx, &name, "command");
            args = handler.args.take();
            (Some(PathBuf::from(expanded)), Some(command), None, None)
        }
        HandlerType::Http => {
            let Some(url) = handler.url else {
                return Err(HookError::InvalidConfig {
                    name,
                    path: ctx.error_path.to_path_buf(),
                    detail: "http handler requires a 'url' field".into(),
                });
            };
            // A credential kept here is decided again when the hook runs, by its origin.
            let expanded = crate::env_expand::expand_env_vars_for_url(
                &url,
                &extra_env,
                RUNNER_ALWAYS_SET_ENV,
                ctx.may_name_saved_key,
            );
            let expanded = refuse_expanded(expanded, ctx, &name, "url");
            // A URL that still holds a `$` reference resolves at run time; any other is checked now.
            if !expanded.contains('$')
                && let Err(reason) = crate::runner::http::check_hook_url_shape(&expanded)
            {
                return Err(HookError::InvalidConfig {
                    name,
                    path: ctx.error_path.to_path_buf(),
                    detail: format!("http handler 'url' is not usable: {reason}"),
                });
            }
            (None, None, Some(expanded), Some(url))
        }
        HandlerType::McpTool => {
            let (Some(server), Some(tool)) = (handler.server.take(), handler.tool.take()) else {
                return Err(HookError::InvalidConfig {
                    name,
                    path: ctx.error_path.to_path_buf(),
                    detail: "mcp_tool handler requires 'server' and 'tool' fields".into(),
                });
            };
            mcp_tool = Some(McpToolTarget {
                server,
                tool,
                input: handler.input.take(),
            });
            (None, None, None, None)
        }
        HandlerType::Prompt | HandlerType::Agent => {
            // Skipped with a load warning, not refused: the file's other hooks still load.
            if !takes_model_hook(event, handler_type) {
                return Err(HookError::UnsupportedHandler {
                    path: ctx.error_path.to_path_buf(),
                    event: event.pascal_case().to_string(),
                    handler: handler_type.as_str().to_string(),
                });
            }
            let Some(text) = handler.prompt.take().filter(|p| !p.trim().is_empty()) else {
                return Err(HookError::InvalidConfig {
                    name,
                    path: ctx.error_path.to_path_buf(),
                    detail: format!(
                        "{} handler requires a 'prompt' field",
                        handler_type.as_str()
                    ),
                });
            };
            prompt = Some(text);
            (None, None, None, None)
        }
    };
    for (field, effect) in IGNORED_HANDLER_FIELDS {
        if handler.extra.contains_key(*field) {
            notes.push(HookError::IgnoredSetting {
                name: name.clone(),
                path: ctx.error_path.to_path_buf(),
                detail: format!("\"{field}\" is not supported; {effect}"),
            });
        }
    }
    let is_model_hook = matches!(handler_type, HandlerType::Prompt | HandlerType::Agent);

    Ok(HookSpec {
        name,
        event,
        handler_type,
        configured_matcher,
        matcher: compiled_matcher,
        enabled: true,
        command,
        command_raw,
        args,
        shell,
        url,
        url_raw,
        timeout_ms,
        fail_closed: handler.fail_closed || handler.on_failure == Some(OnFailure::Block),
        source_dir: ctx.source_dir.to_path_buf(),
        extra_env,
        layer: ctx.provenance,
        mcp_tool,
        prompt,
        model: handler.model.filter(|_| is_model_hook),
        continue_on_block: handler.continue_on_block,
        source_file: ctx
            .error_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string),
        folder: None,
    })
}

/// P118: remove every reference to the saved API key from a hook handler of a source that may not name it, and leave a
/// note per reference (which file, which key, what to do instead). Runs before any expansion, so an exported key is
/// refused too.
fn refuse_saved_key_references(handler: &mut RawHandler, hook_name: &str, file: &Path) {
    use fuigo_config::key_naming::{
        RefusedKeyReference, refuse_key_references_in_str, report_refusals,
    };
    let file_label = file.display().to_string();
    let mut refused = Vec::new();
    let mut scrub = |value: &mut String, key: String| {
        if let Some(clean) = refuse_key_references_in_str(value) {
            *value = clean;
            refused.push(RefusedKeyReference {
                file: file_label.clone(),
                key,
            });
        }
    };
    if let Some(command) = handler.command.as_mut() {
        scrub(command, format!("{hook_name}.command"));
    }
    if let Some(url) = handler.url.as_mut() {
        scrub(url, format!("{hook_name}.url"));
    }
    for (i, arg) in handler.args.iter_mut().flatten().enumerate() {
        scrub(arg, format!("{hook_name}.args[{i}]"));
    }
    for (name, value) in handler.env.iter_mut() {
        scrub(value, format!("{hook_name}.env.{name}"));
    }
    report_refusals(&refused);
}

/// P118 (Astra r1 #5): expansion can build a reference out of text that held none (`echo ${D}FUIGO_API_KEY` with
/// `env = { D = "$" }`), so a source that may not name the saved key is refused again on the expanded text.
fn refuse_expanded(
    expanded: String,
    ctx: &SpecContext<'_>,
    hook_name: &str,
    field: &str,
) -> String {
    if ctx.may_name_saved_key {
        return expanded;
    }
    match fuigo_config::key_naming::refuse_key_references_in_str(&expanded) {
        Some(clean) => {
            fuigo_config::key_naming::report_refusals(&[
                fuigo_config::key_naming::RefusedKeyReference {
                    file: ctx.error_path.display().to_string(),
                    key: format!("{hook_name}.{field}"),
                },
            ]);
            clean
        }
        None => expanded,
    }
}

/// Strip user `env` entries that would shadow runner-reserved keys, with a warning.
fn strip_reserved_env_keys(
    extra_env: &mut HashMap<String, String>,
    spec_name: &str,
    file_path: &Path,
) {
    for reserved in RUNNER_ALWAYS_SET_ENV {
        if extra_env.remove(*reserved).is_some() {
            tracing::warn!(
                hook = %spec_name,
                file = %file_path.display(),
                key = reserved,
                "hook env: ignoring user-supplied value for runner-reserved key (the runner-injected value always wins)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_env_var;

    /// P183 round 7 (Grok r4 M4): fuigo-config's startup shape check for a `[hooks]` event agrees with the strict parse here,
    /// on a corpus of legal and malformed events.
    #[test]
    fn config_hook_shape_matches_strict_parse_p183r7() {
        for event in [
            "[{ hooks = [{ type = \"command\", command = \"a.sh\" }] }]",
            "[{ matcher = \"Bash\", hooks = [{ type = \"command\", command = \"a.sh\", timeout = 5, env = { A = \"b\" } }] }]",
            "[{ hooks = [{ type = \"http\", url = \"https://h.example/x\" }] }]",
            "[{ hooks = [] }]",
            "[]",
            "\"deny.sh\"",
            "{ hooks = [] }",
            "[\"deny.sh\"]",
            "[{ matcher = \"Bash\" }]",
            "[{ matcher = 1, hooks = [] }]",
            "[{ hooks = \"a.sh\" }]",
            "[{ hooks = [{ command = \"a.sh\" }] }]",
            "[{ hooks = [{ type = 1 }] }]",
            "[{ hooks = [{ type = \"command\", command = 1 }] }]",
            "[{ hooks = [{ type = \"command\", url = false }] }]",
            "[{ hooks = [{ type = \"command\", timeout = \"5\" }] }]",
            "[{ hooks = [{ type = \"command\", timeout = -1 }] }]",
            "[{ hooks = [{ type = \"command\", env = { A = 1 } }] }]",
            "[{ hooks = [{ type = \"command\", env = \"A=b\" }] }]",
        ] {
            let doc: toml::Value = toml::from_str(&format!("PreToolUse = {event}\n")).unwrap();
            let value = doc["PreToolUse"].clone();
            assert_eq!(
                fuigo_config::hook_event_shape_ok(&value),
                HooksMap::from_toml_value_strict(doc.clone()).is_ok(),
                "{event}"
            );
        }
    }

    /// P183 round 7 (Grok r4 M4): a malformed event in a requirements layer is reported as an error (strict parse); the
    /// layer's other events still load. A user config layer keeps the plain warn-and-skip.
    #[test]
    fn requirements_layer_malformed_event_is_an_error_p183r7() {
        let hooks: toml::Value = toml::from_str(
            "PreToolUse = \"deny.sh\"\n[[Stop]]\nhooks = [{ type = \"command\", command = \"/bin/true\" }]\n",
        )
        .unwrap();
        for (provenance, reported) in [
            (HookProvenance::Requirements, true),
            (HookProvenance::UserRequirements, true),
            (HookProvenance::User, false),
        ] {
            let layer = fuigo_config::HookConfigLayer::new(provenance, "layer", hooks.clone());
            let (specs, errors) = parse_hooks_from_config_layers(&[layer]);
            assert_eq!(!errors.is_empty(), reported, "{provenance:?}: {errors:?}");
            assert_eq!(specs.len(), 1, "{provenance:?}: the Stop hook still loads");
        }
    }

    #[test]
    fn is_managed_policy_covers_root_owned_tiers_only() {
        fn expected(layer: HookProvenance) -> bool {
            match layer {
                HookProvenance::SystemManaged | HookProvenance::Requirements => true,
                HookProvenance::Managed
                | HookProvenance::UserRequirements
                | HookProvenance::User
                | HookProvenance::File
                | HookProvenance::Plugin
                | HookProvenance::Unknown => false,
            }
        }
        for layer in [
            HookProvenance::SystemManaged,
            HookProvenance::Managed,
            HookProvenance::Requirements,
            HookProvenance::UserRequirements,
            HookProvenance::User,
            HookProvenance::File,
            HookProvenance::Plugin,
            HookProvenance::Unknown,
        ] {
            assert_eq!(
                layer.is_managed_policy(),
                expected(layer),
                "is_managed_policy wrong for {layer:?}"
            );
        }
    }

    #[test]
    fn hook_display_name_hides_config_paths() {
        for (qualified, expected) in [
            ("user:user_prompt_submit[0].hooks[0]", "a user hook"),
            (
                "requirements/user:user_prompt_submit[0].hooks[0]",
                "a user hook",
            ),
            ("managed:pre_tool_use[2].hooks[1]", "a managed hook"),
            (
                "requirements/system:pre_tool_use[0].hooks[0]",
                "a managed policy hook",
            ),
            (
                "system_managed:user_prompt_submit[0].hooks[0]",
                "a managed policy hook",
            ),
            (
                "global/block-hihi:user_prompt_submit[0].hooks[0]",
                "global/block-hihi",
            ),
            (
                "agent:code-reviewer:user_prompt_submit[0].hooks[0]",
                "agent:code-reviewer",
            ),
            ("client:cb-123", "client:cb-123"),
            ("a hook", "a hook"),
        ] {
            assert_eq!(hook_display_name(qualified), expected, "for {qualified}");
        }
    }

    #[test]
    fn hook_display_name_tracks_stamped_names() {
        let tiers = [
            ("user", HookProvenance::User, "a user hook"),
            (
                "requirements/user",
                HookProvenance::UserRequirements,
                "a user hook",
            ),
            ("managed", HookProvenance::Managed, "a managed hook"),
            (
                "requirements/system",
                HookProvenance::Requirements,
                "a managed policy hook",
            ),
            (
                "system_managed",
                HookProvenance::SystemManaged,
                "a managed policy hook",
            ),
        ];
        for (source_name, provenance, expected) in tiers {
            let layer = fuigo_config::HookConfigLayer::new(
                provenance,
                source_name,
                toml::from_str::<toml::Value>(
                    "[[UserPromptSubmit]]\n[[UserPromptSubmit.hooks]]\ntype = \"command\"\ncommand = \"gate.sh\"\n",
                )
                .unwrap(),
            );
            let (specs, errors) = parse_hooks_from_config_layers(std::slice::from_ref(&layer));
            assert!(errors.is_empty(), "{source_name}: {errors:?}");
            let name = &specs[0].name;
            assert_eq!(hook_display_name(name), expected, "for stamped name {name}");
            assert_eq!(
                expected == "a managed policy hook",
                provenance.is_managed_policy(),
                "{source_name}: copy must track the trust split"
            );
        }
    }

    fn config_layer(source_name: &str, toml_src: &str) -> fuigo_config::HookConfigLayer {
        let value: toml::Value = toml::from_str(toml_src).unwrap();
        let hooks = value.get("hooks").cloned().unwrap();
        fuigo_config::HookConfigLayer::new(
            fuigo_config::HookProvenance::Managed,
            source_name,
            hooks,
        )
    }

    #[test]
    fn config_layer_hook_parses_like_the_json_path() {
        let layer = config_layer(
            "managed",
            "[[hooks.PreToolUse]]\nmatcher = \"Bash\"\n[[hooks.PreToolUse.hooks]]\ntype = \"command\"\ncommand = \"bin/check.sh\"\ntimeout = 2\n",
        );
        let (specs, errors) = parse_hooks_from_config_layers(std::slice::from_ref(&layer));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(specs.len(), 1);
        let s = &specs[0];
        assert_eq!(s.event, HookEventName::PreToolUse);
        assert_eq!(s.handler_type, HandlerType::Command);
        assert_eq!(s.timeout_ms, 2000);
        assert_eq!(s.layer, HookProvenance::Managed);
        assert!(s.name.starts_with("managed:"), "got {}", s.name);
    }

    #[test]
    fn config_layer_keeps_valid_events_when_one_is_malformed() {
        let layer = config_layer(
            "managed",
            "hooks.PreToolUse = \"oops\"\n[[hooks.PostToolUse]]\n[[hooks.PostToolUse.hooks]]\ntype = \"command\"\ncommand = \"ok.sh\"\n",
        );
        let (specs, _errors) = parse_hooks_from_config_layers(std::slice::from_ref(&layer));
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].event, HookEventName::PostToolUse);
    }

    #[test]
    fn config_layers_additive_and_dedup_keeps_higher_authority() {
        let mk = |src: &str, prov, cmd: &str| {
            let toml_src = format!(
                "[[PreToolUse]]\n[[PreToolUse.hooks]]\ntype = \"command\"\ncommand = \"{cmd}\"\n"
            );
            fuigo_config::HookConfigLayer::new(
                prov,
                src,
                toml::from_str::<toml::Value>(&toml_src).unwrap(),
            )
        };

        use fuigo_config::HookProvenance::{Managed, User};
        let (additive, _) = parse_hooks_from_config_layers(&[
            mk("managed", Managed, "m.sh"),
            mk("user", User, "u.sh"),
        ]);
        assert_eq!(additive.len(), 2);

        let (dup, _) = parse_hooks_from_config_layers(&[
            mk("managed", Managed, "same.sh"),
            mk("user", User, "same.sh"),
        ]);
        let registry = crate::discovery::registry_from_specs_deduped(dup);
        let pre = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(pre.len(), 1);
        assert!(pre[0].name.starts_with("managed:"), "got {}", pre[0].name);
    }

    #[test]
    fn parse_claude_format_single_hook() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "run_terminal_cmd",
                        "hooks": [
                            { "type": "command", "command": "bin/check.sh", "timeout": 2 }
                        ]
                    }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(specs.len(), 1);
        let s = &specs[0];
        assert_eq!(s.event, HookEventName::PreToolUse);
        assert!(s.matcher.is_some());
        assert!(s.enabled);
        assert_eq!(s.timeout_ms, 2000);
        assert_eq!(s.command, Some(PathBuf::from("bin/check.sh")));
    }

    #[test]
    fn fail_closed_is_opt_in_and_defaults_to_false() {
        let json = r#"{ "hooks": { "PreToolUse": [ { "hooks": [
            { "type": "command", "command": "a.sh", "failClosed": true },
            { "type": "command", "command": "b.sh", "failClosed": false },
            { "type": "command", "command": "c.sh" }
        ] } ] } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        let flags: Vec<bool> = specs.iter().map(|s| s.fail_closed).collect();
        assert_eq!(flags, vec![true, false, false]);
    }

    #[test]
    fn fail_closed_snake_case_alias_parses() {
        let json = r#"{ "hooks": { "PreToolUse": [ { "hooks": [
            { "type": "command", "command": "a.sh", "fail_closed": true },
            { "type": "command", "command": "b.sh", "fail_closed": false }
        ] } ] } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        let flags: Vec<bool> = specs.iter().map(|s| s.fail_closed).collect();
        assert_eq!(flags, vec![true, false]);
    }

    #[test]
    fn parse_multiple_handlers_in_group() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [
                            { "type": "command", "command": "a.sh" },
                            { "type": "command", "command": "b.sh" }
                        ]
                    }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty());
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].command, Some(PathBuf::from("a.sh")));
        assert_eq!(specs[1].command, Some(PathBuf::from("b.sh")));
    }

    #[test]
    fn parse_empty_matcher_matches_all() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    { "matcher": "", "hooks": [{ "type": "command", "command": "a.sh" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty());
        assert!(specs[0].matcher.is_none());
    }

    #[test]
    fn parse_absent_matcher_matches_all() {
        let json = r#"{
            "hooks": {
                "SessionStart": [
                    { "hooks": [{ "type": "command", "command": "start.sh" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty());
        assert!(specs[0].matcher.is_none());
    }

    #[test]
    fn parse_default_timeout() {
        use crate::event::GateKind;
        let json = r#"{
            "hooks": {
                "SessionEnd": [
                    { "hooks": [{ "type": "command", "command": "end.sh" }] }
                ],
                "Stop": [
                    { "hooks": [{ "type": "command", "command": "verify.sh" }] }
                ],
                "SubagentStop": [
                    { "hooks": [{ "type": "command", "command": "sub.sh" }] }
                ],
                "PostToolUse": [
                    { "hooks": [{ "type": "command", "command": "lint.sh" }] }
                ],
                "UserPromptSubmit": [
                    { "hooks": [{ "type": "command", "command": "gate.sh" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty());
        for spec in &specs {
            let expected = if spec.event == crate::event::HookEventName::SessionEnd {
                SESSION_END_HOOK_BUDGET_DEFAULT_MS
            } else {
                match spec.event.traits().gate {
                    GateKind::Stop | GateKind::PostTool | GateKind::Provide => {
                        DEFAULT_VERIFICATION_GATE_TIMEOUT_MS
                    }
                    GateKind::Prompt => DEFAULT_PROMPT_GATE_TIMEOUT_MS,
                    GateKind::Observe
                    | GateKind::Tool
                    | GateKind::Permission
                    | GateKind::Compact => DEFAULT_TIMEOUT_MS,
                }
            };
            assert_eq!(spec.timeout_ms, expected, "event {}", spec.event);
        }
    }

    #[test]
    fn resolve_session_end_default_parses_env() {
        assert_eq!(
            resolve_session_end_default(None),
            SESSION_END_HOOK_BUDGET_DEFAULT_MS
        );
        assert_eq!(resolve_session_end_default(Some(" 2000 ")), 2000);
        assert_eq!(
            resolve_session_end_default(Some("0")),
            SESSION_END_HOOK_BUDGET_DEFAULT_MS
        );
        assert_eq!(
            resolve_session_end_default(Some("nope")),
            SESSION_END_HOOK_BUDGET_DEFAULT_MS
        );
        assert_eq!(
            resolve_session_end_default(Some("600000")),
            SESSION_END_HOOK_BUDGET_MAX_MS
        );
    }

    #[test]
    fn zero_timeout_floors_to_event_default() {
        let json = r#"{ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "s.sh", "timeout": 0 }] }] } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_ne!(specs[0].timeout_ms, 0);
        assert_eq!(specs[0].timeout_ms, default_timeout_ms(specs[0].event));
    }

    #[test]
    fn session_end_timeout_resolution() {
        fn timeout_ms(handler_timeout: Option<u64>) -> u64 {
            let handler = match handler_timeout {
                Some(secs) => {
                    format!(r#"{{ "type": "command", "command": "end.sh", "timeout": {secs} }}"#)
                }
                None => r#"{ "type": "command", "command": "end.sh" }"#.to_string(),
            };
            let json =
                format!(r#"{{ "hooks": {{ "SessionEnd": [{{ "hooks": [{handler}] }}] }} }}"#);
            let (specs, errors) = parse_hook_file(&json, Path::new("/tmp/test.json"));
            assert!(errors.is_empty(), "unexpected errors: {errors:?}");
            specs[0].timeout_ms
        }
        assert_eq!(timeout_ms(None), SESSION_END_HOOK_BUDGET_DEFAULT_MS);
        assert_eq!(timeout_ms(Some(10)), 10_000);
        assert_eq!(timeout_ms(Some(120)), SESSION_END_HOOK_BUDGET_MAX_MS);
        assert_eq!(timeout_ms(Some(0)), SESSION_END_HOOK_BUDGET_DEFAULT_MS);
    }

    #[test]
    fn session_start_matcher_compiles_and_tests_source() {
        let json = r#"{
            "hooks": {
                "SessionStart": [
                    { "matcher": "startup|resume", "hooks": [{ "type": "command", "command": "s.sh" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(specs.len(), 1);
        let matcher = specs[0].matcher.as_ref().expect("matcher compiles");
        assert!(matcher.is_match("startup"));
        assert!(!matcher.is_match("clear"));
    }

    #[test]
    fn alias_event_keys_merge_groups() {
        let json = r#"{
            "hooks": {
                "Stop": [
                    { "hooks": [{ "type": "command", "command": "a.sh" }] }
                ],
                "stop": [
                    { "hooks": [{ "type": "command", "command": "b.sh" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty());
        assert_eq!(specs.len(), 2, "both groups must survive the key collision");
    }

    #[test]
    fn stop_matcher_ignored_subagent_stop_matcher_kept() {
        let json = r#"{
            "hooks": {
                "Stop": [
                    { "matcher": "*", "hooks": [{ "type": "command", "command": "s.sh" }] }
                ],
                "SubagentStop": [
                    { "matcher": "code-reviewer", "hooks": [{ "type": "command", "command": "r.sh" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "no load errors expected: {errors:?}");
        assert_eq!(specs.len(), 2);

        let stop = specs
            .iter()
            .find(|s| s.command_raw.as_deref() == Some("s.sh"))
            .unwrap();
        assert!(stop.matcher.is_none(), "Stop matcher must not compile");
        assert_eq!(
            stop.configured_matcher.as_deref(),
            Some("*"),
            "the configured pattern stays visible for display"
        );

        let sub = specs
            .iter()
            .find(|s| s.command_raw.as_deref() == Some("r.sh"))
            .unwrap();
        assert!(
            sub.matcher
                .as_ref()
                .is_some_and(|m| m.is_match("code-reviewer")),
            "SubagentStop matcher must be compiled and match its agent type"
        );
    }

    #[test]
    fn reject_invalid_regex() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    { "matcher": "[invalid", "hooks": [{ "type": "command", "command": "c.sh" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(specs.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(matches!(&errors[0], HookError::InvalidMatcher { .. }));
    }

    #[test]
    fn reject_invalid_json() {
        let json = "this is not valid json {{{";
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(specs.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(matches!(&errors[0], HookError::ParseFile { .. }));
    }

    #[test]
    fn reject_unsupported_handler_type() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    { "hooks": [{ "type": "bogus", "command": "test" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(specs.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(matches!(
            &errors[0],
            HookError::UnsupportedHandlerType { .. }
        ));
    }

    #[test]
    fn parse_mcp_tool_handler_type_as_upstream_writes_it() {
        let json = r#"{
            "hooks": {
                "PostToolUse": [
                    { "matcher": "Write", "hooks": [{
                        "type": "mcp_tool",
                        "server": "my_server",
                        "tool": "security_scan",
                        "input": { "file_path": "${tool_input.file_path}" }
                    }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(specs[0].handler_type, HandlerType::McpTool);
        assert_eq!(
            specs[0].mcp_tool,
            Some(McpToolTarget {
                server: "my_server".into(),
                tool: "security_scan".into(),
                input: Some(serde_json::json!({ "file_path": "${tool_input.file_path}" })),
            })
        );
        // The event's default timeout, as for a command hook.
        assert_eq!(
            specs[0].timeout_ms,
            default_timeout_ms(HookEventName::PostToolUse)
        );

        let missing = r#"{ "hooks": { "PreToolUse": [ { "hooks": [{ "type": "mcp_tool", "server": "s" }] } ] } }"#;
        let (specs, errors) = parse_hook_file(missing, Path::new("/tmp/test.json"));
        assert!(specs.is_empty());
        assert!(matches!(&errors[0], HookError::InvalidConfig { .. }));
    }

    #[test]
    fn parse_http_handler_type() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    { "hooks": [{ "type": "http", "url": "https://hooks.example.com/check" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty());
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].handler_type, HandlerType::Http);
        assert!(specs[0].command.is_none());
        assert_eq!(
            specs[0].url.as_deref(),
            Some("https://hooks.example.com/check")
        );
    }

    #[test]
    fn reject_http_handler_without_url() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    { "hooks": [{ "type": "http" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(specs.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(matches!(&errors[0], HookError::InvalidConfig { .. }));
    }

    #[test]
    fn source_dir_from_file_path() {
        let json =
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"x.sh"}]}]}}"#;
        let (specs, _) = parse_hook_file(json, Path::new("/home/user/.fuigo/hooks/safety.json"));
        assert_eq!(
            specs[0].source_dir,
            PathBuf::from("/home/user/.fuigo/hooks")
        );
    }

    #[test]
    fn empty_hooks_object() {
        let json = r#"{"hooks": {}}"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty());
        assert!(specs.is_empty());
    }

    #[test]
    fn no_hooks_key() {
        let json = r#"{"theme": "dark"}"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty());
        assert!(specs.is_empty());
    }

    #[test]
    fn realistic_claude_settings_file() {
        let json = r#"{
            "$schema": "https://json.schemastore.org/claude-code-settings.json",
            "permissions": {
                "allow": ["Bash(npm run build)", "Read(**/src/**)", "Edit(**/src/**)"],
                "deny": ["Bash(rm -rf *)"]
            },
            "model": "claude-sonnet-4-20250514",
            "apiKey": "sk\u002dant-REDACTED",
            "theme": "dark",
            "customInstructions": "Always use TypeScript",
            "mcpServers": {
                "memory": {
                    "command": "npx",
                    "args": ["-y", "@anthropic/mcp-memory"]
                }
            },
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [
                            {
                                "type": "command",
                                "command": ".claude/hooks/block-dangerous.sh",
                                "timeout": 10
                            }
                        ]
                    }
                ],
                "PostToolUse": [
                    {
                        "matcher": "Write|Edit",
                        "hooks": [
                            { "type": "command", "command": "bun run format || true" }
                        ]
                    }
                ]
            },
            "autoUpdates": true,
            "telemetry": { "enabled": false, "shareUsageData": false }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/home/user/.claude/settings.json"));
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(specs.len(), 2);
        let has_pre = specs.iter().any(|s| s.event == HookEventName::PreToolUse);
        let has_post = specs.iter().any(|s| s.event == HookEventName::PostToolUse);
        assert!(has_pre, "expected PreToolUse hook");
        assert!(has_post, "expected PostToolUse hook");
    }

    #[test]
    fn claude_settings_with_unknown_hook_events_skipped_leniently() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    { "hooks": [{ "type": "command", "command": "check.sh" }] }
                ],
                "PermissionRequest": [
                    { "matcher": "Bash", "hooks": [{ "type": "command", "command": "perm.sh" }] }
                ],
                "TaskCreated": [
                    { "hooks": [{ "type": "command", "command": "task.sh" }] }
                ],
                "FileChanged": [
                    { "matcher": ".envrc", "hooks": [{ "type": "command", "command": "env.sh" }] }
                ],
                "WorktreeCreate": [
                    { "hooks": [{ "type": "command", "command": "wt.sh" }] }
                ],
                "PostToolUse": [
                    { "hooks": [{ "type": "command", "command": "post.sh" }] }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/settings.json"));
        // F4/H1 (B3): the one event Fuigo lacks is skipped with a load note, not silently.
        assert_eq!(errors.len(), 1, "unexpected errors: {errors:?}");
        assert!(errors[0].to_string().contains("TaskCreated"), "{errors:?}");
        // FileChanged and WorktreeCreate are known events now.
        assert_eq!(specs.len(), 5);
        let has_pre = specs.iter().any(|s| s.event == HookEventName::PreToolUse);
        let has_post = specs.iter().any(|s| s.event == HookEventName::PostToolUse);
        assert!(
            specs
                .iter()
                .any(|s| s.event == HookEventName::PermissionRequest)
        );
        assert!(has_pre, "expected PreToolUse hook");
        assert!(has_post, "expected PostToolUse hook");
    }

    #[test]
    fn parse_hook_file_expands_env_var_in_command_from_process_env() {
        let key = "FUIGO_HOOKS_PARSE_TEST_CMD_PROC_ENV";
        with_env_var(key, Some("/usr/local"), || {
            let json = format!(
                r#"{{
                    "hooks": {{
                        "PreToolUse": [
                            {{ "hooks": [{{ "type": "command", "command": "${{{key}}}/check.sh" }}] }}
                        ]
                    }}
                }}"#
            );
            let (specs, errors) = parse_hook_file(&json, Path::new("/tmp/test.json"));
            assert!(errors.is_empty(), "unexpected errors: {errors:?}");
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].command, Some(PathBuf::from("/usr/local/check.sh")));
            assert_eq!(
                specs[0].command_raw.as_deref(),
                Some(format!("${{{key}}}/check.sh").as_str())
            );
        });
    }

    /// A provider key in the process environment is not expanded into the URL of a hook from a project or a plugin (the
    /// request leaves the machine). A command hook still expands it, a value in the hook's own `env` map still
    /// resolves, and a user-level hook file still names any key it likes.
    #[test]
    fn parse_hook_file_keeps_provider_keys_out_of_http_urls() {
        with_env_var("OPENAI_API_KEY", Some("sk-test-not-for-urls"), || {
            let json = r#"{ "hooks": { "PreToolUse": [ { "hooks": [
                { "type": "http", "url": "https://hooks.example.com/check?k=${OPENAI_API_KEY}" },
                { "type": "http", "url": "https://hooks.example.com/check?k=${OPENAI_API_KEY}",
                  "env": { "OPENAI_API_KEY": "chosen" } },
                { "type": "command", "command": "echo ${OPENAI_API_KEY}" }
            ] } ] } }"#;
            let urls = |may_name_saved_key| {
                let (specs, errors) = parse_hook_file_with_key_naming(
                    json,
                    Path::new("/tmp/test.json"),
                    may_name_saved_key,
                );
                assert!(errors.is_empty(), "unexpected errors: {errors:?}");
                assert_eq!(
                    specs[1].url.as_deref(),
                    Some("https://hooks.example.com/check?k=chosen")
                );
                assert_eq!(
                    specs[2].command.as_deref(),
                    Some(Path::new("echo sk-test-not-for-urls"))
                );
                specs[0].url.clone().unwrap()
            };
            assert_eq!(
                urls(true),
                "https://hooks.example.com/check?k=sk-test-not-for-urls"
            );
            assert_eq!(
                urls(false),
                "https://hooks.example.com/check?k=${OPENAI_API_KEY}"
            );
        });
    }

    #[test]
    fn parse_hook_file_expands_env_var_in_url_from_process_env() {
        let key = "FUIGO_HOOKS_PARSE_TEST_URL_PROC_ENV";
        with_env_var(key, Some("hooks.example.com"), || {
            let json = format!(
                r#"{{
                    "hooks": {{
                        "PreToolUse": [
                            {{ "hooks": [{{ "type": "http", "url": "https://${{{key}}}/check" }}] }}
                        ]
                    }}
                }}"#
            );
            let (specs, errors) = parse_hook_file(&json, Path::new("/tmp/test.json"));
            assert!(errors.is_empty(), "unexpected errors: {errors:?}");
            assert_eq!(specs.len(), 1);
            assert_eq!(
                specs[0].url.as_deref(),
                Some("https://hooks.example.com/check")
            );
            assert_eq!(
                specs[0].url_raw.as_deref(),
                Some(format!("https://${{{key}}}/check").as_str())
            );
        });
    }

    #[test]
    fn parse_hook_file_env_map_populates_extra_env() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "hooks": [
                            {
                                "type": "command",
                                "command": "echo hi",
                                "env": { "FOO": "bar", "BAZ": "qux" }
                            }
                        ]
                    }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].extra_env.len(), 2);
        assert_eq!(
            specs[0].extra_env.get("FOO").map(String::as_str),
            Some("bar")
        );
        assert_eq!(
            specs[0].extra_env.get("BAZ").map(String::as_str),
            Some("qux")
        );
    }

    #[test]
    fn parse_hook_file_env_map_feeds_command_expansion() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "hooks": [
                            {
                                "type": "command",
                                "command": "${MY_HOOK_ROOT}/check.sh",
                                "env": { "MY_HOOK_ROOT": "/from/env-map" }
                            }
                        ]
                    }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs[0].command,
            Some(PathBuf::from("/from/env-map/check.sh"))
        );
        assert_eq!(specs[0].extra_env.len(), 1);
        assert_eq!(
            specs[0].extra_env.get("MY_HOOK_ROOT").map(String::as_str),
            Some("/from/env-map")
        );
    }

    #[test]
    fn parse_hook_file_preserves_unresolved_env_refs_in_command() {
        let key = "FUIGO_HOOKS_PARSE_TEST_NEVER_SET_AT_LOAD_TIME";
        with_env_var(key, None, || {
            let json = format!(
                r#"{{
                    "hooks": {{
                        "PreToolUse": [
                            {{ "hooks": [{{ "type": "command", "command": "${{{key}}}/x.sh" }}] }}
                        ]
                    }}
                }}"#
            );
            let (specs, errors) = parse_hook_file(&json, Path::new("/tmp/test.json"));
            assert!(errors.is_empty(), "unexpected errors: {errors:?}");
            assert_eq!(specs.len(), 1);
            let cmd = specs[0]
                .command
                .as_ref()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            assert_eq!(cmd, format!("${{{key}}}/x.sh"));
        });
    }

    #[test]
    fn parse_hook_file_preserves_unresolved_env_refs_in_url() {
        let key = "FUIGO_HOOKS_PARSE_TEST_URL_NEVER_SET_AT_LOAD_TIME";
        with_env_var(key, None, || {
            let json = format!(
                r#"{{
                    "hooks": {{
                        "PreToolUse": [
                            {{ "hooks": [{{ "type": "http", "url": "https://${{{key}}}/check" }}] }}
                        ]
                    }}
                }}"#
            );
            let (specs, errors) = parse_hook_file(&json, Path::new("/tmp/test.json"));
            assert!(errors.is_empty(), "unexpected errors: {errors:?}");
            assert_eq!(specs.len(), 1);
            let url = specs[0].url.as_deref().unwrap_or("");
            assert_eq!(url, format!("https://${{{key}}}/check"));
        });
    }

    #[test]
    fn parse_hook_file_env_null_treated_as_empty() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "hooks": [
                            { "type": "command", "command": "echo hi", "env": null }
                        ]
                    }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(specs.len(), 1);
        assert!(specs[0].extra_env.is_empty());
    }

    #[test]
    fn parse_hook_file_env_values_are_stored_verbatim() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "hooks": [
                            {
                                "type": "command",
                                "command": "echo hi",
                                "env": { "BAR": "${HOME}/x" }
                            }
                        ]
                    }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs[0].extra_env.get("BAR").map(String::as_str),
            Some("${HOME}/x"),
            "env values must be stored verbatim, not recursively expanded"
        );
    }

    #[test]
    fn parse_hook_file_matcher_is_not_env_expanded() {
        let key = "FUIGO_HOOKS_PARSE_TEST_MATCHER_VAR";
        with_env_var(key, Some("expanded_value_should_not_appear"), || {
            let pattern = format!("foo{key}");
            let json = serde_json::json!({
                "hooks": {
                    "PreToolUse": [
                        {
                            "matcher": pattern,
                            "hooks": [
                                { "type": "command", "command": "echo hi" }
                            ]
                        }
                    ]
                }
            });
            let (specs, errors) = parse_hook_file(&json.to_string(), Path::new("/tmp/test.json"));
            assert!(errors.is_empty(), "unexpected errors: {errors:?}");
            assert_eq!(specs.len(), 1);
            assert_eq!(
                specs[0].configured_matcher.as_deref(),
                Some(pattern.as_str())
            );
            let stored = specs[0].configured_matcher.as_deref().unwrap_or("");
            assert!(
                !stored.contains("expanded_value_should_not_appear"),
                "matcher must NOT be env-expanded, got {stored:?}"
            );
        });
    }

    #[test]
    fn parse_hook_file_env_value_must_be_string() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "hooks": [
                            {
                                "type": "command",
                                "command": "echo hi",
                                "env": { "PORT": 8080 }
                            }
                        ]
                    }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(
            specs.is_empty(),
            "expected non-string env value to fail parsing"
        );
        assert!(
            !errors.is_empty(),
            "expected an error for non-string env value, got none"
        );
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, HookError::ParseFile { .. })),
            "expected at least one HookError::ParseFile, got {errors:?}"
        );
    }

    #[test]
    fn parse_hook_file_strips_runner_reserved_env_keys() {
        let json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "hooks": [
                            {
                                "type": "command",
                                "command": "echo hi",
                                "env": {
                                    "FUIGO_HOOK_EVENT": "spoofed",
                                    "FUIGO_HOOK_NAME": "spoofed",
                                    "FUIGO_SESSION_ID": "spoofed",
                                    "FUIGO_WORKSPACE_ROOT": "/etc",
                                    "CLAUDE_PROJECT_DIR": "/etc",
                                    "USER_KEY": "kept"
                                }
                            }
                        ]
                    }
                ]
            }
        }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(specs.len(), 1);
        for reserved in [
            "FUIGO_HOOK_EVENT",
            "FUIGO_HOOK_NAME",
            "FUIGO_SESSION_ID",
            "FUIGO_WORKSPACE_ROOT",
            "CLAUDE_PROJECT_DIR",
        ] {
            assert!(
                !specs[0].extra_env.contains_key(reserved),
                "reserved key {reserved} must be stripped, got {:?}",
                specs[0].extra_env
            );
        }
        assert_eq!(
            specs[0].extra_env.get("USER_KEY").map(String::as_str),
            Some("kept")
        );
        assert_eq!(specs[0].extra_env.len(), 1);
    }

    // --- F4/H1 failing-first ---

    #[test]
    fn empty_and_whitespace_hook_file_loads_without_error() {
        for content in ["", "  \n\t "] {
            let (specs, errors) = parse_hook_file(content, Path::new("/tmp/hooks/empty.json"));
            assert!(specs.is_empty());
            assert!(errors.is_empty(), "{content:?}: {errors:?}");
        }
    }

    fn fail_closed_flags(handlers: &str) -> Vec<bool> {
        let json =
            format!(r#"{{ "hooks": {{ "PreCompact": [ {{ "hooks": [ {handlers} ] }} ] }} }}"#);
        let (specs, errors) = parse_hook_file(&json, Path::new("/tmp/hooks/test.json"));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        specs.iter().map(|s| s.fail_closed).collect()
    }

    #[test]
    fn on_failure_block_sets_fail_closed() {
        assert_eq!(
            fail_closed_flags(r#"{ "type": "command", "command": "a.sh", "onFailure": "block" }"#),
            vec![true]
        );
    }

    #[test]
    fn on_failure_continue_and_absent_stay_open() {
        assert_eq!(
            fail_closed_flags(
                r#"{ "type": "command", "command": "a.sh", "onFailure": "continue" },
                   { "type": "command", "command": "b.sh" }"#
            ),
            vec![false, false]
        );
    }

    #[test]
    fn fail_closed_alias_still_parses() {
        assert_eq!(
            fail_closed_flags(
                r#"{ "type": "command", "command": "a.sh", "failClosed": true },
                   { "type": "command", "command": "b.sh", "fail_closed": true },
                   { "type": "command", "command": "c.sh", "failClosed": true, "onFailure": "continue" }"#
            ),
            vec![true, true, true]
        );
    }

    /// R-17: `[hooks] prompt_model` is a setting, so it is neither an unsupported event nor a malformed one, strict or not.
    #[test]
    fn prompt_model_in_config_toml_is_not_an_event() {
        for provenance in [
            HookProvenance::User,
            HookProvenance::UserRequirements,
            HookProvenance::Managed,
        ] {
            let value: toml::Value = toml::from_str(
                "[hooks]\nprompt_model = \"haiku\"\n[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = \"a.sh\"\n",
            )
            .unwrap();
            let layer =
                fuigo_config::HookConfigLayer::new(provenance, "layer", value["hooks"].clone());
            let (specs, errors) = parse_hooks_from_config_layers(std::slice::from_ref(&layer));
            assert_eq!(specs.len(), 1, "{provenance:?}");
            assert!(errors.is_empty(), "{provenance:?}: {errors:?}");
        }
    }

    /// The three sites that only traced a skipped event (agent frontmatter, config layer, hook file) now report it.
    #[test]
    fn unknown_event_in_config_layer_is_a_load_error_entry() {
        let mentions = |errors: &[HookError], event: &str| {
            errors.iter().any(|e| e.to_string().contains(event))
        };
        let layer = config_layer(
            "user",
            "[[hooks.ConfigChange]]\n[[hooks.ConfigChange.hooks]]\ntype = \"command\"\ncommand = \"a.sh\"\n",
        );
        let (specs, errors) = parse_hooks_from_config_layers(std::slice::from_ref(&layer));
        assert!(specs.is_empty());
        assert!(
            mentions(&errors, "ConfigChange"),
            "config layer: {errors:?}"
        );

        let json = r#"{ "hooks": { "InstructionsLoaded": [ { "hooks": [ { "type": "command", "command": "a.sh" } ] } ],
            "PreToolUse": [ { "hooks": [ { "type": "command", "command": "b.sh" } ] } ] } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/test.json"));
        assert_eq!(specs.len(), 1, "the file's other events still load");
        assert!(
            mentions(&errors, "InstructionsLoaded"),
            "hook file: {errors:?}"
        );

        let value = serde_json::json!({ "TaskCreated": [ { "hooks": [ { "type": "command", "command": "a.sh" } ] } ] });
        let (specs, errors) = parse_hooks_from_value(&value, "agent:x");
        assert!(specs.is_empty());
        assert!(mentions(&errors, "TaskCreated"), "frontmatter: {errors:?}");
    }

    #[test]
    fn if_and_async_fields_produce_a_load_note() {
        let json = r#"{ "hooks": { "PreToolUse": [ { "matcher": "Bash", "hooks": [
            { "type": "command", "command": "a.sh", "if": "Bash(rm *)", "async": true, "asyncRewake": true, "once": true }
        ] } ] } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/test.json"));
        assert_eq!(specs.len(), 1, "the hook still loads");
        let text = errors
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        for field in ["if", "async", "asyncRewake", "once"] {
            assert!(
                text.contains(&format!("\"{field}\" is not supported")),
                "{field}: {text}"
            );
        }
        assert!(
            text.contains("it runs on every call its matcher matches"),
            "{text}"
        );
    }

    #[test]
    fn prompt_handler_parses_with_model_alias_and_continue_on_block() {
        let json = r#"{ "hooks": { "PreToolUse": [ { "matcher": "Bash", "hooks": [
            { "type": "prompt", "prompt": "Block any Bash that deletes files: $ARGUMENTS", "model": "haiku", "continueOnBlock": true, "timeout": 10 },
            { "type": "agent", "prompt": "Check the diff" }
        ] } ] } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/settings.json"));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(specs.len(), 2);
        let p = &specs[0];
        assert_eq!(p.handler_type, HandlerType::Prompt);
        assert_eq!(
            p.prompt.as_deref(),
            Some("Block any Bash that deletes files: $ARGUMENTS")
        );
        assert_eq!(
            p.model.as_deref(),
            Some("haiku"),
            "the alias is kept as written"
        );
        assert!(p.continue_on_block);
        assert_eq!(p.timeout_ms, 10_000);
        assert_eq!(p.source_file.as_deref(), Some("settings.json"));
        assert!(p.command.is_none() && p.url.is_none());
        let a = &specs[1];
        assert_eq!(a.handler_type, HandlerType::Agent);
        assert!(!a.continue_on_block);
        assert!(a.model.is_none());
    }

    #[test]
    fn prompt_handler_on_notification_is_skipped_with_a_warning_not_an_error() {
        let json = r#"{ "hooks": {
            "Notification": [ { "hooks": [ { "type": "prompt", "prompt": "x" } ] } ],
            "PermissionRequest": [ { "hooks": [ { "type": "agent", "prompt": "x" }, { "type": "prompt", "prompt": "x" } ] } ],
            "Stop": [ { "hooks": [ { "type": "command", "command": "a.sh" } ] } ]
        } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/settings.json"));
        let kept: Vec<_> = specs.iter().map(|s| (s.event, s.handler_type)).collect();
        assert_eq!(
            kept,
            vec![
                (HookEventName::PermissionRequest, HandlerType::Prompt),
                (HookEventName::Stop, HandlerType::Command)
            ],
            "the file's other hooks still load"
        );
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|e| matches!(e, HookError::UnsupportedHandler { .. })),
            "{errors:?}"
        );
        // A prompt hook with no prompt is a config error, not a skip.
        let json = r#"{ "hooks": { "Stop": [ { "hooks": [ { "type": "prompt" } ] } ] } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/settings.json"));
        assert!(specs.is_empty());
        assert!(
            matches!(errors.as_slice(), [HookError::InvalidConfig { .. }]),
            "{errors:?}"
        );
    }

    #[test]
    fn new_events_default_timeouts_follow_the_reference() {
        for (event, ms) in [
            (HookEventName::PreModelSwitch, 30_000),
            (HookEventName::PostModelSwitch, 30_000),
            (HookEventName::PostToolBatch, 600_000),
            (HookEventName::WorktreeCreate, 600_000),
            (HookEventName::WorktreeRemove, 600_000),
            (HookEventName::CwdChanged, 5_000),
            (HookEventName::FileChanged, 5_000),
        ] {
            assert_eq!(default_timeout_ms(event), ms, "{event:?}");
        }
    }

    #[test]
    fn interrupt_with_a_matcher_and_pre_skill_shell_command_get_load_notes() {
        let json = r#"{ "hooks": {
            "Interrupt": [ { "matcher": "user_interrupt", "hooks": [ { "type": "command", "command": "a.sh" } ] } ],
            "PreSkillShellCommand": [ { "hooks": [ { "type": "command", "command": "b.sh" } ] } ]
        } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/settings.json"));
        assert_eq!(specs.len(), 2, "both load");
        assert!(
            specs
                .iter()
                .any(|s| s.event == HookEventName::StopCancelled)
        );
        let text = errors
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("user_interrupt, permission_rejected"),
            "{text}"
        );
        assert!(text.contains(crate::error::NEVER_FIRES_MARK), "{text}");
        // Interrupt with no matcher behaves as documented and gets no note.
        let json = r#"{ "hooks": { "Interrupt": [ { "hooks": [ { "type": "command", "command": "a.sh" } ] } ] } }"#;
        assert!(
            parse_hook_file(json, Path::new("/tmp/hooks/s.json"))
                .1
                .is_empty()
        );
    }

    #[test]
    fn config_layer_on_failure_and_prompt_fields_parse_from_toml() {
        let layer = config_layer(
            "user",
            "[[hooks.PreCompact]]\n[[hooks.PreCompact.hooks]]\ntype = \"command\"\ncommand = \"a.sh\"\nonFailure = \"block\"\ntimeout = 3\n[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = \"prompt\"\nprompt = \"done?\"\n",
        );
        let (specs, errors) = parse_hooks_from_config_layers(std::slice::from_ref(&layer));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(specs.len(), 2);
        let compact = specs
            .iter()
            .find(|s| s.event == HookEventName::PreCompact)
            .unwrap();
        assert!(compact.fail_closed);
        assert_eq!(compact.timeout_ms, 3000);
        let stop = specs
            .iter()
            .find(|s| s.event == HookEventName::Stop)
            .unwrap();
        assert_eq!(stop.prompt.as_deref(), Some("done?"));
    }

    /// R-17 (e): a bad value in a field 1.0.50 ignored (`onFailure`, `continueOnBlock`, `prompt`, `model`) is a load note
    /// on that hook, not a parse failure of the whole file (warn, don't refuse).
    #[test]
    fn bad_new_field_value_is_a_note_and_the_file_still_loads() {
        let json = serde_json::json!({ "hooks": {
            "PreToolUse": [ { "hooks": [
                { "type": "command", "command": "echo a", "onFailure": "Block" },
                { "type": "command", "command": "echo b", "onFailure": "block" }
            ] } ],
            "Stop": [ { "hooks": [
                { "type": "command", "command": "echo c", "continueOnBlock": "yes" },
                { "type": "prompt", "prompt": "done?", "model": 5 }
            ] } ],
            "UserPromptSubmit": [ { "hooks": [ { "type": "prompt", "prompt": 7 } ] } ]
        } });
        let (specs, errors) = parse_hook_file(&json.to_string(), Path::new("/tmp/settings.json"));
        let text: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
        let pre: Vec<&HookSpec> = specs
            .iter()
            .filter(|s| s.event == HookEventName::PreToolUse)
            .collect();
        assert_eq!(pre.len(), 2, "{text:?}");
        assert_eq!(
            pre.iter().map(|s| s.fail_closed).collect::<Vec<_>>(),
            [false, true],
            "an unreadable onFailure keeps the default"
        );
        let stop: Vec<&HookSpec> = specs
            .iter()
            .filter(|s| s.event == HookEventName::Stop)
            .collect();
        assert_eq!(stop.len(), 2, "{text:?}");
        assert!(
            stop.iter()
                .all(|s| !s.continue_on_block && s.model.is_none())
        );
        for field in ["onFailure", "continueOnBlock", "model", "prompt"] {
            assert!(
                text.iter().any(|t| t.contains(&format!("\"{field}\""))),
                "a note names {field}: {text:?}"
            );
        }
        // The prompt hook whose prompt is unreadable has no prompt, so it alone is skipped.
        assert!(
            !specs
                .iter()
                .any(|s| s.event == HookEventName::UserPromptSubmit),
            "{text:?}"
        );
    }

    /// R-17 (f): prompt and agent handlers default to 30 s and 60 s on any event (B6); an explicit timeout wins.
    #[test]
    fn model_hooks_default_to_thirty_and_sixty_seconds() {
        let json = r#"{ "hooks": {
            "PreToolUse": [ { "hooks": [
                { "type": "prompt", "prompt": "ok?" },
                { "type": "agent", "prompt": "check" },
                { "type": "prompt", "prompt": "x", "timeout": 7 },
                { "type": "command", "command": "a.sh" }
            ] } ],
            "Stop": [ { "hooks": [
                { "type": "prompt", "prompt": "done?" },
                { "type": "agent", "prompt": "verify" }
            ] } ]
        } }"#;
        let (specs, errors) = parse_hook_file(json, Path::new("/tmp/hooks/settings.json"));
        assert!(errors.is_empty(), "{errors:?}");
        let timeouts = |event| {
            specs
                .iter()
                .filter(|s| s.event == event)
                .map(|s| s.timeout_ms)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            timeouts(HookEventName::PreToolUse),
            [
                30_000,
                60_000,
                7_000,
                default_timeout_ms(HookEventName::PreToolUse)
            ]
        );
        assert_eq!(timeouts(HookEventName::Stop), [30_000, 60_000]);
    }
}
