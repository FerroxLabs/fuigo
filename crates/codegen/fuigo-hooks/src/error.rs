use std::path::PathBuf;

/// Errors that can occur during hook loading, parsing, or execution.
#[derive(Debug, thiserror::Error)]
pub enum HookError {
    #[error("failed to read hook file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse hook file {path}: {detail}")]
    ParseFile { path: PathBuf, detail: String },

    #[error("hook {name} in {path}: invalid regex pattern: {source}")]
    InvalidMatcher {
        name: String,
        path: PathBuf,
        source: regex::Error,
    },

    #[error("hook {name} timed out after {elapsed_ms}ms")]
    Timeout { name: String, elapsed_ms: u64 },

    #[error("hook {name} command failed: {source}")]
    CommandFailed {
        name: String,
        source: std::io::Error,
    },

    #[error("hook {name} produced invalid output: {detail}")]
    InvalidOutput { name: String, detail: String },

    #[error("hook {name}: command not found or not executable: {path}")]
    CommandNotFound { name: String, path: PathBuf },

    #[error("hook {name} in {path}: {detail}")]
    InvalidConfig {
        name: String,
        path: PathBuf,
        detail: String,
    },

    #[error(
        "hook {name} in {path}: unsupported handler type '{handler_type}', expected 'command', 'http', 'mcp_tool', 'prompt' or 'agent'"
    )]
    UnsupportedHandlerType {
        name: String,
        path: PathBuf,
        handler_type: String,
    },

    /// Non-fatal: an event name Fuigo does not run (the file's other events still load). `gate` is true when Claude
    /// Code's event could block an action, so losing it is louder.
    #[error("{}", unsupported_event_text(path, event, *gate))]
    UnsupportedEvent {
        path: PathBuf,
        event: String,
        gate: bool,
    },

    /// Non-fatal: the hook loads and runs, but a setting on it is not applied as written (a Claude Code field Fuigo
    /// lacks, a value it cannot read, or what an `Interrupt` matcher tests).
    #[error("hook {name} in {}{IGNORED_SETTING_MARK}{detail}", path.display())]
    IgnoredSetting {
        name: String,
        path: PathBuf,
        detail: String,
    },

    /// Non-fatal: a `prompt` or `agent` handler on an event that takes no model-evaluated hooks.
    #[error("{}{UNSUPPORTED_HANDLER_MARK}{handler} on {event}", path.display())]
    UnsupportedHandler {
        path: PathBuf,
        event: String,
        handler: String,
    },
}

/// Claude Code events that can block an action and that Fuigo has no equivalent of (F4 B1).
const CLAUDE_GATE_EVENTS_FUIGO_LACKS: &[&str] = &[
    "UserPromptExpansion",
    "TaskCreated",
    "TaskCompleted",
    "TeammateIdle",
    "ConfigChange",
    "Elicitation",
    "ElicitationResult",
];

/// Stable markers in the load-note texts, so the session notice can group the notes from the `String` form the
/// session keeps (as `health::CONFIG_FAILURE_PREFIX` does for run failures).
pub const UNSUPPORTED_GATE_MARK: &str =
    ": hook event not supported (it would have blocked actions): ";
pub const UNSUPPORTED_EVENT_MARK: &str = ": hook event not supported (Fuigo has no such event): ";
pub const NEVER_FIRES_MARK: &str = ": hook event accepted but never fires: ";
pub const UNSUPPORTED_HANDLER_MARK: &str = ": hook handler not supported on this event: ";
/// Before the detail of a note on a hook that still runs; the detail starts with the setting's name in quotes.
pub const IGNORED_SETTING_MARK: &str = ": hook still runs, with a note: ";

/// The event that loads but never fires (`PreSkillShellCommand`).
const NEVER_FIRING_EVENTS: &[&str] = &[
    "PreSkillShellCommand",
    "pre_skill_shell_command",
    "preSkillShellCommand",
];

fn unsupported_event_text(path: &std::path::Path, event: &str, gate: bool) -> String {
    let mark = if NEVER_FIRING_EVENTS.contains(&event) {
        NEVER_FIRES_MARK
    } else if gate {
        UNSUPPORTED_GATE_MARK
    } else {
        UNSUPPORTED_EVENT_MARK
    };
    format!("{}{mark}{event}", path.display())
}

impl HookError {
    /// The load note for an event key Fuigo does not run, read from `path`.
    pub fn unsupported_event(path: &std::path::Path, event: &str) -> Self {
        Self::UnsupportedEvent {
            path: path.to_path_buf(),
            event: event.to_string(),
            gate: CLAUDE_GATE_EVENTS_FUIGO_LACKS
                .iter()
                .any(|gate| gate.eq_ignore_ascii_case(event)),
        }
    }
}
