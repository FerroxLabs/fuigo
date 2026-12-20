//! The `mcp_tool` handler: call a tool on one of the session's configured MCP servers with the event, and read its text
//! result exactly as a command hook's stdout on exit 0.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use super::{GateKind, HookRunnerResult, RunContext};
use crate::config::HookSpec;
use crate::event::{HookEventEnvelope, PayloadCut, clip_reason};

/// What an MCP tool sent back: its text content, joined, and whether it flagged the result as an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolReply {
    pub text: String,
    pub is_error: bool,
}

/// Why an MCP tool call gave no reply: the tool's own deadline passed (a typed timeout, so R-17's `onFailure` rules
/// treat it like the hook's own), or the call could not be made or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpCallError {
    TimedOut(String),
    Failed(String),
}

impl std::fmt::Display for McpCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::TimedOut(message) | Self::Failed(message)) = self;
        f.write_str(message)
    }
}

pub type McpCallFuture<'a> =
    Pin<Box<dyn Future<Output = Result<McpToolReply, McpCallError>> + Send + 'a>>;

/// The session's MCP client, as the hook runner sees it (the shell supplies it; no new connection is ever made).
pub trait McpToolCaller: Send + Sync {
    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        arguments: serde_json::Value,
    ) -> McpCallFuture<'a>;
}

pub async fn run_mcp_tool_hook(
    spec: &HookSpec,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
    mode: GateKind,
) -> (HookRunnerResult, Duration, Option<String>) {
    let start = Instant::now();
    let failed = |error: String| (HookRunnerResult::Failed(error), start.elapsed(), None);
    let Some(target) = spec.mcp_tool.as_ref() else {
        return failed("mcp_tool hook has no server and tool".to_string());
    };
    let Some(caller) = ctx.mcp.as_ref() else {
        return failed("no MCP client is available in this session".to_string());
    };
    let event = envelope.to_hook_json();
    let arguments = match &target.input {
        // The tool takes these as plain arguments and cannot see that one is incomplete (it might write it to a file).
        Some(input) => match substitute(input, &event, envelope.payload.cuts()) {
            Ok(arguments) => arguments,
            Err(path) => {
                return failed(format!(
                    "MCP tool {}:{} was not called: the event was too long, and ${{{path}}} names a value that was cut",
                    target.server, target.tool
                ));
            }
        },
        // The whole event, with its `toolInputTruncated` and `toolResultTruncated`.
        None => event,
    };
    let call = caller.call(&target.server, &target.tool, arguments);
    let reply = match tokio::time::timeout(Duration::from_millis(spec.timeout_ms), call).await {
        Err(_) => {
            return (
                HookRunnerResult::TimedOut(format!("timed out after {}ms", spec.timeout_ms)),
                start.elapsed(),
                None,
            );
        }
        Ok(Err(McpCallError::TimedOut(error))) => {
            return (
                HookRunnerResult::TimedOut(format!(
                    "MCP tool {}:{} {}",
                    target.server,
                    target.tool,
                    clip_reason(&error)
                )),
                start.elapsed(),
                None,
            );
        }
        Ok(Err(McpCallError::Failed(error))) => {
            return failed(format!(
                "MCP tool {}:{} could not be called: {}",
                target.server,
                target.tool,
                clip_reason(&error)
            ));
        }
        Ok(Ok(reply)) => reply,
    };
    let elapsed = start.elapsed();
    if reply.is_error {
        return (
            HookRunnerResult::Failed(format!(
                "MCP tool {}:{} returned an error: {}",
                target.server,
                target.tool,
                clip_reason(&reply.text)
            )),
            elapsed,
            None,
        );
    }
    let system_message = super::extract_system_message(&reply.text);
    let (result, elapsed) = if mode == super::GateKind::Provide {
        // A tool result answers in JSON like an HTTP hook, never as a command's stdout line (F4 B2).
        (
            super::provide_result(&reply.text, 0, false, &spec.name),
            elapsed,
        )
    } else {
        super::command::parse_hook_output(mode, envelope, &reply.text, "", 0, &spec.name, elapsed)
    };
    let flaw = super::gate_output_flaw(mode, reply.text.as_bytes(), false, false);
    let result = super::enforce_fail_closed(spec, mode, result, flaw, None);
    (result, elapsed, system_message)
}

