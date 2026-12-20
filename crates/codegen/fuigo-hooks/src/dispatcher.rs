use crate::config::HookSpec;
use crate::discovery::HookRegistry;
use crate::event::{HookEventEnvelope, HookEventName};
use crate::result::{HookDecision, HookRunResult, PromptDecision};
use crate::runner::{self, GateKind, HookRunnerResult, RunContext};
use tracing::Instrument;

fn dispatch_span(event: HookEventName, hook_count: usize) -> tracing::Span {
    tracing::info_span!(
        "hooks.dispatch",
        hook_event = %event,
        hook_count = hook_count as i64,
        num_success = tracing::field::Empty,
        num_failed = tracing::field::Empty,
        num_blocking = tracing::field::Empty,
        num_skipped = tracing::field::Empty,
        total_duration_ms = tracing::field::Empty,
    )
}

/// Whether a hook runs for this dispatch.
enum Eligibility {
    Run,
    Skip,
    /// An opted-in (`failClosed`) gate hook that is known to be unable to start: the call or prompt is blocked.
    Block(String),
}

fn eligible_or_record_skip(
    spec: &HookSpec,
    match_value: Option<&str>,
    results: &mut Vec<HookRunResult>,
    disabled: &crate::trust::DisabledHooks,
    session_id: &str,
) -> bool {
    match eligibility(spec, match_value, results, disabled, session_id) {
        Eligibility::Run => true,
        Eligibility::Skip => false,
        // Only a gate dispatch can ask for a block, and it calls `eligibility` itself; anything else just skips.
        Eligibility::Block(_) => {
            results.push(HookRunResult::Skipped {
                hook_name: spec.name.clone(),
            });
            false
        }
    }
}

fn eligibility(
    spec: &HookSpec,
    match_value: Option<&str>,
    results: &mut Vec<HookRunResult>,
    disabled: &crate::trust::DisabledHooks,
    session_id: &str,
) -> Eligibility {
    match disabled.skip_reason(spec) {
        Some(reason) => {
            match reason {
                crate::trust::HookSkipReason::ManagedOnly if disabled.managed_only_by_env() => {
                    tracing::info!(
                        hook_name = %spec.name,
                        "hook skipped (only managed hooks run: FUIGO_MANAGED_HOOKS_ONLY)"
                    )
                }
                crate::trust::HookSkipReason::ManagedOnly => tracing::info!(
                    hook_name = %spec.name,
                    "hook skipped (allow_managed_hooks_only: only managed hooks run)"
                ),
                crate::trust::HookSkipReason::UserDisabled => {
                    tracing::info!(hook_name = %spec.name, "hook skipped (disabled)")
                }
                crate::trust::HookSkipReason::FolderUntrusted => {
                    tracing::info!(hook_name = %spec.name, "hook skipped (its folder is not trusted)");
                    // As if it was not configured: no result, so nothing is shown and nothing is blocked or allowed.
                    return Eligibility::Skip;
                }
            }
            results.push(HookRunResult::Skipped {
                hook_name: spec.name.clone(),
            });
            return Eligibility::Skip;
        }
        None if spec.is_managed_policy() && (!spec.enabled || disabled.contains(&spec.name)) => {
            tracing::info!(
                hook_name = %spec.name,
                layer = spec.layer.as_str(),
                "managed-policy hook cannot be disabled; running anyway"
            );
        }
        None => {}
    }
    if !crate::matcher::matcher_allows(spec.matcher.as_ref(), match_value) {
        return Eligibility::Skip;
    }
    // A hook that can never start (CONFIG failure) was reported once, when it first failed or at the startup check:
    // from then on the session skips it silently instead of failing again on every prompt and tool call.
    // A fail-closed gate is the exception: that the hook cannot start is exactly the failure it asked to block on.
    if let Some(detail) = crate::health::config_failure_for(session_id, &spec.name) {
        if spec.fail_closed && spec.event.traits().gate.honours_on_failure() {
            return Eligibility::Block(format!(
                "hook '{}' cannot start and failClosed is set: {detail}",
                spec.name
            ));
        }
        tracing::debug!(hook_name = %spec.name, "hook skipped (cannot run in this session; reported once)");
        results.push(HookRunResult::Skipped {
            hook_name: spec.name.clone(),
        });
        return Eligibility::Skip;
    }
    Eligibility::Run
}

