//! Decodes the shell's `fuigo/*` extension notifications into the headless [`ExtEvent`] the orchestrator dispatches.
//! Also answers reverse `ext_method` requests with policy replies.
//! This module owns the wire envelope shapes and the method-to-event mapping, kept out of `headless.rs`.

use agent_client_protocol as acp;
use fuigo_acp_lib::{AcpArgsBox, AcpResult};

use crate::headless::reducer::{Lifecycle, StreamEvent};

/// Serialize a typed ext-method reply; a serialize failure becomes an explicit ACP error so the oneshot is always answered.
fn ext_response_from<T: serde::Serialize>(value: &T) -> AcpResult<acp::ExtResponse> {
    serde_json::value::to_raw_value(value)
        .map(|raw| acp::ExtResponse::new(raw.into()))
        .map_err(|e| acp::Error::new(-32603, format!("serialize ext response: {e}")))
}

/// Answer a reverse `ext_method` request without a UI.
/// Known interaction methods get a policy reply; dropping `response_tx` instead would fail the whole turn with a channel `recv_failed`.
pub(crate) fn reply_headless_ext_method(args: AcpArgsBox<acp::ExtRequest>) {
    use fuigo_tools::implementations::fuigo_build::ask_user_question::AskUserQuestionExtResponse;
    use fuigo_tools::implementations::fuigo_build::exit_plan_mode::ExitPlanModeExtResponse;

    let method = args.request.method.as_ref();
    // Known methods are answered without parsing params: even a malformed request gets the policy reply rather than a dropped channel
    let response = match method {
        // The model sees the tool's NO_OPERATOR_TEXT (headless sessions are non-interactive), not the interactive "user declined" cancel text
        "fuigo/ask_user_question" => ext_response_from(&AskUserQuestionExtResponse::Cancelled),
        "fuigo/mcp/elicit" => {
            use fuigo_tools::mcp_elicitation::McpElicitExtResponse;
            ext_response_from(&McpElicitExtResponse::Cancel)
        }
        // The model sees "Your plan has been approved. You can now start coding.".
        "fuigo/exit_plan_mode" => ext_response_from(&ExitPlanModeExtResponse {
            outcome: "approved".to_string(),
            feedback: None,
            revise: false,
        }),
        other => Err(acp::Error::new(
            -32601,
            format!("Method not found: {other}"),
        )),
    };
    args.response_tx.send(response).ok();
}

/// Coerce a numeric `task_id` (version skew) to a string so it does not fail the decode and leak an untracked background task.
fn de_task_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "task_id must be a JSON string or number, got {other}"
        ))),
    }
}

fn session_update_tag(params: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(params)
        .ok()?
        .get("update")?
        .get("sessionUpdate")?
        .as_str()
        .map(str::to_string)
}

pub(crate) enum ExtEvent {
    None,
    /// The session runs another model than the one asked for, or was moved to another one.
    ModelAutoSwitched {
        reason: String,
    },
    TaskBackgrounded {
        task_id: String,
        is_monitor: bool,
    },
    TaskCompleted {
        task_id: String,
    },
    SubagentSpawned {
        subagent_id: String,
        /// The session the child's own output arrives on.
        child_session_id: String,
        /// The tool call that started the child; `None` when no model call did, and from an older shell.
        tool_call_id: Option<String>,
        model: Option<String>,
    },
    SubagentFinished {
        subagent_id: String,
        child_session_id: String,
        /// It ran to its end (not failed, not cancelled).
        completed: bool,
    },
    MonitorEvent,
    /// A goal's status changed; `active` is true while the goal is still driving itself.
    GoalStatus {
        goal_id: String,
        active: bool,
        /// The wire status string (`active`, `user_paused`, `complete`, ...).
        status: String,
    },
    /// A turn reached its terminal outcome (the durable end-of-turn signal).
    TurnCompleted,
    Lifecycle(Lifecycle),
    Stream(Box<StreamEvent>),
    /// A configured MCP server failed to start (`fuigo/mcp/server_status`, `unavailable` + `handshake_failed`).
    McpStartFailed {
        name: String,
        kind: fuigo_shell::extensions::mcp::McpFailureKind,
    },
}

