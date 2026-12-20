//! Streaming reducers that fold the agent ACP event stream into NDJSON lines.
//! Each wire format has one `Reducer` impl, selected by [`reducer_for`].
//! This module owns the shared [`StreamEvent`]/[`Reducer`] types; each format is a submodule.

use agent_client_protocol as proto;
use serde::Serialize;
use serde_json::{Value, json};

use crate::headless::{HeadlessDenial, OutputFormat};

mod acp;
mod messages;

use self::acp::AcpReducer;
use self::messages::MessagesReducer;
use fuigo_shell::extensions::notification::ResponseUsage;

/// Serialize a wire line, degrading to an `error` line rather than panicking.
pub(crate) fn to_line<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value)
        .unwrap_or_else(|e| json!({"type": "error", "message": format!("serialize failed: {e}")}))
}

/// Merge the camelCase `structuredOutput`/`structuredOutputError` fields into a terminal wire line.
/// `Ok` stamps the value, `Err` stamps null plus the error.
pub(crate) fn attach_structured_output(
    target: &mut Value,
    structured: Option<Result<Value, String>>,
) {
    match structured {
        None => {}
        Some(Ok(value)) => target["structuredOutput"] = value,
        Some(Err(err)) => {
            target["structuredOutput"] = Value::Null;
            target["structuredOutputError"] = err.into();
        }
    }
}

/// One event from the agent stream, independent of transport; the single input every reducer folds.
pub(crate) enum StreamEvent {
    AgentMessage(String),
    AgentThought(String),
    ToolCall(ToolCallEvent),
    ToolCallUpdate(ToolCallUpdateEvent),
    Plan(Value),
    /// Session metadata; `skills` is the subset of `commands` that are skills.
    AvailableCommands {
        tools: Vec<String>,
        commands: Vec<String>,
        skills: Vec<String>,
    },
    Lifecycle(Lifecycle),
    /// One model response opened (Messages backend); it carries the real id, model, and input-side token counts.
    ResponseStarted {
        message_id: Option<String>,
        model: Option<String>,
        input_tokens: u64,
        cache_read_input_tokens: u64,
        cache_creation_input_tokens: u64,
    },
    /// One reasoning block finished (Messages backend); it carries its signature for the in-order `signature_delta`.
    ReasoningCompleted {
        signature: Option<String>,
    },
    /// One `redacted_thinking` block (Messages backend); `data` is the opaque blob, kept verbatim and in order.
    RedactedThinking {
        data: String,
    },
    /// P188: the model request streaming the current response failed after output and is being resent
    /// (`retry_state` with `discardEmitted`). Everything the current response streamed is void; the resend streams
    /// the reply again. `message_id` is the discarded response's id when the backend gave one.
    ResponseDiscarded {
        message_id: Option<String>,
        /// The dead attempt's `_meta.streamStartMs`, when the shell named it.
        stream_start_ms: Option<i64>,
    },
    /// One model response finished; it carries its stop reason, id, usage, signature, and stop sequence.
    ResponseCompleted {
        message_id: Option<String>,
        stop_reason: Option<String>,
        usage: Option<ResponseUsage>,
        signature: Option<String>,
        /// Provider's matched stop sequence; set only by the Messages reducer.
        stop_sequence: Option<String>,
    },
}

pub(crate) struct ToolCallEvent {
    tool_call_id: String,
    title: String,
    tool_kind: Option<String>,
    status: Option<proto::ToolCallStatus>,
    tool_name: String,
    raw_input: Value,
    content: Value,
    locations: Value,
    /// True for Fuigo's backend `web_search`; it is folded inline instead of taking the split path client tools take.
    backend_web_search: bool,
}

#[cfg(test)]
impl ToolCallEvent {
    /// A pending client-path tool call, as a hosted x_search reports one mid-response.
    pub(crate) fn hosted_for_test(id: &str, name: &str) -> Self {
        Self {
            tool_call_id: id.to_string(),
            title: name.to_string(),
            tool_kind: None,
            status: Some(proto::ToolCallStatus::Pending),
            tool_name: name.to_string(),
            raw_input: serde_json::json!({}),
            content: Value::Null,
            locations: Value::Null,
            backend_web_search: false,
        }
    }
}

