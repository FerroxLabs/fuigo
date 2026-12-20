use serde::Serialize;

pub const MAX_PAYLOAD_SIZE: usize = 128 * 1024;

macro_rules! hook_events {
    ($(
        $(#[$vmeta:meta])*
        $variant:ident {
            display: $display:literal,
            aliases: [$first_alias:literal $(, $alias:literal)* $(,)?],
            traits: ($gate:ident, $matcher:ident, $hub:literal $(,)?),
        }
    ),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum HookEventName {
            $($(#[$vmeta])* $variant),*
        }

        impl HookEventName {
            pub const ALL: &'static [HookEventName] = &[$(HookEventName::$variant),*];

            fn from_key_str(s: &str) -> Option<Self> {
                match s {
                    $($first_alias $(| $alias)* => Some(Self::$variant),)*
                    _ => None,
                }
            }

            pub fn pascal_case(self) -> &'static str {
                match self { $(Self::$variant => $first_alias,)* }
            }

            pub fn traits(self) -> EventTraits {
                use GateKind::*;
                use MatcherPolicy::*;
                match self {
                    $(Self::$variant => EventTraits {
                        gate: $gate,
                        matcher: $matcher,
                        hub_forward: $hub,
                    },)*
                }
            }
        }

        impl std::fmt::Display for HookEventName {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(match self { $(Self::$variant => $display,)* })
            }
        }

        impl<'de> serde::Deserialize<'de> for HookEventName {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let s = <String as serde::Deserialize>::deserialize(deserializer)?;
                Self::from_key_str(&s).ok_or_else(|| {
                    let known = Self::ALL
                        .iter()
                        .map(|e| e.to_string())
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join(", ");
                    serde::de::Error::custom(format!(
                        "unknown hook event: '{s}'. Expected one of: {known} \
                         (camelCase and per-operation aliases such as \
                         beforeShellExecution are also accepted)"
                    ))
                })
            }
        }
    };
}