/// The session an extension notification is about; `None` when it names none.
pub(crate) fn notification_session_id(
    notif: &fuigo_acp_lib::AcpArgsBox<acp::ExtNotification>,
) -> Option<String> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Envelope {
        session_id: String,
    }
    serde_json::from_str::<Envelope>(notif.request.params.get())
        .ok()
        .map(|e| e.session_id)
}

pub(crate) fn handle_ext_notification(
    notif: &fuigo_acp_lib::AcpArgsBox<acp::ExtNotification>,
) -> ExtEvent {
    let method = notif.request.method.as_ref();
    let params = notif.request.params.get();
    if crate::acp::is_session_update_ext_method(method) {
        return decode_session_notification(method, params);
    }
    match method {
        "fuigo/task_backgrounded" => decode_task_backgrounded(method, params),
        "fuigo/task_completed" => decode_task_completed(method, params),
        "fuigo/monitor_event" => ExtEvent::MonitorEvent,
        "fuigo/mcp/server_status" => decode_mcp_server_status(params),
        // The decoder strips the ACP `_`; the prefixed arm is defence in depth for a method that reaches here unstripped
        "fuigo/leader/version_mismatch" | "_fuigo/leader/version_mismatch" => {
            match crate::acp::version_mismatch_banner(params) {
                Some(banner) => tracing::warn!(%banner, "fuigo/leader/version_mismatch"),
                None => {
                    tracing::warn!("ignoring fuigo/leader/version_mismatch without usable versions")
                }
            }
            ExtEvent::None
        }
        _ => ExtEvent::None,
    }
}

/// Only a failed start is news to a headless run; every other status push (ready, restarts, config changes) is ignored.
/// The raw `detail` is never read here: the closed `failure_kind` is the only cause a headless run prints. A push without
/// a kind (older sender) and a sign-in failure are both left out.
fn decode_mcp_server_status(params: &str) -> ExtEvent {
    use fuigo_shell::extensions::mcp::{
        McpServerStatus, McpServerStatusPayload, McpServerStatusReason,
    };
    match serde_json::from_str::<McpServerStatusPayload>(params) {
        Ok(p)
            if p.status == McpServerStatus::Unavailable
                && p.reason == McpServerStatusReason::HandshakeFailed =>
        {
            match p.failure_kind {
                None | Some(fuigo_shell::extensions::mcp::McpFailureKind::NeedsAuth) => {
                    ExtEvent::None
                }
                Some(kind) => ExtEvent::McpStartFailed { name: p.name, kind },
            }
        }
        Ok(_) => ExtEvent::None,
        Err(e) => {
            tracing::warn!(error = %e, "headless: undecodable fuigo/mcp/server_status; ignoring");
            ExtEvent::None
        }
    }
}

fn decode_task_backgrounded(method: &str, params: &str) -> ExtEvent {
    #[derive(serde::Deserialize)]
    struct TaskBgEnvelope {
        update: TaskBgUpdate,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "snake_case", tag = "sessionUpdate")]
    enum TaskBgUpdate {
        TaskBackgrounded {
            #[serde(deserialize_with = "de_task_id")]
            task_id: String,
            #[serde(default)]
            monitor_description: Option<String>,
        },
        #[serde(other)]
        Other,
    }
    match serde_json::from_str::<TaskBgEnvelope>(params) {
        Ok(env) => match env.update {
            TaskBgUpdate::TaskBackgrounded {
                task_id,
                monitor_description,
            } => ExtEvent::TaskBackgrounded {
                task_id,
                is_monitor: monitor_description.is_some(),
            },
            // The sessionUpdate tag does not match the method; log loudly instead of silently dropping
            TaskBgUpdate::Other => {
                tracing::error!(
                    method,
                    payload = params,
                    "headless: fuigo/task_backgrounded with mismatched sessionUpdate \
                     tag; background task will not be tracked for reaping"
                );
                ExtEvent::None
            }
        },
        Err(e) => {
            tracing::error!(
                method,
                error = %e,
                payload = params,
                "headless: undecodable fuigo/task_backgrounded notification; \
                 background task will not be tracked for reaping"
            );
            ExtEvent::None
        }
    }
}