pub(crate) struct ToolCallUpdateEvent {
    tool_call_id: String,
    status: Option<proto::ToolCallStatus>,
    content: Value,
    raw_output: Value,
    locations: Value,
}

pub(crate) enum Lifecycle {
    CompactStarted {
        percentage: u8,
    },
    CompactCompleted {
        pre_tokens: u64,
    },
    CompactFailed {
        error: String,
    },
    CompactCancelled,
    AutoContinue {
        total_tokens: u64,
    },
    ImageCompressed {
        message: String,
    },
    /// A config source was refused a reference to the saved API key (P133).
    ConfigNotice {
        message: String,
    },
    MemoryFlushStarted,
    MemoryFlushCompleted {
        result: String,
        path: Option<String>,
    },
}

/// Longest server name (in characters) a start-failure warning carries.
const MCP_START_FAILED_NAME_MAX_CHARS: usize = 80;

/// Cut `text` to `max` characters, marking the cut.
fn cap_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// The fixed, safe-to-print reason for a start failure. The raw error text is never used: it can hold URL passwords,
/// header values, tokens, env strings and command-line arguments.
pub(crate) fn mcp_start_failed_reason(
    kind: fuigo_shell::extensions::mcp::McpFailureKind,
) -> String {
    use fuigo_shell::extensions::mcp::McpFailureKind as K;
    match kind {
        K::CommandNotStarted => "the command could not be started".to_string(),
        K::ExitedBeforeAnswer => "the server exited before it answered".to_string(),
        K::Timeout { secs } => format!("the server did not answer within {secs} s"),
        K::Unreachable => "the server could not be reached".to_string(),
        K::ServerRejected => "the server rejected the connection (it may need sign-in)".to_string(),
        K::NeedsAuth | K::Other | K::Unknown => "the start-up handshake failed".to_string(),
    }
}

impl Lifecycle {
    /// The warning for an MCP server that failed to start, with the name as printed (the de-duplication key). Rides the
    /// existing `ConfigNotice` path: a `warning:` line on stderr for `plain`/`json`, a lifecycle line for the streaming formats.
    pub(crate) fn mcp_start_failed(
        name: &str,
        kind: fuigo_shell::extensions::mcp::McpFailureKind,
    ) -> (String, Self) {
        let name = fuigo_tty_utils::scrub_unsafe_display(name, Some(' '));
        let name = cap_chars(name.trim(), MCP_START_FAILED_NAME_MAX_CHARS).replace('"', "'");
        let reason = mcp_start_failed_reason(kind);
        let notice = Lifecycle::ConfigNotice {
            message: format!(
                "MCP server \"{name}\" failed to start: {reason}. Run `fuigo mcp doctor`."
            ),
        };
        (name, notice)
    }

    /// The human-readable `plain` line for this lifecycle event.
    pub(crate) fn plain_message(&self) -> String {
        match self {
            Lifecycle::CompactStarted { percentage } => {
                format!("Auto-compacting conversation ({percentage}% full)...")
            }
            Lifecycle::CompactCompleted { .. } => "Conversation compacted.".to_string(),
            Lifecycle::CompactFailed { error } if error.trim().is_empty() => {
                "Auto-compact failed.".to_string()
            }
            Lifecycle::CompactFailed { error } => {
                // Plain output is line-oriented, so the two-line error message collapses to one; JSON carries the raw string
                // The hyphen matches the TUI
                // The error is untrusted text printed to a terminal: hidden characters and controls go before the join
                let clean = fuigo_tty_utils::scrub_unsafe_display(error, Some(' '));
                let single_line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
                format!("Auto-compact failed - {single_line}")
            }
            Lifecycle::CompactCancelled => "Auto-compact cancelled.".to_string(),
            Lifecycle::AutoContinue { .. } => "Resumed after compaction.".to_string(),
            Lifecycle::ImageCompressed { message } => message.clone(),
            // Config keys, paths and server names come from project files, so the notice is untrusted text on stderr
            Lifecycle::ConfigNotice { message } => {
                format!(
                    "warning: {}",
                    fuigo_tty_utils::scrub_unsafe_display(message, Some(' '))
                )
            }
            Lifecycle::MemoryFlushStarted => "Memory flush started.".to_string(),
            // `result` can hold an API error message and `path` a project path: both are untrusted text on stderr
            Lifecycle::MemoryFlushCompleted { result, path } => {
                let result = fuigo_tty_utils::scrub_unsafe_display(result, Some(' '));
                match path {
                    Some(path) => {
                        let path = fuigo_tty_utils::scrub_unsafe_display(path, Some(' '));
                        format!("Memory flush {result}: {path}")
                    }
                    None => format!("Memory flush {result}."),
                }
            }
        }
    }
}

