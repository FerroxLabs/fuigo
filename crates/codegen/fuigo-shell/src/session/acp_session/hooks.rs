use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol as acp;
use agent_client_protocol::Client as _;
use fuigo_hooks::event::{
    HookEventEnvelope, HookEventName, HookPayload, MAX_HOOK_FEEDBACK_CHARS, clip_text,
};
use fuigo_telemetry::events::{ClientHookGateOutcome, HookBlockCause};
use futures::stream::{FuturesUnordered, StreamExt as _};
use serde_json::value::RawValue;

use super::{SessionActor, ToolLoop};
use crate::extensions::hooks::{
    ClientHookDecision, ClientHookDispatch, ClientHookGroup, ClientHookResponse,
};
use crate::sampling::types::ToolCallResponse;

const HOOK_EVENT_METHOD: &str = "fuigo/hooks/event";
const HOOK_RUN_METHOD: &str = "fuigo/hooks/run";

const CLIENT_HOOK_TIMEOUT: Duration = Duration::from_secs(30);

const CLIENT_VERIFICATION_GATE_TIMEOUT: Duration =
    Duration::from_secs(fuigo_hooks::config::DEFAULT_VERIFICATION_GATE_TIMEOUT_SECS);

fn default_client_gate_timeout(gate: fuigo_hooks::event::GateKind) -> Duration {
    use fuigo_hooks::event::GateKind;
    match gate {
        GateKind::Stop | GateKind::PostTool | GateKind::Provide => CLIENT_VERIFICATION_GATE_TIMEOUT,
        GateKind::Observe
        | GateKind::Tool
        | GateKind::Prompt
        | GateKind::Permission
        | GateKind::Compact => CLIENT_HOOK_TIMEOUT,
    }
}

pub(super) enum RewriteProblem {
    FailsSchema(String),
    RetargetsCall,
}

impl std::fmt::Display for RewriteProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FailsSchema(error) => {
                write!(f, "the updatedInput failed the tool's schema: {error}")
            }
            Self::RetargetsCall => write!(f, "the updatedInput may not change which tool runs"),
        }
    }
}

enum ReverseOutcome {
    Responded(Arc<RawValue>),
    Transport(acp::Error),
    Timeout,
}

fn classify(outcome: ReverseOutcome) -> (ClientHookResponse, ClientHookGateOutcome) {
    let raw = match outcome {
        ReverseOutcome::Responded(raw) => raw,
        ReverseOutcome::Transport(err) => {
            tracing::warn!(error = %crate::sampling::error::acp_error_text(&err), "fuigo/hooks/run transport error (no client wired?); failing open");
            return fail_open(ClientHookGateOutcome::TransportError);
        }
        ReverseOutcome::Timeout => {
            tracing::warn!("fuigo/hooks/run timed out; failing open");
            return fail_open(ClientHookGateOutcome::TimedOut);
        }
    };
    match serde_json::from_str::<ClientHookResponse>(raw.get()) {
        Ok(resp) => {
            let label = decision_label(resp.decision);
            (resp, label)
        }
        Err(err) => {
            tracing::warn!(%err, "malformed fuigo/hooks/run response; failing open");
            fail_open(ClientHookGateOutcome::Malformed)
        }
    }
}

fn fail_open(outcome: ClientHookGateOutcome) -> (ClientHookResponse, ClientHookGateOutcome) {
    (ClientHookResponse::default(), outcome)
}

fn decision_label(decision: ClientHookDecision) -> ClientHookGateOutcome {
    match decision {
        ClientHookDecision::Deny => ClientHookGateOutcome::Denied,
        ClientHookDecision::Continue => ClientHookGateOutcome::Proceeded,
        ClientHookDecision::Ask => {
            tracing::warn!(
                "fuigo/hooks/run returned 'ask'; client hooks cannot ask yet — failing open"
            );
            ClientHookGateOutcome::UnknownDecision
        }
        ClientHookDecision::Other => {
            tracing::warn!("fuigo/hooks/run returned an unknown decision value; failing open");
            ClientHookGateOutcome::UnknownDecision
        }
    }
}