fn decode_task_completed(method: &str, params: &str) -> ExtEvent {
    #[derive(serde::Deserialize)]
    struct TaskDoneEnvelope {
        update: TaskDoneUpdate,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "snake_case", tag = "sessionUpdate")]
    enum TaskDoneUpdate {
        TaskCompleted {
            task_snapshot: TaskSnapshotLite,
        },
        #[serde(other)]
        Other,
    }
    #[derive(serde::Deserialize)]
    struct TaskSnapshotLite {
        #[serde(deserialize_with = "de_task_id")]
        task_id: String,
    }
    match serde_json::from_str::<TaskDoneEnvelope>(params) {
        Ok(env) => match env.update {
            TaskDoneUpdate::TaskCompleted { task_snapshot } => ExtEvent::TaskCompleted {
                task_id: task_snapshot.task_id,
            },
            // The sessionUpdate tag does not match the method; log loudly instead of silently dropping
            TaskDoneUpdate::Other => {
                tracing::error!(
                    method,
                    payload = params,
                    "headless: fuigo/task_completed with mismatched sessionUpdate \
                     tag; background task completion will not be recorded"
                );
                ExtEvent::None
            }
        },
        Err(e) => {
            tracing::error!(
                method,
                error = %e,
                payload = params,
                "headless: undecodable fuigo/task_completed notification; \
                 background task completion will not be recorded"
            );
            ExtEvent::None
        }
    }
}