/// The `streaming-json` wire token for an ACP [`proto::ToolKind`].
/// The match is typed rather than serde so renaming a variant is a compile error, not a dropped `None`.
pub(crate) fn tool_kind_wire(kind: proto::ToolKind) -> Option<String> {
    let token = match kind {
        proto::ToolKind::Read => "read",
        proto::ToolKind::Edit => "edit",
        proto::ToolKind::Delete => "delete",
        proto::ToolKind::Move => "move",
        proto::ToolKind::Search => "search",
        proto::ToolKind::Execute => "execute",
        proto::ToolKind::Think => "think",
        proto::ToolKind::Fetch => "fetch",
        proto::ToolKind::SwitchMode => "switch_mode",
        proto::ToolKind::Other => "other",
        _ => return serde_wire_token(&kind),
    };
    Some(token.to_string())
}

/// The `streaming-json` wire token for an ACP [`proto::ToolCallStatus`] (see [`tool_kind_wire`]).
pub(crate) fn tool_call_status_wire(status: proto::ToolCallStatus) -> Option<String> {
    let token = match status {
        proto::ToolCallStatus::Pending => "pending",
        proto::ToolCallStatus::InProgress => "in_progress",
        proto::ToolCallStatus::Completed => "completed",
        proto::ToolCallStatus::Failed => "failed",
        _ => return serde_wire_token(&status),
    };
    Some(token.to_string())
}

/// Fallback wire token for a future `#[non_exhaustive]` ACP variant not covered above.
fn serde_wire_token<T: serde::Serialize>(value: &T) -> Option<String> {
    match serde_json::to_value(value) {
        Ok(Value::String(s)) => Some(s),
        _ => None,
    }
}

/// Serialize an ACP value expected to be a JSON array, degrading to `[]` on failure.
fn json_array_or_empty<T: serde::Serialize>(value: &T) -> Value {
    match serde_json::to_value(value) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "headless: failed to serialize ACP value; emitting []");
            json!([])
        }
    }
}

/// Canonical model-facing tool name from the `fuigo/tool` `_meta` envelope, else the display title, else kind, else `"tool"`.
/// The shell stamps the wire name (`bash`, `x_search`, `read_file`) under `fuigo/tool.name`; the human title (`Execute ...`, `X search:`) is the fallback.
fn tool_name_from(meta: Option<&proto::Meta>, title: &str, kind: Option<&str>) -> String {
    if let Some(meta) = meta
        && let Some(name) = meta
            .get("fuigo/tool")
            .and_then(|v| v.get("name"))
            .and_then(|v| v.as_str())
        && !name.is_empty()
    {
        return name.to_string();
    }
    if !title.is_empty() {
        return title.to_string();
    }
    if let Some(kind) = kind
        && !kind.is_empty()
    {
        return kind.to_string();
    }
    "tool".to_string()
}