fn matching_callback_ids<'a>(
    groups: &'a [ClientHookGroup],
    match_value: Option<&str>,
) -> Vec<&'a str> {
    groups
        .iter()
        .filter(|group| fuigo_hooks::matcher::matcher_allows(group.matcher.as_ref(), match_value))
        .flat_map(|group| group.callback_ids.iter().map(String::as_str))
        .collect()
}

fn dispatch_params(dispatch: &ClientHookDispatch<'_>) -> Option<Arc<RawValue>> {
    let params = if dispatch.envelope.hook_event_name == HookEventName::PostToolBatch {
        let mut event = dispatch.envelope.to_hook_json();
        let event = event.as_object_mut()?;
        // ACP clients receive the camelCase batch. The second spelling is for hook runners.
        event.remove("tool_calls");
        event.remove("tool_calls_truncated");
        event.insert("hookCallbackId".into(), dispatch.hook_callback_id.into());
        let serialized = serde_json::value::to_raw_value(event);
        if serialized
            .as_ref()
            .is_ok_and(|raw| raw.get().len() > fuigo_hooks::event::MAX_PAYLOAD_SIZE)
        {
            return None;
        }
        serialized
    } else {
        serde_json::value::to_raw_value(dispatch)
    };
    params
        .inspect_err(|err| tracing::warn!(%err, "failed to serialize client hook dispatch"))
        .ok()
        .map(Into::into)
}

fn gate_failure_reason(outcome: ClientHookGateOutcome) -> Option<&'static str> {
    match outcome {
        ClientHookGateOutcome::TimedOut => Some("timed out"),
        ClientHookGateOutcome::TransportError => Some("transport error"),
        ClientHookGateOutcome::Denied
        | ClientHookGateOutcome::Proceeded
        | ClientHookGateOutcome::Malformed
        | ClientHookGateOutcome::UnknownDecision => None,
    }
}

struct OrderedGateResponse<'a> {
    callback_id: &'a str,
    response: ClientHookResponse,
    elapsed: Duration,
    outcome: ClientHookGateOutcome,
}