hook_events! {
    SessionStart {
        display: "session_start",
        aliases: ["SessionStart", "session_start", "sessionStart"],
        traits: (Observe, Tested, true),
    },
    UserPromptSubmit {
        display: "user_prompt_submit",
        aliases: ["UserPromptSubmit", "user_prompt_submit", "beforeSubmitPrompt"],
        traits: (Prompt, Ignored, true),
    },
    PreToolUse {
        display: "pre_tool_use",
        aliases: [
            "PreToolUse",
            "pre_tool_use",
            "preToolUse",
            "beforeShellExecution",
            "beforeMCPExecution",
            "beforeReadFile",
        ],
        traits: (Tool, Tested, false),
    },
    PostToolUse {
        display: "post_tool_use",
        aliases: [
            "PostToolUse",
            "post_tool_use",
            "postToolUse",
            "afterShellExecution",
            "afterMCPExecution",
            "afterFileEdit",
            "afterAgentResponse",
            "afterAgentThought",
        ],
        traits: (PostTool, Tested, true),
    },
    PostToolUseFailure {
        display: "post_tool_use_failure",
        aliases: ["PostToolUseFailure", "post_tool_use_failure", "postToolUseFailure"],
        traits: (Observe, Tested, true),
    },
    PermissionDenied {
        display: "permission_denied",
        aliases: ["PermissionDenied", "permission_denied", "permissionDenied"],
        traits: (Observe, Tested, true),
    },
    /// Fires when a permission prompt is about to be shown; a hook may answer it (allow or deny) instead.
    PermissionRequest {
        display: "permission_request",
        aliases: ["PermissionRequest", "permission_request", "permissionRequest"],
        traits: (Permission, Tested, false),
    },
    Stop {
        display: "stop",
        aliases: ["Stop", "stop"],
        traits: (Stop, Ignored, true),
    },
    StopFailure {
        display: "stop_failure",
        aliases: ["StopFailure", "stop_failure", "stopFailure"],
        traits: (Observe, Tested, true),
    },
    StopCancelled {
        display: "stop_cancelled",
        aliases: [
            "StopCancelled",
            "stop_cancelled",
            "stopCancelled",
            // Claude Code's `Interrupt` has the same meaning and documents no payload of its own (F4 B1).
            "Interrupt",
            "interrupt",
        ],
        traits: (Observe, Tested, true),
    },
    Notification {
        display: "notification",
        aliases: ["Notification", "notification"],
        traits: (Observe, Tested, true),
    },
    SubagentStart {
        display: "subagent_start",
        aliases: ["SubagentStart", "subagent_start", "subagentStart"],
        traits: (Observe, Tested, true),
    },
    SubagentStop {
        display: "subagent_stop",
        aliases: ["SubagentStop", "subagent_stop", "subagentStop"],
        traits: (Stop, Tested, true),
    },
    /// Legacy alias of `SubagentStop`, collapsed by [`HookEventName::canonical`].
    SubagentEnd {
        display: "subagent_stop",
        aliases: ["SubagentEnd", "subagent_end", "subagentEnd"],
        traits: (Stop, Tested, true),
    },
    PreCompact {
        display: "pre_compact",
        aliases: ["PreCompact", "pre_compact", "preCompact"],
        traits: (Compact, Tested, true),
    },
    PostCompact {
        display: "post_compact",
        aliases: ["PostCompact", "post_compact", "postCompact"],
        traits: (Observe, Tested, true),
    },
    SessionEnd {
        display: "session_end",
        aliases: ["SessionEnd", "session_end", "sessionEnd"],
        traits: (Observe, Tested, true),
    },
    /// After every tool call of one model response has finished; a block keeps its reason in the conversation.
    PostToolBatch {
        display: "post_tool_batch",
        aliases: ["PostToolBatch", "post_tool_batch", "postToolBatch"],
        traits: (Prompt, Ignored, true),
    },
    CwdChanged {
        display: "cwd_changed",
        aliases: ["CwdChanged", "cwd_changed", "cwdChanged"],
        traits: (Observe, Ignored, true),
    },
    /// A watched file changed; the matcher tests the file's basename.
    FileChanged {
        display: "file_changed",
        aliases: ["FileChanged", "file_changed", "fileChanged"],
        traits: (Observe, Tested, true),
    },
    /// The hook provides the worktree directory instead of git.
    WorktreeCreate {
        display: "worktree_create",
        aliases: ["WorktreeCreate", "worktree_create", "worktreeCreate"],
        traits: (Provide, Ignored, false),
    },
    WorktreeRemove {
        display: "worktree_remove",
        aliases: ["WorktreeRemove", "worktree_remove", "worktreeRemove"],
        traits: (Observe, Ignored, false),
    },
    /// Before a model switch; the matcher tests the target model.
    PreModelSwitch {
        display: "pre_model_switch",
        aliases: ["PreModelSwitch", "pre_model_switch", "preModelSwitch"],
        traits: (Tool, Tested, false),
    },
    PostModelSwitch {
        display: "post_model_switch",
        aliases: ["PostModelSwitch", "post_model_switch", "postModelSwitch"],
        traits: (Observe, Tested, true),
    },
    /// Accepted so imported files load, but it never fires: Fuigo skills run no injected shell lines.
    PreSkillShellCommand {
        display: "pre_skill_shell_command",
        aliases: [
            "PreSkillShellCommand",
            "pre_skill_shell_command",
            "preSkillShellCommand",
        ],
        traits: (Observe, Tested, false),
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateKind {
    Observe,
    Tool,
    Stop,
    PostTool,
    /// Prompt decision control (`decision: "block"` with `reason`, exit 2).
    /// The block reason is user-facing, never model context.
    /// Exit 2 blocks regardless of JSON, and the default timeout is 30s.
    Prompt,
    /// Permission-prompt answer (`hookSpecificOutput.decision.behavior` allow/deny, `updatedInput`, `message`).
    /// Exit 2 is not a decision here, and every failure fails open to the normal prompt.
    Permission,
    /// Compaction control (upstream PreCompact): exit 2 or `decision: "block"` blocks the compaction; other stdout on
    /// exit 0 is extra instructions for the summary. A failure fails open unless the hook sets `onFailure: "block"`.
    Compact,
    /// The hook provides a path (`WorktreeCreate`): a command's last non-empty stdout line, or an HTTP or `mcp_tool`
    /// answer's `hookSpecificOutput.worktreePath`. Any failure, or no path, is a failure.
    Provide,
}

impl GateKind {
    /// Whether `onFailure: "block"` (`failClosed`) turns a failure of a hook at this gate into the gate's own block.
    /// Never on Stop gates (a hook that cannot run is not repaired by continuing) or observers; Provide fails anyway.
    pub fn honours_on_failure(self) -> bool {
        matches!(
            self,
            Self::Tool | Self::Prompt | Self::Permission | Self::Compact
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatcherPolicy {
    Ignored,
    Tested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventTraits {
    pub gate: GateKind,
    pub matcher: MatcherPolicy,
    pub hub_forward: bool,
}

impl HookEventName {
    pub fn canonical(self) -> Self {
        match self {
            Self::SubagentEnd => Self::SubagentStop,
            other => other,
        }
    }

    pub fn parse_key(s: &str) -> Option<Self> {
        Self::from_key_str(s)
    }
}

pub const MAX_STOP_ENTRY_TEXT_CHARS: usize = 1000;

pub const MAX_CANCEL_TRIGGER_CHARS: usize = 64;

pub const MAX_ASSISTANT_MESSAGE_CHARS: usize = 32_768;

pub fn clip_assistant_message(text: &str) -> String {
    clip_text(text, MAX_ASSISTANT_MESSAGE_CHARS)
}

pub fn clip_text(text: &str, max: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max {
        return text.to_string();
    }
    let clipped: String = text.chars().take(max).collect();
    format!("{clipped}… [+{} chars]", char_count - max)
}

pub fn clip_stop_entry_text(text: &str) -> String {
    clip_text(text, MAX_STOP_ENTRY_TEXT_CHARS)
}

// Cap on hook-influenced strings so one huge line can't flood the model or logs.
pub const MAX_REASON_CHARS: usize = 256;

pub const MAX_HOOK_FEEDBACK_CHARS: usize = 10_000;

pub const MAX_HOOK_OUTPUT_REPLACEMENT_CHARS: usize = 64 * 1024;

pub fn clip_reason(reason: &str) -> String {
    clip_text(reason, MAX_REASON_CHARS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentStopPhase {
    Gate,
    Observe,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopBackgroundTask {
    pub id: String,
    pub r#type: BackgroundTaskType,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopSessionCron {
    pub id: String,
    pub schedule: String,
    pub recurring: bool,
    pub prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskType {
    Shell,
    Monitor,
    Subagent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, strum::IntoStaticStr, strum::EnumIter)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum StopFailureKind {
    RateLimit,
    AuthenticationFailed,
    InvalidRequest,
    ServerError,
    MaxOutputTokens,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, strum::IntoStaticStr, strum::EnumIter)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum StopCancelledReason {
    UserInterrupt,
    PermissionRejected,
    PermissionCancelled,
    MaxTurns,
    NoProgress,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelledBy {
    User,
    Runtime,
    Unknown,
}

impl StopCancelledReason {
    pub fn cancelled_by(self) -> CancelledBy {
        match self {
            Self::UserInterrupt | Self::PermissionRejected | Self::PermissionCancelled => {
                CancelledBy::User
            }
            Self::MaxTurns | Self::NoProgress => CancelledBy::Runtime,
            Self::Unknown => CancelledBy::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

impl StopFailureKind {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookEventEnvelope {
    pub hook_event_name: HookEventName,
    pub session_id: String,
    pub cwd: String,
    pub workspace_root: String,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_identifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// The kind of run this hook fired inside (`"workflow"`, `"scheduled"`, `"subagent"`, ...); filled by F1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_kind: Option<String>,
    /// The workflow run or scheduled-task id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// The session that owns the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(flatten)]
    pub payload: HookPayload,
}

// Additive snake_case aliases for fuigo's camelCase keys, which some hook clients read; the camelCase keys stay authoritative
const SNAKE_CASE_ALIASES: &[(&str, &str)] = &[
    ("hookEventName", "hook_event_name"),
    ("sessionId", "session_id"),
    ("transcriptPath", "transcript_path"),
    ("permissionMode", "permission_mode"),
    ("toolName", "tool_name"),
    ("toolInput", "tool_input"),
    ("toolResult", "tool_response"),
    ("toolUseId", "tool_use_id"),
    ("durationMs", "duration_ms"),
    ("isInterrupt", "is_interrupt"),
    ("customInstructions", "custom_instructions"),
    ("stopHookActive", "stop_hook_active"),
    ("lastAssistantMessage", "last_assistant_message"),
    ("subagentId", "agent_id"),
    ("subagentType", "agent_type"),
    ("notificationType", "notification_type"),
    ("modelId", "model"),
    ("agentType", "agent_type"),
    ("backgroundTasks", "background_tasks"),
    ("sessionCrons", "session_crons"),
    ("errorDetails", "error_details"),
    ("cancelledBy", "cancelled_by"),
    ("worktreePath", "worktree_path"),
    ("agentTranscriptPath", "agent_transcript_path"),
    ("oldCwd", "old_cwd"),
    ("newCwd", "new_cwd"),
    ("filePath", "file_path"),
    ("fromModel", "from_model"),
    ("toModel", "to_model"),
    ("requestedModel", "requested_model"),
    ("contextTokens", "context_tokens"),
    ("runKind", "run_kind"),
    ("runId", "run_id"),
    ("parentSessionId", "parent_session_id"),
];

impl HookEventEnvelope {
    pub fn to_hook_json(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let serde_json::Value::Object(map) = &mut value {
            for (camel, snake) in SNAKE_CASE_ALIASES {
                if let Some(aliased) = map.get(*camel).cloned() {
                    map.entry(*snake).or_insert(aliased);
                }
            }
            // The snake key carries Claude's PascalCase value; the camel key stays fuigo-native.
            map.insert(
                "hook_event_name".to_string(),
                self.hook_event_name.pascal_case().into(),
            );
        }
        if matches!(self.payload, HookPayload::PostToolBatch { .. }) {
            // Budget both aliases together so even a clipped batch has identical spellings.
            let mut calls = value["toolCalls"].take();
            value["tool_calls"] = serde_json::Value::Null;
            value["toolCallsTruncated"] = true.into();
            value["tool_calls_truncated"] = true.into();
            let room = MAX_PAYLOAD_SIZE.saturating_sub(value.to_string().len()) / 2;
            let cut = shrink(&mut calls, room.max(64)).was_cut() || room < 64;
            // Keep the flag even if the envelope itself needs clipping.
            if room < 64 {
                shrink(&mut value, MAX_PAYLOAD_SIZE - 128);
                if !value.is_object() {
                    return value;
                }
            }
            value["toolCallsTruncated"] = cut.into();
            value["tool_calls_truncated"] = cut.into();
            value["toolCalls"] = calls.clone();
            value["tool_calls"] = calls;
        }
        value
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum HookPayload {
    SessionStart {
        source: String,
        #[serde(rename = "modelId", skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
        #[serde(rename = "agentType", skip_serializing_if = "Option::is_none")]
        agent_type: Option<String>,
    },
    SessionEnd {
        reason: String,
        #[serde(rename = "turnCount", skip_serializing_if = "Option::is_none")]
        turn_count: Option<u64>,
        #[serde(rename = "toolCallCount", skip_serializing_if = "Option::is_none")]
        tool_call_count: Option<u64>,
        #[serde(rename = "subagentType", skip_serializing_if = "Option::is_none")]
        subagent_type: Option<String>,
    },
    Stop {
        reason: String,
        #[serde(rename = "stopHookActive")]
        stop_hook_active: bool,
        #[serde(
            rename = "lastAssistantMessage",
            skip_serializing_if = "Option::is_none"
        )]
        last_assistant_message: Option<String>,
        #[serde(rename = "backgroundTasks", skip_serializing_if = "Option::is_none")]
        background_tasks: Option<Vec<StopBackgroundTask>>,
        #[serde(rename = "sessionCrons", skip_serializing_if = "Option::is_none")]
        session_crons: Option<Vec<StopSessionCron>>,
    },
    StopFailure {
        error: StopFailureKind,
        #[serde(rename = "errorDetails", skip_serializing_if = "Option::is_none")]
        error_details: Option<String>,
        #[serde(
            rename = "lastAssistantMessage",
            skip_serializing_if = "Option::is_none"
        )]
        last_assistant_message: Option<String>,
        #[serde(rename = "subagentType", skip_serializing_if = "Option::is_none")]
        subagent_type: Option<String>,
    },
    StopCancelled {
        reason: StopCancelledReason,
        #[serde(rename = "cancelledBy")]
        cancelled_by: CancelledBy,
        #[serde(rename = "cancelTrigger", skip_serializing_if = "Option::is_none")]
        cancel_trigger: Option<String>,
        #[serde(rename = "reasonDetails", skip_serializing_if = "Option::is_none")]
        reason_details: Option<String>,
        #[serde(
            rename = "lastAssistantMessage",
            skip_serializing_if = "Option::is_none"
        )]
        last_assistant_message: Option<String>,
        #[serde(rename = "subagentType", skip_serializing_if = "Option::is_none")]
        subagent_type: Option<String>,
    },

    PreToolUse {
        /// For meta-dispatch tools (`use_tool`, the external MCP-call tool) this is the underlying tool (`server__tool`), not the dispatcher.
        /// Matchers key on the real target.
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(rename = "toolUseId")]
        tool_use_id: String,
        #[serde(rename = "toolInput")]
        tool_input: serde_json::Value,
        #[serde(rename = "toolInputTruncated")]
        tool_input_truncated: PayloadCut,
        #[serde(rename = "subagentType", skip_serializing_if = "Option::is_none")]
        subagent_type: Option<String>,
        /// `"peer_message"` when the turn started from a message of another session (S6.7); absent otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
        /// `true` when the session has read peer messages (S6.7); absent otherwise.
        #[serde(
            rename = "peerInfluenced",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        peer_influenced: Option<bool>,
    },
    PostToolUse {
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(rename = "toolUseId")]
        tool_use_id: String,
        #[serde(rename = "toolInput")]
        tool_input: serde_json::Value,
        #[serde(rename = "toolResult")]
        tool_result: serde_json::Value,
        #[serde(rename = "toolInputTruncated")]
        tool_input_truncated: PayloadCut,
        #[serde(rename = "toolResultTruncated")]
        tool_result_truncated: PayloadCut,
        #[serde(rename = "durationMs", skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(rename = "isBackgrounded")]
        is_backgrounded: bool,
        #[serde(rename = "subagentType", skip_serializing_if = "Option::is_none")]
        subagent_type: Option<String>,
    },
    PostToolUseFailure {
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(rename = "toolUseId")]
        tool_use_id: String,
        #[serde(rename = "toolInput")]
        tool_input: serde_json::Value,
        #[serde(rename = "toolInputTruncated")]
        tool_input_truncated: PayloadCut,
        error: String,
        #[serde(rename = "durationMs", skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(rename = "isInterrupt")]
        is_interrupt: bool,
        #[serde(rename = "subagentType", skip_serializing_if = "Option::is_none")]
        subagent_type: Option<String>,
    },
    PermissionDenied {
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(rename = "toolUseId")]
        tool_use_id: String,
        #[serde(rename = "toolInput")]
        tool_input: serde_json::Value,
        #[serde(rename = "toolInputTruncated")]
        tool_input_truncated: PayloadCut,
    },
    /// Like `PreToolUse` but without a tool-use id, as upstream sends it.
    PermissionRequest {
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(rename = "toolInput")]
        tool_input: serde_json::Value,
        #[serde(rename = "toolInputTruncated")]
        tool_input_truncated: PayloadCut,
    },

    UserPromptSubmit {
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// Set only for a `!` shell line the user typed: the command that would run. Absent for every other prompt.
        #[serde(rename = "shellCommand", skip_serializing_if = "Option::is_none")]
        shell_command: Option<String>,
        #[serde(rename = "subagentType", skip_serializing_if = "Option::is_none")]
        subagent_type: Option<String>,
        /// Absent for a prompt the human typed. Otherwise the origin tag: `"peer_message"` (a message from another session,
        /// decision 35), `"parent_agent_message"`, `"scheduled"`, `"unverified_scheduled"`, `"task_completed"`,
        /// `"subagent_completed"`, `"workflow_completed"`, `"notification"`, `"goal_summary"`, `"goal_classifier_nudge"`,
        /// `"plan_resume"`, `"subagent_task"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
        /// The peer sender's address (a claim by a same-user process; never the release token).
        #[serde(
            rename = "peerSender",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        peer_sender: Option<String>,
        /// The mode the sender claims to run in.
        #[serde(
            rename = "peerClaimedMode",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        peer_claimed_mode: Option<String>,
    },
    Notification {
        #[serde(rename = "notificationType")]
        notification_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        level: Option<String>,
    },

    SubagentStart {
        #[serde(rename = "subagentId")]
        subagent_id: String,
        #[serde(rename = "subagentType")]
        subagent_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        background: bool,
        #[serde(rename = "worktreePath", skip_serializing_if = "Option::is_none")]
        worktree_path: Option<String>,
    },
    SubagentStop {
        phase: SubagentStopPhase,
        #[serde(rename = "subagentId")]
        subagent_id: String,
        #[serde(rename = "subagentType")]
        subagent_type: String,
        #[serde(rename = "stopHookActive", skip_serializing_if = "Option::is_none")]
        stop_hook_active: Option<bool>,
        #[serde(
            rename = "lastAssistantMessage",
            skip_serializing_if = "Option::is_none"
        )]
        last_assistant_message: Option<String>,
        background: bool,
        #[serde(rename = "worktreePath", skip_serializing_if = "Option::is_none")]
        worktree_path: Option<String>,
        #[serde(
            rename = "agentTranscriptPath",
            skip_serializing_if = "Option::is_none"
        )]
        agent_transcript_path: Option<String>,
    },

    PreCompact {
        source: String,
        /// Upstream's name for `source` (`manual` / `auto`).
        trigger: String,
        /// What the user typed after `/compact`; `null` when nothing was typed.
        #[serde(rename = "customInstructions")]
        custom_instructions: Option<String>,
    },
    PostCompact {
        source: String,
    },

    PostToolBatch {
        #[serde(rename = "toolCalls")]
        tool_calls: Vec<PostToolBatchCall>,
    },
    CwdChanged {
        #[serde(rename = "oldCwd")]
        old_cwd: String,
        #[serde(rename = "newCwd")]
        new_cwd: String,
    },
    FileChanged {
        #[serde(rename = "filePath")]
        file_path: String,
        /// `"change"`, `"add"` or `"unlink"`.
        event: String,
    },
    WorktreeCreate {
        /// The label slug.
        name: String,
    },
    WorktreeRemove {
        #[serde(rename = "worktreePath")]
        worktree_path: String,
    },
    /// `PreModelSwitch` and `PostModelSwitch`.
    ModelSwitch {
        #[serde(rename = "fromModel")]
        from_model: String,
        #[serde(rename = "toModel")]
        to_model: String,
        #[serde(rename = "requestedModel")]
        requested_model: String,
        /// `"command"`, `"picker"` or `"sdk"`, plus `"auto"` on PostModelSwitch.
        source: String,
        #[serde(rename = "contextTokens")]
        context_tokens: u64,
    },
}

/// One call of a `PostToolBatch` payload. Snake_case only: it has no Fuigo-native reader.
#[derive(Debug, Clone, Serialize)]
pub struct PostToolBatchCall {
    pub tool_name: String,
    pub tool_input: serde_json::Value,
    pub tool_use_id: String,
    /// The serialized content the model sees.
    pub tool_response: serde_json::Value,
}

impl HookPayload {
    pub(crate) fn was_cut(&self) -> bool {
        let (input, output) = self.cuts();
        input.was_cut() || output.was_cut()
    }

    pub(crate) fn cuts(&self) -> (&PayloadCut, &PayloadCut) {
        match self {
            Self::PreToolUse {
                tool_input_truncated: cut,
                ..
            }
            | Self::PostToolUseFailure {
                tool_input_truncated: cut,
                ..
            }
            | Self::PermissionDenied {
                tool_input_truncated: cut,
                ..
            }
            | Self::PermissionRequest {
                tool_input_truncated: cut,
                ..
            } => (cut, &PayloadCut::Whole),
            Self::PostToolUse {
                tool_input_truncated,
                tool_result_truncated,
                ..
            } => (tool_input_truncated, tool_result_truncated),
            _ => (&PayloadCut::Whole, &PayloadCut::Whole),
        }
    }

    pub fn match_value(&self) -> Option<&str> {
        let value = match self {
            Self::PreToolUse { tool_name, .. }
            | Self::PostToolUse { tool_name, .. }
            | Self::PostToolUseFailure { tool_name, .. }
            | Self::PermissionDenied { tool_name, .. }
            | Self::PermissionRequest { tool_name, .. } => tool_name,
            Self::Notification {
                notification_type, ..
            } => notification_type,
            Self::SubagentStart { subagent_type, .. }
            | Self::SubagentStop { subagent_type, .. } => subagent_type,
            Self::SessionStart { source, .. }
            | Self::PreCompact { source, .. }
            | Self::PostCompact { source } => source,
            Self::SessionEnd { reason, .. } => reason,
            Self::StopFailure { error, .. } => return Some(error.as_str()),
            Self::StopCancelled { reason, .. } => return Some(reason.as_str()),
            Self::FileChanged { file_path, .. } => {
                return file_path
                    .rsplit(['/', '\\'])
                    .next()
                    .filter(|name| !name.is_empty());
            }
            Self::ModelSwitch { to_model, .. } => to_model,
            Self::Stop { .. }
            | Self::UserPromptSubmit { .. }
            | Self::PostToolBatch { .. }
            | Self::CwdChanged { .. }
            | Self::WorktreeCreate { .. }
            | Self::WorktreeRemove { .. } => return None,
        };
        Some(value.as_str()).filter(|v| !v.is_empty())
    }
}

/// Keep the cut paths for MCP substitution. A literal clip marker in an intact field is just text.
#[derive(Debug, Clone, Default)]
pub enum PayloadCut {
    #[default]
    Whole,
    Here,
    Fields(Vec<(String, PayloadCut)>),
}

impl PayloadCut {
    pub(crate) fn was_cut(&self) -> bool {
        !matches!(self, Self::Whole)
    }

    pub(crate) fn affects(&self, mut path: std::str::Split<'_, char>) -> bool {
        match (self, path.next()) {
            (Self::Fields(fields), Some(key)) => fields
                .iter()
                .find(|(name, _)| name == key)
                .is_some_and(|(_, cut)| cut.affects(path)),
            _ => self.was_cut(),
        }
    }
}

impl Serialize for PayloadCut {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(self.was_cut())
    }
}

/// Keep short values beside long ones unless there are too many members to keep the shape.
pub fn truncate_payload(mut value: serde_json::Value) -> (serde_json::Value, PayloadCut) {
    let cut = shrink(&mut value, MAX_PAYLOAD_SIZE);
    (value, cut)
}

/// Cut `value` to at most `room` bytes of JSON: each member keeps a fair share, and what short ones do not use goes to the
/// long ones. A list or object with too many members for that becomes the start of its own JSON text.
pub(crate) fn shrink(value: &mut serde_json::Value, room: usize) -> PayloadCut {
    use serde_json::Value;
    const LEAST_SHARE: usize = 64;
    let size = value.to_string().len();
    if size <= room {
        return PayloadCut::Whole;
    }
    let mut members: Vec<_> = match value {
        Value::String(text) => {
            *text = cut_text(text, room);
            return PayloadCut::Here;
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|v| (v.to_string().len(), None, v))
            .collect(),
        Value::Object(map) => map
            .iter_mut()
            .map(|(key, v)| (v.to_string().len(), Some(key), v))
            .collect(),
        _ => return PayloadCut::Whole,
    };
    members.sort_by_key(|(size, ..)| *size);
    let punctuation = size - members.iter().map(|(size, ..)| size).sum::<usize>();
    let mut left = room.saturating_sub(punctuation);
    let mut count = members.len();
    let mut fields = Vec::new();
    for (size, key, member) in members {
        let share = left / count;
        if size > share {
            if share < LEAST_SHARE {
                *value = Value::String(cut_text(&value.to_string(), room));
                return PayloadCut::Here;
            }
            let cut = shrink(member, share);
            if let Some(key) = key {
                fields.push((key.clone(), cut));
            }
        }
        left -= size.min(share);
        count -= 1;
    }
    // MCP paths traverse object keys only. A list can only be substituted whole.
    if fields.is_empty() {
        PayloadCut::Here
    } else {
        PayloadCut::Fields(fields)
    }
}

/// Follows the part that is left of a cut value, then the number of characters that are not.
pub(crate) const CUT_MARK: &str = "… [+";

/// The start of `text`, marked, so that the whole takes at most `room` bytes as a JSON string.
fn cut_text(text: &str, room: usize) -> String {
    const MARK: usize = "\"… [+18446744073709551615 chars]\"".len();
    let mut left = room.saturating_sub(MARK);
    let mut head = 0;
    for c in text.chars() {
        let size = match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => c.len_utf8(),
        };
        if size > left {
            break;
        }
        left -= size;
        head += c.len_utf8();
    }
    let (head, tail) = text.split_at(head);
    format!("{head}{CUT_MARK}{} chars]", tail.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_name_deser_all_variants() {
        let cases: &[(&str, &str, HookEventName)] = &[
            ("SessionStart", "session_start", HookEventName::SessionStart),
            ("PreToolUse", "pre_tool_use", HookEventName::PreToolUse),
            ("PostToolUse", "post_tool_use", HookEventName::PostToolUse),
            (
                "PostToolUseFailure",
                "post_tool_use_failure",
                HookEventName::PostToolUseFailure,
            ),
            ("SessionEnd", "session_end", HookEventName::SessionEnd),
            ("Stop", "stop", HookEventName::Stop),
            ("StopFailure", "stop_failure", HookEventName::StopFailure),
            (
                "StopCancelled",
                "stop_cancelled",
                HookEventName::StopCancelled,
            ),
            ("Notification", "notification", HookEventName::Notification),
            (
                "UserPromptSubmit",
                "user_prompt_submit",
                HookEventName::UserPromptSubmit,
            ),
            (
                "PermissionDenied",
                "permission_denied",
                HookEventName::PermissionDenied,
            ),
            (
                "PermissionRequest",
                "permission_request",
                HookEventName::PermissionRequest,
            ),
            (
                "SubagentStart",
                "subagent_start",
                HookEventName::SubagentStart,
            ),
            ("SubagentStop", "subagent_stop", HookEventName::SubagentStop),
            ("SubagentEnd", "subagent_end", HookEventName::SubagentEnd),
            ("PreCompact", "pre_compact", HookEventName::PreCompact),
            ("PostCompact", "post_compact", HookEventName::PostCompact),
        ];

        for (pascal, snake, expected) in cases {
            let from_pascal: HookEventName =
                serde_json::from_str(&format!("\"{pascal}\"")).unwrap();
            assert_eq!(
                from_pascal, *expected,
                "PascalCase deser failed for {pascal}"
            );

            let from_snake: HookEventName = serde_json::from_str(&format!("\"{snake}\"")).unwrap();
            assert_eq!(from_snake, *expected, "snake_case deser failed for {snake}");
        }
    }

    #[test]
    fn event_name_deser_camel_and_operation_aliases() {
        let cases: &[(&str, HookEventName)] = &[
            ("sessionStart", HookEventName::SessionStart),
            ("preToolUse", HookEventName::PreToolUse),
            ("beforeShellExecution", HookEventName::PreToolUse),
            ("beforeMCPExecution", HookEventName::PreToolUse),
            ("beforeReadFile", HookEventName::PreToolUse),
            ("postToolUse", HookEventName::PostToolUse),
            ("afterShellExecution", HookEventName::PostToolUse),
            ("afterMCPExecution", HookEventName::PostToolUse),
            ("afterFileEdit", HookEventName::PostToolUse),
            ("afterAgentResponse", HookEventName::PostToolUse),
            ("afterAgentThought", HookEventName::PostToolUse),
            ("beforeSubmitPrompt", HookEventName::UserPromptSubmit),
            ("subagentStop", HookEventName::SubagentStop),
            ("subagentEnd", HookEventName::SubagentEnd),
            ("preCompact", HookEventName::PreCompact),
            ("stopFailure", HookEventName::StopFailure),
            ("stopCancelled", HookEventName::StopCancelled),
        ];
        for (spelling, expected) in cases {
            let parsed: HookEventName = serde_json::from_str(&format!("\"{spelling}\"")).unwrap();
            assert_eq!(parsed, *expected, "alias deser failed for {spelling}");
        }
    }

    #[test]
    fn event_name_unknown_rejected() {
        let result = serde_json::from_str::<HookEventName>("\"UnknownEvent\"");
        assert!(result.is_err());
    }

    #[test]
    fn pascal_case_is_the_pascal_alias() {
        for event in HookEventName::ALL {
            let pascal = event.pascal_case();
            let first = pascal.chars().next().expect("alias is non-empty");
            assert!(
                first.is_ascii_uppercase() && !pascal.contains('_'),
                "{event}: pascal_case() must be the PascalCase alias, got {pascal:?}"
            );
        }
    }

    #[test]
    fn event_traits_report_gate_matcher_and_hub_forward() {
        use super::{GateKind, MatcherPolicy};

        assert_eq!(HookEventName::PreToolUse.traits().gate, GateKind::Tool);
        assert_eq!(HookEventName::Stop.traits().gate, GateKind::Stop);
        assert_eq!(
            HookEventName::UserPromptSubmit.traits().gate,
            GateKind::Prompt
        );
        assert_eq!(HookEventName::SubagentStop.traits().gate, GateKind::Stop);
        assert_eq!(
            HookEventName::SubagentEnd.traits().gate,
            GateKind::Stop,
            "alias resolves through canonical()"
        );
        assert_eq!(HookEventName::PostToolUse.traits().gate, GateKind::PostTool);

        assert_eq!(HookEventName::Stop.traits().matcher, MatcherPolicy::Ignored);
        assert_eq!(
            HookEventName::UserPromptSubmit.traits().matcher,
            MatcherPolicy::Ignored
        );
        assert_eq!(
            HookEventName::SessionStart.traits().matcher,
            MatcherPolicy::Tested
        );

        assert!(!HookEventName::PreToolUse.traits().hub_forward);
        assert!(HookEventName::Stop.traits().hub_forward);
    }

    #[test]
    fn clip_stop_entry_text_clips_on_char_boundary() {
        assert_eq!(clip_stop_entry_text("short"), "short");
        let exact = "x".repeat(MAX_STOP_ENTRY_TEXT_CHARS);
        assert_eq!(clip_stop_entry_text(&exact), exact);

        let long = "x".repeat(MAX_STOP_ENTRY_TEXT_CHARS + 42);
        let clipped = clip_stop_entry_text(&long);
        assert!(clipped.ends_with("… [+42 chars]"));

        let unicode = "€".repeat(MAX_STOP_ENTRY_TEXT_CHARS + 7);
        let clipped = clip_stop_entry_text(&unicode);
        assert!(clipped.ends_with("… [+7 chars]"));
    }

    #[test]
    fn whole_batch_including_aliases_fits_the_payload_limit() {
        let call = PostToolBatchCall {
            tool_name: "read_file".into(),
            tool_use_id: "id".into(),
            tool_input: serde_json::json!({"path":"path"}),
            tool_response: "x".repeat(MAX_PAYLOAD_SIZE).into(),
        };
        let value = hook_json(
            HookEventName::PostToolBatch,
            HookPayload::PostToolBatch {
                tool_calls: vec![call],
            },
        );
        assert!(value.to_string().len() <= MAX_PAYLOAD_SIZE);
        assert_eq!(value["tool_calls"], value["toolCalls"]);
        assert_eq!(value["tool_calls"][0]["tool_use_id"], "id");
    }

    #[test]
    fn truncate_payload_respects_limit() {
        let small = serde_json::json!({"key": "small"});
        let (result, truncated) = truncate_payload(small.clone());
        assert!(!truncated.was_cut());
        assert_eq!(result, small);

        let (result, truncated) = truncate_payload(serde_json::Value::String(
            "x".repeat(MAX_PAYLOAD_SIZE + 1000),
        ));
        assert!(truncated.was_cut());
        let s = result.as_str().unwrap();
        assert!(s.ends_with("… [+1035 chars]"));
        assert!(result.to_string().len() <= MAX_PAYLOAD_SIZE);

        let (unicode, truncated) =
            truncate_payload(serde_json::Value::String("€".repeat(MAX_PAYLOAD_SIZE)));
        assert!(truncated.was_cut());
        assert!(unicode.as_str().unwrap().ends_with(" chars]"));
        assert!(unicode.to_string().len() <= MAX_PAYLOAD_SIZE);
    }

    /// Up to the limit a payload is what it always was, byte for byte. Over it, the longest values are cut first.
    #[test]
    fn truncate_payload_cuts_the_longest_values_first() {
        let payload = |pad: usize| {
            serde_json::json!({
                "a_note": "n".repeat(pad), "command": "rm -rf ~", "n": 7, "list": ["é\"\n\u{1}", null],
            })
        };
        let rest = payload(0).to_string().len();
        let at_limit = payload(MAX_PAYLOAD_SIZE - rest);
        assert_eq!(at_limit.to_string().len(), MAX_PAYLOAD_SIZE);
        let (same, cut) = truncate_payload(at_limit.clone());
        assert!(!cut.was_cut());
        assert_eq!(same.to_string(), at_limit.to_string());

        let (short, cut) = truncate_payload(payload(200 * 1024));
        assert!(cut.was_cut());
        assert!(short.to_string().len() <= MAX_PAYLOAD_SIZE);
        let mut whole = payload(0);
        whole["a_note"] = short["a_note"].clone();
        assert_eq!(short, whole, "only the long value changed");
        assert!(short["a_note"].as_str().unwrap().ends_with(" chars]"));

        // Every kind of character takes the room it has in JSON.
        for text in ["\u{1}", "\"\\\n", "é€", "x\u{7f}\u{2028}"] {
            let (short, cut) = truncate_payload(text.repeat(MAX_PAYLOAD_SIZE).into());
            assert!(cut.was_cut());
            let size = short.to_string().len();
            assert!(
                (MAX_PAYLOAD_SIZE - 50..=MAX_PAYLOAD_SIZE).contains(&size),
                "{text:?} {size}"
            );
        }
    }

    #[test]
    fn to_hook_json_emits_camel_and_snake_tool_aliases() {
        let base = |payload| HookEventEnvelope {
            hook_event_name: HookEventName::PreToolUse,
            session_id: "sess-1".into(),
            cwd: "/repo".into(),
            workspace_root: "/repo".into(),
            timestamp: "2025-01-01T00:00:00Z".into(),
            transcript_path: Some("/tmp/transcript.jsonl".into()),
            client_identifier: None,
            prompt_id: None,
            permission_mode: Some("default".into()),
            run_kind: None,
            run_id: None,
            parent_session_id: None,
            payload,
        };

        let assert_base_aliases = |v: &serde_json::Value| {
            for (camel, snake) in [
                ("sessionId", "session_id"),
                ("transcriptPath", "transcript_path"),
                ("permissionMode", "permission_mode"),
            ] {
                assert_eq!(v[camel], v[snake], "{camel} != {snake}");
                assert!(!v[camel].is_null(), "missing base key pair for {camel}");
            }
            assert_eq!(v["cwd"], "/repo");
        };

        let pre = base(HookPayload::PreToolUse {
            tool_name: "run_terminal_command".into(),
            tool_use_id: "tu-1".into(),
            tool_input: serde_json::json!({ "command": "ls" }),
            tool_input_truncated: Default::default(),
            subagent_type: None,
            origin: None,
            peer_influenced: None,
        })
        .to_hook_json();
        assert_base_aliases(&pre);
        for (camel, snake) in [
            ("toolName", "tool_name"),
            ("toolInput", "tool_input"),
            ("toolUseId", "tool_use_id"),
        ] {
            assert_eq!(pre[camel], pre[snake], "{camel} != {snake}");
            assert!(!pre[camel].is_null(), "missing tool key pair for {camel}");
        }
        assert_eq!(pre["hookEventName"], "pre_tool_use");
        assert_eq!(pre["hook_event_name"], "PreToolUse");
        assert_eq!(pre["tool_name"], "run_terminal_command");

        let post = HookEventEnvelope {
            hook_event_name: HookEventName::PostToolUse,
            payload: HookPayload::PostToolUse {
                tool_name: "run_terminal_command".into(),
                tool_use_id: "tu-1".into(),
                tool_input: serde_json::json!({ "command": "ls" }),
                tool_result: serde_json::json!({ "stdout": "a\nb\n" }),
                tool_input_truncated: Default::default(),
                tool_result_truncated: Default::default(),
                duration_ms: Some(12),
                is_backgrounded: false,
                subagent_type: None,
            },
            ..base(HookPayload::PreToolUse {
                tool_name: String::new(),
                tool_use_id: String::new(),
                tool_input: serde_json::Value::Null,
                tool_input_truncated: Default::default(),
                subagent_type: None,
                origin: None,
                peer_influenced: None,
            })
        }
        .to_hook_json();
        assert_base_aliases(&post);
        for (camel, snake) in [
            ("toolName", "tool_name"),
            ("toolInput", "tool_input"),
            ("toolUseId", "tool_use_id"),
            ("toolResult", "tool_response"),
        ] {
            assert_eq!(post[camel], post[snake], "{camel} != {snake}");
            assert!(!post[camel].is_null(), "missing tool key pair for {camel}");
        }
        assert_eq!(post["toolResult"], post["tool_response"]);
        assert_eq!(
            post["tool_response"],
            serde_json::json!({ "stdout": "a\nb\n" })
        );
        assert_eq!(post["hookEventName"], "post_tool_use");
        assert_eq!(post["hook_event_name"], "PostToolUse");
        assert!(post.get("durationMs").is_some());
    }

    #[test]
    fn post_tool_use_failure_carries_duration_and_interrupt() {
        let value = HookEventEnvelope {
            hook_event_name: HookEventName::PostToolUseFailure,
            session_id: "sess-1".into(),
            cwd: "/repo".into(),
            workspace_root: "/repo".into(),
            timestamp: "2025-01-01T00:00:00Z".into(),
            transcript_path: None,
            client_identifier: None,
            prompt_id: None,
            permission_mode: None,
            run_kind: None,
            run_id: None,
            parent_session_id: None,
            payload: HookPayload::PostToolUseFailure {
                tool_name: "run_terminal_command".into(),
                tool_use_id: "tu-1".into(),
                tool_input: serde_json::json!({ "command": "ls" }),
                tool_input_truncated: Default::default(),
                error: "boom".into(),
                duration_ms: Some(42),
                is_interrupt: true,
                subagent_type: None,
            },
        }
        .to_hook_json();
        assert_eq!(value["hookEventName"], "post_tool_use_failure");
        assert_eq!(value["hook_event_name"], "PostToolUseFailure");
        assert_eq!(value["error"], "boom");
        assert_eq!(value["durationMs"], 42);
        assert_eq!(value["duration_ms"], 42);
        assert_eq!(value["isInterrupt"], true);
        assert_eq!(value["is_interrupt"], true);
    }

    #[test]
    fn stop_cancelled_wire_shape() {
        let wire_of = |reason: StopCancelledReason| match reason {
            StopCancelledReason::UserInterrupt => ("user_interrupt", "user"),
            StopCancelledReason::PermissionRejected => ("permission_rejected", "user"),
            StopCancelledReason::PermissionCancelled => ("permission_cancelled", "user"),
            StopCancelledReason::MaxTurns => ("max_turns", "runtime"),
            StopCancelledReason::NoProgress => ("no_progress", "runtime"),
            StopCancelledReason::Unknown => ("unknown", "unknown"),
        };
        for reason in <StopCancelledReason as strum::IntoEnumIterator>::iter() {
            let (wire, cancelled_by) = wire_of(reason);
            let payload = HookPayload::StopCancelled {
                reason,
                cancelled_by: reason.cancelled_by(),
                cancel_trigger: None,
                reason_details: None,
                last_assistant_message: None,
                subagent_type: None,
            };
            assert_eq!(payload.match_value(), Some(wire));
            let value = serde_json::to_value(&payload).unwrap();
            assert_eq!(value["reason"], wire);
            assert_eq!(value["cancelledBy"], cancelled_by);
            assert!(value.get("cancelTrigger").is_none());
        }
    }

    /// S6.7: the `PreToolUse` payload carries the origin and the influenced flag only when set; otherwise the bytes are
    /// exactly what they were before.
    #[test]
    fn pre_tool_use_peer_fields_are_absent_unless_set() {
        let pre = |origin: Option<&str>, infl: Option<bool>| {
            serde_json::to_value(HookPayload::PreToolUse {
                tool_name: "run_terminal_command".into(),
                tool_use_id: "tu-1".into(),
                tool_input: serde_json::json!({ "command": "ls" }),
                tool_input_truncated: Default::default(),
                subagent_type: None,
                origin: origin.map(str::to_owned),
                peer_influenced: infl,
            })
            .unwrap()
        };
        assert_eq!(
            serde_json::to_string(&pre(None, None)).unwrap(),
            r#"{"toolName":"run_terminal_command","toolUseId":"tu-1","toolInput":{"command":"ls"},"toolInputTruncated":false}"#
        );
        let v = pre(Some("peer_message"), Some(true));
        assert_eq!(v["origin"], "peer_message");
        assert_eq!(v["peerInfluenced"], true);
    }

    // --- F4/H1 failing-first ---

    fn hook_json(event: HookEventName, payload: HookPayload) -> serde_json::Value {
        HookEventEnvelope {
            hook_event_name: event,
            session_id: "sess-1".into(),
            cwd: "/repo".into(),
            workspace_root: "/repo".into(),
            timestamp: "2025-01-01T00:00:00Z".into(),
            transcript_path: None,
            client_identifier: None,
            prompt_id: None,
            permission_mode: None,
            run_kind: None,
            run_id: None,
            parent_session_id: None,
            payload,
        }
        .to_hook_json()
    }

    #[test]
    fn interrupt_key_parses_to_stop_cancelled() {
        for key in ["Interrupt", "interrupt"] {
            assert_eq!(
                HookEventName::parse_key(key),
                Some(HookEventName::StopCancelled),
                "{key}"
            );
        }
    }

    #[test]
    fn stop_payload_has_stop_hook_active_and_last_assistant_message_snake() {
        let v = hook_json(
            HookEventName::Stop,
            HookPayload::Stop {
                reason: "end_turn".into(),
                stop_hook_active: true,
                last_assistant_message: Some("done".into()),
                background_tasks: Some(vec![]),
                session_crons: Some(vec![]),
            },
        );
        assert_eq!(v["stop_hook_active"], true);
        assert_eq!(v["last_assistant_message"], "done");
        assert_eq!(v["background_tasks"], serde_json::json!([]));
        assert_eq!(v["session_crons"], serde_json::json!([]));
        let cancelled = hook_json(
            HookEventName::StopCancelled,
            HookPayload::StopCancelled {
                reason: StopCancelledReason::UserInterrupt,
                cancelled_by: CancelledBy::User,
                cancel_trigger: None,
                reason_details: None,
                last_assistant_message: None,
                subagent_type: None,
            },
        );
        assert_eq!(cancelled["cancelled_by"], "user");
    }

    #[test]
    fn subagent_payloads_have_agent_id_and_agent_type() {
        let start = hook_json(
            HookEventName::SubagentStart,
            HookPayload::SubagentStart {
                subagent_id: "sub-1".into(),
                subagent_type: "explore".into(),
                description: None,
                background: false,
                worktree_path: None,
            },
        );
        assert_eq!(start["agent_id"], "sub-1");
        assert_eq!(start["agent_type"], "explore");
        let stop = hook_json(
            HookEventName::SubagentStop,
            HookPayload::SubagentStop {
                phase: SubagentStopPhase::Observe,
                subagent_id: "sub-1".into(),
                subagent_type: "explore".into(),
                stop_hook_active: Some(false),
                last_assistant_message: Some("ok".into()),
                background: false,
                worktree_path: None,
                agent_transcript_path: None,
            },
        );
        assert_eq!(stop["agent_id"], "sub-1");
        assert_eq!(stop["agent_type"], "explore");
        assert_eq!(stop["stop_hook_active"], false);
        assert_eq!(stop["last_assistant_message"], "ok");
        let notification = hook_json(
            HookEventName::Notification,
            HookPayload::Notification {
                notification_type: "idle".into(),
                message: None,
                title: None,
                level: None,
            },
        );
        assert_eq!(notification["notification_type"], "idle");
    }

    #[test]
    fn new_events_parse_with_their_traits() {
        use super::{GateKind::*, MatcherPolicy::*};
        for (key, event, gate, matcher, hub) in [
            (
                "PostToolBatch",
                HookEventName::PostToolBatch,
                Prompt,
                Ignored,
                true,
            ),
            (
                "CwdChanged",
                HookEventName::CwdChanged,
                Observe,
                Ignored,
                true,
            ),
            (
                "FileChanged",
                HookEventName::FileChanged,
                Observe,
                Tested,
                true,
            ),
            (
                "WorktreeCreate",
                HookEventName::WorktreeCreate,
                Provide,
                Ignored,
                false,
            ),
            (
                "WorktreeRemove",
                HookEventName::WorktreeRemove,
                Observe,
                Ignored,
                false,
            ),
            (
                "PreModelSwitch",
                HookEventName::PreModelSwitch,
                Tool,
                Tested,
                false,
            ),
            (
                "PostModelSwitch",
                HookEventName::PostModelSwitch,
                Observe,
                Tested,
                true,
            ),
            (
                "PreSkillShellCommand",
                HookEventName::PreSkillShellCommand,
                Observe,
                Tested,
                false,
            ),
        ] {
            assert_eq!(HookEventName::parse_key(key), Some(event), "{key}");
            assert_eq!(event.pascal_case(), key);
            let traits = event.traits();
            assert_eq!(
                (traits.gate, traits.matcher, traits.hub_forward),
                (gate, matcher, hub),
                "{key}"
            );
        }
    }

    #[test]
    fn post_tool_batch_wire_shape() {
        let v = hook_json(
            HookEventName::PostToolBatch,
            HookPayload::PostToolBatch {
                tool_calls: vec![PostToolBatchCall {
                    tool_name: "read_file".into(),
                    tool_input: serde_json::json!({"path": "a"}),
                    tool_use_id: "tu-1".into(),
                    tool_response: serde_json::json!("text"),
                }],
            },
        );
        assert_eq!(v["hook_event_name"], "PostToolBatch");
        let call = serde_json::json!([{"tool_name": "read_file", "tool_input": {"path": "a"}, "tool_use_id": "tu-1", "tool_response": "text"}]);
        assert_eq!(v["toolCalls"], call);
        assert_eq!(v["tool_calls"], call);
    }

    #[test]
    fn cwd_changed_wire_shape() {
        let payload = HookPayload::CwdChanged {
            old_cwd: "/a".into(),
            new_cwd: "/b".into(),
        };
        assert_eq!(payload.match_value(), None);
        let v = hook_json(HookEventName::CwdChanged, payload);
        assert_eq!(v["hook_event_name"], "CwdChanged");
        assert_eq!((&v["oldCwd"], &v["old_cwd"]), (&"/a".into(), &"/a".into()));
        assert_eq!((&v["newCwd"], &v["new_cwd"]), (&"/b".into(), &"/b".into()));
    }

    #[test]
    fn file_changed_wire_shape_matches_on_basename() {
        let payload = HookPayload::FileChanged {
            file_path: "/repo/sub/.envrc".into(),
            event: "change".into(),
        };
        assert_eq!(payload.match_value(), Some(".envrc"));
        let v = hook_json(HookEventName::FileChanged, payload);
        assert_eq!(v["hook_event_name"], "FileChanged");
        assert_eq!(v["filePath"], "/repo/sub/.envrc");
        assert_eq!(v["file_path"], "/repo/sub/.envrc");
        assert_eq!(v["event"], "change");
    }

    #[test]
    fn worktree_create_and_remove_wire_shape() {
        let create = hook_json(
            HookEventName::WorktreeCreate,
            HookPayload::WorktreeCreate {
                name: "fix-login".into(),
            },
        );
        assert_eq!(create["hook_event_name"], "WorktreeCreate");
        assert_eq!(create["name"], "fix-login");
        let remove = hook_json(
            HookEventName::WorktreeRemove,
            HookPayload::WorktreeRemove {
                worktree_path: "/wt/fix-login".into(),
            },
        );
        assert_eq!(remove["hook_event_name"], "WorktreeRemove");
        assert_eq!(remove["worktreePath"], "/wt/fix-login");
        assert_eq!(remove["worktree_path"], "/wt/fix-login");
    }

    #[test]
    fn pre_model_switch_wire_shape_matches_on_target_model() {
        let payload = HookPayload::ModelSwitch {
            from_model: "a".into(),
            to_model: "b".into(),
            requested_model: "bee".into(),
            source: "picker".into(),
            context_tokens: 1234,
        };
        assert_eq!(payload.match_value(), Some("b"));
        let v = hook_json(HookEventName::PreModelSwitch, payload);
        assert_eq!(v["hook_event_name"], "PreModelSwitch");
        for (camel, snake, want) in [
            ("fromModel", "from_model", serde_json::json!("a")),
            ("toModel", "to_model", serde_json::json!("b")),
            (
                "requestedModel",
                "requested_model",
                serde_json::json!("bee"),
            ),
            ("contextTokens", "context_tokens", serde_json::json!(1234)),
        ] {
            assert_eq!(v[camel], want, "{camel}");
            assert_eq!(v[snake], want, "{snake}");
        }
        assert_eq!(v["source"], "picker");
    }

    #[test]
    fn run_fields_are_absent_unless_set_and_aliased_when_set() {
        let payload = || HookPayload::WorktreeCreate { name: "x".into() };
        let v = hook_json(HookEventName::WorktreeCreate, payload());
        for key in ["runKind", "runId", "parentSessionId", "run_kind"] {
            assert!(v.get(key).is_none(), "{key}");
        }
        let v = HookEventEnvelope {
            hook_event_name: HookEventName::WorktreeCreate,
            session_id: "s".into(),
            cwd: "/".into(),
            workspace_root: "/".into(),
            timestamp: "t".into(),
            transcript_path: None,
            client_identifier: None,
            prompt_id: None,
            permission_mode: None,
            run_kind: Some("workflow".into()),
            run_id: Some("r1".into()),
            parent_session_id: Some("p".into()),
            payload: payload(),
        }
        .to_hook_json();
        assert_eq!(v["runKind"], "workflow");
        assert_eq!(v["run_kind"], "workflow");
        assert_eq!(v["run_id"], "r1");
        assert_eq!(v["parent_session_id"], "p");
    }
}