/// True iff `tc` is Fuigo's backend `web_search` (`_meta.backend` and `raw_input.variant == "WebSearch"`).
fn is_backend_web_search(meta: Option<&proto::Meta>, raw_input: &Value) -> bool {
    let backend = meta
        .and_then(|m| m.get("backend"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_web_search = raw_input.get("variant").and_then(Value::as_str) == Some("WebSearch");
    backend && is_web_search
}

/// Canonical tool kind from the `fuigo/tool` `_meta` envelope, else the ACP `ToolCall.kind`.
/// Client tools register as `ToolKind::Other` on the early notification, so the real kind (`read`, `edit`, `execute`) arrives in `fuigo/tool.kind`.
fn tool_kind_from(meta: Option<&proto::Meta>, kind: proto::ToolKind) -> Option<String> {
    if let Some(meta) = meta
        && let Some(k) = meta
            .get("fuigo/tool")
            .and_then(|v| v.get("kind"))
            .and_then(|v| v.as_str())
        && !k.is_empty()
    {
        return Some(k.to_string());
    }
    tool_kind_wire(kind)
}

pub(crate) fn tool_call_event(tc: &proto::ToolCall) -> ToolCallEvent {
    let tool_kind = tool_kind_from(tc.meta.as_ref(), tc.kind);
    let tool_name = tool_name_from(tc.meta.as_ref(), &tc.title, tool_kind.as_deref());
    let raw_input = tc.raw_input.clone().unwrap_or(Value::Null);
    let backend_web_search = is_backend_web_search(tc.meta.as_ref(), &raw_input);
    ToolCallEvent {
        tool_call_id: tc.tool_call_id.0.to_string(),
        title: tc.title.clone(),
        tool_kind,
        status: Some(tc.status),
        tool_name,
        raw_input,
        content: json_array_or_empty(&tc.content),
        locations: json_array_or_empty(&tc.locations),
        backend_web_search,
    }
}

fn tool_call_update_event(tcu: &proto::ToolCallUpdate) -> ToolCallUpdateEvent {
    ToolCallUpdateEvent {
        tool_call_id: tcu.tool_call_id.0.to_string(),
        status: tcu.fields.status,
        content: tcu
            .fields
            .content
            .as_ref()
            .map_or_else(|| json!([]), json_array_or_empty),
        raw_output: tcu.fields.raw_output.clone().unwrap_or(Value::Null),
        locations: tcu
            .fields
            .locations
            .as_ref()
            .map_or_else(|| json!([]), json_array_or_empty),
    }
}

fn tools_from_meta(meta: Option<&proto::Meta>) -> Vec<String> {
    meta.and_then(|m| m.get("tools"))
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn command_names(commands: &[proto::AvailableCommand]) -> Vec<String> {
    commands.iter().map(|c| c.name.clone()).collect()
}

/// Skill names from the `AvailableCommandsUpdate`: commands stamped with `_meta.scope` and `_meta.path`.
pub(crate) fn skill_names(commands: &[proto::AvailableCommand]) -> Vec<String> {
    commands
        .iter()
        .filter(|c| {
            c.meta
                .as_ref()
                .is_some_and(|m| m.get("scope").is_some() && m.get("path").is_some())
        })
        .map(|c| c.name.clone())
        .collect()
}

/// Map an ACP `SessionUpdate` to a [`StreamEvent`], or `None` for variants the reducers ignore.
pub(crate) fn map_session_update(update: &proto::SessionUpdate) -> Option<StreamEvent> {
    Some(match update {
        proto::SessionUpdate::ToolCall(tc) => StreamEvent::ToolCall(tool_call_event(tc)),
        proto::SessionUpdate::ToolCallUpdate(tcu) => {
            StreamEvent::ToolCallUpdate(tool_call_update_event(tcu))
        }
        proto::SessionUpdate::Plan(p) => StreamEvent::Plan(json_array_or_empty(&p.entries)),
        proto::SessionUpdate::AvailableCommandsUpdate(u) => StreamEvent::AvailableCommands {
            tools: tools_from_meta(u.meta.as_ref()),
            commands: command_names(&u.available_commands),
            skills: skill_names(&u.available_commands),
        },
        _ => return None,
    })
}

/// Session facts known once the ACP session is open.
pub(crate) struct SessionContext {
    pub session_id: String,
    pub model: Option<String>,
    pub cwd: String,
    pub permission_mode: Option<String>,
    pub mcp_servers: Vec<McpServer>,
    pub include_partial_messages: bool,
    /// True when the session authenticated with an API key (vs OAuth).
    pub api_key_auth: bool,
    /// The current model's total context window in tokens, when known.
    pub context_window: Option<u64>,
}

pub(crate) struct TurnEnd<'a> {
    pub stop_reason: &'a str,
    pub session_id: &'a str,
    pub request_id: &'a str,
    pub usage: Option<&'a Value>,
    pub structured_output: Option<Result<Value, String>>,
    pub result_text: &'a str,
    /// Total wall-clock time for the run (`duration_ms` on the Messages `result`).
    pub duration_ms: u64,
    /// A run-level failure that arrived after the turn answered (the `--timeout` hard cap).
    ///
    /// It is carried on the terminal document rather than emitted as a second one: `json` must stay
    /// a single parseable object and `stream-json` a single `result` line.
    pub error: Option<&'a str>,
}

/// One entry of the Messages API `system`/`init` `mcp_servers` list.
#[derive(Clone, Serialize)]
pub(crate) struct McpServer {
    pub name: String,
    pub status: String,
}

/// How many subagents that are not running a reducer still knows, for events that arrive after the finish notice or
/// before the spawn notice. Older ones are forgotten, so a long run does not grow with its subagent count.
pub(crate) const IDLE_SUBAGENTS_KEPT: usize = 64;

/// Folds the agent event stream into NDJSON lines for one wire format.
pub(crate) trait Reducer {
    fn begin(&mut self, _ctx: SessionContext) -> Vec<Value> {
        Vec::new()
    }

    fn reduce(&mut self, event: StreamEvent) -> Vec<Value>;

    /// A subagent started on session `child`. `call` is the tool call that started it, when the shell named one.
    fn subagent_spawned(
        &mut self,
        child: &str,
        call: Option<&str>,
        model: Option<&str>,
    ) -> Vec<Value>;

    /// One event of subagent session `child`. Every line it gives names the subagent: a reader must never take a
    /// subagent's output for the main agent's.
    fn subagent_event(&mut self, child: &str, event: StreamEvent) -> Vec<Value>;

    fn subagent_finished(&mut self, child: &str, completed: bool) -> Vec<Value>;

    /// The run's first permission denial is about this tool call: keep what the terminal line says about it.
    fn denied_call(&mut self, _call: &proto::ToolCallUpdate) {}

    fn max_turns(&mut self) -> Vec<Value> {
        Vec::new()
    }

    fn finish(&mut self, end: &TurnEnd<'_>) -> Vec<Value>;

    /// Contract D.2.2: a permission denial the terminal line must carry as data.
    ///
    /// Called by the emitter immediately before [`Self::finish`] or [`Self::error`], with the run's
    /// first latched denial. `ended_run` is true only when the turn ended at that refusal, which is
    /// when the process exits with the dedicated code. Required, not defaulted: a new wire format
    /// has to decide how it represents a denial, or it would silently drop one — the defect
    /// Contract D exists to fix.
    fn permission_denied(&mut self, denial: &HeadlessDenial, ended_run: bool);

    /// Terminal error line(s). `stop_reason` is a Messages-only override (e.g. `max_tokens`); `None` keeps the fallback.
    fn error(
        &mut self,
        message: &str,
        usage: Option<&Value>,
        duration_ms: u64,
        stop_reason: Option<&str>,
    ) -> Vec<Value>;
}

/// The reducer for `format`, or `None` for `plain`/`json` (rendered directly).
pub(crate) fn reducer_for(format: OutputFormat) -> Option<Box<dyn Reducer>> {
    match format {
        OutputFormat::StreamingJson => Some(Box::new(AcpReducer::default())),
        OutputFormat::StreamingMessagesJson => Some(Box::new(MessagesReducer::new())),
        OutputFormat::Plain | OutputFormat::Json => None,
    }
}
