//! Parent/subagent boundary: every parent-side lifecycle call site, in order.
//!
//! 1. `MvpAgent::start_subagent_coordinator` (parent thread, in `mvp_agent`) hands the event receiver and concurrency limit here.
//!    `subagent_coordinator_task` builds the coordinator future (living in `fuigo-tools`).
//! 2. `ShellChildRunner::run` (parent thread) gathers what a child needs from the parent via `MvpAgent::try_build_subagent_spawn_context`.
//!    That is the parent-to-child snapshot, built by the owner in `mvp_agent`.
//!    It then runs the spawn work on the worker pool (`worker_runtime()`, built on first use).
//! 3. `run_shell_child` (worker pool, in `handle_request.rs`) prepares the child (toolset, optional worktree, context).
//!    It starts the child on its own thread via `spawn_session_on_thread`.
//! 4. `on_completed` then `present_child_completion` (worker pool): reports the child finished, persists the result, and may wake the parent.
//!
//! Stage timings are recorded in `subagent_spawn::SubagentSpawnPhase`.
use super::ShellCompletionData;
use crate::agent::mvp_agent::{LocalRef, MvpAgent};
use crate::extensions::notification::{SessionNotification, SessionUpdate};
use crate::session::SessionCommand;
use agent_client_protocol as acp;
use fuigo_acp_lib::AcpAgentGatewaySender as GatewaySender;
pub(crate) use fuigo_tools::implementations::fuigo_build::task::coordinator::{
    self, ChildCompletion, ChildRunOutput, StartedChild,
};
use fuigo_tools::implementations::fuigo_build::task::types::{SubagentRequest, SubagentResult};
use futures::future::LocalBoxFuture;
use tokio::sync::mpsc;
/// Floor keeps the pool responsive when `available_parallelism` is tiny.
const MIN_WORKER_THREADS: usize = 2;
/// Four suffice for 32 children (each runs on its own OS thread); `FUIGO_SUBAGENT_WORKER_THREADS` overrides.
const MAX_WORKER_THREADS: usize = 4;
/// Pool for the per-child pipeline: a dedicated multi-thread runtime so concurrent subagents run in parallel.
/// It sits off the user-facing session's `LocalSet`.
pub(crate) fn worker_runtime() -> Result<&'static tokio::runtime::Handle, std::io::Error> {
    static WORKER: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    static INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if let Some(runtime) = WORKER.get() {
        return Ok(runtime.handle());
    }
    let _guard = INIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(runtime) = WORKER.get() {
        return Ok(runtime.handle());
    }
    let runtime = build_worker_runtime()?;
    Ok(WORKER.get_or_init(|| runtime).handle())
}
fn build_worker_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let workers = std::env::var("FUIGO_SUBAGENT_WORKER_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(MAX_WORKER_THREADS)
                .clamp(MIN_WORKER_THREADS, MAX_WORKER_THREADS)
        });
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(workers)
        .thread_name("subagent-worker");
    fuigo_tty_utils::runtime::apply_blocking_pool(builder.enable_all()).build()
}
struct ShellChildRunner<'a> {
    agent_ref: LocalRef<'a, MvpAgent>,
    /// Owned: panics are logged, coordinator teardown aborts stragglers.
    presentations: std::cell::RefCell<Vec<tokio_util::task::AbortOnDropHandle<()>>>,
}
pub(crate) fn subagent_coordinator_channel() -> (
    fuigo_tools::implementations::fuigo_build::task::backend::SubagentCoordinatorSender,
    coordinator::SubagentCoordinatorReceiver,
) {
    coordinator::SubagentCoordinator::<ShellChildRunner<'static>>::channel()
}
/// Resumes worker panics into the coordinator's `catch_unwind` (`finish_panicked_child`); the handle aborts on drop.
pub(crate) async fn join_worker_task<T>(task: tokio::task::JoinHandle<T>) -> T {
    let mut task = tokio_util::task::AbortOnDropHandle::new(task);
    match (&mut task).await {
        Ok(output) => output,
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(_) => unreachable!("worker runtime is never shut down"),
    }
}
impl<'a> coordinator::ChildRunner for ShellChildRunner<'a> {
    type Control = crate::agent::subagent::ShellChildRuntime;
    type CompletionData = crate::agent::subagent::ShellCompletionData;
    type RunFuture = LocalBoxFuture<'a, coordinator::ChildRunOutput<Self::CompletionData>>;
    type ValidateFuture = LocalBoxFuture<
        'a,
        fuigo_tools::implementations::fuigo_build::task::types::SubagentValidateTypeOutcome,
    >;
    type DescribeFuture = LocalBoxFuture<
        'a,
        fuigo_tools::implementations::fuigo_build::task::types::SubagentDescribeOutcome,
    >;
    fn run(&self, run: coordinator::ChildRunRequest<Self::Control>) -> Self::RunFuture {
        // Freeze ownership before queue/runtime awaits. A late queued child may
        // not borrow a new prompt's grant from the same parent session.
        let execution_parent = run
            .request
            .parent_prompt_id
            .as_deref()
            .and_then(|prompt_id| {
                crate::session::execution_state::Execution::for_prompt(
                    &run.request.parent_session_id,
                    prompt_id,
                )
            });
        let execution_required = fuigo_sampler::execution_budget::process_budget()
            .map_or(true, |budget| budget.is_some());
        let agent_ref = self.agent_ref.clone();
        Box::pin(async move {
            let this = agent_ref.get();
            let parent_sid = run.request.parent_session_id.clone();
            let Some(mut ctx) = this.try_build_subagent_spawn_context(&parent_sid) else {
                tracing::warn!(
                    parent_session_id = %parent_sid,
                    subagent_id = %run.request.id,
                    "Spawn for unknown or evicted parent session"
                );
                return coordinator::ChildRunOutput {
                    result: fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                        success: false,
                        error: Some(
                            "Parent session not found (evicted or torn down); cannot spawn subagent."
                                .to_owned(),
                        ),
                        subagent_id: run.request.id.clone(),
                        child_session_id: run.request.id,
                        ..Default::default()
                    },
                    completion_data: Default::default(),
                    snapshot_ref: None,
                };
            };
            if execution_required && execution_parent.is_none() {
                return coordinator::ChildRunOutput {
                    result: fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                        success: false,
                        error: Some("Parent execution grant is absent or stale; child was not dispatched.".into()),
                        subagent_id: run.request.id.clone(), child_session_id: run.request.id,
                        ..Default::default()
                    }, completion_data: Default::default(), snapshot_ref: None,
                };
            }
            ctx.execution_parent = execution_parent;
            let parent_handle = {
                let parent_sid = acp::SessionId::new(parent_sid);
                this.resident_handle(&parent_sid)
            };
            if let Some(handle) = parent_handle {
                let (pool, hooks, mut definitions) = tokio::join!(
                    handle.snapshot_mcp_pool(),
                    handle.snapshot_client_hooks(),
                    handle.snapshot_tool_definitions()
                );
                ctx.parent_mcp_pool = pool;
                ctx.client_hooks = hooks;
                super::strip_ask_user_question_tool(&mut definitions);
                super::strip_workflow_tool(&mut definitions);
                ctx.parent_tool_definitions = (!definitions.is_empty()).then_some(definitions);
            }
            let gateway = this.gateway.clone();
            let handle = match crate::agent::subagent::worker_runtime() {
                Ok(handle) => handle,
                Err(err) => {
                    tracing::error!(
                        subagent_id = %run.request.id,
                        error = %err,
                        "subagent worker runtime failed to build"
                    );
                    return coordinator::ChildRunOutput {
                        result:
                            fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                                success: false,
                                error: Some(format!(
                                    "Failed to start the subagent worker runtime: {err}"
                                )),
                                subagent_id: run.request.id.clone(),
                                child_session_id: run.request.id,
                                ..Default::default()
                            },
                        completion_data: Default::default(),
                        snapshot_ref: None,
                    };
                }
            };
            let child = crate::agent::subagent::run_shell_child(run, ctx, gateway);
            let agent = tokio::runtime::Handle::current();
            join_worker_task(
                handle.spawn(crate::session::worktree::AGENT_RUNTIME.scope(agent, child)),
            )
            .await
        })
    }
    fn validate_type(
        &self,
        subagent_type: String,
        parent_session_id: String,
    ) -> Self::ValidateFuture {
        let agent_ref = self.agent_ref.clone();
        Box::pin(async move {
            let this = agent_ref.get();
            let ctx = this.build_subagent_validation_context(&parent_session_id);
            crate::agent::subagent::validate_subagent_type(&subagent_type, &ctx)
        })
    }
    fn describe_type(
        &self,
        subagent_type: String,
        harness_agent_type: Option<String>,
        parent_session_id: String,
    ) -> Self::DescribeFuture {
        let agent_ref = self.agent_ref.clone();
        Box::pin(async move {
            let this = agent_ref.get();
            match this.try_build_subagent_spawn_context(&parent_session_id) {
                Some(ctx) => crate::agent::subagent::describe_subagent_type(
                    &subagent_type,
                    harness_agent_type.as_deref(),
                    &ctx,
                ),
                None => {
                    tracing::warn!(
                        parent_session_id,
                        subagent_type,
                        "DescribeType for unknown/evicted parent session, replying Unavailable",
                    );
                    fuigo_tools::implementations::fuigo_build::task::types::SubagentDescribeOutcome::Unavailable
                }
            }
        })
    }
    /// `handle_request` resumes a spawn whose `resume_from` is its own id in
    /// place (same session dir, no copy), so a completed child can be woken.
    fn supports_wake(&self) -> bool {
        true
    }

    fn on_completed(&self, completion: coordinator::ChildCompletion<Self::CompletionData>) {
        let gateway = self.agent_ref.get().gateway.clone();
        let will_wake = will_wake_for(&completion);
        let reservations = completion
            .completion_data
            .task_completion_reservations
            .clone();
        if will_wake && let Some(reservations) = &reservations {
            reservations.reserve(completion.request.id.clone());
        }
        let subagent_id = completion.request.id.clone();
        let present = move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                present_child_completion(completion, &gateway, will_wake)
            }))
            .is_err()
            {
                if will_wake && let Some(reservations) = &reservations {
                    reservations.release(&subagent_id);
                }
                tracing::error!(subagent_id, "subagent completion presentation panicked");
            }
        };
        match worker_runtime() {
            Ok(handle) => {
                let task = handle.spawn(async move { present() });
                let mut tasks = self.presentations.borrow_mut();
                tasks.retain(|t| !t.is_finished());
                tasks.push(tokio_util::task::AbortOnDropHandle::new(task));
            }
            Err(_) => present(),
        }
    }
    fn running_count_changed(&self, running: usize) {
        self.agent_ref
            .get()
            .activity
            .subagent_gauge()
            .store(running, std::sync::atomic::Ordering::Relaxed);
    }
    fn persisted_output_ref(&self, completion_data: &Self::CompletionData) -> Option<String> {
        completion_data
            .persisted_output_dir()
            .map(|path| path.to_string_lossy().into_owned())
    }
    fn load_persisted_output(&self, reference: &str) -> Option<std::sync::Arc<str>> {
        crate::agent::subagent::read_subagent_output(std::path::Path::new(reference))
            .map(std::sync::Arc::from)
    }
}
/// Coordinator limit sink; the coordinator cannot link telemetry directly.
fn log_limit_notice(notice: coordinator::SubagentLimitNotice) {
    use coordinator::{LimitedSpawnOrigin, SubagentLimitDecision};
    use fuigo_telemetry::events::{SubagentLimitDisposition, SubagentLimitHit, SubagentOwnerKind};
    let (disposition, limit) = match notice.decision {
        SubagentLimitDecision::QueuedAtConcurrentLimit { limit } => {
            (SubagentLimitDisposition::Queued, limit as u64)
        }
        SubagentLimitDecision::RejectedAtConcurrentLimit { limit } => {
            (SubagentLimitDisposition::Failed, limit as u64)
        }
    };
    fuigo_telemetry::session_ctx::log_event(SubagentLimitHit::session_concurrent(
        notice.parent_session_id,
        disposition,
        limit,
        u32::try_from(notice.running).unwrap_or(u32::MAX),
        u32::try_from(notice.queue_depth).unwrap_or(u32::MAX),
        match notice.origin {
            LimitedSpawnOrigin::SchedulerLoop => SubagentOwnerKind::SchedulerLoop,
            LimitedSpawnOrigin::Task => SubagentOwnerKind::Task,
        },
    ));
}
/// The shared subagent coordinator actor, for the agent to spawn bound to itself (`MvpAgent::spawn_bound`).
/// Builds the `ShellChildRunner`, attaches the limit sink, and returns the `SubagentCoordinator` draining `rx`.
/// Coordinator/runner construction lives here in the boundary module.
/// `MvpAgent::start_subagent_coordinator` owns the parent state (the event receiver and concurrency limits) it feeds in.
pub(crate) fn subagent_coordinator_task<'a>(
    agent_ref: LocalRef<'a, MvpAgent>,
    rx: coordinator::SubagentCoordinatorReceiver,
    limits: fuigo_tools::implementations::fuigo_build::task::admission::SubagentLimits,
) -> impl std::future::Future<Output = ()> + 'a {
    let runner = ShellChildRunner {
        agent_ref,
        presentations: Default::default(),
    };
    let limit_sink: coordinator::SubagentLimitSink = std::sync::Arc::new(log_limit_notice);
    let config = coordinator::CoordinatorConfig {
        foreground_budget:
            fuigo_tools::implementations::fuigo_build::task::backend::env_duration_or(
                "FUIGO_SUBAGENT_AWAIT_BUDGET_MS",
                std::time::Duration::from_secs(600),
            ),
        limits,
        limit_sink: Some(limit_sink),
        buffer_completions: true,
        // Stays `None` on purpose. This cap is per BUFFERED SUMMARY and would
        // fire even for a toolset with no polling tool, where the between-turn
        // reminder is the model's only copy of the child's output. The
        // aggregate the audit flagged — an unbounded 256-entry batch at
        // `INLINE_SUBAGENT_OUTPUT_BYTES` each — is bounded one layer up
        // instead, by `BETWEEN_TURN_INLINE_OUTPUT_BYTES` in
        // `fuigo_tools::reminders::task_completion::format_between_turn_completions`,
        // which applies only where a `get_task_output` pointer exists to
        // recover the rest.
        buffered_completion_output_cap: None,
    };
    coordinator::SubagentCoordinator::from_channel(rx, runner, config).run()
}
/// Whether this completion will inject an auto-wake prompt; decided (and the reservation taken) on the coordinator thread in `on_completed`.
pub(crate) fn will_wake_for(completion: &ChildCompletion<ShellCompletionData>) -> bool {
    should_auto_wake_subagent(AutoWakeInputs::from_completion(completion))
        && completion.disposition.should_surface
}
/// The scope of the run that completed. Read from its request, not looked up by subagent id: a wake may have rebound the id
/// by the time the completion is presented.
fn completed_run_scope(request: &SubagentRequest) -> crate::session::prompt_scope::PromptScope {
    crate::session::prompt_scope::subagent_run_scope(
        &request.parent_session_id,
        request.parent_prompt_id.as_deref(),
        request.runtime_overrides.origin_prompt_id.as_deref(),
    )
}
pub(crate) fn present_child_completion(
    completion: ChildCompletion<ShellCompletionData>,
    gateway: &GatewaySender,
    will_wake: bool,
) {
    let ChildCompletion {
        request,
        result,
        completion_data,
        disposition: _,
    } = completion;
    if completion_data.spawned_notification_emitted || request.run_in_background {
        emit_scoped_subagent_notification(
            gateway,
            &request.parent_session_id,
            SessionUpdate::SubagentFinished {
                subagent_id: request.id.clone(),
                child_session_id: result.child_session_id.clone(),
                status: result.status().to_owned(),
                error: result.error.clone(),
                tool_calls: result.tool_calls,
                turns: result.turns,
                duration_ms: result.duration_ms,
                tokens_used: completion_data.telemetry_tokens,
                output: result.success.then(|| result.output.to_string()),
                will_wake,
            },
            completion_data.parent_cmd_tx.as_ref(),
            Some(completed_run_scope(&request)),
        );
    }
    if will_wake {
        inject_subagent_completed_prompt(InjectParams {
            subagent_id: &request.id,
            result: &result,
            request: &request,
            task_completion_reservations: &completion_data.task_completion_reservations,
            parent_cmd_tx: completion_data.parent_cmd_tx.as_ref(),
            task_output_tool_name: &completion_data.task_output_tool_name,
            scheduler_delete_tool_name: completion_data.scheduler_delete_tool_name.as_deref(),
            scheduler_create_tool_name: completion_data.scheduler_create_tool_name.as_deref(),
            synthetic_trace_tx: &completion_data.synthetic_trace_tx,
            goal_loop_active: &completion_data.goal_loop_active,
        });
    }
}
/// Inputs to the auto-wake gate, one field per suppression reason.
#[derive(Clone, Copy)]
pub(crate) struct AutoWakeInputs {
    pub run_in_background: bool,
    pub cancelled: bool,
    pub auto_wake_enabled: bool,
    pub block_waited: bool,
    pub explicitly_killed: bool,
    pub goal_loop_active: bool,
    pub parent_channel_open: bool,
}
impl AutoWakeInputs {
    pub(crate) fn from_completion(completion: &ChildCompletion<ShellCompletionData>) -> Self {
        Self {
            run_in_background: completion.disposition.backgrounded,
            cancelled: completion.result.cancelled,
            auto_wake_enabled: completion.completion_data.auto_wake_enabled,
            block_waited: completion.disposition.waiter_delivered,
            explicitly_killed: completion.disposition.explicitly_killed,
            goal_loop_active: completion
                .completion_data
                .goal_loop_active
                .load(std::sync::atomic::Ordering::Relaxed),
            parent_channel_open: completion
                .completion_data
                .parent_cmd_tx
                .as_ref()
                .is_some_and(|tx| !tx.is_closed()),
        }
    }
}
/// Auto-wake gate.
/// `parent_channel_open` folds the inject's no-channel bail into the decision, so a stamped `will_wake` never promises a wake the inject won't do.
/// `cancelled` never wakes: the Ctrl+C race can background a foreground child moments before its cancel lands.
/// Waking would prompt the model right after the user stopped everything.
pub(crate) fn should_auto_wake_subagent(inputs: AutoWakeInputs) -> bool {
    inputs.run_in_background
        && !inputs.cancelled
        && inputs.auto_wake_enabled
        && !inputs.block_waited
        && !inputs.explicitly_killed
        && !inputs.goal_loop_active
        && inputs.parent_channel_open
}
/// Inputs to [`inject_subagent_completed_prompt`], grouped so the call site names each field (mirrors [`AutoWakeInputs`]).
pub(crate) struct InjectParams<'a> {
    pub subagent_id: &'a str,
    pub result: &'a SubagentResult,
    pub request: &'a SubagentRequest,
    pub task_completion_reservations:
        &'a Option<fuigo_tools::reminders::task_completion::TaskCompletionReservations>,
    pub parent_cmd_tx: Option<&'a mpsc::UnboundedSender<SessionCommand>>,
    pub task_output_tool_name: &'a str,
    pub scheduler_delete_tool_name: Option<&'a str>,
    pub scheduler_create_tool_name: Option<&'a str>,
    pub synthetic_trace_tx:
        &'a Option<mpsc::UnboundedSender<crate::upload::turn::SyntheticTurnTraceRequest>>,
    pub goal_loop_active: &'a std::sync::atomic::AtomicBool,
}
/// Inject the auto-wake synthetic prompt for a completed background subagent.
pub(crate) fn inject_subagent_completed_prompt(params: InjectParams) {
    let InjectParams {
        subagent_id,
        result,
        request,
        task_completion_reservations,
        parent_cmd_tx,
        task_output_tool_name,
        scheduler_delete_tool_name,
        scheduler_create_tool_name,
        synthetic_trace_tx,
        goal_loop_active,
    } = params;
    if goal_loop_active.load(std::sync::atomic::Ordering::Relaxed) {
        if let Some(reservations) = task_completion_reservations {
            reservations.release(subagent_id);
        }
        return;
    }
    let Some(cmd_tx) = parent_cmd_tx else {
        if let Some(reservations) = task_completion_reservations {
            reservations.release(subagent_id);
        }
        return;
    };
    let summary =
        fuigo_tools::implementations::fuigo_build::task::completion_summary(request, result);
    let message = fuigo_tools::reminders::task_completion::format_subagent_completion(
        &summary,
        Some(task_output_tool_name),
        scheduler_delete_tool_name,
        scheduler_create_tool_name,
    );
    let wrapped = fuigo_tools::reminders::wrap_reminder(&message);
    let prompt_id = format!("subagent-completed-{subagent_id}");
    let before_rx = if synthetic_trace_tx.is_some() {
        let (before_tx, before_rx) = tokio::sync::oneshot::channel();
        let _ = cmd_tx.send(SessionCommand::CopyFile {
            respond_to: before_tx,
        });
        Some(before_rx)
    } else {
        None
    };
    let (respond_to, completion_rx) = tokio::sync::oneshot::channel();
    let prompt_blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(wrapped))];
    if cmd_tx
        .send(SessionCommand::Prompt {
            peer_terminal: None,
            prompt_id: prompt_id.clone(),
            prompt_blocks,
            prompt_mode: crate::session::plan_mode::PromptMode::Agent,
            artifact_upload_ctx: None,
            client_identifier: None,
            screen_mode: None,
            verbatim: true,
            traceparent: None,
            json_schema: None,
            send_now: false,
            admission: None,
            origin: crate::session::PromptOrigin::SubagentCompleted {
                subagent_id: subagent_id.to_string(),
                origin_prompt_id: completed_run_scope(request).origin_prompt_id,
            },
            tool_overrides_update: None,
            respond_to,
            prompt_admitted: None,
            persist_ack: None,
            parsed_prompt_tx: None,
        })
        .is_err()
    {
        if let Some(reservations) = task_completion_reservations {
            reservations.release(subagent_id);
        }
        return;
    }
    if let Some(trace_tx) = synthetic_trace_tx {
        let _ = trace_tx.send(crate::upload::turn::SyntheticTurnTraceRequest {
            session_id: acp::SessionId::new(request.parent_session_id.clone()),
            prompt_id,
            completion_rx,
            before_session_copy_rx: before_rx
                .expect("before_rx set when synthetic_trace_tx is Some"),
        });
    }
}
pub(crate) fn emit_subagent_notification(
    gateway: &GatewaySender,
    parent_session_id: &str,
    update: SessionUpdate,
    parent_cmd_tx: Option<&mpsc::UnboundedSender<SessionCommand>>,
) {
    // Prompt scope (1.0.48, WF-5): a subagent's frames carry the parent prompt bound at its spawn, whichever task sends
    // them; one not bound yet (its spawn notice, sent in the spawning turn) takes the sending task's scope at the gateway.
    let subagent_id = match &update {
        SessionUpdate::SubagentSpawned { subagent_id, .. }
        | SessionUpdate::SubagentProgress { subagent_id, .. }
        | SessionUpdate::SubagentFinished { subagent_id, .. } => Some(subagent_id.as_str()),
        _ => None,
    };
    let scope = subagent_id.and_then(|id| {
        crate::session::prompt_scope::registry_for_session(parent_session_id)?
            .scope_of(&crate::session::prompt_scope::subagent_work_id(id))
    });
    emit_scoped_subagent_notification(gateway, parent_session_id, update, parent_cmd_tx, scope);
}
fn emit_scoped_subagent_notification(
    gateway: &GatewaySender,
    parent_session_id: &str,
    mut update: SessionUpdate,
    parent_cmd_tx: Option<&mpsc::UnboundedSender<SessionCommand>>,
    scope: Option<crate::session::prompt_scope::PromptScope>,
) {
    // P70b display sink: this rail goes to the client and to the parent's `updates.jsonl` without passing through
    // the session's notification helpers. A child's failure text has credentials sent upstream replaced here.
    update.scrub_sent_credentials();
    let mut meta = None;
    crate::util::event_id::ensure_event_id_meta(parent_session_id, &mut meta);
    if let Some(scope) = scope {
        scope.stamp(meta.get_or_insert_with(Default::default));
    }
    let notification = SessionNotification {
        session_id: acp::SessionId::new(parent_session_id),
        update,
        meta: meta.map(serde_json::Value::Object),
    };
    if let Some(cmd_tx) = parent_cmd_tx {
        let _ = cmd_tx.send(SessionCommand::FuigoSessionNotification {
            notification: notification.clone(),
        });
    }
    let params = serde_json::to_value(&notification)
        .and_then(|v| serde_json::value::to_raw_value(&v))
        .ok();
    if let Some(params) = params {
        let ext_notification =
            acp::ExtNotification::new("fuigo/session_notification", params.into());
        gateway.forward_fire_and_forget(ext_notification);
    }
}

#[cfg(test)]
mod p70b_tests {
    use super::*;

    /// P70b: a child's failure text goes to the client on this rail without passing through the session's
    /// notification helpers; credentials sent upstream are replaced before it is forwarded.
    #[test]
    fn a_forwarded_subagent_failure_has_sent_credentials_replaced() {
        const CRED: &str = "p70b-subagent-cred-0123456789";
        fuigo_telemetry::sent_credentials::record(CRED);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gateway = GatewaySender::new(tx);
        emit_subagent_notification(
            &gateway,
            "parent-session",
            SessionUpdate::SubagentFinished {
                subagent_id: "sa-1".into(),
                child_session_id: "child-1".into(),
                status: "failed".into(),
                error: Some(format!("API error (status 400): bad key {CRED}")),
                tool_calls: 0,
                turns: 1,
                duration_ms: 3,
                tokens_used: 0,
                output: None,
                will_wake: false,
            },
            None,
        );
        let forwarded = format!("{:?}", rx.try_recv().expect("notification forwarded"));
        assert!(!forwarded.contains(CRED), "{forwarded}");
        assert!(forwarded.contains("bad key <redacted>"), "{forwarded}");
    }
}