impl SessionActor {
    pub(super) fn make_hook_envelope(
        &self,
        hook_event_name: HookEventName,
        prompt_id: Option<String>,
        payload: HookPayload,
    ) -> HookEventEnvelope {
        let run = self.startup_hints.run.as_ref();
        HookEventEnvelope {
            hook_event_name: hook_event_name.canonical(),
            session_id: self.session_id_string(),
            cwd: self.session_info.cwd.clone(),
            workspace_root: self.hook_workspace_root(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            transcript_path: self.get_transcript_path(),
            client_identifier: None,
            prompt_id,
            permission_mode: Some(self.permission_mode_label().to_string()),
            run_kind: run.map(|run| run.kind.to_string()),
            run_id: run.map(|run| run.id.clone()),
            parent_session_id: run
                .and(self.startup_hints.parent_session_id.as_ref())
                .cloned(),
            payload,
        }
    }

    pub(super) fn may_have_hooks_for(&self, event: HookEventName) -> bool {
        self.hook_registry.borrow().is_some()
            || self.client_hooks.borrow().contains_key(&event.canonical())
    }

    pub(super) fn has_enabled_hooks_for(&self, event: HookEventName) -> bool {
        self.hook_registry
            .borrow()
            .as_ref()
            .is_some_and(|registry| registry.has_enabled_hooks_for_canonical(event))
            || self.client_hooks.borrow().contains_key(&event.canonical())
    }

    /// Whether an enabled `event` hook would fire on `tool`, by the matcher rule the dispatcher and the client-hook
    /// gate apply (round-3 R3-7: a Bash-only matcher never runs on read_file).
    pub(super) fn has_enabled_hooks_matching(&self, event: HookEventName, tool: &str) -> bool {
        let canonical = event.canonical();
        self.hook_registry
            .borrow()
            .as_ref()
            .is_some_and(|registry| {
                let disabled = fuigo_hooks::trust::DisabledHooks::load();
                registry
                    .hooks_for_canonical(canonical)
                    .into_iter()
                    .any(|spec| {
                        !disabled.blocks(spec)
                            && fuigo_hooks::matcher::matcher_allows(
                                spec.matcher.as_ref(),
                                Some(tool),
                            )
                    })
            })
            || self
                .client_hooks
                .borrow()
                .get(&canonical)
                .is_some_and(|groups| !matching_callback_ids(groups, Some(tool)).is_empty())
    }

    pub(super) fn fire_hook(
        &self,
        hook_event_name: HookEventName,
        prompt_id: Option<String>,
        payload: HookPayload,
    ) -> HookEventEnvelope {
        let envelope = self.make_hook_envelope(hook_event_name, prompt_id, payload);
        self.notify_client_hooks(&envelope);
        envelope
    }

    pub(super) async fn deny_tool(
        &self,
        model_call_id: &str,
        tool_call_id: &acp::ToolCallId,
        tool_name: &str,
        hook_name: String,
        reason: String,
    ) -> Result<ToolLoop, acp::Error> {
        tracing::info!(%tool_name, %hook_name, %reason, "tool call denied by pre_tool_use hook");
        self.block_tool_call(
            model_call_id,
            tool_call_id,
            tool_name,
            hook_name,
            HookBlockCause::Denied,
            &reason,
        )
        .await
    }

    /// A `PreToolUse` hook answered `continue: false`: the call is not made and the turn ends (row 59.7).
    /// The model's tool call still gets a result so the provider batch stays paired; the user sees the
    /// hook's `stopReason` when the turn loop turns the returned `HookStop` into a cancelled turn.
    pub(super) async fn stop_turn_at_tool(
        &self,
        model_call_id: &str,
        tool_call_id: &acp::ToolCallId,
        tool_name: &str,
        hook_name: String,
        reason: String,
    ) -> Result<ToolLoop, acp::Error> {
        tracing::info!(%tool_name, %hook_name, %reason, "turn stopped by pre_tool_use hook (continue: false)");
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::HookBlocked {
            hook_name: hook_name.clone(),
            cause: HookBlockCause::Denied,
        });
        self.handle_tool_not_executed(
            model_call_id,
            tool_call_id,
            format!("Hook stopped the turn: {reason}"),
        )
        .await?;
        Ok(ToolLoop::HookStop {
            hook_name,
            reason: Some(reason),
        })
    }

    pub(super) async fn block_unusable_rewrite(
        &self,
        model_call_id: &str,
        tool_call_id: &acp::ToolCallId,
        tool_name: &str,
        hook_name: String,
        problem: RewriteProblem,
    ) -> Result<ToolLoop, acp::Error> {
        tracing::warn!(
            %tool_name,
            %hook_name,
            hook_failure = %problem,
            "pre_tool_use hook returned an unusable updatedInput"
        );
        self.block_tool_call(
            model_call_id,
            tool_call_id,
            tool_name,
            hook_name,
            HookBlockCause::UnusableRewrite,
            &problem.to_string(),
        )
        .await
    }