pub struct InputRewrite {
    pub hook_name: String,
    pub input: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AdditionalContext {
    pub hook_name: String,
    pub text: String,
}

pub struct PreToolUseResult {
    #[cfg(test)]
    pub(crate) allowed_by: Option<String>,
    pub decision: HookDecision,
    pub updated_input: Option<InputRewrite>,
    pub additional_context: Vec<AdditionalContext>,
    pub results: Vec<HookRunResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GateBlock {
    hook_name: String,
    reason: String,
    /// The hook answered `continue: false`, so the turn ends as well as the call.
    ends_turn: bool,
}

struct SequentialGateOutcome {
    block: Option<GateBlock>,
    /// The last hook that answered with an explicit allow (read only by the permission-request gate).
    allowed_by: Option<String>,
    pending_ask: Option<PendingAsk>,
    deferring_hook: Option<String>,
    updated_input: Option<InputRewrite>,
    additional_context: Vec<AdditionalContext>,
    results: Vec<HookRunResult>,
}

/// A single provider replaces the builder. Never run a second creator or fall back on failure.
pub async fn dispatch_worktree_create(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> Result<(std::path::PathBuf, bool), String> {
    let disabled = crate::trust::DisabledHooks::load();
    let spec = registry
        .hooks_for(HookEventName::WorktreeCreate)
        .iter()
        .find(|spec| !disabled.blocks(spec))
        .ok_or("no enabled WorktreeCreate hook")?;
    if let Some(detail) = crate::health::config_failure_for(ctx.session_id, &spec.name) {
        return Err(detail);
    }
    match runner::run_hook(spec, envelope, ctx, GateKind::Provide)
        .await
        .0
    {
        HookRunnerResult::Provided { path, by_command } => Ok((path, by_command)),
        HookRunnerResult::Failed(reason) | HookRunnerResult::TimedOut(reason) => Err(reason),
        _ => Err(format!("hook '{}' provided no path", spec.name)),
    }
}

// SECURITY: a hook that errors fails open (contributes nothing); only a healthy deny blocks.
// The exception is a hook with `fail_closed` set, whose failure blocks.
async fn dispatch_sequential_gate(
    registry: &HookRegistry,
    event: HookEventName,
    gate: GateKind,
    block_verb: &str,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> SequentialGateOutcome {
    let hooks = registry.hooks_for(event);
    if hooks.is_empty() {
        return SequentialGateOutcome {
            block: None,
            allowed_by: None,
            pending_ask: None,
            deferring_hook: None,
            updated_input: None,
            additional_context: Vec::new(),
            results: Vec::new(),
        };
    }

    let span = dispatch_span(event, hooks.len());
    async {
        let match_value = envelope.payload.match_value().map(str::to_string);
        let mut run_results = Vec::new();
        let mut updated_input: Option<InputRewrite> = None;
        let mut additional_context: Vec<AdditionalContext> = Vec::new();
        let mut pending_ask: Option<PendingAsk> = None;
        let mut deferring_hook: Option<String> = None;
        let mut allowed_by: Option<String> = None;
        let disabled = crate::trust::DisabledHooks::load();

        for spec in hooks {
            match eligibility(spec, match_value.as_deref(), &mut run_results, &disabled, ctx.session_id) {
                Eligibility::Run => {}
                Eligibility::Skip => continue,
                Eligibility::Block(reason) => {
                    tracing::warn!(hook_name = %spec.name, %reason, "fail-closed gate hook cannot start; blocking");
                    run_results.push(HookRunResult::Blocked {
                        hook_name: spec.name.clone(),
                        detail: format!("{block_verb}: {reason}"),
                        elapsed: std::time::Duration::ZERO,
                        http_info: None,
                        system_message: None,
                    });
                    record_dispatch_counts(&span, &run_results);
                    return SequentialGateOutcome {
                        block: Some(GateBlock {
                            hook_name: spec.name.clone(),
                            reason,
                            ends_turn: false,
                        }),
                        allowed_by: None,
                        pending_ask: None,
                        deferring_hook: None,
                        updated_input: None,
                        additional_context: Vec::new(),
                        results: run_results,
                    };
                }
            }

            let hook_span = tracing::info_span!(
                "hook.run",
                hook_name = %spec.name,
                hook_event = %event,
            );

            let (result, elapsed, http_info, system_message) =
                runner::run_hook(spec, envelope, ctx, gate)
                    .instrument(hook_span.clone())
                    .await;
            // Entered only after the await: a span guard held across it would stay entered on the worker while suspended.
            let _in_hook = hook_span.enter();
            let switch = event.canonical() == HookEventName::PreModelSwitch;
            let result = if switch {
                model_switch_answer(result, &spec.name, ctx.session_id)
            } else {
                result
            };
            let timed_out = matches!(result, HookRunnerResult::TimedOut(_));

            match result {
                HookRunnerResult::Deny { reason, .. } | HookRunnerResult::Block { reason, .. } => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        reason = %reason,
                        "gate hook blocked"
                    );
                    run_results.push(HookRunResult::Blocked {
                        hook_name: spec.name.clone(),
                        detail: format!("{block_verb}: {reason}"),
                        elapsed,
                        http_info,
                        system_message,
                    });
                    record_dispatch_counts(&span, &run_results);
                    return SequentialGateOutcome {
                        block: Some(GateBlock {
                            hook_name: spec.name.clone(),
                            reason,
                            ends_turn: false,
                        }),
                        allowed_by: None,
                        pending_ask: None,
                        deferring_hook: None,
                        updated_input: None,
                        additional_context: Vec::new(),
                        results: run_results,
                    };
                }
                HookRunnerResult::GateStop { reason, .. } => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        reason = %reason,
                        "gate hook stopped the turn (continue: false)"
                    );
                    run_results.push(HookRunResult::Blocked {
                        hook_name: spec.name.clone(),
                        detail: format!("{block_verb} and stopped the turn: {reason}"),
                        elapsed,
                        http_info,
                        system_message,
                    });
                    record_dispatch_counts(&span, &run_results);
                    return SequentialGateOutcome {
                        block: Some(GateBlock {
                            hook_name: spec.name.clone(),
                            reason,
                            ends_turn: true,
                        }),
                        allowed_by: None,
                        pending_ask: None,
                        deferring_hook: None,
                        updated_input: None,
                        additional_context: Vec::new(),
                        results: run_results,
                    };
                }
                HookRunnerResult::Allow {
                    updated_input: hook_updated_input,
                    additional_context: hook_additional_context,
                } => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        updated_input = hook_updated_input.is_some(),
                        additional_context = hook_additional_context.is_some(),
                        "hook allowed"
                    );
                    allowed_by = Some(spec.name.clone());
                    if let Some(rewrite) = hook_updated_input {
                        record_rewrite(&mut updated_input, &spec.name, rewrite);
                    }
                    if let Some(text) = hook_additional_context {
                        record_additional_context(&mut additional_context, &spec.name, text);
                    }
                    run_results.push(HookRunResult::Success {
                        hook_name: spec.name.clone(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Ask {
                    reason,
                    updated_input: hook_updated_input,
                    additional_context: hook_additional_context,
                } => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        updated_input = hook_updated_input.is_some(),
                        additional_context = hook_additional_context.is_some(),
                        "hook asked"
                    );
                    if let Some(rewrite) = hook_updated_input {
                        record_rewrite(&mut updated_input, &spec.name, rewrite);
                    }
                    if let Some(text) = hook_additional_context {
                        record_additional_context(&mut additional_context, &spec.name, text);
                    }
                    record_ask(&mut pending_ask, &spec.name, reason);
                    run_results.push(HookRunResult::Success {
                        hook_name: spec.name.clone(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Defer => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        "hook deferred"
                    );
                    deferring_hook = Some(spec.name.clone());
                    run_results.push(HookRunResult::Success {
                        hook_name: spec.name.clone(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Failed(err) | HookRunnerResult::TimedOut(err) => {
                    // Opt-in (`"onFailure": "block"` / `"failClosed": true`): this hook's failure blocks instead of
                    // being ignored, on every gate that can block (F4 B7). A PreModelSwitch timeout always blocks.
                    let switch_timeout = switch && timed_out;
                    if (spec.fail_closed && gate.honours_on_failure()) || switch_timeout {
                        tracing::warn!(
                            hook_name = %spec.name,
                            elapsed_ms = elapsed.as_millis() as u64,
                            hook_failure = %err,
                            "gate hook failed; blocking (failClosed)"
                        );
                        let reason = if spec.fail_closed {
                            format!("hook '{}' failed and failClosed is set: {err}", spec.name)
                        } else {
                            format!("hook '{}' {err}; a model switch hook that times out blocks the switch", spec.name)
                        };
                        run_results.push(HookRunResult::Blocked {
                            hook_name: spec.name.clone(),
                            detail: format!("{block_verb}: {reason}"),
                            elapsed,
                            http_info,
                            system_message,
                        });
                        record_dispatch_counts(&span, &run_results);
                        return SequentialGateOutcome {
                            block: Some(GateBlock {
                                hook_name: spec.name.clone(),
                                reason,
                                ends_turn: false,
                            }),
                            allowed_by: None,
                            pending_ask: None,
                            deferring_hook: None,
                            updated_input: None,
                            additional_context: Vec::new(),
                            results: run_results,
                        };
                    }
                    tracing::warn!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        hook_failure = %err,
                        "gate hook failed; ignoring (fail-open)"
                    );
                    run_results.push(HookRunResult::Failed {
                        hook_name: spec.name.clone(),
                        error: err,
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Success
                | HookRunnerResult::Stop(_)
                | HookRunnerResult::PostToolUse { .. }
                | HookRunnerResult::Observed { .. }
                | HookRunnerResult::Provided { .. } => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        "hook completed"
                    );
                    run_results.push(HookRunResult::Success {
                        hook_name: spec.name.clone(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
            }
        }

        record_dispatch_counts(&span, &run_results);
        SequentialGateOutcome {
            block: None,
            allowed_by,
            pending_ask,
            deferring_hook,
            updated_input,
            additional_context,
            results: run_results,
        }
    }
    .instrument(span.clone())
    .await
}

/// PreModelSwitch takes only allow, deny and ask (F4 B2): a `defer`, or an allow or ask that rewrites the switch
/// (`updatedInput`), is invalid output and so a failure, which `onFailure: "block"` turns into a denial. `run_hook` has
/// already recorded the run as healthy, so the failure is recorded here for `/hooks`.
fn model_switch_answer(
    result: HookRunnerResult,
    hook_name: &str,
    session_id: &str,
) -> HookRunnerResult {
    let flaw = match &result {
        HookRunnerResult::Defer => "answered defer",
        HookRunnerResult::Allow {
            updated_input: Some(_),
            ..
        }
        | HookRunnerResult::Ask {
            updated_input: Some(_),
            ..
        } => "sent an updatedInput",
        _ => return result,
    };
    let error = format!("hook '{hook_name}' {flaw}, which a model switch hook cannot do");
    crate::health::record_runtime_failure(session_id, hook_name, &error);
    HookRunnerResult::Failed(error)
}

struct PendingAsk {
    hook_name: String,
    reason: Option<String>,
}

fn record_ask(pending: &mut Option<PendingAsk>, hook_name: &str, reason: Option<String>) {
    if let Some(replaced) = pending.replace(PendingAsk {
        hook_name: hook_name.to_string(),
        reason,
    }) {
        tracing::warn!(
            hook_name,
            replaced_hook = %replaced.hook_name,
            "a later ask replaced an earlier one"
        );
    }
}

fn record_additional_context(context: &mut Vec<AdditionalContext>, hook_name: &str, text: String) {
    context.push(AdditionalContext {
        hook_name: hook_name.to_string(),
        text,
    });
}

fn record_rewrite(
    updated_input: &mut Option<InputRewrite>,
    hook_name: &str,
    input: serde_json::Map<String, serde_json::Value>,
) {
    if let Some(replaced) = updated_input.replace(InputRewrite {
        hook_name: hook_name.to_string(),
        input,
    }) {
        tracing::warn!(
            hook_name,
            replaced_hook = %replaced.hook_name,
            "a later rewrite replaced an earlier one"
        );
    }
}

pub async fn dispatch_pre_tool_use(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PreToolUseResult {
    let outcome = dispatch_sequential_gate(
        registry,
        HookEventName::PreToolUse,
        GateKind::Tool,
        "denied",
        envelope,
        ctx,
    )
    .await;
    let decision = match outcome.block {
        Some(GateBlock {
            hook_name,
            reason,
            ends_turn: true,
        }) => HookDecision::Stop { reason, hook_name },
        Some(GateBlock {
            hook_name, reason, ..
        }) => HookDecision::Deny { reason, hook_name },
        None => match (outcome.pending_ask, outcome.deferring_hook) {
            (Some(ask), _) => HookDecision::Ask {
                hook_name: ask.hook_name,
                reason: ask.reason,
            },
            (None, Some(hook_name)) => HookDecision::Defer { hook_name },
            (None, None) => HookDecision::Allow,
        },
    };
    PreToolUseResult {
        #[cfg(test)]
        allowed_by: outcome.allowed_by,
        decision,
        updated_input: outcome.updated_input,
        additional_context: outcome.additional_context,
        results: outcome.results,
    }
}

/// What `PermissionRequest` hooks answered for one permission prompt.
pub enum PermissionRequestDecision {
    /// Grant without prompting; `updated_input` (last writer wins) replaces the tool input.
    Allow { updated_input: Option<InputRewrite> },
    /// Refuse without prompting; `message` tells the model why.
    Deny { hook_name: String, message: String },
}

pub struct PermissionRequestResult {
    /// `None`: no hook answered (or every one failed), so the normal prompt is shown.
    pub decision: Option<PermissionRequestDecision>,
    pub results: Vec<HookRunResult>,
}

/// Run the `PermissionRequest` hooks for a prompt about to be shown: the first deny wins, otherwise any allow grants.
/// Failures contribute nothing (fail open is the prompt, never an allow).
pub async fn dispatch_permission_request(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PermissionRequestResult {
    let outcome = dispatch_sequential_gate(
        registry,
        HookEventName::PermissionRequest,
        GateKind::Permission,
        "denied",
        envelope,
        ctx,
    )
    .await;
    let decision = match (outcome.block, outcome.allowed_by) {
        (
            Some(GateBlock {
                hook_name, reason, ..
            }),
            _,
        ) => Some(PermissionRequestDecision::Deny {
            hook_name,
            message: reason,
        }),
        (None, Some(_)) => Some(PermissionRequestDecision::Allow {
            updated_input: outcome.updated_input,
        }),
        (None, None) => None,
    };
    PermissionRequestResult {
        decision,
        results: outcome.results,
    }
}

pub struct PromptGateResult {
    pub decision: PromptDecision,
    /// `additionalContext` from allowing hooks, in call order. Empty on a block.
    pub additional_context: Vec<AdditionalContext>,
    pub results: Vec<HookRunResult>,
}

pub async fn dispatch_prompt_gate(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PromptGateResult {
    dispatch_text_gate(
        registry,
        HookEventName::UserPromptSubmit,
        GateKind::Prompt,
        envelope,
        ctx,
    )
    .await
}

pub async fn dispatch_post_tool_batch(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PromptGateResult {
    dispatch_text_gate(
        registry,
        HookEventName::PostToolBatch,
        GateKind::Prompt,
        envelope,
        ctx,
    )
    .await
}

/// `PreCompact`: a block stops the compaction; `additional_context` holds the hooks' extra summary instructions.
pub async fn dispatch_pre_compact(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PromptGateResult {
    dispatch_text_gate(
        registry,
        HookEventName::PreCompact,
        GateKind::Compact,
        envelope,
        ctx,
    )
    .await
}

/// What `PreModelSwitch` hooks answered for one model switch (F4 B4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSwitchDecision {
    Allow,
    /// Keep the current model; `reason` is returned as the ACP error.
    Deny {
        hook_name: String,
        reason: String,
    },
    /// A person must confirm; a surface that cannot ask treats it as a refusal.
    Ask {
        hook_name: String,
        reason: Option<String>,
    },
}

pub struct PreModelSwitchResult {
    pub decision: ModelSwitchDecision,
    pub results: Vec<HookRunResult>,
}

/// `PreModelSwitch` on the tool gate's `permissionDecision`: the first deny wins, then any ask. `dispatch_sequential_gate`
/// already turns a `defer` or an `updatedInput` into a hook failure (blocking only under `onFailure: "block"`) and makes a
/// timeout always block.
pub async fn dispatch_pre_model_switch(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PreModelSwitchResult {
    let event = HookEventName::PreModelSwitch;
    let outcome =
        dispatch_sequential_gate(registry, event, GateKind::Tool, "denied", envelope, ctx).await;
    let decision = match outcome.block {
        Some(GateBlock {
            hook_name, reason, ..
        }) => ModelSwitchDecision::Deny { hook_name, reason },
        None => match outcome.pending_ask {
            Some(ask) => ModelSwitchDecision::Ask {
                hook_name: ask.hook_name,
                reason: ask.reason,
            },
            None => ModelSwitchDecision::Allow,
        },
    };
    PreModelSwitchResult {
        decision,
        results: outcome.results,
    }
}

async fn dispatch_text_gate(
    registry: &HookRegistry,
    event: HookEventName,
    gate: GateKind,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PromptGateResult {
    let outcome = dispatch_sequential_gate(registry, event, gate, "blocked", envelope, ctx).await;
    let (decision, additional_context) = match outcome.block {
        Some(GateBlock {
            hook_name, reason, ..
        }) => (PromptDecision::Block { reason, hook_name }, Vec::new()),
        None => (PromptDecision::Allow, outcome.additional_context),
    };
    PromptGateResult {
        decision,
        additional_context,
        results: outcome.results,
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopBlock {
    pub hook_name: String,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct StopDispatchResult {
    pub blocks: Vec<StopBlock>,
    pub additional_context: Vec<String>,
    pub prevent_continuation: Option<StopBlock>,
    pub results: Vec<HookRunResult>,
}

impl StopDispatchResult {
    pub fn wants_continuation(&self) -> bool {
        self.prevent_continuation.is_none()
            && (!self.blocks.is_empty() || !self.additional_context.is_empty())
    }

    pub fn absorb(&mut self, hook_name: &str, signals: StopSignals) {
        if let Some(reason) = signals.stop_reason
            && self.prevent_continuation.is_none()
        {
            self.prevent_continuation = Some(StopBlock {
                hook_name: hook_name.to_string(),
                reason,
            });
        }
        if let Some(reason) = signals.block_reason {
            self.blocks.push(StopBlock {
                hook_name: hook_name.to_string(),
                reason,
            });
        }
        if let Some(context) = signals.additional_context {
            self.additional_context.push(context);
        }
    }
}

#[derive(Debug, Default)]
pub struct StopSignals {
    pub block_reason: Option<String>,
    pub stop_reason: Option<String>,
    pub additional_context: Option<String>,
}

pub fn stop_detail(
    prevented: bool,
    prevent_reason: Option<&str>,
    block_reason: Option<&str>,
) -> Option<String> {
    if prevented {
        return Some(match prevent_reason {
            Some(reason) => format!("prevented continuation: {reason}"),
            None => "prevented continuation".to_string(),
        });
    }
    block_reason.map(|reason| format!("blocked stop: {reason}"))
}

fn stop_outcome_detail(outcome: &crate::result::StopHookOutcome) -> Option<String> {
    stop_detail(
        outcome.force_stop.is_some(),
        outcome
            .force_stop
            .as_ref()
            .and_then(|f| f.reason.as_deref()),
        outcome.block_reason.as_deref(),
    )
}

pub async fn dispatch_stop(
    registry: &HookRegistry,
    event: HookEventName,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> StopDispatchResult {
    if event.traits().gate != GateKind::Stop {
        debug_assert!(false, "dispatch_stop called with non-stop event {event:?}");
        tracing::error!(%event, "dispatch_stop called with a non-stop event; ignoring");
        return StopDispatchResult::default();
    }
    let event = event.canonical();
    let hooks = registry.hooks_for_canonical(event);
    if hooks.is_empty() {
        return StopDispatchResult::default();
    }

    let span = dispatch_span(event, hooks.len());
    async {
        let mut out = StopDispatchResult::default();
        let match_value = envelope.payload.match_value().map(str::to_string);
        let disabled = crate::trust::DisabledHooks::load();

        for spec in hooks {
            if !eligible_or_record_skip(
                spec,
                match_value.as_deref(),
                &mut out.results,
                &disabled,
                ctx.session_id,
            ) {
                continue;
            }

            let hook_span = tracing::info_span!(
                "hook.run",
                hook_name = %spec.name,
                hook_event = %event,
            );

            let (result, elapsed, http_info, system_message) =
                runner::run_hook(spec, envelope, ctx, GateKind::Stop)
                    .instrument(hook_span.clone())
                    .await;
            // Entered only after the await: a span guard held across it would stay entered on the worker while suspended.
            let _in_hook = hook_span.enter();

            match result {
                HookRunnerResult::Stop(outcome) => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        block = outcome.block_reason.is_some(),
                        additional_context = outcome.additional_context.is_some(),
                        prevent_continuation = outcome.force_stop.is_some(),
                        "stop hook completed"
                    );
                    match stop_outcome_detail(&outcome) {
                        Some(detail) => {
                            out.results.push(HookRunResult::Blocked {
                                hook_name: spec.name.clone(),
                                detail,
                                elapsed,
                                http_info,
                                system_message,
                            });
                        }
                        None => out.results.push(HookRunResult::Success {
                            hook_name: spec.name.clone(),
                            elapsed,
                            http_info,
                            system_message,
                        }),
                    }
                    out.absorb(
                        &spec.name,
                        StopSignals {
                            block_reason: outcome.block_reason,
                            stop_reason: outcome.force_stop.map(|force| {
                                force
                                    .reason
                                    .unwrap_or_else(|| "stopped by hook".to_string())
                            }),
                            additional_context: outcome.additional_context,
                        },
                    );
                }
                HookRunnerResult::Failed(err) | HookRunnerResult::TimedOut(err) => {
                    tracing::warn!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        hook_failure = %err,
                        "stop hook failed; ignoring (fail-open)"
                    );
                    out.results.push(HookRunResult::Failed {
                        hook_name: spec.name.clone(),
                        error: err,
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Success
                | HookRunnerResult::Allow { .. }
                | HookRunnerResult::Ask { .. }
                | HookRunnerResult::Defer
                | HookRunnerResult::Deny { .. }
                | HookRunnerResult::Block { .. }
                | HookRunnerResult::GateStop { .. }
                | HookRunnerResult::PostToolUse { .. }
                | HookRunnerResult::Observed { .. }
                | HookRunnerResult::Provided { .. } => {
                    out.results.push(HookRunResult::Success {
                        hook_name: spec.name.clone(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
            }
        }

        record_dispatch_counts(&span, &out.results);
        out
    }
    .instrument(span.clone())
    .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostToolUseBlock {
    pub hook_name: String,
    pub reason: String,
}

pub use crate::result::{OutputReplacement, ReplacementKind};

#[derive(Debug, Clone, PartialEq)]
pub struct SelectedReplacement {
    pub replacement: OutputReplacement,
    pub run_index: usize,
}

/// A replacement the tool's kind refuses, with the hook run that wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedReplacement {
    pub hook_name: String,
    pub run_index: usize,
    pub reason: String,
}

/// The replacement a tool's output takes, and the one it refuses (if any).
#[derive(Debug, PartialEq)]
pub struct ReplacementChoice {
    pub chosen: Option<SelectedReplacement>,
    pub rejected: Option<RejectedReplacement>,
}

/// A `PostToolUse` hook answered `continue: false`: the turn ends after this tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostToolUseStop {
    pub hook_name: String,
    pub reason: Option<String>,
}

#[derive(Debug, Default)]
pub struct PostToolUseResult {
    pub blocks: Vec<PostToolUseBlock>,
    pub additional_context: Vec<AdditionalContext>,
    pub builtin_replacement: Option<SelectedReplacement>,
    pub mcp_replacement: Option<SelectedReplacement>,
    /// The first hook that asked to stop wins.
    pub force_stop: Option<PostToolUseStop>,
    pub results: Vec<HookRunResult>,
}

impl PostToolUseResult {
    fn absorb(
        &mut self,
        hook_name: &str,
        run_index: usize,
        outcome: crate::result::PostToolUseHookOutcome,
    ) {
        let crate::result::PostToolUseHookOutcome {
            block_reason,
            additional_context,
            output_replacement,
            force_stop,
        } = outcome;
        if let Some(stop) = force_stop
            && self.force_stop.is_none()
        {
            self.force_stop = Some(PostToolUseStop {
                hook_name: hook_name.to_string(),
                reason: stop.reason,
            });
        }
        if let Some(reason) = block_reason {
            self.blocks.push(PostToolUseBlock {
                hook_name: hook_name.to_string(),
                reason,
            });
        }
        if let Some(text) = additional_context {
            self.additional_context.push(AdditionalContext {
                hook_name: hook_name.to_string(),
                text,
            });
        }
        if let Some(replacement) = output_replacement {
            self.set_replacement(replacement, run_index);
        }
    }

    /// An MCP tool takes either kind of replacement, and the later hook run wins.
    /// A built-in tool rejects an MCP replacement.
    #[must_use]
    pub fn take_replacement(&mut self, tool_kind: ReplacementKind) -> ReplacementChoice {
        let builtin = self.builtin_replacement.take();
        let mcp = self.mcp_replacement.take();
        match tool_kind {
            ReplacementKind::Mcp => ReplacementChoice {
                chosen: match (builtin, mcp) {
                    (Some(builtin), Some(mcp)) => Some(if mcp.run_index > builtin.run_index {
                        mcp
                    } else {
                        builtin
                    }),
                    (builtin, mcp) => builtin.or(mcp),
                },
                rejected: None,
            },
            ReplacementKind::Builtin => ReplacementChoice {
                chosen: builtin,
                rejected: mcp.map(|mcp| RejectedReplacement {
                    reason: format!(
                        "{} does not match the tool's kind",
                        mcp.replacement.wire_field()
                    ),
                    hook_name: mcp.replacement.hook_name,
                    run_index: mcp.run_index,
                }),
            },
        }
    }

    pub fn merge(&mut self, other: PostToolUseResult) {
        let PostToolUseResult {
            blocks,
            additional_context,
            builtin_replacement,
            mcp_replacement,
            force_stop,
            results,
        } = other;
        if self.force_stop.is_none() {
            self.force_stop = force_stop;
        }
        debug_assert!(
            builtin_replacement.is_none() && mcp_replacement.is_none(),
            "client results carry no output replacement"
        );
        self.results.extend(results);
        self.blocks.extend(blocks);
        self.additional_context.extend(additional_context);
    }

    fn set_replacement(&mut self, replacement: OutputReplacement, run_index: usize) {
        let slot = match replacement.kind {
            ReplacementKind::Builtin => &mut self.builtin_replacement,
            ReplacementKind::Mcp => &mut self.mcp_replacement,
        };
        if let Some(replaced) = slot.as_ref() {
            tracing::warn!(
                hook_name = replacement.hook_name.as_str(),
                wire_field = replacement.wire_field(),
                replaced_hook = replaced.replacement.hook_name.as_str(),
                "a later output replacement replaced an earlier one of the same kind"
            );
        }
        *slot = Some(SelectedReplacement {
            replacement,
            run_index,
        });
    }
}

pub async fn dispatch_post_tool_use(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PostToolUseResult {
    let event = HookEventName::PostToolUse;
    let gate = event.traits().gate;
    debug_assert!(
        gate == GateKind::PostTool,
        "dispatch_post_tool_use gate regressed to {gate:?}"
    );
    let hooks = registry.hooks_for_canonical(event);
    if hooks.is_empty() {
        return PostToolUseResult::default();
    }

    let span = dispatch_span(event, hooks.len());
    async {
        let mut out = PostToolUseResult::default();
        let match_value = envelope.payload.match_value().map(str::to_string);
        let disabled = crate::trust::DisabledHooks::load();

        for spec in hooks {
            if !eligible_or_record_skip(
                spec,
                match_value.as_deref(),
                &mut out.results,
                &disabled,
                ctx.session_id,
            ) {
                continue;
            }

            let hook_span = tracing::info_span!(
                "hook.run",
                hook_name = %spec.name,
                hook_event = %event,
            );

            let (result, elapsed, http_info, system_message) =
                runner::run_hook(spec, envelope, ctx, gate)
                    .instrument(hook_span.clone())
                    .await;
            // Entered only after the await: a span guard held across it would stay entered on the worker while suspended.
            let _in_hook = hook_span.enter();

            match result {
                HookRunnerResult::PostToolUse { outcome, failure } => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        block = outcome.block_reason.is_some(),
                        additional_context = outcome.additional_context.is_some(),
                        output_replacement = outcome.output_replacement.is_some(),
                        prevent_continuation = outcome.force_stop.is_some(),
                        "post_tool_use hook completed"
                    );
                    out.results.push(match failure {
                        Some(error) => HookRunResult::Failed {
                            hook_name: spec.name.clone(),
                            error,
                            elapsed,
                            http_info,
                            system_message,
                        },
                        None => HookRunResult::Success {
                            hook_name: spec.name.clone(),
                            elapsed,
                            http_info,
                            system_message,
                        },
                    });
                    let run_index = out.results.len() - 1;
                    out.absorb(&spec.name, run_index, outcome);
                }
                HookRunnerResult::Failed(err) | HookRunnerResult::TimedOut(err) => {
                    tracing::warn!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        hook_failure = %err,
                        "post_tool_use hook failed; ignoring (fail-open)"
                    );
                    out.results.push(HookRunResult::Failed {
                        hook_name: spec.name.clone(),
                        error: err,
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Success
                | HookRunnerResult::Allow { .. }
                | HookRunnerResult::Ask { .. }
                | HookRunnerResult::Defer
                | HookRunnerResult::Deny { .. }
                | HookRunnerResult::Block { .. }
                | HookRunnerResult::GateStop { .. }
                | HookRunnerResult::Stop(_)
                | HookRunnerResult::Observed { .. }
                | HookRunnerResult::Provided { .. } => {
                    out.results.push(HookRunResult::Success {
                        hook_name: spec.name.clone(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
            }
        }

        record_dispatch_counts(&span, &out.results);
        out
    }
    .instrument(span.clone())
    .await
}

#[derive(Debug, Default)]
pub struct PostToolUseFailureResult {
    pub additional_context: Vec<AdditionalContext>,
    pub results: Vec<HookRunResult>,
}

// CC's PostToolUseFailure is context-only: it reuses the PostToolUse stdout
// parse but honors only `additionalContext` — block and output replacement are
// dropped.
pub async fn dispatch_post_tool_use_failure(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> PostToolUseFailureResult {
    let event = HookEventName::PostToolUseFailure;
    let hooks = registry.hooks_for_canonical(event);
    if hooks.is_empty() {
        return PostToolUseFailureResult::default();
    }

    let span = dispatch_span(event, hooks.len());
    async {
        let mut out = PostToolUseFailureResult::default();
        let match_value = envelope.payload.match_value().map(str::to_string);
        let disabled = crate::trust::DisabledHooks::load();

        for spec in hooks {
            if !eligible_or_record_skip(
                spec,
                match_value.as_deref(),
                &mut out.results,
                &disabled,
                ctx.session_id,
            ) {
                continue;
            }

            let hook_span = tracing::info_span!(
                "hook.run",
                hook_name = %spec.name,
                hook_event = %event,
            );

            let (result, elapsed, http_info, system_message) =
                runner::run_hook(spec, envelope, ctx, GateKind::PostTool)
                    .instrument(hook_span.clone())
                    .await;
            // Entered only after the await: a span guard held across it would stay entered on the worker while suspended.
            let _in_hook = hook_span.enter();

            match result {
                HookRunnerResult::PostToolUse { outcome, failure } => {
                    if let Some(text) = outcome.additional_context {
                        out.additional_context.push(AdditionalContext {
                            hook_name: spec.name.clone(),
                            text,
                        });
                    }
                    out.results.push(match failure {
                        Some(error) => HookRunResult::Failed {
                            hook_name: spec.name.clone(),
                            error,
                            elapsed,
                            http_info,
                            system_message,
                        },
                        None => HookRunResult::Success {
                            hook_name: spec.name.clone(),
                            elapsed,
                            http_info,
                            system_message,
                        },
                    });
                }
                HookRunnerResult::Failed(err) | HookRunnerResult::TimedOut(err) => {
                    tracing::warn!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        hook_failure = %err,
                        "post_tool_use_failure hook failed; ignoring (fail-open)"
                    );
                    out.results.push(HookRunResult::Failed {
                        hook_name: spec.name.clone(),
                        error: err,
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Success
                | HookRunnerResult::Allow { .. }
                | HookRunnerResult::Ask { .. }
                | HookRunnerResult::Defer
                | HookRunnerResult::Deny { .. }
                | HookRunnerResult::Block { .. }
                | HookRunnerResult::GateStop { .. }
                | HookRunnerResult::Stop(_)
                | HookRunnerResult::Observed { .. }
                | HookRunnerResult::Provided { .. } => {
                    out.results.push(HookRunResult::Success {
                        hook_name: spec.name.clone(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
            }
        }

        record_dispatch_counts(&span, &out.results);
        out
    }
    .instrument(span.clone())
    .await
}

pub async fn dispatch_non_blocking(
    registry: &HookRegistry,
    event: HookEventName,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> Vec<HookRunResult> {
    dispatch_observe(registry, event, envelope, ctx, &mut Default::default()).await
}

/// Run the `SessionStart` hooks; also returns their `additionalContext` for the model, in call order.
pub async fn dispatch_session_start(
    registry: &HookRegistry,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
) -> (Vec<HookRunResult>, Vec<AdditionalContext>) {
    let mut output = ObserveOutput::default();
    let results = dispatch_observe(
        registry,
        HookEventName::SessionStart,
        envelope,
        ctx,
        &mut output,
    )
    .await;
    (results, output.context)
}

#[derive(Default)]
pub struct ObserveOutput {
    pub context: Vec<AdditionalContext>,
    pub changes: runner::ObserveChanges,
    pub env_file_unavailable: bool,
}

pub async fn dispatch_observe(
    registry: &HookRegistry,
    event: HookEventName,
    envelope: &HookEventEnvelope,
    ctx: &RunContext<'_>,
    output: &mut ObserveOutput,
) -> Vec<HookRunResult> {
    debug_assert!(
        event.traits().gate == GateKind::Observe,
        "dispatch_non_blocking called with gate event {event:?}"
    );
    let hooks = registry.hooks_for_canonical(event);
    if hooks.is_empty() {
        return Vec::new();
    }

    let span = dispatch_span(event, hooks.len());
    async {
        let match_value = envelope.payload.match_value().map(str::to_string);
        let mut results = Vec::with_capacity(hooks.len());
        let disabled = crate::trust::DisabledHooks::load();

        for spec in hooks {
            if !eligible_or_record_skip(
                spec,
                match_value.as_deref(),
                &mut results,
                &disabled,
                ctx.session_id,
            ) {
                continue;
            }

            let hook_span = tracing::info_span!(
                "hook.run",
                hook_name = %spec.name,
                hook_event = %event,
            );

            let (result, elapsed, http_info, system_message) = runner::run_hook_recording_env_file(
                spec,
                envelope,
                ctx,
                GateKind::Observe,
                &mut output.env_file_unavailable,
            )
            .instrument(hook_span.clone())
            .await;
            // Entered only after the await: a span guard held across it would stay entered on the worker while suspended.
            let _in_hook = hook_span.enter();

            match result {
                HookRunnerResult::Failed(err) | HookRunnerResult::TimedOut(err) => {
                    tracing::warn!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        hook_failure = %err,
                        "hook failed"
                    );
                    results.push(HookRunResult::Failed {
                        hook_name: spec.name.clone(),
                        error: err,
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Success
                | HookRunnerResult::Observed { .. }
                | HookRunnerResult::Allow { .. }
                | HookRunnerResult::Ask { .. }
                | HookRunnerResult::Defer
                | HookRunnerResult::Deny { .. }
                | HookRunnerResult::Block { .. }
                | HookRunnerResult::GateStop { .. } => {
                    tracing::info!(
                        hook_name = %spec.name,
                        elapsed_ms = elapsed.as_millis() as u64,
                        "hook completed"
                    );
                    let context = match result {
                        HookRunnerResult::Observed {
                            changes,
                            additional_context,
                        } => {
                            if changes.watch_paths.is_some() {
                                output.changes.watch_paths = changes.watch_paths;
                            }
                            output.changes.exports_dropped |= changes.exports_dropped;
                            if !changes.exports.is_empty() {
                                output.changes.exports.push_str(&changes.exports);
                                output.changes.exports.push('\n');
                            }
                            additional_context
                        }
                        HookRunnerResult::Allow {
                            additional_context, ..
                        } => additional_context,
                        _ => None,
                    };
                    if let Some(text) = context {
                        record_additional_context(&mut output.context, &spec.name, text);
                    }
                    results.push(HookRunResult::Success {
                        hook_name: spec.name.clone(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
                HookRunnerResult::Stop(_)
                | HookRunnerResult::PostToolUse { .. }
                | HookRunnerResult::Provided { .. } => {
                    results.push(HookRunResult::Failed {
                        hook_name: spec.name.clone(),
                        error: "a gate hook result routed to the observe dispatch".to_string(),
                        elapsed,
                        http_info,
                        system_message,
                    });
                }
            }
        }

        record_dispatch_counts(&span, &results);

        results
    }
    .instrument(span.clone())
    .await
}

fn record_dispatch_counts(span: &tracing::Span, results: &[HookRunResult]) {
    let mut num_success = 0i64;
    let mut num_failed = 0i64;
    let mut num_skipped = 0i64;
    let mut total_duration_ms = 0i64;
    let mut num_blocked = 0i64;
    for r in results {
        match r {
            HookRunResult::Success { elapsed, .. } => {
                num_success += 1;
                total_duration_ms += elapsed.as_millis() as i64;
            }
            HookRunResult::Blocked { elapsed, .. } => {
                num_blocked += 1;
                total_duration_ms += elapsed.as_millis() as i64;
            }
            HookRunResult::Failed { elapsed, .. } => {
                num_failed += 1;
                total_duration_ms += elapsed.as_millis() as i64;
            }
            HookRunResult::Skipped { .. } => num_skipped += 1,
        }
    }
    span.record("num_success", num_success);
    span.record("num_failed", num_failed);
    span.record("num_blocking", num_blocked);
    span.record("num_skipped", num_skipped);
    span.record("total_duration_ms", total_duration_ms);
}

pub fn hub_hook_kind(event: HookEventName) -> Option<String> {
    event.traits().hub_forward.then(|| format!("hook.{event}"))
}

#[cfg(test)]
#[path = "dispatcher_r17_tests.rs"]
mod r17_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn tool_kind_decides_which_replacement_its_output_takes() {
        let replacement = |kind: ReplacementKind, run_index: usize| SelectedReplacement {
            replacement: OutputReplacement {
                kind,
                hook_name: format!("{kind:?}"),
                value: serde_json::json!("replaced"),
            },
            run_index,
        };
        let rejected = RejectedReplacement {
            hook_name: "Mcp".to_owned(),
            run_index: 1,
            reason: "updatedMCPToolOutput does not match the tool's kind".to_owned(),
        };
        let cases = [
            (
                ReplacementKind::Mcp,
                0,
                ReplacementChoice {
                    chosen: Some(replacement(ReplacementKind::Mcp, 1)),
                    rejected: None,
                },
            ),
            (
                ReplacementKind::Mcp,
                2,
                ReplacementChoice {
                    chosen: Some(replacement(ReplacementKind::Builtin, 2)),
                    rejected: None,
                },
            ),
            (
                ReplacementKind::Builtin,
                0,
                ReplacementChoice {
                    chosen: Some(replacement(ReplacementKind::Builtin, 0)),
                    rejected: Some(rejected),
                },
            ),
        ];
        for (tool_kind, builtin_run, expected) in cases {
            let mut result = PostToolUseResult {
                builtin_replacement: Some(replacement(ReplacementKind::Builtin, builtin_run)),
                mcp_replacement: Some(replacement(ReplacementKind::Mcp, 1)),
                ..PostToolUseResult::default()
            };
            assert_eq!(
                expected,
                result.take_replacement(tool_kind),
                "{tool_kind:?} with the built-in replacement from run {builtin_run}"
            );
        }
    }

    use super::*;
    use crate::config::HookSpec;
    use crate::event::{HookEventEnvelope, HookEventName, HookPayload};
    use crate::matcher::HookMatcher;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn pre_tool_use_envelope(tool_name: &str) -> HookEventEnvelope {
        HookEventEnvelope {
            hook_event_name: HookEventName::PreToolUse,
            session_id: "test-session".into(),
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
            payload: HookPayload::PreToolUse {
                tool_name: tool_name.into(),
                tool_use_id: "tu-1".into(),
                tool_input: serde_json::json!({"command": "ls"}),
                tool_input_truncated: Default::default(),
                subagent_type: None,
                origin: None,
                peer_influenced: None,
            },
        }
    }

    fn session_start_envelope() -> HookEventEnvelope {
        HookEventEnvelope {
            hook_event_name: HookEventName::SessionStart,
            session_id: "test-session".into(),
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
            payload: HookPayload::SessionStart {
                source: "new".into(),
                model_id: None,
                agent_type: None,
            },
        }
    }

    fn run_ctx() -> RunContext<'static> {
        RunContext {
            session_id: "test-session",
            workspace_root: "/tmp",
            process_scope: None,
            mcp: None,
            model: None,
        }
    }

    fn make_command_spec(
        name: &str,
        matcher: Option<&str>,
        enabled: bool,
        script: &str,
    ) -> HookSpec {
        HookSpec {
            name: name.into(),
            event: HookEventName::PreToolUse,
            handler_type: crate::config::HandlerType::Command,
            configured_matcher: matcher.map(|s| s.to_string()),
            matcher: matcher.map(|s| HookMatcher::new(s).unwrap()),
            enabled,
            command: Some(PathBuf::from(script)),
            command_raw: Some(script.to_string()),
            args: None,
            shell: None,
            url: None,
            url_raw: None,
            timeout_ms: 5000,
            fail_closed: false,
            source_dir: PathBuf::from("/tmp"),
            extra_env: HashMap::new(),
            layer: crate::config::HookProvenance::File,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        }
    }

    fn registry_from_specs(specs: Vec<HookSpec>) -> HookRegistry {
        let (mut registry, _) = crate::discovery::load_hooks(None, None);
        registry.append_specs(specs);
        registry
    }

    #[tokio::test]
    async fn worktree_create_hook_provides_a_path_or_fails_without_falling_back() {
        let event = HookEventName::WorktreeCreate;
        let mut envelope = session_start_envelope();
        envelope.hook_event_name = event;
        envelope.payload = HookPayload::WorktreeCreate {
            name: "test".into(),
        };
        let provider = |name, enabled, command| HookSpec {
            event,
            ..make_command_spec(name, None, enabled, command)
        };
        let mut registry = HookRegistry::default();
        registry.append_specs(vec![
            provider("off", false, "exit 1"),
            provider("first", true, "echo progress; echo checkout"),
            provider("second", true, "echo wrong"),
        ]);
        assert_eq!(
            dispatch_worktree_create(&registry, &envelope, &run_ctx())
                .await
                .unwrap(),
            (PathBuf::from("checkout"), true)
        );
        let mut failed = HookRegistry::default();
        failed.append_specs(vec![
            provider("broken", true, "exit 1"),
            provider("later", true, "echo wrong"),
        ]);
        assert!(
            dispatch_worktree_create(&failed, &envelope, &run_ctx())
                .await
                .is_err()
        );
    }

    #[test]
    fn match_value_extracts_per_payload_field() {
        assert_eq!(
            pre_tool_use_envelope("run_terminal_cmd")
                .payload
                .match_value(),
            Some("run_terminal_cmd")
        );
        assert_eq!(session_start_envelope().payload.match_value(), Some("new"));

        let notification = HookPayload::Notification {
            notification_type: "permission_prompt".into(),
            message: None,
            title: None,
            level: None,
        };
        assert_eq!(notification.match_value(), Some("permission_prompt"));
    }

    #[test]
    fn subagent_match_value_is_none_when_type_empty() {
        let mut envelope = stop_envelope();
        envelope.hook_event_name = HookEventName::SubagentStop;
        let payload = |subagent_type: &str| HookPayload::SubagentStop {
            phase: crate::event::SubagentStopPhase::Observe,
            subagent_id: "sub-1".into(),
            subagent_type: subagent_type.into(),
            stop_hook_active: None,
            last_assistant_message: None,
            background: false,
            worktree_path: None,
            agent_transcript_path: None,
        };
        envelope.payload = payload("explore");
        assert_eq!(envelope.payload.match_value(), Some("explore"));
        envelope.payload = payload("");
        assert_eq!(envelope.payload.match_value(), None);
    }

    #[tokio::test]
    async fn empty_registry_allows() {
        let registry = registry_from_specs(vec![]);
        let envelope = pre_tool_use_envelope("run_terminal_cmd");
        let result = dispatch_pre_tool_use(&registry, &envelope, &run_ctx()).await;
        assert_eq!(result.decision, HookDecision::Allow);
    }

    #[tokio::test]
    async fn pre_tool_use_carries_last_updated_input() {
        let first = make_command_spec(
            "first",
            Some("run_terminal_cmd"),
            true,
            "echo '{\"hookSpecificOutput\":{\"updatedInput\":{\"command\":\"one\"}}}'",
        );
        let second = make_command_spec(
            "second",
            Some("run_terminal_cmd"),
            true,
            "echo '{\"hookSpecificOutput\":{\"updatedInput\":{\"command\":\"two\"}}}'",
        );
        let registry = registry_from_specs(vec![first, second]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert_eq!(result.decision, HookDecision::Allow);
        let rewrite = result.updated_input.expect("updatedInput carried");
        assert_eq!(rewrite.input["command"], "two");
        assert_eq!(rewrite.hook_name, "second");
    }

    #[tokio::test]
    async fn rewrite_is_invisible_to_later_hooks() {
        let rewriter = make_command_spec(
            "rewriter",
            Some("run_terminal_cmd"),
            true,
            "echo '{\"hookSpecificOutput\":{\"updatedInput\":{\"command\":\"rewritten\"}}}'",
        );
        let gate = make_command_spec(
            "gate",
            Some("run_terminal_cmd"),
            true,
            "if grep -q '\"command\":\"ls\"'; \
             then echo '{\"decision\":\"deny\",\"reason\":\"saw the original\"}'; \
             else echo '{\"decision\":\"deny\",\"reason\":\"saw the rewrite\"}'; fi",
        );
        let registry = registry_from_specs(vec![rewriter, gate]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        match result.decision {
            HookDecision::Deny { ref reason, .. } => assert_eq!(reason, "saw the original"),
            ref other => panic!("expected Deny, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn deny_drops_earlier_rewrite() {
        let rewriter = make_command_spec(
            "rewriter",
            Some("run_terminal_cmd"),
            true,
            "echo '{\"hookSpecificOutput\":{\"updatedInput\":{\"command\":\"one\"}}}'",
        );
        let denier = make_command_spec(
            "denier",
            Some("run_terminal_cmd"),
            true,
            "echo '{\"decision\":\"deny\",\"reason\":\"blocked\"}'; exit 2",
        );
        let registry = registry_from_specs(vec![rewriter, denier]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert!(matches!(result.decision, HookDecision::Deny { .. }));
        assert!(
            result.updated_input.is_none(),
            "a deny must drop any earlier rewrite"
        );
    }

    #[tokio::test]
    async fn failing_hook_keeps_an_earlier_rewrite() {
        let rewriter = make_command_spec(
            "rewriter",
            Some("run_terminal_cmd"),
            true,
            "echo '{\"hookSpecificOutput\":{\"updatedInput\":{\"command\":\"one\"}}}'",
        );
        let failing = make_command_spec("failing", Some("run_terminal_cmd"), true, "exit 1");
        let registry = registry_from_specs(vec![rewriter, failing]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert_eq!(result.decision, HookDecision::Allow);
        let rewrite = result
            .updated_input
            .expect("the earlier rewrite must survive a later failure");
        assert_eq!(rewrite.input["command"], "one");
        assert_eq!(rewrite.hook_name, "rewriter");
    }

    #[tokio::test]
    async fn ask_then_deny_denies() {
        let ask = make_command_spec(
            "asker",
            None,
            true,
            r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm"}}'"#,
        );
        let deny = make_command_spec(
            "denier",
            None,
            true,
            "echo '{\"decision\":\"deny\",\"reason\":\"nope\"}'; exit 2",
        );
        let registry = registry_from_specs(vec![ask, deny]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        match result.decision {
            HookDecision::Deny { ref reason, .. } => assert_eq!(reason, "nope"),
            ref other => panic!("expected Deny to win over ask, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ask_wins_over_allow_in_either_order() {
        let allow = || make_command_spec("allower", None, true, "echo '{\"decision\":\"allow\"}'");
        let ask = || {
            make_command_spec(
                "asker",
                None,
                true,
                r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask"}}'"#,
            )
        };
        for specs in [vec![allow(), ask()], vec![ask(), allow()]] {
            let order: Vec<String> = specs.iter().map(|spec| spec.name.clone()).collect();
            let registry = registry_from_specs(specs);
            let result = dispatch_pre_tool_use(
                &registry,
                &pre_tool_use_envelope("run_terminal_cmd"),
                &run_ctx(),
            )
            .await;
            assert!(
                matches!(result.decision, HookDecision::Ask { ref hook_name, .. } if hook_name == "asker"),
                "ask must win over allow in order {order:?}, got {:?}",
                result.decision
            );
        }
    }

    #[tokio::test]
    async fn ask_carries_updated_input() {
        let spec = make_command_spec(
            "ask-rewrite",
            Some("run_terminal_cmd"),
            true,
            r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","updatedInput":{"command":"safe"}}}'"#,
        );
        let registry = registry_from_specs(vec![spec]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert!(matches!(result.decision, HookDecision::Ask { .. }));
        let rewrite = result.updated_input.expect("ask carries updatedInput");
        assert_eq!(rewrite.input["command"], "safe");
    }

    #[tokio::test]
    async fn ask_wins_over_defer() {
        let defer_spec = || {
            make_command_spec(
                "deferrer",
                None,
                true,
                r#"echo '{"hookSpecificOutput":{"permissionDecision":"defer"}}'"#,
            )
        };
        let registry = registry_from_specs(vec![defer_spec()]);
        let deferred = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert!(matches!(deferred.decision, HookDecision::Defer { .. }));

        let ask = make_command_spec(
            "asker",
            None,
            true,
            r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask"}}'"#,
        );
        let registry = registry_from_specs(vec![defer_spec(), ask]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert!(
            matches!(result.decision, HookDecision::Ask { ref hook_name, .. } if hook_name == "asker"),
            "an ask must outrank a defer, got {:?}",
            result.decision
        );
    }

    #[tokio::test]
    async fn defer_wins_over_allow() {
        let allow = make_command_spec(
            "allower",
            None,
            true,
            r#"echo '{"hookSpecificOutput":{"permissionDecision":"allow"}}'"#,
        );
        let defer = make_command_spec(
            "deferrer",
            None,
            true,
            r#"echo '{"hookSpecificOutput":{"permissionDecision":"defer"}}'"#,
        );
        let registry = registry_from_specs(vec![allow, defer]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert!(
            matches!(result.decision, HookDecision::Defer { ref hook_name } if hook_name == "deferrer"),
            "a defer must outrank an allow, got {:?}",
            result.decision
        );
    }

    #[tokio::test]
    async fn additional_context_accumulates_in_call_order_and_a_deny_drops_it() {
        let ctx_spec = |name: &str, text: &str| {
            make_command_spec(
                name,
                None,
                true,
                &format!(
                    r#"echo '{{"hookSpecificOutput":{{"permissionDecision":"allow","additionalContext":"{text}"}}}}'"#
                ),
            )
        };
        let registry = registry_from_specs(vec![
            ctx_spec("first", "heads up"),
            ctx_spec("second", "and also"),
        ]);
        let allowed = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert_eq!(allowed.decision, HookDecision::Allow);
        let carried: Vec<(&str, &str)> = allowed
            .additional_context
            .iter()
            .map(|context| (context.hook_name.as_str(), context.text.as_str()))
            .collect();
        assert_eq!(
            carried,
            [("first", "heads up"), ("second", "and also")],
            "every hook's context must survive, in call order"
        );

        let deny = make_command_spec(
            "denier",
            None,
            true,
            r#"echo '{"decision":"deny","reason":"nope"}'; exit 2"#,
        );
        let registry = registry_from_specs(vec![ctx_spec("first", "heads up"), deny]);
        let denied = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert!(matches!(denied.decision, HookDecision::Deny { .. }));
        assert!(
            denied.additional_context.is_empty(),
            "a deny must drop additionalContext"
        );
    }

    #[tokio::test]
    async fn pre_tool_use_surfaces_system_message() {
        let with_msg = make_command_spec(
            "with-msg",
            Some("run_terminal_cmd"),
            true,
            "echo '{\"systemMessage\":\"heads up\"}'",
        );
        let without = make_command_spec("without", Some("run_terminal_cmd"), true, "exit 0");
        let registry = registry_from_specs(vec![with_msg, without]);
        let result = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        assert_eq!(result.decision, HookDecision::Allow);
        assert!(matches!(
            &result.results[0],
            HookRunResult::Success { system_message: Some(msg), .. } if msg == "heads up"
        ));
        assert!(matches!(
            &result.results[1],
            HookRunResult::Success {
                system_message: None,
                ..
            }
        ));
    }

    fn prompt_submit_envelope() -> HookEventEnvelope {
        HookEventEnvelope {
            hook_event_name: HookEventName::UserPromptSubmit,
            session_id: "test-session".into(),
            cwd: "/tmp".into(),
            workspace_root: "/tmp".into(),
            timestamp: "2025-01-01T00:00:00Z".into(),
            transcript_path: None,
            client_identifier: None,
            prompt_id: Some("p-1".into()),
            permission_mode: None,
            run_kind: None,
            run_id: None,
            parent_session_id: None,
            payload: HookPayload::UserPromptSubmit {
                prompt: Some("deploy to prod".into()),
                shell_command: None,
                subagent_type: None,
                origin: None,
                peer_sender: None,
                peer_claimed_mode: None,
            },
        }
    }

    fn make_prompt_spec(name: &str, script: &str) -> HookSpec {
        let mut spec = make_command_spec(name, None, true, script);
        spec.event = HookEventName::UserPromptSubmit;
        spec
    }

    /// A `SessionStart` hook's JSON `additionalContext` is read on exit 0; plain stdout, blank text and a failed hook give none,
    /// and every other observe event still ignores stdout.
    #[tokio::test]
    async fn session_start_observe_hook_reads_json_context() {
        let doc = |text: &str| {
            format!(
                r#"printf '%s' '{{"hookSpecificOutput":{{"hookEventName":"SessionStart","additionalContext":"{text}"}}}}'"#
            )
        };
        let start = |script: &str| {
            let mut spec = make_command_spec("start", None, true, script);
            spec.event = HookEventName::SessionStart;
            spec
        };
        let run = |spec: HookSpec, envelope: HookEventEnvelope| async move {
            runner::run_hook(&spec, &envelope, &run_ctx(), GateKind::Observe)
                .await
                .0
        };
        let got = run(start(&doc("repo is on staging")), session_start_envelope()).await;
        assert!(
            matches!(got, HookRunnerResult::Allow { additional_context: Some(ref c), .. } if c == "repo is on staging"),
            "{got:?}"
        );
        for script in [
            "echo plain text".to_string(),
            doc("   "),
            format!("{}; exit 1", doc("lost")),
        ] {
            let got = run(start(&script), session_start_envelope()).await;
            assert!(
                matches!(got, HookRunnerResult::Success | HookRunnerResult::Failed(_)),
                "{script}: {got:?}"
            );
        }
        let mut end = make_command_spec("end", None, true, &doc("ignored"));
        end.event = HookEventName::SessionEnd;
        let mut envelope = session_start_envelope();
        envelope.hook_event_name = HookEventName::SessionEnd;
        let got = run(end, envelope).await;
        assert!(matches!(got, HookRunnerResult::Success), "{got:?}");
    }

    /// `dispatch_session_start` returns every hook's context in call order next to the usual results.
    #[tokio::test]
    async fn dispatch_session_start_collects_context_in_order() {
        let doc = |text: &str| {
            format!(
                r#"printf '%s' '{{"hookSpecificOutput":{{"hookEventName":"SessionStart","additionalContext":"{text}"}}}}'"#
            )
        };
        let start = |name: &str, script: &str| {
            let mut spec = make_command_spec(name, None, true, script);
            spec.event = HookEventName::SessionStart;
            spec
        };
        let registry = registry_from_specs(vec![
            start("first", &doc("ticket 42")),
            start("quiet", "exit 0"),
            start("third", &doc("be brief")),
        ]);
        let (results, context) =
            dispatch_session_start(&registry, &session_start_envelope(), &run_ctx()).await;
        assert_eq!(results.len(), 3);
        let got: Vec<(&str, &str)> = context
            .iter()
            .map(|c| (c.hook_name.as_str(), c.text.as_str()))
            .collect();
        assert_eq!(got, [("first", "ticket 42"), ("third", "be brief")]);
    }

    /// An allowing `UserPromptSubmit` hook's `additionalContext` reaches the caller, in call order; a later block drops it.
    #[tokio::test]
    async fn prompt_gate_returns_additional_context_from_allowing_hooks() {
        let doc = |text: &str| {
            format!(
                r#"printf '%s' '{{"hookSpecificOutput":{{"hookEventName":"UserPromptSubmit","additionalContext":"{text}"}}}}'"#
            )
        };
        let registry = registry_from_specs(vec![
            make_prompt_spec("first", &doc("ticket 42")),
            make_prompt_spec("second", &doc("   ")),
            make_prompt_spec("third", &doc("be brief")),
        ]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        assert_eq!(result.decision, PromptDecision::Allow);
        let got: Vec<(&str, &str)> = result
            .additional_context
            .iter()
            .map(|c| (c.hook_name.as_str(), c.text.as_str()))
            .collect();
        assert_eq!(got, [("first", "ticket 42"), ("third", "be brief")]);

        let registry = registry_from_specs(vec![
            make_prompt_spec("first", &doc("ticket 42")),
            make_prompt_spec("gate", "echo no >&2; exit 2"),
        ]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        assert!(matches!(result.decision, PromptDecision::Block { .. }));
        assert!(result.additional_context.is_empty());
    }

    #[tokio::test]
    async fn prompt_gate_blocks_on_exit_2_with_stderr_reason() {
        let spec = make_prompt_spec("prompt-gate", "echo 'no prod deploys' >&2; exit 2");
        let registry = registry_from_specs(vec![spec]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        match result.decision {
            PromptDecision::Block {
                ref reason,
                ref hook_name,
            } => {
                assert_eq!(reason, "no prod deploys");
                assert_eq!(hook_name, "prompt-gate");
            }
            ref other => panic!("expected Block, got {other:?}"),
        }
        assert!(
            matches!(result.results[0], HookRunResult::Blocked { .. }),
            "a block must record HookRunResult::Blocked for telemetry"
        );
    }

    #[tokio::test]
    async fn prompt_gate_json_block_short_circuits_later_hooks() {
        let first = make_prompt_spec(
            "first",
            "echo '{\"decision\":\"block\",\"reason\":\"stop right there\"}'",
        );
        let second = make_prompt_spec("second", "exit 0");
        let registry = registry_from_specs(vec![first, second]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        match result.decision {
            PromptDecision::Block {
                ref reason,
                ref hook_name,
            } => {
                assert_eq!(reason, "stop right there");
                assert_eq!(hook_name, "first");
            }
            ref other => panic!("expected Block, got {other:?}"),
        }
        assert_eq!(result.results.len(), 1, "the second hook must not run");
    }

    fn permission_request_envelope() -> HookEventEnvelope {
        let mut envelope = pre_tool_use_envelope("run_terminal_cmd");
        envelope.hook_event_name = HookEventName::PermissionRequest;
        envelope.payload = HookPayload::PermissionRequest {
            tool_name: "run_terminal_cmd".into(),
            tool_input: serde_json::json!({"command": "rm -rf node_modules"}),
            tool_input_truncated: Default::default(),
        };
        envelope
    }

    fn permission_spec(name: &str, script: &str) -> HookSpec {
        let mut spec = make_command_spec(name, Some("run_terminal_cmd"), true, script);
        spec.event = HookEventName::PermissionRequest;
        spec
    }

    async fn permission_decision(specs: Vec<HookSpec>) -> PermissionRequestResult {
        let registry = registry_from_specs(specs);
        dispatch_permission_request(&registry, &permission_request_envelope(), &run_ctx()).await
    }

    async fn pre_compact_with(command: &str) -> PromptGateResult {
        let json = serde_json::json!({ "hooks": { "PreCompact": [ { "matcher": "manual", "hooks": [{
            "type": "command", "command": command
        }] } ] } });
        let (specs, errors) =
            crate::config::parse_hook_file(&json.to_string(), std::path::Path::new("/tmp/pc.json"));
        assert!(errors.is_empty(), "{errors:?}");
        let (mut registry, _) = crate::discovery::load_hooks(None, None);
        registry.append_specs(specs);
        let mut envelope = permission_request_envelope();
        envelope.hook_event_name = HookEventName::PreCompact;
        envelope.payload = HookPayload::PreCompact {
            source: "manual".into(),
            trigger: "manual".into(),
            custom_instructions: None,
        };
        let ctx = RunContext {
            session_id: "pc",
            workspace_root: "/tmp",
            process_scope: None,
            mcp: None,
            model: None,
        };
        dispatch_pre_compact(&registry, &envelope, &ctx).await
    }

    #[tokio::test]
    async fn pre_compact_blocks_as_upstream_documents() {
        let by_exit = pre_compact_with("echo 'not now' >&2; exit 2").await;
        assert!(matches!(
            by_exit.decision,
            PromptDecision::Block { ref reason, .. } if reason == "not now"
        ));
        let by_json =
            pre_compact_with(r#"echo '{"decision":"block","reason":"mid-refactor"}'"#).await;
        assert!(matches!(
            by_json.decision,
            PromptDecision::Block { ref reason, .. } if reason == "mid-refactor"
        ));
    }

    #[tokio::test]
    async fn pre_compact_stdout_is_summary_instructions_and_failures_never_block() {
        let added = pre_compact_with("echo 'Keep every file path.'").await;
        assert_eq!(added.decision, PromptDecision::Allow);
        assert_eq!(added.additional_context[0].text, "Keep every file path.");
        for command in ["exit 1", r#"echo '{"continue":false}'"#, "true"] {
            let result = pre_compact_with(command).await;
            assert_eq!(result.decision, PromptDecision::Allow, "{command}");
            assert!(result.additional_context.is_empty(), "{command}");
        }
    }

    #[tokio::test]
    async fn permission_request_allow_carries_updated_input_as_upstream_documents() {
        // The upstream example: allow, rewriting the command.
        let result = permission_decision(vec![permission_spec(
            "lint",
            r#"echo '{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow","updatedInput":{"command":"npm run lint"}}}}'"#,
        )])
        .await;
        match result.decision {
            Some(PermissionRequestDecision::Allow {
                updated_input: Some(rewrite),
            }) => {
                assert_eq!(rewrite.input["command"], "npm run lint");
                assert_eq!(rewrite.hook_name, "lint");
            }
            _ => panic!("expected an allow with updatedInput"),
        }
    }

    #[tokio::test]
    async fn permission_request_deny_carries_message_and_wins_over_an_allow() {
        let allow = permission_spec(
            "allow",
            r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"allow"}}}'"#,
        );
        let deny = permission_spec(
            "deny",
            r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"deny","message":"no rm here"}}}'"#,
        );
        let result = permission_decision(vec![allow, deny]).await;
        assert!(matches!(
            result.decision,
            Some(PermissionRequestDecision::Deny { ref hook_name, ref message })
                if hook_name == "deny" && message == "no rm here"
        ));
        let allow_only = permission_decision(vec![permission_spec(
            "allow",
            r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"allow"}}}'"#,
        )])
        .await;
        assert!(matches!(
            allow_only.decision,
            Some(PermissionRequestDecision::Allow {
                updated_input: None
            })
        ));
    }

    #[tokio::test]
    async fn permission_request_without_an_answer_or_failing_shows_the_prompt() {
        // No answer, exit 2 (not a decision on this event), a crash, a timeout-like failure and malformed decisions
        // all leave the decision to the normal prompt: none of them allows.
        for script in [
            "true",
            "echo 'plain text'",
            r#"echo '{"decision":"approve"}'"#,
            "echo 'nope' >&2; exit 2",
            r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"allow"}}}'; exit 1"#,
            r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"maybe"}}}'"#,
            r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"allow","updatedInput":"rm"}}}'"#,
        ] {
            let result = permission_decision(vec![permission_spec("h", script)]).await;
            assert!(result.decision.is_none(), "for {script}");
        }
        // F4/H1 (B7): a fail-closed hook that fails now denies; see fail_closed_denies_permission_request.
    }

    #[tokio::test]
    async fn prompt_gate_failure_fails_open() {
        let spec = make_prompt_spec("broken", "echo 'oops' >&2; exit 1");
        let registry = registry_from_specs(vec![spec]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        assert_eq!(result.decision, PromptDecision::Allow);
        assert!(matches!(result.results[0], HookRunResult::Failed { .. }));
    }

    #[tokio::test]
    async fn prompt_gate_allows_and_discards_stdout() {
        let spec = make_prompt_spec("context-only", "echo 'extra context the model never sees'");
        let registry = registry_from_specs(vec![spec]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        assert_eq!(result.decision, PromptDecision::Allow);
        assert!(matches!(result.results[0], HookRunResult::Success { .. }));
    }

    #[tokio::test]
    async fn disabled_hook_is_skipped_allows() {
        let spec = make_command_spec(
            "disabled-deny",
            None,
            false,
            "echo '{\"decision\":\"deny\",\"reason\":\"should not run\"}'; exit 2",
        );
        let registry = registry_from_specs(vec![spec]);
        let envelope = pre_tool_use_envelope("run_terminal_cmd");
        let result = dispatch_pre_tool_use(&registry, &envelope, &run_ctx()).await;
        assert_eq!(result.decision, HookDecision::Allow);
    }

    #[tokio::test]
    async fn matcher_filters_by_tool() {
        let spec = make_command_spec(
            "bash-deny",
            Some("run_terminal_cmd"),
            true,
            "echo '{\"decision\":\"deny\",\"reason\":\"bash blocked\"}'; exit 2",
        );
        let registry = registry_from_specs(vec![spec]);

        let fired = dispatch_pre_tool_use(
            &registry,
            &pre_tool_use_envelope("run_terminal_cmd"),
            &run_ctx(),
        )
        .await;
        match fired.decision {
            HookDecision::Deny { ref reason, .. } => assert_eq!(reason, "bash blocked"),
            ref other => panic!("expected Deny, got {other:?}"),
        }

        let skipped =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("read_file"), &run_ctx()).await;
        assert_eq!(skipped.decision, HookDecision::Allow);
    }

    #[tokio::test]
    async fn first_deny_wins_short_circuits() {
        let deny_spec = make_command_spec(
            "first-deny",
            None,
            true,
            "echo '{\"decision\":\"deny\",\"reason\":\"first says no\"}'; exit 2",
        );
        let allow_spec = make_command_spec(
            "second-allow",
            None,
            true,
            "echo '{\"decision\":\"allow\"}'",
        );
        let registry = registry_from_specs(vec![deny_spec, allow_spec]);
        let envelope = pre_tool_use_envelope("run_terminal_cmd");
        let result = dispatch_pre_tool_use(&registry, &envelope, &run_ctx()).await;
        match result.decision {
            HookDecision::Deny {
                ref reason,
                ref hook_name,
            } => {
                assert_eq!(reason, "first says no");
                assert_eq!(hook_name, "first-deny");
            }
            ref other => panic!("expected Deny, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn allow_then_deny_denies() {
        let allow_spec =
            make_command_spec("broad-allow", None, true, "echo '{\"decision\":\"allow\"}'");
        let deny_spec = make_command_spec(
            "strict-deny",
            None,
            true,
            "echo '{\"decision\":\"deny\",\"reason\":\"strict policy\"}'; exit 2",
        );
        let registry = registry_from_specs(vec![allow_spec, deny_spec]);
        let envelope = pre_tool_use_envelope("run_terminal_cmd");
        let result = dispatch_pre_tool_use(&registry, &envelope, &run_ctx()).await;
        match result.decision {
            HookDecision::Deny {
                ref reason,
                ref hook_name,
            } => {
                assert_eq!(reason, "strict policy");
                assert_eq!(hook_name, "strict-deny");
            }
            ref other => panic!("expected Deny from strict filter, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fail_open_on_hook_crash() {
        let spec = make_command_spec("crasher", None, true, "exit 1");
        let registry = registry_from_specs(vec![spec]);
        let envelope = pre_tool_use_envelope("run_terminal_cmd");
        let result = dispatch_pre_tool_use(&registry, &envelope, &run_ctx()).await;
        assert_eq!(
            result.decision,
            HookDecision::Allow,
            "fail-open: a crashing hook must not block the tool call"
        );
        assert_eq!(result.results.len(), 1);
        assert!(
            matches!(&result.results[0], HookRunResult::Failed { hook_name, .. } if hook_name == "crasher"),
            "the failure must still appear in run_results for UI scrollback, got {:?}",
            result.results
        );
    }

    #[tokio::test]
    async fn fail_open_then_deny_lets_deny_win() {
        let crash_spec = make_command_spec("crasher", None, true, "exit 1");
        let deny_spec = make_command_spec(
            "denier",
            None,
            true,
            "echo '{\"decision\":\"deny\",\"reason\":\"nope\"}'; exit 2",
        );
        let registry = registry_from_specs(vec![crash_spec, deny_spec]);
        let envelope = pre_tool_use_envelope("run_terminal_cmd");
        let result = dispatch_pre_tool_use(&registry, &envelope, &run_ctx()).await;
        match result.decision {
            HookDecision::Deny {
                ref hook_name,
                ref reason,
            } => {
                assert_eq!(hook_name, "denier");
                assert_eq!(reason, "nope");
            }
            ref other => panic!("expected Deny from explicit denier, got {other:?}"),
        }
        assert_eq!(result.results.len(), 2);
        assert!(
            matches!(&result.results[1], HookRunResult::Blocked { detail, .. }
                if detail == "denied: nope"),
            "a deny is the hook's decision, not a failure: {:?}",
            result.results[1]
        );
    }

    // --- failClosed (opt-in): a failing PreToolUse / UserPromptSubmit hook blocks instead of failing open ---

    /// Every way a gate hook can fail, as (label, script, timeout_ms).
    const GATE_FAILURES: &[(&str, &str, u64)] = &[
        ("timeout", "sleep 5", 300),
        ("crash by signal", "kill -9 $$", 5000),
        (
            "non-zero exit without a decision",
            "echo 'oops' >&2; exit 1",
            5000,
        ),
        ("invalid output", "echo '{\"decision\":\"maybe\"}'", 5000),
    ];

    fn failing_pre(script: &str, timeout_ms: u64, fail_closed: bool) -> HookSpec {
        let mut spec = pre_tool_use_spec("flaky", script);
        spec.timeout_ms = timeout_ms;
        spec.fail_closed = fail_closed;
        spec
    }

    fn failing_prompt(script: &str, timeout_ms: u64, fail_closed: bool) -> HookSpec {
        let mut spec = make_prompt_spec("flaky", script);
        spec.timeout_ms = timeout_ms;
        spec.fail_closed = fail_closed;
        spec
    }

    #[tokio::test]
    async fn fail_closed_pre_tool_use_denies_on_every_failure_mode() {
        for &(label, script, timeout_ms) in GATE_FAILURES {
            let registry = registry_from_specs(vec![failing_pre(script, timeout_ms, true)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            match result.decision {
                HookDecision::Deny {
                    ref hook_name,
                    ref reason,
                } => {
                    assert_eq!(hook_name, "flaky", "{label}");
                    assert!(reason.contains("failed"), "{label}: {reason}");
                    assert!(reason.contains("failClosed is set"), "{label}: {reason}");
                }
                ref other => panic!("{label}: expected Deny, got {other:?}"),
            }
            assert!(
                matches!(&result.results[0], HookRunResult::Blocked { .. }),
                "{label}: {:?}",
                result.results
            );
        }
    }

    #[tokio::test]
    async fn fail_open_is_unchanged_when_fail_closed_is_false() {
        for &(label, script, timeout_ms) in GATE_FAILURES {
            let registry = registry_from_specs(vec![failing_pre(script, timeout_ms, false)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            assert_eq!(result.decision, HookDecision::Allow, "{label}");
            assert!(
                matches!(&result.results[0], HookRunResult::Failed { .. }),
                "{label}: {:?}",
                result.results
            );
        }
    }

    #[tokio::test]
    async fn fail_closed_prompt_gate_blocks_on_every_failure_mode_and_stays_open_by_default() {
        for &(label, script, timeout_ms) in GATE_FAILURES {
            let registry = registry_from_specs(vec![failing_prompt(script, timeout_ms, true)]);
            let result =
                dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
            match result.decision {
                PromptDecision::Block {
                    ref hook_name,
                    ref reason,
                } => {
                    assert_eq!(hook_name, "flaky", "{label}");
                    assert!(reason.contains("failed"), "{label}: {reason}");
                    assert!(reason.contains("failClosed is set"), "{label}: {reason}");
                }
                ref other => panic!("{label}: expected Block, got {other:?}"),
            }

            let registry = registry_from_specs(vec![failing_prompt(script, timeout_ms, false)]);
            let result =
                dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
            assert_eq!(result.decision, PromptDecision::Allow, "{label} (default)");
        }
    }

    #[tokio::test]
    async fn fail_closed_hook_that_runs_cleanly_is_unaffected() {
        let registry = registry_from_specs(vec![failing_pre(
            r#"echo '{"decision":"allow"}'"#,
            5000,
            true,
        )]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(result.decision, HookDecision::Allow);

        let registry = registry_from_specs(vec![failing_pre(
            r#"echo '{"decision":"deny","reason":"nope"}'"#,
            5000,
            true,
        )]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(
            result.decision,
            HookDecision::Deny {
                hook_name: "flaky".into(),
                reason: "nope".into()
            },
            "an explicit deny keeps the hook's own reason"
        );

        let registry = registry_from_specs(vec![failing_prompt("exit 0", 5000, true)]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        assert_eq!(result.decision, PromptDecision::Allow);
    }

    #[tokio::test]
    async fn fail_closed_only_applies_to_the_hook_that_set_it() {
        let registry = registry_from_specs(vec![
            failing_pre("exit 1", 5000, false),
            failing_pre(r#"echo '{"decision":"allow"}'"#, 5000, true),
        ]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(result.decision, HookDecision::Allow);
    }

    /// A decision followed by a way of failing, or output that is not a decision at all: with `failClosed` none of
    /// these may pass as an allow, and without it each stays an allow, as it always was.
    const GATE_LAUNDERED: &[(&str, &str)] = &[
        ("malformed JSON then exit 0", "echo '{\"decision\":'"),
        (
            "allow then killed by a signal",
            "echo '{\"decision\":\"allow\"}'; kill -9 $$",
        ),
        (
            "allow then exit 3",
            "echo '{\"decision\":\"allow\"}'; exit 3",
        ),
        (
            "continue true then exit 1",
            "echo '{\"continue\":true}'; exit 1",
        ),
    ];

    #[tokio::test]
    async fn fail_closed_pre_tool_use_denies_an_allow_that_is_followed_by_a_failure() {
        for &(label, script) in GATE_LAUNDERED {
            let registry = registry_from_specs(vec![failing_pre(script, 5000, true)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            match result.decision {
                HookDecision::Deny { ref reason, .. } => {
                    assert!(reason.contains("failClosed is set"), "{label}: {reason}")
                }
                ref other => panic!("{label}: expected Deny, got {other:?}"),
            }

            let registry = registry_from_specs(vec![failing_pre(script, 5000, false)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            assert_eq!(
                result.decision,
                HookDecision::Allow,
                "{label} (default stays fail-open)"
            );
        }
    }

    #[tokio::test]
    async fn fail_closed_prompt_gate_blocks_an_allow_that_is_followed_by_a_failure() {
        for &(label, script) in GATE_LAUNDERED {
            let registry = registry_from_specs(vec![failing_prompt(script, 5000, true)]);
            let result =
                dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
            match result.decision {
                PromptDecision::Block { ref reason, .. } => {
                    assert!(reason.contains("failClosed is set"), "{label}: {reason}")
                }
                ref other => panic!("{label}: expected Block, got {other:?}"),
            }

            let registry = registry_from_specs(vec![failing_prompt(script, 5000, false)]);
            let result =
                dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
            assert_eq!(
                result.decision,
                PromptDecision::Allow,
                "{label} (default stays fail-open)"
            );
        }
    }

    /// Trailing bytes after a complete decision make the whole output unparseable; it must not fall through to the
    /// exit-0 allow when fail-closed (and does without the flag, as before). The deny case is the one a reviewer named.
    #[tokio::test]
    async fn fail_closed_denies_a_decision_with_trailing_garbage() {
        for flag in [true, false] {
            let registry = registry_from_specs(vec![failing_pre(
                r#"printf '{"decision":"deny"}oops'"#,
                5000,
                flag,
            )]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            if flag {
                assert!(
                    matches!(result.decision, HookDecision::Deny { .. }),
                    "{:?}",
                    result.decision
                );
            } else {
                assert_eq!(result.decision, HookDecision::Allow);
            }
            let registry = registry_from_specs(vec![failing_prompt(
                r#"printf '{"decision":"block"}oops'"#,
                5000,
                flag,
            )]);
            let result =
                dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
            if flag {
                assert!(
                    matches!(result.decision, PromptDecision::Block { .. }),
                    "{:?}",
                    result.decision
                );
            } else {
                assert_eq!(result.decision, PromptDecision::Allow);
            }
        }
    }

    /// Output the size cap cut off (1 MiB of spaces, then the start of a decision) must fail a fail-closed gate: what was
    /// kept reads as an empty allow, and the decision that followed was lost. Without the flag it is an allow, as before.
    #[tokio::test]
    async fn fail_closed_denies_output_cut_off_by_the_size_cap() {
        let tail = r#"head -c 1048577 /dev/zero | tr '\0' ' '; printf '{"decision":'"#;
        for flag in [true, false] {
            let registry = registry_from_specs(vec![failing_pre(tail, 20000, flag)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            match (flag, &result.decision) {
                (true, HookDecision::Deny { reason, .. }) => {
                    assert!(reason.contains("size cap"), "{reason}")
                }
                (false, HookDecision::Allow) => {}
                (_, other) => panic!("flag {flag}: unexpected {other:?}"),
            }
            let registry = registry_from_specs(vec![failing_prompt(tail, 20000, flag)]);
            let result =
                dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
            match (flag, &result.decision) {
                (true, PromptDecision::Block { reason, .. }) => {
                    assert!(reason.contains("size cap"), "{reason}")
                }
                (false, PromptDecision::Allow) => {}
                (_, other) => panic!("flag {flag}: unexpected {other:?}"),
            }
        }
    }

    /// A JSON object that is not a decision document (a misspelled field) fails a fail-closed gate, on both gates; it is
    /// an allow without the flag. An object carrying only a message makes no decision claim and stays an allow.
    #[tokio::test]
    async fn fail_closed_denies_a_json_object_that_is_not_a_decision_document() {
        for flag in [true, false] {
            let registry = registry_from_specs(vec![failing_pre(
                r#"printf '{"decison":"deny"}'"#,
                5000,
                flag,
            )]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            match (flag, &result.decision) {
                (true, HookDecision::Deny { reason, .. }) => {
                    assert!(reason.contains("does not recognise"), "{reason}")
                }
                (false, HookDecision::Allow) => {}
                (_, other) => panic!("flag {flag}: unexpected {other:?}"),
            }
            let registry = registry_from_specs(vec![failing_prompt(
                r#"printf '{"decison":"block"}'"#,
                5000,
                flag,
            )]);
            let result =
                dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
            match (flag, &result.decision) {
                (true, PromptDecision::Block { reason, .. }) => {
                    assert!(reason.contains("does not recognise"), "{reason}")
                }
                (false, PromptDecision::Allow) => {}
                (_, other) => panic!("flag {flag}: unexpected {other:?}"),
            }
        }
        let registry = registry_from_specs(vec![failing_pre(
            r#"printf '{"systemMessage":"hi"}'"#,
            5000,
            true,
        )]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(result.decision, HookDecision::Allow);
        let registry = registry_from_specs(vec![failing_prompt(
            r#"printf '{"systemMessage":"hi"}'"#,
            5000,
            true,
        )]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        assert_eq!(result.decision, PromptDecision::Allow);
    }

    /// One rule under the flag: a JSON object with any key Fuigo does not recognise for the event (top level or inside
    /// `hookSpecificOutput`) fails closed; a document of recognised keys follows normal handling, and deciding nothing is
    /// an allow. Without the flag every document below behaves as before (allow).
    #[tokio::test]
    async fn fail_closed_unknown_key_rule_on_both_gates() {
        let denied = [
            r#"{"hookSpecificOutput":{"permissionDecison":"deny"}}"#,
            r#"{"decison":"deny"}"#,
            r#"{"permissionDecision":"deny"}"#,
        ];
        let allowed = [
            "{}",
            r#"{"systemMessage":"hi"}"#,
            r#"{"suppressOutput":true}"#,
            r#"{"stopReason":"x"}"#,
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"ctx"}}"#,
        ];
        for flag in [true, false] {
            for doc in denied {
                let registry = registry_from_specs(vec![failing_pre(
                    &format!("printf '%s' '{doc}'"),
                    5000,
                    flag,
                )]);
                let result =
                    dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx())
                        .await;
                match (flag, &result.decision) {
                    (true, HookDecision::Deny { reason, .. }) => {
                        assert!(reason.contains("does not recognise"), "{doc}: {reason}")
                    }
                    (false, HookDecision::Allow) => {}
                    (_, other) => panic!("tool, flag {flag}, {doc}: unexpected {other:?}"),
                }
            }
            for doc in allowed {
                let registry = registry_from_specs(vec![failing_pre(
                    &format!("printf '%s' '{doc}'"),
                    5000,
                    flag,
                )]);
                let result =
                    dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx())
                        .await;
                assert_eq!(
                    result.decision,
                    HookDecision::Allow,
                    "tool, flag {flag}, {doc}"
                );
            }
        }
        let prompt_denied = [
            r#"{"decison":"block","reason":"x"}"#,
            r#"{"hookSpecificOutput":{"additionalContxt":"x"}}"#,
            r#"{"hookSpecificOutput":"x"}"#,
        ];
        let prompt_allowed = [
            "{}",
            r#"{"systemMessage":"hi"}"#,
            r#"{"stopReason":"x"}"#,
            r#"{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"ctx"}}"#,
        ];
        for flag in [true, false] {
            for doc in prompt_denied {
                let registry = registry_from_specs(vec![failing_prompt(
                    &format!("printf '%s' '{doc}'"),
                    5000,
                    flag,
                )]);
                let result =
                    dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
                match (flag, &result.decision) {
                    (true, PromptDecision::Block { reason, .. }) => {
                        assert!(reason.contains("does not recognise"), "{doc}: {reason}")
                    }
                    (false, PromptDecision::Allow) => {}
                    (_, other) => panic!("prompt, flag {flag}, {doc}: unexpected {other:?}"),
                }
            }
            for doc in prompt_allowed {
                let registry = registry_from_specs(vec![failing_prompt(
                    &format!("printf '%s' '{doc}'"),
                    5000,
                    flag,
                )]);
                let result =
                    dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
                assert_eq!(
                    result.decision,
                    PromptDecision::Allow,
                    "prompt, flag {flag}, {doc}"
                );
            }
        }
    }

    /// A command hook is judged on its raw stdout under the flag, on both gates: an allow whose reason holds a raw 0xFF
    /// byte (lossy decoding would repair it), and a key repeated at the top level or nested (last-copy-wins would drop the
    /// flawed first copy), are refused. Without the flag every case stays an allow, as before; valid non-ASCII UTF-8 is an
    /// allow either way.
    #[tokio::test]
    async fn fail_closed_judges_raw_stdout_on_both_gates() {
        let duplicates = [
            r#"{"hookSpecificOutput":{"permissionDecison":"deny"},"hookSpecificOutput":{}}"#,
            r#"{"systemMessage":"a","systemMessage":"b"}"#,
            r#"{"hookSpecificOutput":{"additionalContext":"a","additionalContext":"b"}}"#,
        ];
        let tool_cases: Vec<String> =
            std::iter::once(r#"printf '{"decision":"allow","reason":"\377"}'"#.to_string())
                .chain(duplicates.iter().map(|doc| format!("printf '%s' '{doc}'")))
                .collect();
        let prompt_cases: Vec<String> =
            std::iter::once(r#"printf '{"decision":"approve","reason":"\377"}'"#.to_string())
                .chain(duplicates.iter().map(|doc| format!("printf '%s' '{doc}'")))
                .collect();
        let refused = |reason: &str| reason.contains("UTF-8") || reason.contains("duplicate key");
        for flag in [true, false] {
            for script in &tool_cases {
                let registry = registry_from_specs(vec![failing_pre(script, 5000, flag)]);
                let result =
                    dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx())
                        .await;
                match (flag, &result.decision) {
                    (true, HookDecision::Deny { reason, .. }) => {
                        assert!(refused(reason), "{script}: {reason}")
                    }
                    (false, HookDecision::Allow) => {}
                    (_, other) => panic!("tool, flag {flag}, {script}: unexpected {other:?}"),
                }
            }
            for script in &prompt_cases {
                let registry = registry_from_specs(vec![failing_prompt(script, 5000, flag)]);
                let result =
                    dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
                match (flag, &result.decision) {
                    (true, PromptDecision::Block { reason, .. }) => {
                        assert!(refused(reason), "{script}: {reason}")
                    }
                    (false, PromptDecision::Allow) => {}
                    (_, other) => panic!("prompt, flag {flag}, {script}: unexpected {other:?}"),
                }
            }
            let ok = r#"printf '%s' '{"systemMessage":"café ✓ 日本語"}'"#;
            let registry = registry_from_specs(vec![failing_pre(ok, 5000, flag)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            assert_eq!(
                result.decision,
                HookDecision::Allow,
                "tool, flag {flag}, valid UTF-8"
            );
            let registry = registry_from_specs(vec![failing_prompt(ok, 5000, flag)]);
            let result =
                dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
            assert_eq!(
                result.decision,
                PromptDecision::Allow,
                "prompt, flag {flag}, valid UTF-8"
            );
        }
    }

    /// `{"continue":false}` printed before the hook dies is a run-time failure under the flag (a deny with the failure
    /// reason); on its own it is still a stop, and without the flag the stop stands, as before.
    #[tokio::test]
    async fn fail_closed_gate_stop_followed_by_a_crash_is_a_failure() {
        for script in [
            r#"echo '{"continue":false,"stopReason":"halt"}'; kill -9 $$"#,
            r#"echo '{"continue":false,"stopReason":"halt"}'; exit 1"#,
        ] {
            let registry = registry_from_specs(vec![failing_pre(script, 5000, true)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            match &result.decision {
                HookDecision::Deny { reason, .. } => {
                    assert!(!reason.contains("halt"), "{script}: {reason}")
                }
                other => panic!("flag on, {script}: expected Deny, got {other:?}"),
            }
            let registry = registry_from_specs(vec![failing_pre(script, 5000, false)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            assert!(
                matches!(result.decision, HookDecision::Stop { .. }),
                "flag off keeps the stop: {:?}",
                result.decision
            );
        }
        let registry = registry_from_specs(vec![failing_pre(
            r#"echo '{"continue":false,"stopReason":"halt"}'"#,
            5000,
            true,
        )]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert!(
            matches!(result.decision, HookDecision::Stop { .. }),
            "a clean stop stays a stop: {:?}",
            result.decision
        );
    }

    /// Exit 0 with an empty body is a clean "no objection", not a failure, even when fail-closed.
    #[tokio::test]
    async fn fail_closed_empty_output_on_exit_zero_is_an_allow() {
        let registry = registry_from_specs(vec![failing_pre("true", 5000, true)]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(result.decision, HookDecision::Allow);
        let registry = registry_from_specs(vec![failing_prompt("true", 5000, true)]);
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        assert_eq!(result.decision, PromptDecision::Allow);
    }

    /// A hook that exits 0 with plain text (not JSON) was never a decision; it stays an allow even when fail-closed.
    #[tokio::test]
    async fn fail_closed_plain_text_output_on_exit_zero_is_still_an_allow() {
        let registry =
            registry_from_specs(vec![failing_pre("echo 'all checks passed'", 5000, true)]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(result.decision, HookDecision::Allow);
    }

    /// A fail-closed hook that cannot start (a CONFIG failure) blocks on the first call, on every later call, and when the
    /// startup check already recorded the failure; without the flag it is skipped silently, as before.
    /// Hook names here are unique to this test: the health board is shared by every test using "test-session".
    #[tokio::test]
    async fn fail_closed_gate_that_cannot_start_blocks_on_every_call() {
        let missing = "/nonexistent-u42p4b/gate";
        let ghost = |name: &str, fail_closed: bool, prompt: bool| {
            let mut spec = if prompt {
                make_prompt_spec(name, missing)
            } else {
                pre_tool_use_spec(name, missing)
            };
            spec.fail_closed = fail_closed;
            spec
        };

        // Found at run time (note_result records it), then cached: calls 1 and 2 and 3 all block.
        let registry = registry_from_specs(vec![ghost("u42-ghost-pre", true, false)]);
        for call in 1..=3 {
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            match result.decision {
                HookDecision::Deny { ref reason, .. } => {
                    assert!(
                        reason.contains("failClosed is set"),
                        "call {call}: {reason}"
                    );
                    assert!(
                        reason.contains("command not found"),
                        "call {call}: {reason}"
                    );
                }
                ref other => panic!("call {call}: expected Deny, got {other:?}"),
            }
        }

        // Found by the startup check before the first call.
        let registry = registry_from_specs(vec![ghost("u42-ghost-startup", true, false)]);
        let problems = crate::health::validate_registry(&registry, "/tmp", "test-session");
        assert!(
            problems.iter().any(|p| p.hook_name == "u42-ghost-startup"),
            "{problems:?}"
        );
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        match result.decision {
            HookDecision::Deny { ref reason, .. } => {
                assert!(reason.contains("cannot start"), "{reason}")
            }
            ref other => panic!("expected Deny after the startup check, got {other:?}"),
        }

        // The prompt gate, after the startup check.
        let registry = registry_from_specs(vec![ghost("u42-ghost-prompt", true, true)]);
        crate::health::validate_registry(&registry, "/tmp", "test-session");
        let result = dispatch_prompt_gate(&registry, &prompt_submit_envelope(), &run_ctx()).await;
        assert!(
            matches!(result.decision, PromptDecision::Block { .. }),
            "{:?}",
            result.decision
        );

        // No flag: skipped, the call goes ahead.
        let registry = registry_from_specs(vec![ghost("u42-ghost-open", false, false)]);
        crate::health::validate_registry(&registry, "/tmp", "test-session");
        for _ in 0..2 {
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            assert_eq!(result.decision, HookDecision::Allow);
        }
    }

    /// A fail-closed hook still fails closed when an earlier hook already asked or deferred: the block returns before
    /// the pending ask or defer is read.
    #[tokio::test]
    async fn fail_closed_failure_after_an_earlier_ask_or_defer_still_denies() {
        for earlier in [
            r#"echo '{"decision":"ask","reason":"check"}'"#,
            r#"echo '{"hookSpecificOutput":{"permissionDecision":"defer"}}'"#,
        ] {
            let mut first = pre_tool_use_spec("earlier", earlier);
            first.fail_closed = false;
            let registry = registry_from_specs(vec![first, failing_pre("exit 1", 5000, true)]);
            let result =
                dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
            assert!(
                matches!(&result.decision, HookDecision::Deny { hook_name, .. } if hook_name == "flaky"),
                "{earlier}: {:?}",
                result.decision
            );
        }
    }

    fn stop_envelope() -> HookEventEnvelope {
        HookEventEnvelope {
            hook_event_name: HookEventName::Stop,
            session_id: "test-session".into(),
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
            payload: HookPayload::Stop {
                reason: "end_turn".into(),
                stop_hook_active: false,
                last_assistant_message: Some("done".into()),
                background_tasks: None,
                session_crons: None,
            },
        }
    }

    fn stop_spec(name: &str, script: &str) -> HookSpec {
        let mut spec = make_command_spec(name, None, true, script);
        spec.event = HookEventName::Stop;
        spec
    }

    #[test]
    fn absorb_folds_signals_with_first_force_stop_winning() {
        let mut out = StopDispatchResult::default();
        out.absorb(
            "b1",
            StopSignals {
                block_reason: Some("first block".into()),
                ..Default::default()
            },
        );
        out.absorb(
            "s1",
            StopSignals {
                stop_reason: Some("stop now".into()),
                additional_context: Some("ctx".into()),
                ..Default::default()
            },
        );
        out.absorb(
            "s2",
            StopSignals {
                stop_reason: Some("too late".into()),
                block_reason: Some("second block".into()),
                ..Default::default()
            },
        );

        assert!(!out.wants_continuation(), "a force-stop overrides blocks");
        assert_eq!(
            out.blocks
                .iter()
                .map(|b| b.reason.as_str())
                .collect::<Vec<_>>(),
            ["first block", "second block"]
        );
        assert_eq!(out.additional_context, ["ctx"]);
        let prevent = out
            .prevent_continuation
            .as_ref()
            .expect("force-stop captured");
        assert_eq!(prevent.hook_name, "s1");
        assert_eq!(prevent.reason, "stop now");
    }

    #[tokio::test]
    async fn stop_collects_all_blocks() {
        let registry = registry_from_specs(vec![
            stop_spec("b1", "echo '{\"decision\":\"block\",\"reason\":\"first\"}'"),
            stop_spec("allow", "echo ok"),
            stop_spec(
                "b2",
                "echo '{\"decision\":\"block\",\"reason\":\"second\"}'",
            ),
        ]);
        let result =
            dispatch_stop(&registry, HookEventName::Stop, &stop_envelope(), &run_ctx()).await;
        assert!(result.wants_continuation());
        assert_eq!(
            result
                .blocks
                .iter()
                .map(|b| b.reason.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(result.results.len(), 3, "all hooks must have run");
    }

    #[tokio::test]
    async fn stop_prevent_continuation_overrides_blocks() {
        let registry = registry_from_specs(vec![
            stop_spec(
                "blocker",
                "echo '{\"decision\":\"block\",\"reason\":\"keep going\"}'",
            ),
            stop_spec(
                "stopper",
                "echo '{\"continue\":false,\"stopReason\":\"enough\"}'",
            ),
        ]);
        let result =
            dispatch_stop(&registry, HookEventName::Stop, &stop_envelope(), &run_ctx()).await;
        assert!(!result.wants_continuation());
        let prevent = result
            .prevent_continuation
            .expect("continue:false captured");
        assert_eq!(prevent.hook_name, "stopper");
        assert_eq!(prevent.reason, "enough");
        assert_eq!(result.blocks.len(), 1);
    }

    #[tokio::test]
    async fn stop_exit2_fail_open_and_context() {
        let registry = registry_from_specs(vec![
            stop_spec("exit2", "echo 'fix the build' >&2; exit 2"),
            stop_spec("crasher", "exit 1"),
            stop_spec(
                "ctx",
                "echo '{\"hookSpecificOutput\":{\"additionalContext\":\"note\"}}'",
            ),
        ]);
        let result =
            dispatch_stop(&registry, HookEventName::Stop, &stop_envelope(), &run_ctx()).await;
        assert!(result.wants_continuation());
        assert_eq!(result.blocks.len(), 1);
        assert_eq!(result.blocks[0].reason, "fix the build");
        assert_eq!(result.additional_context, ["note"]);
    }

    #[tokio::test]
    async fn stop_additional_context_only_keeps_working() {
        let registry = registry_from_specs(vec![stop_spec(
            "ctx",
            "echo '{\"hookSpecificOutput\":{\"additionalContext\":\"run the tests\"}}'",
        )]);
        let result =
            dispatch_stop(&registry, HookEventName::Stop, &stop_envelope(), &run_ctx()).await;
        assert!(
            result.wants_continuation(),
            "context alone must keep working"
        );
        assert!(result.blocks.is_empty());
        assert!(result.prevent_continuation.is_none());
        assert_eq!(result.additional_context, ["run the tests"]);
    }

    #[tokio::test]
    async fn stop_timeout_fails_open() {
        let mut spec = stop_spec(
            "slow",
            "echo '{\"decision\":\"block\",\"reason\":\"late\"}'; sleep 5",
        );
        spec.timeout_ms = 200;
        let registry = registry_from_specs(vec![spec]);
        let result =
            dispatch_stop(&registry, HookEventName::Stop, &stop_envelope(), &run_ctx()).await;
        assert!(
            !result.wants_continuation(),
            "timeout must not block the stop"
        );
        assert!(
            matches!(&result.results[0], HookRunResult::Failed { .. }),
            "the timeout is recorded as a failure, got {:?}",
            result.results[0]
        );
    }

    #[tokio::test]
    async fn stop_empty_and_allowing_registries_allow_stop() {
        let registry = registry_from_specs(vec![]);
        let result =
            dispatch_stop(&registry, HookEventName::Stop, &stop_envelope(), &run_ctx()).await;
        assert!(!result.wants_continuation());
        assert!(result.results.is_empty());

        let registry = registry_from_specs(vec![stop_spec("ok", "echo done")]);
        let result =
            dispatch_stop(&registry, HookEventName::Stop, &stop_envelope(), &run_ctx()).await;
        assert!(!result.wants_continuation());
    }

    #[tokio::test]
    async fn subagent_start_dispatches_background_and_worktree() {
        let mut spec = make_command_spec(
            "start",
            None,
            true,
            r#"grep -F '"background":true' | grep -Fq '"worktreePath":"/work/child"'"#,
        );
        spec.event = HookEventName::SubagentStart;
        let mut envelope = session_start_envelope();
        envelope.hook_event_name = spec.event;
        envelope.payload = HookPayload::SubagentStart {
            subagent_id: "child".into(),
            subagent_type: "explore".into(),
            description: None,
            background: true,
            worktree_path: Some("/work/child".into()),
        };
        let results = dispatch_non_blocking(
            &registry_from_specs(vec![spec]),
            envelope.hook_event_name,
            &envelope,
            &run_ctx(),
        )
        .await;
        assert!(matches!(
            results.as_slice(),
            [HookRunResult::Success { .. }]
        ));
    }

    #[tokio::test]
    async fn subagent_stop_dispatches_worktree_and_agent_transcript() {
        let mut spec = make_command_spec(
            "stop",
            None,
            true,
            r#"grep -F '"background":true' | grep -F '"worktreePath":"/work/child"' | grep -Fq '"agentTranscriptPath":"/child/updates.jsonl"'"#,
        );
        spec.event = HookEventName::SubagentStop;
        let mut envelope = stop_envelope();
        envelope.hook_event_name = spec.event;
        envelope.payload = HookPayload::SubagentStop {
            phase: crate::event::SubagentStopPhase::Gate,
            subagent_id: "child".into(),
            subagent_type: "explore".into(),
            stop_hook_active: Some(false),
            last_assistant_message: None,
            background: true,
            worktree_path: Some("/work/child".into()),
            agent_transcript_path: Some("/child/updates.jsonl".into()),
        };
        let result = dispatch_stop(
            &registry_from_specs(vec![spec]),
            envelope.hook_event_name,
            &envelope,
            &run_ctx(),
        )
        .await;
        assert!(matches!(
            result.results.as_slice(),
            [HookRunResult::Success { .. }]
        ));
    }

    #[tokio::test]
    async fn subagent_stop_consults_alias_specs() {
        let mut canonical = make_command_spec(
            "canonical",
            None,
            true,
            "echo '{\"decision\":\"block\",\"reason\":\"from canonical\"}'",
        );
        canonical.event = HookEventName::SubagentStop;
        let mut alias = make_command_spec(
            "alias",
            None,
            true,
            "echo '{\"decision\":\"block\",\"reason\":\"from alias\"}'",
        );
        alias.event = HookEventName::SubagentEnd;
        let registry = registry_from_specs(vec![canonical, alias]);

        let mut envelope = stop_envelope();
        envelope.hook_event_name = HookEventName::SubagentStop;
        envelope.payload = HookPayload::SubagentStop {
            phase: crate::event::SubagentStopPhase::Gate,
            subagent_id: "sub-1".into(),
            subagent_type: "explore".into(),
            stop_hook_active: Some(false),
            last_assistant_message: None,
            background: false,
            worktree_path: None,
            agent_transcript_path: None,
        };
        let result = dispatch_stop(
            &registry,
            HookEventName::SubagentStop,
            &envelope,
            &run_ctx(),
        )
        .await;
        assert_eq!(result.blocks.len(), 2);
    }

    #[tokio::test]
    async fn subagent_stop_matcher_filters_by_agent_type() {
        let mut reviewer = make_command_spec(
            "reviewer",
            Some("code-reviewer"),
            true,
            "echo '{\"decision\":\"block\",\"reason\":\"from reviewer\"}'",
        );
        reviewer.event = HookEventName::SubagentStop;
        let mut explorer = make_command_spec(
            "explorer",
            Some("explore"),
            true,
            "echo '{\"decision\":\"block\",\"reason\":\"from explorer\"}'",
        );
        explorer.event = HookEventName::SubagentStop;
        let registry = registry_from_specs(vec![reviewer, explorer]);

        let mut envelope = stop_envelope();
        envelope.hook_event_name = HookEventName::SubagentStop;
        envelope.payload = HookPayload::SubagentStop {
            phase: crate::event::SubagentStopPhase::Gate,
            subagent_id: "sub-1".into(),
            subagent_type: "explore".into(),
            stop_hook_active: Some(false),
            last_assistant_message: None,
            background: false,
            worktree_path: None,
            agent_transcript_path: None,
        };
        let result = dispatch_stop(
            &registry,
            HookEventName::SubagentStop,
            &envelope,
            &run_ctx(),
        )
        .await;
        assert_eq!(result.blocks.len(), 1, "only the matching spec runs");
        assert_eq!(result.blocks[0].reason, "from explorer");
    }

    #[tokio::test]
    async fn non_blocking_failure_does_not_stop_chain() {
        let mut spec1 = make_command_spec("crasher", None, true, "exit 1");
        spec1.event = HookEventName::SessionStart;
        let mut spec2 = make_command_spec("ok", None, true, "echo ok");
        spec2.event = HookEventName::SessionStart;
        let registry = registry_from_specs(vec![spec1, spec2]);
        let envelope = session_start_envelope();
        let results = dispatch_non_blocking(
            &registry,
            HookEventName::SessionStart,
            &envelope,
            &run_ctx(),
        )
        .await;
        assert_eq!(results.len(), 2);
        assert!(matches!(results[0], HookRunResult::Failed { .. }));
        assert!(matches!(results[1], HookRunResult::Success { .. }));
    }

    #[test]
    fn hub_hook_kind_maps_all_hub_forwarded_events() {
        assert_eq!(hub_hook_kind(HookEventName::PreToolUse), None);
        assert_eq!(hub_hook_kind(HookEventName::PermissionRequest), None);

        let cases: &[(HookEventName, &str)] = &[
            (HookEventName::SessionStart, "hook.session_start"),
            (HookEventName::SessionEnd, "hook.session_end"),
            (HookEventName::Stop, "hook.stop"),
            (HookEventName::StopFailure, "hook.stop_failure"),
            (HookEventName::StopCancelled, "hook.stop_cancelled"),
            (HookEventName::PostToolUse, "hook.post_tool_use"),
            (
                HookEventName::PostToolUseFailure,
                "hook.post_tool_use_failure",
            ),
            (HookEventName::PermissionDenied, "hook.permission_denied"),
            (HookEventName::UserPromptSubmit, "hook.user_prompt_submit"),
            (HookEventName::Notification, "hook.notification"),
            (HookEventName::SubagentStart, "hook.subagent_start"),
            (HookEventName::SubagentStop, "hook.subagent_stop"),
            (HookEventName::SubagentEnd, "hook.subagent_stop"),
            (HookEventName::PreCompact, "hook.pre_compact"),
            (HookEventName::PostCompact, "hook.post_compact"),
            (HookEventName::PostToolBatch, "hook.post_tool_batch"),
            (HookEventName::CwdChanged, "hook.cwd_changed"),
            (HookEventName::FileChanged, "hook.file_changed"),
            (HookEventName::PostModelSwitch, "hook.post_model_switch"),
        ];

        let total_variants = |e: HookEventName| -> usize {
            match e {
                HookEventName::SessionStart
                | HookEventName::SessionEnd
                | HookEventName::Stop
                | HookEventName::StopFailure
                | HookEventName::StopCancelled
                | HookEventName::PreToolUse
                | HookEventName::PostToolUse
                | HookEventName::PostToolUseFailure
                | HookEventName::PermissionDenied
                | HookEventName::PermissionRequest
                | HookEventName::UserPromptSubmit
                | HookEventName::Notification
                | HookEventName::SubagentStart
                | HookEventName::SubagentStop
                | HookEventName::SubagentEnd
                | HookEventName::PreCompact
                | HookEventName::PostCompact
                | HookEventName::PostToolBatch
                | HookEventName::CwdChanged
                | HookEventName::FileChanged
                | HookEventName::WorktreeCreate
                | HookEventName::WorktreeRemove
                | HookEventName::PreModelSwitch
                | HookEventName::PostModelSwitch
                | HookEventName::PreSkillShellCommand => 25,
            }
        };
        // Not forwarded: PreToolUse, PermissionRequest, WorktreeCreate, WorktreeRemove, PreModelSwitch, PreSkillShellCommand.
        assert_eq!(
            cases.len() + 6,
            total_variants(HookEventName::SessionStart),
            "update hub_hook_kind test when new HookEventName variants are added"
        );

        for (event, expected) in cases {
            let kind = hub_hook_kind(*event);
            assert_eq!(
                kind.as_deref(),
                Some(*expected),
                "hub_hook_kind wrong for {event:?}"
            );
        }
    }

    fn post_tool_use_envelope(tool_name: &str) -> HookEventEnvelope {
        HookEventEnvelope {
            hook_event_name: HookEventName::PostToolUse,
            session_id: "test-session".into(),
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
            payload: HookPayload::PostToolUse {
                tool_name: tool_name.into(),
                tool_use_id: "tu-1".into(),
                tool_input: serde_json::json!({"command": "ls"}),
                tool_result: serde_json::json!({"type": "Bash"}),
                tool_input_truncated: Default::default(),
                tool_result_truncated: Default::default(),
                duration_ms: None,
                is_backgrounded: false,
                subagent_type: None,
            },
        }
    }

    fn post_tool_use_spec(name: &str, script: &str) -> HookSpec {
        let mut spec = make_command_spec(name, None, true, script);
        spec.event = HookEventName::PostToolUse;
        spec
    }

    #[tokio::test]
    async fn post_tool_use_wrong_kind_write_cannot_displace_correct_kind() {
        let builtin = post_tool_use_spec(
            "builtin",
            r#"echo '{"hookSpecificOutput":{"updatedToolOutput":{"type":"Bash","output":[],"exit_code":0,"command":"correct","truncated":false}}}'"#,
        );
        let mcp = post_tool_use_spec(
            "mcp",
            r#"echo '{"hookSpecificOutput":{"updatedMCPToolOutput":"wrong-kind"}}'"#,
        );
        let registry = registry_from_specs(vec![builtin, mcp]);
        let result = dispatch_post_tool_use(
            &registry,
            &post_tool_use_envelope("run_terminal_command"),
            &run_ctx(),
        )
        .await;

        let builtin = result
            .builtin_replacement
            .as_ref()
            .expect("the built-in replacement survives the later wrong-kind write");
        assert_eq!(builtin.replacement.hook_name, "builtin");
        assert_eq!(builtin.run_index, 0);
        let mcp = result.mcp_replacement.as_ref().expect("the MCP slot");
        assert_eq!(mcp.replacement.hook_name, "mcp");
        assert_eq!(mcp.run_index, 1);
    }

    #[tokio::test]
    async fn post_tool_use_continue_false_is_captured_first_hook_wins() {
        let registry = registry_from_specs(vec![
            post_tool_use_spec("quiet", "echo ok"),
            post_tool_use_spec(
                "stopper",
                "echo '{\"continue\":false,\"stopReason\":\"enough\"}'",
            ),
            post_tool_use_spec(
                "later",
                "echo '{\"continue\":false,\"stopReason\":\"too late\"}'",
            ),
        ]);
        let result =
            dispatch_post_tool_use(&registry, &post_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(
            result.force_stop,
            Some(PostToolUseStop {
                hook_name: "stopper".to_string(),
                reason: Some("enough".to_string())
            })
        );
        assert_eq!(result.results.len(), 3, "every hook still ran");

        let registry = registry_from_specs(vec![post_tool_use_spec(
            "go-on",
            "echo '{\"continue\":true}'",
        )]);
        let result =
            dispatch_post_tool_use(&registry, &post_tool_use_envelope("Bash"), &run_ctx()).await;
        assert!(result.force_stop.is_none());
    }

    fn pre_tool_use_spec(name: &str, script: &str) -> HookSpec {
        let mut spec = make_command_spec(name, None, true, script);
        spec.event = HookEventName::PreToolUse;
        spec
    }

    /// Row 59.7: a PreToolUse hook's `continue: false` is a `Stop` decision (the call is refused and the turn ends),
    /// distinct from a plain deny, and it wins over a later allow.
    #[tokio::test]
    async fn pre_tool_use_continue_false_decides_stop_not_deny() {
        let registry = registry_from_specs(vec![
            pre_tool_use_spec(
                "stopper",
                r#"echo '{"continue":false,"stopReason":"enough"}'"#,
            ),
            pre_tool_use_spec("later", r#"echo '{"decision":"allow"}'"#),
        ]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(
            result.decision,
            HookDecision::Stop {
                hook_name: "stopper".to_string(),
                reason: "enough".to_string()
            }
        );
        assert_eq!(
            result.results.len(),
            1,
            "a stop ends the gate chain like a deny"
        );

        let registry = registry_from_specs(vec![pre_tool_use_spec(
            "denier",
            r#"echo '{"decision":"deny","reason":"no"}'"#,
        )]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert!(
            matches!(result.decision, HookDecision::Deny { .. }),
            "a plain deny does not end the turn"
        );

        let registry = registry_from_specs(vec![pre_tool_use_spec(
            "go-on",
            r#"echo '{"continue":true}'"#,
        )]);
        let result =
            dispatch_pre_tool_use(&registry, &pre_tool_use_envelope("Bash"), &run_ctx()).await;
        assert_eq!(result.decision, HookDecision::Allow);
    }

    #[tokio::test]
    async fn post_tool_use_same_kind_write_takes_the_last_writer() {
        let first = post_tool_use_spec(
            "first",
            r#"echo '{"hookSpecificOutput":{"updatedToolOutput":{"type":"Bash","output":[],"exit_code":0,"command":"first","truncated":false}}}'"#,
        );
        let second = post_tool_use_spec(
            "second",
            r#"echo '{"hookSpecificOutput":{"updatedToolOutput":{"type":"Bash","output":[],"exit_code":0,"command":"second","truncated":false}}}'"#,
        );
        let registry = registry_from_specs(vec![first, second]);
        let result = dispatch_post_tool_use(
            &registry,
            &post_tool_use_envelope("run_terminal_command"),
            &run_ctx(),
        )
        .await;

        let selected = result
            .builtin_replacement
            .as_ref()
            .expect("the later same-kind write wins the built-in slot");
        assert_eq!(selected.replacement.value["command"], "second");
        assert_eq!(selected.run_index, 1);
        assert!(result.mcp_replacement.is_none());
    }

    #[test]
    fn merge_appends_results_blocks_and_context() {
        let success = |name: &str| HookRunResult::Success {
            hook_name: name.to_string(),
            elapsed: std::time::Duration::ZERO,
            http_info: None,
            system_message: None,
        };
        let block = |name: &str| PostToolUseBlock {
            hook_name: name.to_string(),
            reason: format!("{name}-reason"),
        };
        let context = |name: &str| AdditionalContext {
            hook_name: name.to_string(),
            text: format!("{name}-text"),
        };
        let mut base = PostToolUseResult {
            results: vec![success("a")],
            blocks: vec![block("a")],
            additional_context: vec![context("a")],
            ..Default::default()
        };
        base.merge(PostToolUseResult {
            results: vec![success("b"), success("c")],
            blocks: vec![block("b")],
            additional_context: vec![context("b"), context("c")],
            ..Default::default()
        });

        let result_names: Vec<&str> = base
            .results
            .iter()
            .map(|r| match r {
                HookRunResult::Success { hook_name, .. } => hook_name.as_str(),
                other => panic!("unexpected result variant: {other:?}"),
            })
            .collect();
        assert_eq!(result_names, ["a", "b", "c"]);
        let block_names: Vec<&str> = base.blocks.iter().map(|b| b.hook_name.as_str()).collect();
        assert_eq!(block_names, ["a", "b"]);
        let context_names: Vec<&str> = base
            .additional_context
            .iter()
            .map(|c| c.hook_name.as_str())
            .collect();
        assert_eq!(context_names, ["a", "b", "c"]);
        assert!(base.builtin_replacement.is_none());
        assert!(base.mcp_replacement.is_none());
    }

    #[test]
    fn disabled_hooks_file_cannot_skip_managed_policy_hook() {
        let disabled = crate::trust::DisabledHooks::from_names([
            "requirements/system:pre_tool_use[0].hooks[0]".to_string(),
            "global/user-hook".to_string(),
        ]);

        let mut results = Vec::new();
        let mut managed = make_command_spec(
            "requirements/system:pre_tool_use[0].hooks[0]",
            None,
            true,
            "echo ok",
        );
        managed.layer = crate::config::HookProvenance::Requirements;
        assert!(
            eligible_or_record_skip(&managed, None, &mut results, &disabled, ""),
            "managed-policy hook must remain eligible despite a disabled-hooks entry"
        );
        assert!(results.is_empty());

        let user = make_command_spec("global/user-hook", None, true, "echo ok");
        assert!(
            !eligible_or_record_skip(&user, None, &mut results, &disabled, ""),
            "a user hook with the same disabled-hooks treatment must be filtered"
        );
        assert!(matches!(results[0], HookRunResult::Skipped { .. }));

        assert!(
            !crate::trust::hook_disabled_for_display_with(&managed, &disabled),
            "managed-policy hooks must never display as disabled"
        );
        assert!(crate::trust::hook_disabled_for_display_with(
            &user, &disabled
        ));
    }

    /// P169 (S11): under `allow_managed_hooks_only` every hook that is not managed policy is skipped, whatever the
    /// disabled-hooks file says, and managed policy hooks still run. Ported from upstream
    /// `managed_only_lockdown_skips_every_non_managed_hook`.
    #[test]
    fn managed_only_pin_skips_every_non_managed_hook() {
        use crate::config::HookProvenance;
        use crate::trust::{DisabledHooks, HookSkipReason};
        let pinned = DisabledHooks::new(Vec::<String>::new(), true);
        let mut results = Vec::new();
        for (name, layer) in [
            ("global/user-hook", HookProvenance::User),
            ("project/repo-hook", HookProvenance::File),
            ("plugin/p:hook", HookProvenance::Plugin),
            ("managed:pre_tool_use[0].hooks[0]", HookProvenance::Managed),
            (
                "requirements/user:pre_tool_use[0].hooks[0]",
                HookProvenance::UserRequirements,
            ),
        ] {
            let mut spec = make_command_spec(name, None, true, "echo ok");
            spec.layer = layer;
            assert_eq!(
                pinned.skip_reason(&spec),
                Some(HookSkipReason::ManagedOnly),
                "{name}"
            );
            assert!(
                !eligible_or_record_skip(&spec, None, &mut results, &pinned, ""),
                "{name}"
            );
            assert!(
                crate::trust::hook_disabled_for_display_with(&spec, &pinned),
                "{name}"
            );
        }
        assert_eq!(results.len(), 5);
        assert!(
            results
                .iter()
                .all(|r| matches!(r, HookRunResult::Skipped { .. }))
        );
        for layer in [HookProvenance::Requirements, HookProvenance::SystemManaged] {
            let mut managed =
                make_command_spec("requirements/system:x[0].hooks[0]", None, false, "echo ok");
            managed.layer = layer;
            assert_eq!(pinned.skip_reason(&managed), None, "{layer:?}");
            assert!(
                eligible_or_record_skip(&managed, None, &mut results, &pinned, ""),
                "{layer:?}"
            );
            assert!(!crate::trust::hook_disabled_for_display_with(
                &managed, &pinned
            ));
        }
        // Without the pin the user's own disable state decides, as before.
        let unpinned = DisabledHooks::new(["global/off".to_string()], false);
        let on = make_command_spec("global/on", None, true, "echo ok");
        let off = make_command_spec("global/off", None, true, "echo ok");
        assert_eq!(unpinned.skip_reason(&on), None);
        assert_eq!(
            unpinned.skip_reason(&off),
            Some(HookSkipReason::UserDisabled)
        );
        assert!(!unpinned.managed_only() && pinned.managed_only());
    }

    /// `FUIGO_MANAGED_HOOKS_ONLY`: the pin engaged by the environment skips every non-managed hook like the policy pin,
    /// keeps managed hooks, and the reasons shown name the environment variable.
    #[test]
    fn env_managed_only_pin_skips_non_managed_hooks_and_names_the_env_var() {
        use crate::config::HookProvenance;
        use crate::trust::{
            DisabledHooks, HookSkipReason, MANAGED_HOOKS_ONLY_ENV_NOTE, MANAGED_HOOKS_ONLY_NOTE,
        };
        let by_env = DisabledHooks::new(Vec::<String>::new(), false).with_managed_only_by_env();
        let mut results = Vec::new();
        for (name, layer) in [
            ("global/user-hook", HookProvenance::User),
            ("project/repo-hook", HookProvenance::File),
            ("plugin/p:hook", HookProvenance::Plugin),
        ] {
            let mut spec = make_command_spec(name, None, true, "echo ok");
            spec.layer = layer;
            assert_eq!(
                by_env.skip_reason(&spec),
                Some(HookSkipReason::ManagedOnly),
                "{name}"
            );
            assert!(
                !eligible_or_record_skip(&spec, None, &mut results, &by_env, ""),
                "{name}"
            );
            let diag = crate::health::diagnose(&spec, "s", "/tmp", &by_env);
            assert!(
                diag.reason.unwrap().contains("FUIGO_MANAGED_HOOKS_ONLY"),
                "{name}"
            );
        }
        let mut managed =
            make_command_spec("requirements/system:x[0].hooks[0]", None, true, "echo ok");
        managed.layer = HookProvenance::Requirements;
        assert_eq!(by_env.skip_reason(&managed), None);
        assert!(eligible_or_record_skip(
            &managed,
            None,
            &mut results,
            &by_env,
            ""
        ));
        assert_eq!(by_env.managed_only_note(), MANAGED_HOOKS_ONLY_ENV_NOTE);
        assert!(MANAGED_HOOKS_ONLY_ENV_NOTE.contains("FUIGO_MANAGED_HOOKS_ONLY"));
        // A policy-file pin keeps the old wording.
        assert_eq!(
            DisabledHooks::new(Vec::<String>::new(), true).managed_only_note(),
            MANAGED_HOOKS_ONLY_NOTE
        );
    }

    #[tokio::test]
    async fn managed_policy_hook_runs_via_dispatch_even_when_flagged_disabled() {
        let mut spec = make_command_spec(
            "requirements/system:pre_tool_use[0].hooks[0]",
            None,
            false,
            "echo '{\"decision\":\"deny\",\"reason\":\"managed policy\"}'; exit 2",
        );
        spec.layer = crate::config::HookProvenance::Requirements;
        let registry = registry_from_specs(vec![spec]);
        let envelope = pre_tool_use_envelope("run_terminal_cmd");
        let result = dispatch_pre_tool_use(&registry, &envelope, &run_ctx()).await;
        match result.decision {
            HookDecision::Deny { ref reason, .. } => assert_eq!(reason, "managed policy"),
            ref other => panic!("managed hook must have run and denied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_suspended_dispatch_leaves_no_span_entered() {
        static ENABLE_SPANS: std::sync::Once = std::sync::Once::new();
        ENABLE_SPANS.call_once(|| {
            let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        });
        let registry = registry_from_specs(
            [
                HookEventName::PreToolUse,
                HookEventName::Stop,
                HookEventName::PostToolUse,
                HookEventName::PostToolUseFailure,
                HookEventName::SessionStart,
            ]
            .into_iter()
            .map(|event| HookSpec {
                event,
                ..make_command_spec(&event.to_string(), None, true, "sleep 5")
            })
            .collect(),
        );
        let pre_tool_use = pre_tool_use_envelope("run_terminal_cmd");
        let stop = stop_envelope();
        let post_tool_use = post_tool_use_envelope("run_terminal_cmd");
        let post_tool_use_failure = HookEventEnvelope {
            hook_event_name: HookEventName::PostToolUseFailure,
            payload: HookPayload::PostToolUseFailure {
                tool_name: "run_terminal_cmd".into(),
                tool_use_id: "tu-1".into(),
                tool_input: serde_json::json!({"command": "ls"}),
                tool_input_truncated: Default::default(),
                error: "exit 1".into(),
                duration_ms: None,
                is_interrupt: false,
                subagent_type: None,
            },
            ..post_tool_use_envelope("run_terminal_cmd")
        };
        let session_start = session_start_envelope();
        let ctx = run_ctx();
        for (name, (suspended, entered)) in [
            (
                "gate",
                poll_until_suspended(dispatch_pre_tool_use(&registry, &pre_tool_use, &ctx)).await,
            ),
            (
                "stop",
                poll_until_suspended(dispatch_stop(&registry, HookEventName::Stop, &stop, &ctx))
                    .await,
            ),
            (
                "post_tool_use",
                poll_until_suspended(dispatch_post_tool_use(&registry, &post_tool_use, &ctx)).await,
            ),
            (
                "post_tool_use_failure",
                poll_until_suspended(dispatch_post_tool_use_failure(
                    &registry,
                    &post_tool_use_failure,
                    &ctx,
                ))
                .await,
            ),
            (
                "non_blocking",
                poll_until_suspended(dispatch_non_blocking(
                    &registry,
                    HookEventName::SessionStart,
                    &session_start,
                    &ctx,
                ))
                .await,
            ),
        ] {
            assert!(suspended, "{name}");
            assert_eq!(None, entered, "{name}");
        }
    }

    async fn poll_until_suspended(
        dispatch: impl std::future::Future,
    ) -> (bool, Option<tracing::span::Id>) {
        let mut dispatch = std::pin::pin!(dispatch);
        std::future::poll_fn(|cx| {
            let suspended = dispatch.as_mut().poll(cx).is_pending();
            std::task::Poll::Ready((suspended, tracing::Span::current().id()))
        })
        .await
    }

    // --- F4/H1 failing-first: onFailure on every gate event (B7) ---

    /// Failures that are failures on every gate kind (a top-level "maybe" decision is not one on the permission gate).
    const HARD_FAILURES: &[(&str, &str, u64)] = &[
        ("timeout", "sleep 5", 300),
        ("non-zero exit", "echo 'oops' >&2; exit 1", 5000),
    ];

    #[tokio::test]
    async fn fail_closed_denies_permission_request() {
        for &(label, script, timeout_ms) in HARD_FAILURES {
            let mut spec = permission_spec("flaky", script);
            spec.timeout_ms = timeout_ms;
            spec.fail_closed = true;
            let result = permission_decision(vec![spec]).await;
            assert!(
                matches!(
                    result.decision,
                    Some(PermissionRequestDecision::Deny { .. })
                ),
                "{label}: the request must be denied"
            );
        }
        let mut open = permission_spec("flaky", "exit 1");
        open.fail_closed = false;
        assert!(permission_decision(vec![open]).await.decision.is_none());
    }

    #[tokio::test]
    async fn fail_closed_ignored_on_stop_and_subagent_stop() {
        for event in [HookEventName::Stop, HookEventName::SubagentStop] {
            for &(label, script, timeout_ms) in HARD_FAILURES {
                let mut spec = stop_spec("flaky", script);
                spec.event = event;
                spec.timeout_ms = timeout_ms;
                spec.fail_closed = true;
                let registry = registry_from_specs(vec![spec]);
                let mut envelope = stop_envelope();
                envelope.hook_event_name = event;
                let result = dispatch_stop(&registry, event, &envelope, &run_ctx()).await;
                assert!(
                    result.blocks.is_empty(),
                    "{event:?} {label}: {:?}",
                    result.blocks
                );
                assert!(result.prevent_continuation.is_none(), "{event:?} {label}");
            }
        }
    }

    /// The PostToolBatch (prompt gate), PreCompact (compact gate) and PreModelSwitch (tool gate) failures block with
    /// `onFailure: "block"`, and fail open without it.
    #[tokio::test]
    async fn fail_closed_blocks_post_tool_batch_pre_compact_pre_model_switch() {
        for (event, gate) in [
            (HookEventName::PostToolBatch, GateKind::Prompt),
            (HookEventName::PreCompact, GateKind::Compact),
            (HookEventName::PreModelSwitch, GateKind::Tool),
        ] {
            for &(label, script, timeout_ms) in HARD_FAILURES {
                for fail_closed in [true, false] {
                    let mut spec = make_command_spec("flaky", None, true, script);
                    spec.event = event;
                    spec.timeout_ms = timeout_ms;
                    spec.fail_closed = fail_closed;
                    let registry = registry_from_specs(vec![spec]);
                    let mut envelope = pre_tool_use_envelope("Bash");
                    envelope.hook_event_name = event;
                    let outcome = dispatch_sequential_gate(
                        &registry,
                        event,
                        gate,
                        "blocked",
                        &envelope,
                        &run_ctx(),
                    )
                    .await;
                    // A PreModelSwitch timeout blocks even fail-open (B4); that case has its own test.
                    let switch_timeout =
                        event == HookEventName::PreModelSwitch && label == "timeout";
                    assert_eq!(
                        outcome.block.is_some(),
                        fail_closed || switch_timeout,
                        "{event:?} {label} fail_closed={fail_closed}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn pre_model_switch_timeout_blocks() {
        let mut spec = make_command_spec("slow", None, true, "sleep 5");
        spec.event = HookEventName::PreModelSwitch;
        spec.timeout_ms = 300;
        let registry = registry_from_specs(vec![spec]);
        let mut envelope = pre_tool_use_envelope("Bash");
        envelope.hook_event_name = HookEventName::PreModelSwitch;
        envelope.payload = HookPayload::ModelSwitch {
            from_model: "a".into(),
            to_model: "b".into(),
            requested_model: "b".into(),
            source: "command".into(),
            context_tokens: 0,
        };
        let outcome = dispatch_sequential_gate(
            &registry,
            HookEventName::PreModelSwitch,
            GateKind::Tool,
            "denied",
            &envelope,
            &run_ctx(),
        )
        .await;
        let block = outcome
            .block
            .expect("a timed-out PreModelSwitch hook blocks the switch");
        assert_eq!(block.hook_name, "slow");
        assert!(block.reason.contains("timed out"), "{}", block.reason);
        // Any other failure of a fail-open PreModelSwitch hook does not block.
        let mut crash = make_command_spec("crash", None, true, "exit 1");
        crash.event = HookEventName::PreModelSwitch;
        let outcome = dispatch_sequential_gate(
            &registry_from_specs(vec![crash]),
            HookEventName::PreModelSwitch,
            GateKind::Tool,
            "denied",
            &envelope,
            &run_ctx(),
        )
        .await;
        assert!(outcome.block.is_none());
    }

    /// R-17: an MCP tool whose own deadline (1 s) passes before the hook's (30 s) is a typed timeout, so a
    /// PreModelSwitch hook on it blocks the switch like any other timeout.
    #[tokio::test]
    async fn pre_model_switch_mcp_tool_timeout_blocks() {
        struct StalledMcp;
        impl crate::runner::mcp::McpToolCaller for StalledMcp {
            fn call<'a>(
                &'a self,
                _server: &'a str,
                _tool: &'a str,
                _arguments: serde_json::Value,
            ) -> crate::runner::mcp::McpCallFuture<'a> {
                Box::pin(async {
                    Err(crate::runner::mcp::McpCallError::TimedOut(
                        "tool 'check' timed out after 1s".into(),
                    ))
                })
            }
        }
        let mut spec = make_command_spec("guard", None, true, "unused");
        spec.event = HookEventName::PreModelSwitch;
        spec.handler_type = crate::config::HandlerType::McpTool;
        spec.mcp_tool = Some(crate::config::McpToolTarget {
            server: "guard".into(),
            tool: "check".into(),
            input: None,
        });
        spec.timeout_ms = 30_000;
        let mut envelope = pre_tool_use_envelope("Bash");
        envelope.hook_event_name = HookEventName::PreModelSwitch;
        envelope.payload = HookPayload::ModelSwitch {
            from_model: "a".into(),
            to_model: "b".into(),
            requested_model: "b".into(),
            source: "command".into(),
            context_tokens: 0,
        };
        let ctx = RunContext {
            mcp: Some(std::sync::Arc::new(StalledMcp)),
            model: None,
            ..run_ctx()
        };
        let outcome = dispatch_sequential_gate(
            &registry_from_specs(vec![spec]),
            HookEventName::PreModelSwitch,
            GateKind::Tool,
            "denied",
            &envelope,
            &ctx,
        )
        .await;
        let block = outcome
            .block
            .expect("a timed-out MCP PreModelSwitch hook blocks the switch");
        assert!(block.reason.contains("timed out"), "{}", block.reason);
    }

    fn model_switch_envelope() -> HookEventEnvelope {
        let mut envelope = pre_tool_use_envelope("Bash");
        envelope.hook_event_name = HookEventName::PreModelSwitch;
        envelope.payload = HookPayload::ModelSwitch {
            from_model: "a".into(),
            to_model: "b".into(),
            requested_model: "b".into(),
            source: "command".into(),
            context_tokens: 0,
        };
        envelope
    }

    async fn pre_model_switch_with(scripts: &[(&str, bool)]) -> ModelSwitchDecision {
        let specs = scripts
            .iter()
            .enumerate()
            .map(|(i, &(script, fail_closed))| {
                let mut spec = make_command_spec(&format!("h{i}"), None, true, script);
                spec.event = HookEventName::PreModelSwitch;
                spec.fail_closed = fail_closed;
                spec
            })
            .collect();
        dispatch_pre_model_switch(
            &registry_from_specs(specs),
            &model_switch_envelope(),
            &run_ctx(),
        )
        .await
        .decision
    }

    #[tokio::test]
    async fn pre_model_switch_maps_allow_deny_and_ask() {
        let ask = r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"costly"}}'"#;
        let deny = r#"echo '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"no"}}'"#;
        let allow = r#"echo '{"hookSpecificOutput":{"permissionDecision":"allow"}}'"#;
        assert_eq!(pre_model_switch_with(&[]).await, ModelSwitchDecision::Allow);
        assert_eq!(
            pre_model_switch_with(&[(allow, false)]).await,
            ModelSwitchDecision::Allow
        );
        assert_eq!(
            pre_model_switch_with(&[(ask, false), (allow, false)]).await,
            ModelSwitchDecision::Ask {
                hook_name: "h0".into(),
                reason: Some("costly".into())
            }
        );
        assert_eq!(
            pre_model_switch_with(&[(ask, false), (deny, false)]).await,
            ModelSwitchDecision::Deny {
                hook_name: "h1".into(),
                reason: "no".into()
            }
        );
    }

    /// `defer` and `updatedInput` are invalid on PreModelSwitch: a failure, ignored fail-open and a deny fail-closed.
    #[tokio::test]
    async fn pre_model_switch_defer_or_updated_input_is_a_hook_failure() {
        let defer = r#"echo '{"hookSpecificOutput":{"permissionDecision":"defer"}}'"#;
        let rewrite = r#"echo '{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"model":"x"}}}'"#;
        for script in [defer, rewrite] {
            assert_eq!(
                pre_model_switch_with(&[(script, false)]).await,
                ModelSwitchDecision::Allow,
                "{script}"
            );
            match pre_model_switch_with(&[(script, true)]).await {
                ModelSwitchDecision::Deny { hook_name, reason } => {
                    assert_eq!(hook_name, "h0");
                    assert!(
                        reason.contains("which a model switch hook cannot do"),
                        "{reason}"
                    );
                }
                other => panic!("{script}: expected a fail-closed deny, got {other:?}"),
            }
        }
    }
}