fn decode_session_notification(method: &str, params: &str) -> ExtEvent {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "snake_case", tag = "sessionUpdate")]
    enum FuigoUpdate {
        AutoCompactStarted {
            percentage: u8,
        },
        AutoCompactCompleted {
            #[serde(default)]
            tokens_before: Option<u64>,
        },
        AutoCompactFailed {
            error: String,
        },
        AutoCompactCancelled {},
        AutoContinueCompleted {
            total_tokens: u64,
        },
        ImageCompressed {
            message: String,
        },
        ConfigNotice {
            message: String,
        },
        ModelAutoSwitched {
            reason: String,
        },
        GoalUpdated {
            goal_id: String,
            #[serde(default)]
            status: String,
        },
        TurnCompleted {},
        MemoryFlushStarted {},
        MemoryFlushCompleted {
            result: String,
            #[serde(default)]
            path: Option<String>,
        },
        SubagentSpawned {
            subagent_id: String,
            #[serde(default)]
            child_session_id: Option<String>,
            #[serde(default)]
            tool_call_id: Option<String>,
            #[serde(default)]
            model: Option<String>,
        },
        SubagentFinished {
            subagent_id: String,
            #[serde(default)]
            child_session_id: Option<String>,
            #[serde(default)]
            status: String,
        },
        ResponseStarted {
            #[serde(default)]
            message_id: Option<String>,
            #[serde(default)]
            model: Option<String>,
            #[serde(default)]
            input_tokens: u64,
            #[serde(default)]
            cache_read_input_tokens: u64,
            #[serde(default)]
            cache_creation_input_tokens: u64,
        },
        ReasoningCompleted {
            #[serde(default)]
            signature: Option<String>,
        },
        RedactedThinking {
            data: String,
        },
        /// P188: only `retrying` with `discardEmitted` matters here; every other retry state is progress the
        /// headless formats do not print.
        RetryState {
            #[serde(rename = "type")]
            kind: String,
            #[serde(default, rename = "discardEmitted")]
            discard_emitted: bool,
            #[serde(default, rename = "messageId")]
            message_id: Option<String>,
            #[serde(default, rename = "streamStartMs")]
            stream_start_ms: Option<i64>,
        },
        ResponseCompleted {
            #[serde(default)]
            message_id: Option<String>,
            #[serde(default)]
            stop_reason: Option<String>,
            #[serde(default)]
            usage: Option<fuigo_shell::extensions::notification::ResponseUsage>,
            #[serde(default)]
            signature: Option<String>,
            #[serde(default)]
            stop_sequence: Option<String>,
        },
        #[serde(other)]
        Other,
    }
    #[derive(serde::Deserialize)]
    struct FuigoNotif {
        update: FuigoUpdate,
    }

    let fuigo_notif = match serde_json::from_str::<FuigoNotif>(params) {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(
                method,
                error = %e,
                "headless: malformed Fuigo session notification; ignoring"
            );
            return ExtEvent::None;
        }
    };

    match fuigo_notif.update {
        FuigoUpdate::AutoCompactStarted { percentage } => {
            ExtEvent::Lifecycle(Lifecycle::CompactStarted { percentage })
        }
        FuigoUpdate::AutoCompactCompleted { tokens_before } => {
            ExtEvent::Lifecycle(Lifecycle::CompactCompleted {
                pre_tokens: tokens_before.unwrap_or(0),
            })
        }
        FuigoUpdate::AutoCompactFailed { error } => {
            ExtEvent::Lifecycle(Lifecycle::CompactFailed { error })
        }
        FuigoUpdate::AutoCompactCancelled {} => ExtEvent::Lifecycle(Lifecycle::CompactCancelled),
        FuigoUpdate::AutoContinueCompleted { total_tokens } => {
            ExtEvent::Lifecycle(Lifecycle::AutoContinue { total_tokens })
        }
        FuigoUpdate::ImageCompressed { message } => {
            ExtEvent::Lifecycle(Lifecycle::ImageCompressed { message })
        }
        FuigoUpdate::ModelAutoSwitched { reason } => ExtEvent::ModelAutoSwitched { reason },
        FuigoUpdate::ConfigNotice { message } => {
            ExtEvent::Lifecycle(Lifecycle::ConfigNotice { message })
        }
        FuigoUpdate::MemoryFlushStarted {} => ExtEvent::Lifecycle(Lifecycle::MemoryFlushStarted),
        FuigoUpdate::MemoryFlushCompleted { result, path } => {
            ExtEvent::Lifecycle(Lifecycle::MemoryFlushCompleted { result, path })
        }
        FuigoUpdate::GoalUpdated { goal_id, status } => ExtEvent::GoalStatus {
            goal_id,
            active: status == "active",
            status,
        },
        FuigoUpdate::TurnCompleted {} => ExtEvent::TurnCompleted,
        // The child's session id is its subagent id, so a notification without it still names the session
        FuigoUpdate::SubagentSpawned {
            subagent_id,
            child_session_id,
            tool_call_id,
            model,
        } => ExtEvent::SubagentSpawned {
            child_session_id: child_session_id.unwrap_or_else(|| subagent_id.clone()),
            subagent_id,
            tool_call_id,
            model,
        },
        FuigoUpdate::SubagentFinished {
            subagent_id,
            child_session_id,
            status,
        } => ExtEvent::SubagentFinished {
            child_session_id: child_session_id.unwrap_or_else(|| subagent_id.clone()),
            subagent_id,
            completed: status == "completed",
        },
        FuigoUpdate::ResponseStarted {
            message_id,
            model,
            input_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        } => ExtEvent::Stream(Box::new(StreamEvent::ResponseStarted {
            message_id,
            model,
            input_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        })),
        FuigoUpdate::ReasoningCompleted { signature } => {
            ExtEvent::Stream(Box::new(StreamEvent::ReasoningCompleted { signature }))
        }
        FuigoUpdate::RedactedThinking { data } => {
            ExtEvent::Stream(Box::new(StreamEvent::RedactedThinking { data }))
        }
        FuigoUpdate::ResponseCompleted {
            message_id,
            stop_reason,
            usage,
            signature,
            stop_sequence,
        } => ExtEvent::Stream(Box::new(StreamEvent::ResponseCompleted {
            message_id,
            stop_reason,
            usage,
            signature,
            stop_sequence,
        })),
        // P188: the resend replaces what the failed attempt streamed, so the formats drop it (`StreamEvent::ResponseDiscarded`)
        FuigoUpdate::RetryState {
            kind,
            discard_emitted: true,
            message_id,
            stream_start_ms,
        } if kind == "retrying" => ExtEvent::Stream(Box::new(StreamEvent::ResponseDiscarded {
            message_id,
            stream_start_ms,
        })),
        FuigoUpdate::RetryState { .. } => ExtEvent::None,
        // A task_backgrounded or task_completed tag arriving here belongs on its dedicated method; log loudly
        // Any other unknown tag stays a clean ignore
        FuigoUpdate::Other => {
            if let Some(tag) = session_update_tag(params)
                && matches!(tag.as_str(), "task_backgrounded" | "task_completed")
            {
                tracing::error!(
                    method,
                    tag,
                    payload = params,
                    "headless: background-task lifecycle tag on a session notification \
                     (expected the dedicated fuigo/task_backgrounded|task_completed method); \
                     background tracking will not be updated"
                );
            }
            ExtEvent::None
        }
    }
}

#[cfg(test)]
#[path = "ext_protocol_tests.rs"]
mod tests;