    async fn block_tool_call(
        &self,
        model_call_id: &str,
        tool_call_id: &acp::ToolCallId,
        tool_name: &str,
        hook_name: String,
        cause: HookBlockCause,
        detail: &str,
    ) -> Result<ToolLoop, acp::Error> {
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::HookBlocked {
            hook_name: hook_name.clone(),
            cause,
        });
        self.handle_tool_not_executed(
            model_call_id,
            tool_call_id,
            format!("Hook denied: {detail}"),
        )
        .await?;
        self.send_hook_annotation(&format!(
            "\u{26a0} `{tool_name}` blocked by hook `{hook_name}`: {detail}"
        ))
        .await;
        Ok(ToolLoop::HookDenied { hook_name })
    }

    fn client_gate_responses<'a>(
        &'a self,
        groups: &'a [ClientHookGroup],
        tool_name: Option<&'a str>,
        envelope: &'a HookEventEnvelope,
    ) -> FuturesUnordered<
        impl Future<Output = (&'a str, ClientHookResponse, Duration, ClientHookGateOutcome)> + 'a,
    > {
        let default_timeout = default_client_gate_timeout(envelope.hook_event_name.traits().gate);
        let mut seen = std::collections::HashSet::new();
        groups
            .iter()
            .filter(move |group| {
                fuigo_hooks::matcher::matcher_allows(group.matcher.as_ref(), tool_name)
            })
            .flat_map(move |group| {
                let timeout = group.timeout.unwrap_or(default_timeout);
                group
                    .callback_ids
                    .iter()
                    .map(move |callback_id| (callback_id.as_str(), timeout))
            })
            .filter(move |(callback_id, _)| seen.insert(*callback_id))
            .map(move |(callback_id, timeout)| {
                let dispatch = ClientHookDispatch {
                    hook_callback_id: callback_id,
                    envelope,
                };
                async move {
                    let started = tokio::time::Instant::now();
                    let (response, gate_outcome) =
                        classify(self.send_hook_run(&dispatch, timeout).await);
                    let elapsed = started.elapsed();
                    fuigo_telemetry::session_ctx::log_event(
                        fuigo_telemetry::events::ClientHookGate {
                            callback_id: callback_id.to_string(),
                            tool_name: tool_name.map(str::to_string),
                            outcome: gate_outcome,
                            duration_ms: elapsed.as_millis() as u64,
                        },
                    );
                    (callback_id, response, elapsed, gate_outcome)
                }
            })
            .collect()
    }

    async fn ordered_client_gate_responses<'a>(
        &'a self,
        groups: &'a [ClientHookGroup],
        envelope: &'a HookEventEnvelope,
    ) -> Vec<OrderedGateResponse<'a>> {
        let match_value = envelope.payload.match_value();
        let mut pending = self.client_gate_responses(groups, match_value, envelope);
        let mut responses = std::collections::HashMap::new();
        while let Some((callback_id, response, elapsed, gate_outcome)) = pending.next().await {
            responses.insert(callback_id, (response, elapsed, gate_outcome));
        }
        groups
            .iter()
            .flat_map(|group| group.callback_ids.iter())
            .filter_map(|id| {
                responses
                    .remove(id.as_str())
                    .map(|(response, elapsed, outcome)| OrderedGateResponse {
                        callback_id: id.as_str(),
                        response,
                        elapsed,
                        outcome,
                    })
            })
            .collect()
    }

    pub(super) async fn run_pre_tool_use_client_hook(
        &self,
        call: &ToolCallResponse,
        tool_call_id: &acp::ToolCallId,
        envelope: &HookEventEnvelope,
    ) -> Result<Option<ToolLoop>, acp::Error> {
        let Some(groups) = self
            .client_hooks
            .borrow()
            .get(&HookEventName::PreToolUse)
            .cloned()
        else {
            return Ok(None);
        };
        let tool_name = envelope
            .payload
            .match_value()
            .unwrap_or(call.function.name.as_str());

        let mut pending = self.client_gate_responses(&groups, Some(tool_name), envelope);
        while let Some((callback_id, response, _elapsed, _outcome)) = pending.next().await {
            if response.continue_ == Some(false) {
                let reason = response
                    .stop_reason
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| response.system_message.filter(|s| !s.trim().is_empty()))
                    .unwrap_or_else(|| "stopped by client hook".to_string());
                let reason = clip_text(&reason, MAX_HOOK_FEEDBACK_CHARS);
                return Ok(Some(
                    self.stop_turn_at_tool(
                        &call.id,
                        tool_call_id,
                        tool_name,
                        format!("client:{callback_id}"),
                        reason,
                    )
                    .await?,
                ));
            }
            if response.decision == ClientHookDecision::Deny {
                let reason = response
                    .system_message
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "blocked by client hook".to_string());
                let reason = clip_text(&reason, MAX_HOOK_FEEDBACK_CHARS);
                return Ok(Some(
                    self.deny_tool(
                        &call.id,
                        tool_call_id,
                        tool_name,
                        format!("client:{callback_id}"),
                        reason,
                    )
                    .await?,
                ));
            }
        }
        Ok(None)
    }

    pub(super) async fn run_stop_client_hooks(
        &self,
        envelope: &HookEventEnvelope,
    ) -> fuigo_hooks::dispatcher::StopDispatchResult {
        use fuigo_hooks::result::HookRunResult;

        let mut out = fuigo_hooks::dispatcher::StopDispatchResult::default();
        let Some(groups) = self
            .client_hooks
            .borrow()
            .get(&envelope.hook_event_name.canonical())
            .cloned()
        else {
            return out;
        };

        let ordered = self.ordered_client_gate_responses(&groups, envelope).await;
        for OrderedGateResponse {
            callback_id,
            response,
            elapsed,
            outcome,
        } in ordered
        {
            let hook_name = format!("client:{callback_id}");
            let block_reason = (response.decision == ClientHookDecision::Deny).then(|| {
                let reason = response
                    .system_message
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "blocked by client hook".to_string());
                clip_text(&reason, MAX_HOOK_FEEDBACK_CHARS)
            });
            let stop_reason = (response.continue_ == Some(false)).then(|| {
                response
                    .stop_reason
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "stopped by client hook".to_string())
            });

            let detail = fuigo_hooks::dispatcher::stop_detail(
                stop_reason.is_some(),
                stop_reason.as_deref(),
                block_reason.as_deref(),
            );
            let unanswered = gate_failure_reason(outcome);
            out.results.push(match (detail, unanswered) {
                (Some(detail), _) => HookRunResult::Blocked {
                    hook_name: hook_name.clone(),
                    detail,
                    elapsed,
                    http_info: None,
                    system_message: None,
                },
                (None, Some(why)) => HookRunResult::Failed {
                    hook_name: hook_name.clone(),
                    error: format!("client hook {why}"),
                    elapsed,
                    http_info: None,
                    system_message: None,
                },
                (None, None) => HookRunResult::Success {
                    hook_name: hook_name.clone(),
                    elapsed,
                    http_info: None,
                    system_message: None,
                },
            });

            out.absorb(
                &hook_name,
                fuigo_hooks::dispatcher::StopSignals {
                    block_reason,
                    stop_reason,
                    additional_context: response
                        .additional_context
                        .filter(|c| !c.trim().is_empty())
                        .map(|c| clip_text(&c, MAX_HOOK_FEEDBACK_CHARS)),
                },
            );
        }
        out
    }

    pub(super) async fn run_post_tool_use_client_hooks(
        &self,
        envelope: &HookEventEnvelope,
    ) -> fuigo_hooks::dispatcher::PostToolUseResult {
        use fuigo_hooks::result::HookRunResult;

        let mut out = fuigo_hooks::dispatcher::PostToolUseResult::default();
        let Some(groups) = self
            .client_hooks
            .borrow()
            .get(&envelope.hook_event_name.canonical())
            .cloned()
        else {
            return out;
        };

        let ordered = self.ordered_client_gate_responses(&groups, envelope).await;
        for OrderedGateResponse {
            callback_id,
            response,
            elapsed,
            outcome,
        } in ordered
        {
            let hook_name = format!("client:{callback_id}");
            if let Some(why) = gate_failure_reason(outcome) {
                out.results.push(HookRunResult::Failed {
                    hook_name,
                    error: format!("client hook {why}"),
                    elapsed,
                    http_info: None,
                    system_message: None,
                });
                continue;
            }
            out.results.push(HookRunResult::Success {
                hook_name: hook_name.clone(),
                elapsed,
                http_info: None,
                system_message: None,
            });
            if response.continue_ == Some(false) && out.force_stop.is_none() {
                out.force_stop = Some(fuigo_hooks::dispatcher::PostToolUseStop {
                    hook_name: hook_name.clone(),
                    reason: response
                        .stop_reason
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| clip_text(&s, MAX_HOOK_FEEDBACK_CHARS)),
                });
            }
            if response.decision == ClientHookDecision::Deny {
                let reason = response
                    .system_message
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "blocked by client hook".to_string());
                out.blocks.push(fuigo_hooks::dispatcher::PostToolUseBlock {
                    hook_name: hook_name.clone(),
                    reason: clip_text(&reason, MAX_HOOK_FEEDBACK_CHARS),
                });
            }
            if let Some(context) = response.additional_context.filter(|c| !c.trim().is_empty()) {
                out.additional_context
                    .push(fuigo_hooks::dispatcher::AdditionalContext {
                        hook_name,
                        text: clip_text(&context, MAX_HOOK_FEEDBACK_CHARS),
                    });
            }
        }
        out
    }

    async fn send_hook_run(
        &self,
        dispatch: &ClientHookDispatch<'_>,
        timeout: Duration,
    ) -> ReverseOutcome {
        let Some(params) = dispatch_params(dispatch) else {
            return ReverseOutcome::Transport(crate::acp_error::internal_error(
                "could not build the client hook request",
            ));
        };
        let ext_request = acp::ExtRequest::new(HOOK_RUN_METHOD, params);
        match tokio::time::timeout(timeout, self.notifications.gateway.ext_method(ext_request))
            .await
        {
            Ok(Ok(raw)) => ReverseOutcome::Responded(raw.0),
            Ok(Err(err)) => ReverseOutcome::Transport(err),
            Err(_) => ReverseOutcome::Timeout,
        }
    }

    pub(super) fn notify_client_hooks(&self, envelope: &HookEventEnvelope) {
        let hooks = self.client_hooks.borrow();
        let Some(groups) = hooks.get(&envelope.hook_event_name.canonical()) else {
            return;
        };
        let match_value = envelope.payload.match_value();
        for callback_id in matching_callback_ids(groups, match_value) {
            let dispatch = ClientHookDispatch {
                hook_callback_id: callback_id,
                envelope,
            };
            if let Some(params) = dispatch_params(&dispatch) {
                self.notifications
                    .gateway
                    .forward_fire_and_forget(acp::ExtNotification::new(HOOK_EVENT_METHOD, params));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hook_run_fields_follow_the_child_and_stay_absent_at_top_level() {
        use fuigo_tools::implementations::fuigo_build::task::types::{RunKind, RunRef};

        tokio::task::LocalSet::new()
            .run_until(async {
                let (mut actor, _) = crate::session::acp_session::support::build_actor().await;
                let actor = Arc::get_mut(&mut actor).unwrap();
                let start = |actor: &SessionActor| {
                    actor
                        .make_hook_envelope(
                            HookEventName::SessionStart,
                            None,
                            HookPayload::SessionStart {
                                source: "new".into(),
                                model_id: None,
                                agent_type: None,
                            },
                        )
                        .to_hook_json()
                };
                actor.startup_hints = serde_json::from_value(serde_json::json!({
                    "parentSessionId": "untrusted",
                    "run": {"kind":"workflow", "id":"forged", "changed_paths":[]}
                }))
                .unwrap();
                let top = start(actor);
                for name in [
                    "runKind",
                    "runId",
                    "parentSessionId",
                    "run_kind",
                    "run_id",
                    "parent_session_id",
                ] {
                    assert!(top.get(name).is_none(), "{name}");
                }
                actor.startup_hints.is_subagent = true;
                actor.startup_hints.parent_session_id = Some("parent".into());
                for (kind, label, id) in [
                    (RunKind::Workflow, "workflow", "wf-1"),
                    (RunKind::Automation, "automation", "file-2"),
                    (RunKind::Scheduled, "scheduled", "timer-3"),
                    (RunKind::Subagent, "subagent", "child-4"),
                ] {
                    let mut run = RunRef::new(kind, id);
                    if kind == RunKind::Automation {
                        run.changed_paths.push("src/file.rs".into());
                    }
                    actor.startup_hints.run = Some(run);
                    let child = start(actor);
                    assert_eq!(child["run_kind"], label);
                    assert_eq!(child["run_id"], id);
                    assert_eq!(child["parent_session_id"], "parent");
                    assert!(!child.to_string().contains("src/file.rs"));
                }
            })
            .await;
    }

    #[tokio::test]
    async fn subagent_start_uses_the_local_spawn_details_only() {
        use crate::extensions::notification::{SessionNotification, SessionUpdate};
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, mut rx) = crate::session::acp_session::support::build_actor().await;
                actor.client_hooks.borrow_mut().insert(
                    HookEventName::SubagentStart,
                    vec![ClientHookGroup {
                        matcher: None,
                        callback_ids: vec!["start".into()],
                        timeout: None,
                    }],
                );
                let update = SessionUpdate::SubagentSpawned {
                    subagent_id: "child".into(),
                    parent_session_id: "parent".into(),
                    spawned_by: None,
                    parent_prompt_id: None,
                    child_session_id: "child".into(),
                    subagent_type: "explore".into(),
                    description: "scan".into(),
                    effective_context_source: None,
                    context_normalized: false,
                    capability_mode: None,
                    persona: None,
                    role: None,
                    model: None,
                    resumed_from: None,
                    workflow_run_id: None,
                    tool_call_id: None,
                    background: true,
                    worktree_path: Some("/work/child".into()),
                };
                let wire = serde_json::to_value(&update).unwrap();
                assert!(wire.get("background").is_none());
                assert!(wire.get("worktree_path").is_none());
                actor
                    .handle_fuigo_session_notification(SessionNotification {
                        session_id: actor.session_info.id.clone(),
                        update,
                        meta: None,
                    })
                    .await;
                let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = rx.try_recv().unwrap()
                else {
                    panic!("expected a client hook");
                };
                let payload: serde_json::Value =
                    serde_json::from_str(args.request.params.get()).unwrap();
                assert_eq!(payload["background"], true);
                assert_eq!(payload["worktreePath"], "/work/child");
            })
            .await;
    }

    #[tokio::test]
    async fn subagent_stop_names_its_own_worktree_and_transcript() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        tokio::task::LocalSet::new()
            .run_until(async {
                let (mut actor, _) = crate::session::acp_session::support::build_actor().await;
                let actor = Arc::get_mut(&mut actor).unwrap();
                actor.startup_hints.is_subagent = true;
                actor.startup_hints.background = true;
                actor.startup_hints.worktree = Some("/work/child".into());
                let path = actor.transcript_path();
                let writer = fuigo_session_writer::SessionWriter::try_claim(
                    actor.session_id_string(),
                    path.parent().unwrap(),
                )
                .unwrap();
                writer.append_sync("updates.jsonl", b"{}\n").unwrap();
                let payload = serde_json::to_value(actor.stop_payload_for_test().await).unwrap();
                assert_eq!(payload["background"], true);
                assert_eq!(payload["worktreePath"], "/work/child");
                assert_eq!(
                    payload["agentTranscriptPath"],
                    path.to_string_lossy().as_ref()
                );
            })
            .await;
    }

    fn raw(value: serde_json::Value) -> Arc<RawValue> {
        serde_json::value::to_raw_value(&value).unwrap().into()
    }

    #[test]
    fn classify_only_deny_blocks_and_every_failure_mode_reports_a_distinct_outcome() {
        let (denied, outcome) = classify(ReverseOutcome::Responded(raw(
            serde_json::json!({ "decision": "deny" }),
        )));
        assert_eq!(denied.decision, ClientHookDecision::Deny);
        assert!(matches!(outcome, ClientHookGateOutcome::Denied));

        let (cont, outcome) = classify(ReverseOutcome::Responded(raw(
            serde_json::json!({ "decision": "continue" }),
        )));
        assert_eq!(cont.decision, ClientHookDecision::Continue);
        assert!(matches!(outcome, ClientHookGateOutcome::Proceeded));

        for decision in ["maybe_later", "ask"] {
            let (unknown, outcome) = classify(ReverseOutcome::Responded(raw(
                serde_json::json!({ "decision": decision }),
            )));
            assert_ne!(unknown.decision, ClientHookDecision::Deny, "{decision}");
            assert!(
                matches!(outcome, ClientHookGateOutcome::UnknownDecision),
                "{decision}"
            );
        }

        let (malformed, outcome) = classify(ReverseOutcome::Responded(raw(
            serde_json::json!({ "decision": 123 }),
        )));
        assert_eq!(malformed.decision, ClientHookDecision::Continue);
        assert!(matches!(outcome, ClientHookGateOutcome::Malformed));

        let (transport, outcome) =
            classify(ReverseOutcome::Transport(acp::Error::internal_error()));
        assert_eq!(transport.decision, ClientHookDecision::Continue);
        assert!(matches!(outcome, ClientHookGateOutcome::TransportError));

        let (timeout, outcome) = classify(ReverseOutcome::Timeout);
        assert_eq!(timeout.decision, ClientHookDecision::Continue);
        assert!(matches!(outcome, ClientHookGateOutcome::TimedOut));
    }

    #[test]
    fn verification_gates_get_the_long_deadline() {
        use fuigo_hooks::event::HookEventName;

        for event in [HookEventName::Stop, HookEventName::PostToolUse] {
            assert_eq!(
                default_client_gate_timeout(event.traits().gate),
                CLIENT_VERIFICATION_GATE_TIMEOUT,
                "{event:?}"
            );
        }
        for event in [HookEventName::PreToolUse, HookEventName::UserPromptSubmit] {
            assert_eq!(
                default_client_gate_timeout(event.traits().gate),
                CLIENT_HOOK_TIMEOUT,
                "{event:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn may_have_hooks_for_inert_vs_active() {
        use fuigo_hooks::event::HookEventName;

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = crate::session::acp_session::support::create_test_actor(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence_tx,
                )
                .await;

                assert!(actor.hook_registry.borrow().is_none());
                assert!(actor.client_hooks.borrow().is_empty());
                assert!(!actor.may_have_hooks_for(HookEventName::PreToolUse));

                actor.client_hooks.borrow_mut().insert(
                    HookEventName::PreToolUse,
                    vec![ClientHookGroup {
                        matcher: None,
                        callback_ids: vec!["cb_0".to_string()],
                        timeout: None,
                    }],
                );
                assert!(actor.may_have_hooks_for(HookEventName::PreToolUse));
                assert!(!actor.may_have_hooks_for(HookEventName::Stop));

                *actor.hook_registry.borrow_mut() = Some(std::sync::Arc::new(
                    fuigo_hooks::discovery::HookRegistry::default(),
                ));
                assert!(actor.may_have_hooks_for(HookEventName::Stop));
                assert!(actor.may_have_hooks_for(HookEventName::PostCompact));
            })
            .await;
    }

    #[test]
    fn matching_callback_ids_filters_by_matcher() {
        use fuigo_hooks::matcher::HookMatcher;

        let groups = vec![
            ClientHookGroup {
                matcher: Some(HookMatcher::new("run_terminal_command").unwrap()),
                callback_ids: vec!["bash_only".to_string()],
                timeout: None,
            },
            ClientHookGroup {
                matcher: None,
                callback_ids: vec!["all_a".to_string(), "all_b".to_string()],
                timeout: None,
            },
            ClientHookGroup {
                matcher: Some(HookMatcher::new("read_file").unwrap()),
                callback_ids: vec!["read_only".to_string()],
                timeout: None,
            },
        ];

        assert_eq!(
            matching_callback_ids(&groups, Some("run_terminal_command")),
            ["bash_only", "all_a", "all_b"]
        );
        assert_eq!(
            matching_callback_ids(&groups, Some("list_dir")),
            ["all_a", "all_b"]
        );
        assert_eq!(
            matching_callback_ids(&groups, None),
            ["bash_only", "all_a", "all_b", "read_only"]
        );
    }
}