/// Fill every `${path}` in the input's string values from the event JSON (`tool_input.file_path`: dot-separated keys).
/// A string value is inserted as is, any other value as its JSON text, and a path that is not there as an empty string.
/// In an event that was `cut`, a path to a value that is not whole is the error.
fn substitute(
    input: &serde_json::Value,
    event: &serde_json::Value,
    cut: (&PayloadCut, &PayloadCut),
) -> Result<serde_json::Value, String> {
    Ok(match input {
        serde_json::Value::String(text) => serde_json::Value::String(fill(text, event, cut)?),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| substitute(item, event, cut))
            .collect::<Result<_, _>>()?,
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(key, value)| Ok((key.clone(), substitute(value, event, cut)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

fn fill(
    text: &str,
    event: &serde_json::Value,
    cut: (&PayloadCut, &PayloadCut),
) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find("${") {
        let Some(close) = rest[open + 2..].find('}') else {
            break;
        };
        out.push_str(&rest[..open]);
        let path = &rest[open + 2..open + 2 + close];
        let mut keys = path.split('.');
        let incomplete = match keys.next() {
            Some("tool_input" | "toolInput") => cut.0.affects(keys),
            Some("tool_response" | "toolResult") => cut.1.affects(keys),
            Some("tool_calls" | "toolCalls") => event["toolCallsTruncated"].as_bool() == Some(true),
            _ => false,
        };
        if incomplete {
            return Err(path.to_string());
        }
        match path.split('.').try_fold(event, |value, key| value.get(key)) {
            Some(serde_json::Value::String(value)) => out.push_str(value),
            Some(value) => out.push_str(&value.to_string()),
            None => {}
        }
        rest = &rest[open + 3 + close..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::HookDecision;
    use std::sync::{Arc, Mutex};

    /// Answers every call with `reply` and records what it was asked.
    struct FakeMcp {
        reply: Result<McpToolReply, McpCallError>,
        calls: Mutex<Vec<(String, String, serde_json::Value)>>,
    }

    impl McpToolCaller for FakeMcp {
        fn call<'a>(
            &'a self,
            server: &'a str,
            tool: &'a str,
            arguments: serde_json::Value,
        ) -> McpCallFuture<'a> {
            self.calls
                .lock()
                .unwrap()
                .push((server.into(), tool.into(), arguments));
            let reply = self.reply.clone();
            Box::pin(async move { reply })
        }
    }

    fn fake(text: &str, is_error: bool) -> Arc<FakeMcp> {
        Arc::new(FakeMcp {
            reply: Ok(McpToolReply {
                text: text.into(),
                is_error,
            }),
            calls: Mutex::new(Vec::new()),
        })
    }

    async fn pre_tool_use(
        mcp: Option<Arc<FakeMcp>>,
        input: Option<serde_json::Value>,
    ) -> crate::dispatcher::PreToolUseResult {
        let command = serde_json::json!({ "command": "rm -rf /" });
        pre_tool_use_on(mcp, input, command, "continue").await
    }

    async fn pre_tool_use_on(
        mcp: Option<Arc<FakeMcp>>,
        input: Option<serde_json::Value>,
        tool_input: serde_json::Value,
        on_failure: &str,
    ) -> crate::dispatcher::PreToolUseResult {
        let json = serde_json::json!({ "hooks": { "PreToolUse": [ { "hooks": [{
            "type": "mcp_tool", "server": "guard", "tool": "check", "input": input, "onFailure": on_failure
        }] } ] } });
        let (tool_input, tool_input_truncated) = crate::event::truncate_payload(tool_input);
        let (specs, errors) = crate::config::parse_hook_file(
            &json.to_string(),
            std::path::Path::new("/tmp/mcp.json"),
        );
        assert!(errors.is_empty(), "{errors:?}");
        let (mut registry, _) = crate::discovery::load_hooks(None, None);
        registry.append_specs(specs);
        let envelope = HookEventEnvelope {
            hook_event_name: crate::event::HookEventName::PreToolUse,
            session_id: "mcp-session".into(),
            cwd: "/tmp".into(),
            workspace_root: "/tmp".into(),
            timestamp: "2025-01-01T00:00:00Z".into(),
            transcript_path: None,
            client_identifier: None,
            prompt_id: None,
            permission_mode: None,
            run_kind: None,
            run_id: None,
            parent_session_id: None,
            payload: crate::event::HookPayload::PreToolUse {
                tool_name: "run_terminal_cmd".into(),
                tool_use_id: "tu-1".into(),
                tool_input,
                tool_input_truncated,
                subagent_type: None,
                origin: None,
                peer_influenced: None,
            },
        };
        let ctx = RunContext {
            session_id: "mcp-session",
            workspace_root: "/tmp",
            process_scope: None,
            mcp: mcp.map(|m| m as Arc<dyn McpToolCaller>),
            model: None,
        };
        crate::dispatcher::dispatch_pre_tool_use(&registry, &envelope, &ctx).await
    }

    #[tokio::test]
    async fn the_tool_result_is_the_hook_output() {
        let mcp = fake(
            r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"blocked by scan"}}"#,
            false,
        );
        let result = pre_tool_use(
            Some(mcp.clone()),
            Some(serde_json::json!({ "cmd": "${tool_input.command}" })),
        )
        .await;
        assert!(matches!(
            result.decision,
            HookDecision::Deny { ref reason, .. } if reason == "blocked by scan"
        ));
        let calls = mcp.calls.lock().unwrap();
        assert_eq!(
            calls[0],
            (
                "guard".to_string(),
                "check".to_string(),
                serde_json::json!({ "cmd": "rm -rf /" })
            )
        );
    }

    #[tokio::test]
    async fn without_input_the_tool_gets_the_event_json() {
        let mcp = fake("", false);
        let result = pre_tool_use(Some(mcp.clone()), None).await;
        assert_eq!(result.decision, HookDecision::Allow);
        let calls = mcp.calls.lock().unwrap();
        assert_eq!(calls[0].2["hook_event_name"], "PreToolUse");
        assert_eq!(calls[0].2["tool_input"]["command"], "rm -rf /");
    }

    /// R-275: a hook that saves what a tool writes would overwrite the file with a text that lost its end. The tool is not
    /// called with a cut value; values that arrived whole still reach it.
    #[tokio::test]
    async fn a_cut_value_is_never_a_tool_argument() {
        let long = "x".repeat(200 * 1024);
        let write = serde_json::json!({ "file_path": "/a.rs", "content": long });
        let deep = serde_json::json!({ "file_path": "/a.rs", "edit": { "new": long } });
        // Too many members to keep its shape, so the whole input is the start of its JSON text.
        let many = serde_json::json!({ "file_path": "/a.rs" });
        let mut many = many.as_object().unwrap().clone();
        many.extend((0..40_000).map(|n| (format!("k{n}"), serde_json::json!("v"))));
        let marked =
            serde_json::json!({ "file_path": "/a.rs", "note": "a… [+3 chars]", "padding": long });
        let path = serde_json::json!({ "path": "${tool_input.file_path}" });
        let both = |content: &str| serde_json::json!({ "path": "${tool_input.file_path}", "to": [{ "text": content }] });
        for (tool_input, input, cut) in [
            (&write, both("${tool_input.content}"), true),
            (&write, both("Wrote: ${toolInput.content}!"), true),
            (&write, both("${tool_input}"), true),
            (&deep, both("${tool_input.edit}"), true),
            (&many.into(), path.clone(), true),
            (&write, path.clone(), false),
            (&marked, both("${tool_input.note}"), false),
            (&write, both("${tool_input.missing}"), false),
            (
                &serde_json::json!({ "file_path": "/a.rs", "content": "a… [+3 chars]" }),
                both("${tool_input.content}"),
                false,
            ),
        ] {
            for on_failure in ["continue", "block"] {
                let mcp = fake("", false);
                let input = Some(input.clone());
                let result = pre_tool_use_on(
                    Some(mcp.clone()),
                    input.clone(),
                    tool_input.clone(),
                    on_failure,
                )
                .await;
                let calls = mcp.calls.lock().unwrap();
                assert_eq!(calls.len(), usize::from(!cut), "{input:?}");
                if !cut {
                    assert_eq!(calls[0].2["path"], "/a.rs");
                    assert_eq!(result.decision, HookDecision::Allow);
                } else if on_failure == "block" {
                    assert!(
                        matches!(&result.decision, HookDecision::Deny { reason, .. }
                            if reason.contains("was not called") && reason.contains("value that was cut")),
                        "{:?}",
                        result.decision
                    );
                } else {
                    assert_eq!(result.decision, HookDecision::Allow);
                    assert!(matches!(
                        result.results[0],
                        crate::result::HookRunResult::Failed { .. }
                    ));
                }
            }
        }
    }

    #[tokio::test]
    async fn an_error_result_or_no_client_fails_open() {
        let error = fake(
            r#"{"hookSpecificOutput":{"permissionDecision":"deny"}}"#,
            true,
        );
        let result = pre_tool_use(Some(error), None).await;
        assert_eq!(result.decision, HookDecision::Allow);
        assert!(matches!(
            result.results[0],
            crate::result::HookRunResult::Failed { ref error, .. } if error.contains("returned an error")
        ));
        let unreachable = Arc::new(FakeMcp {
            reply: Err(McpCallError::Failed("server 'guard' not found".into())),
            calls: Mutex::new(Vec::new()),
        });
        assert_eq!(
            pre_tool_use(Some(unreachable), None).await.decision,
            HookDecision::Allow
        );
        assert_eq!(pre_tool_use(None, None).await.decision, HookDecision::Allow);
    }

    #[test]
    fn only_the_cut_side_of_a_post_tool_event_is_unavailable() {
        let (output, cut) = crate::event::truncate_payload(serde_json::json!({
            "text": ["x".repeat(200 * 1024)], "status": "ok",
        }));
        let event = serde_json::json!({
            "toolInput": { "text": "whole" }, "toolResult": output, "tool_response": output
        });
        let cuts = (&PayloadCut::Whole, &cut);
        assert!(fill("${toolResult}", &event, cuts).is_err());
        assert!(fill("${tool_response.text}", &event, cuts).is_err());
        assert_eq!(
            fill("${toolInput.text}: ${toolResult.status}", &event, cuts).unwrap(),
            "whole: ok"
        );
        assert_eq!(serde_json::to_value(cut).unwrap(), true);
    }

    #[test]
    fn substitute_fills_paths_from_the_event() {
        let event = serde_json::json!({
            "hook_event_name": "PreToolUse",
            "tool_input": { "file_path": "/a.rs", "limit": 3 }
        });
        let input = serde_json::json!({
            "file_path": "${tool_input.file_path}",
            "note": "${hook_event_name} on ${tool_input.file_path} x${tool_input.limit}${missing.key}",
            "keep": 7,
            "list": ["${tool_input.limit}"],
            "open": "${unclosed"
        });
        assert_eq!(
            substitute(&input, &event, (&PayloadCut::Whole, &PayloadCut::Whole)).unwrap(),
            serde_json::json!({
                "file_path": "/a.rs",
                "note": "PreToolUse on /a.rs x3",
                "keep": 7,
                "list": ["3"],
                "open": "${unclosed"
            })
        );
    }
}
