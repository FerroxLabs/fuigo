use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use fuigo_tools::implementations::fuigo_build::task::backend::{ChannelBackend, SubagentBackend};
use fuigo_tools::implementations::fuigo_build::task::types::{
    ChildGuard, ModelOverrideProvenance, RunKind, RunRef, SubagentCancelRequest,
    SubagentCancelTarget, SubagentEvent, SubagentOwner, SubagentRequest, SubagentRuntimeOverrides,
};
use fuigo_workflow::{AgentOpts, AgentResult, BudgetState, HostError, WorkflowHostRequest};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::notify::WorkflowNotifySender;
use super::schema_contract::{
    SCHEMA_CONTRACT_RETRIES, compile_contract_schema, contract_prompt, validate_contract_output,
};
use super::tracker::{WorkflowRunState, WorkflowTracker};

pub(crate) const WORKFLOW_MAX_AGENT_RUNS: u32 =
    (fuigo_workflow::MAX_AGENT_BUDGET as u32) * (SCHEMA_CONTRACT_RETRIES + 1);
pub(crate) const DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS: usize = 32;

/// The configured cap clamped to the machine's parallelism, so small hosts run fewer agents at once.
pub(crate) fn workflow_max_concurrent_agents(configured: usize) -> usize {
    workflow_max_concurrent_agents_from(
        configured,
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS),
    )
}

fn workflow_max_concurrent_agents_from(configured: usize, parallelism: usize) -> usize {
    let clamp = parallelism.max(2);
    let requested = configured.max(1);
    // Logged for the default too: a small host silently running fewer than the default agents per run would otherwise be invisible to operators
    if requested > clamp {
        tracing::info!(
            requested,
            clamped_to = clamp,
            "workflow agent concurrency clamped to machine parallelism"
        );
    }
    requested.min(clamp)
}
pub(crate) const WORKFLOW_MAX_SCRIPT_TELEMETRY_EVENTS: u32 = 64;
pub(crate) const WORKFLOW_MAX_SCRATCH_FILES: usize = 64;
pub(crate) const WORKFLOW_MAX_SCRATCH_FILE_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const WORKFLOW_MAX_SCRATCH_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const WORKFLOW_MAX_AGENT_PROMPT_BYTES: usize = 1024 * 1024;
const WORKFLOW_MAX_TEMPLATE_OUTPUT_BYTES: usize = 1024 * 1024;
const WORKFLOW_MAX_PHASE_BYTES: usize = 256;
const WORKFLOW_MAX_LOG_BYTES: usize = 4 * 1024;
const WORKFLOW_CHILD_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);
const WORKFLOW_MAX_SCRATCH_NAME_BYTES: usize = 255;
const SCRATCH_ARTIFACT_ROOT: &str = "scratch";

pub(crate) type TelemetryHook = Arc<dyn Fn(&str, &serde_json::Value, bool) + Send + Sync>;

/// Per-episode agent counters, reported on `WorkflowRunEnded`.
#[derive(Debug, Default)]
pub(crate) struct WorkflowAgentStats {
    pub peak_concurrent: AtomicU32,
    pub agents_failed: AtomicU32,
    pub slot_waits: AtomicU32,
    pub slot_wait_ms_total: AtomicU64,
    pub slot_wait_ms_max: AtomicU64,
}

pub(crate) struct WorkflowHostParams {
    pub limit: Arc<parking_lot::Mutex<Option<super::tracker::LimitPause>>>,
    pub resume: Option<(super::tracker::LimitPause, Option<String>)>,
    pub run_id: String,
    /// Agents this run keeps live at once; wider fan-outs queue in order.
    pub max_concurrent_agents: usize,
    pub cwd: PathBuf,
    pub scratch_dir: PathBuf,
    pub tracker: Arc<parking_lot::Mutex<WorkflowTracker>>,
    pub store: super::store::WorkflowRunStore,
    pub notify: WorkflowNotifySender,
    pub subagent_event_tx: mpsc::UnboundedSender<
        fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent,
    >,
    pub parent_session_id: String,
    /// Design A7: the launching turn's client prompt, carried to every agent the run spawns.
    pub origin_prompt_id: Option<String>,
    /// See [`super::tracker::WorkflowRunState::builtin`].
    pub builtin: Option<String>,
    pub effort: Option<fuigo_sampling_types::ReasoningEffort>,
    pub templates: std::collections::HashMap<String, String>,
    pub telemetry: TelemetryHook,
    pub stats: Arc<WorkflowAgentStats>,
    pub cancel: CancellationToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostDrainOutcome {
    Drained,
    TimedOut,
}

pub(crate) fn spawn_workflow_host_service(
    params: WorkflowHostParams,
    mut rx: mpsc::UnboundedReceiver<WorkflowHostRequest>,
) -> (
    tokio::task::JoinHandle<()>,
    oneshot::Receiver<HostDrainOutcome>,
) {
    let (drained_tx, drained_rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        let service = Arc::new(HostService {
            active_agents: AtomicU32::new(0),
            agent_runs: AtomicU32::new(0),
            script_telemetry_events: AtomicU32::new(0),
            scratch_io: tokio::sync::Mutex::new(()),
            agent_slots: tokio::sync::Semaphore::new(params.max_concurrent_agents.max(1)),
            params,
        });
        loop {
            let req = tokio::select! {
                req = rx.recv() => match req {
                    Some(req) => req,
                    None => break,
                },
                _ = service.params.cancel.cancelled() => {
                    while let Ok(req) = rx.try_recv() {
                        reply_cancelled(req);
                    }
                    break;
                }
            };
            service.clone().dispatch(req);
        }
        let drain_outcome = service.cancel_and_drain_children().await;
        let _ = drained_tx.send(drain_outcome);
    });
    (handle, drained_rx)
}

fn reply_cancelled(req: WorkflowHostRequest) {
    use WorkflowHostRequest as R;
    match req {
        R::ReserveAgentCalls { reply, .. } | R::ReleaseAgentCalls { reply, .. } => {
            let _ = reply.send(Err(HostError::Cancelled));
        }
        R::SpawnAgent { reply, .. } => {
            let _ = reply.send(Err(HostError::Cancelled));
        }
        R::BudgetQuery { reply } => {
            let _ = reply.send(Err(HostError::Cancelled));
        }
        R::RenderTemplate { reply, .. }
        | R::WriteScratchFile { reply, .. }
        | R::ReadScratchFile { reply, .. }
        | R::GitDiffSince { reply, .. } => {
            let _ = reply.send(Err(HostError::Cancelled));
        }
        R::Phase { .. } | R::Log { .. } | R::Telemetry { .. } => {}
    }
}

struct HostService {
    active_agents: AtomicU32,
    agent_runs: AtomicU32,
    script_telemetry_events: AtomicU32,
    scratch_io: tokio::sync::Mutex<()>,
    agent_slots: tokio::sync::Semaphore,
    params: WorkflowHostParams,
}

struct FinishOnce<'a> {
    host: &'a HostService,
    agent_id: String,
    finished: bool,
}

impl FinishOnce<'_> {
    fn finish(&mut self, state: &str, total_tokens: u64, total_duration: u64) {
        debug_assert!(!self.finished, "agent roster row finished twice");
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        if state == "failed" {
            // The roster is capped and survives resume, so failed rows cannot be counted from it; count here
            self.host
                .params
                .stats
                .agents_failed
                .fetch_add(1, Ordering::Relaxed);
        }
        self.host.params.tracker.lock().agent_finished(
            &self.host.params.run_id,
            &self.agent_id,
            state,
            total_tokens,
            total_duration,
        );
    }

    fn rebind(&mut self, new_agent_id: &str) {
        self.host.params.tracker.lock().rebind_agent_id(
            &self.host.params.run_id,
            &self.agent_id,
            new_agent_id,
        );
        self.agent_id = new_agent_id.to_string();
    }
}

impl HostService {
    fn dispatch(self: Arc<Self>, req: WorkflowHostRequest) {
        match req {
            WorkflowHostRequest::ReserveAgentCalls { count, reply } => {
                let reserved = self
                    .params
                    .tracker
                    .lock()
                    .reserve_agents(&self.params.run_id, count);
                let result = match reserved {
                    Ok(state) => {
                        if let Err(error) = self.params.store.persist_now(&state) {
                            self.params
                                .tracker
                                .lock()
                                .release_agents(&self.params.run_id, count);
                            Err(HostError::Failed(format!(
                                "workflow agent-budget reservation could not be persisted: {error}"
                            )))
                        } else {
                            Ok(())
                        }
                    }
                    Err((requested, maximum)) => {
                        Err(HostError::AgentCallQuotaExceeded { requested, maximum })
                    }
                };
                let _ = reply.send(result);
            }
            WorkflowHostRequest::ReleaseAgentCalls { count, reply } => {
                let released = self
                    .params
                    .tracker
                    .lock()
                    .release_agents(&self.params.run_id, count);
                let result = match released {
                    Some(state) => {
                        if let Err(error) = self.params.store.persist_now(&state) {
                            tracing::warn!(
                                run_id = %self.params.run_id,
                                %error,
                                "workflow agent-budget release not persisted; keeping in-memory release"
                            );
                        }
                        Ok(())
                    }
                    None => Err(HostError::Failed(format!(
                        "workflow run not found for agent-budget release: {}",
                        self.params.run_id
                    ))),
                };
                let _ = reply.send(result);
            }
            WorkflowHostRequest::SpawnAgent { seq, opts, reply } => {
                let svc = self.clone();
                tokio::spawn(async move {
                    let result = svc.spawn_agent(seq, opts).await;
                    let _ = reply.send(result);
                });
            }
            WorkflowHostRequest::Phase { title, replayed } => {
                if title.len() > WORKFLOW_MAX_PHASE_BYTES {
                    tracing::warn!(run_id = %self.params.run_id, "workflow phase title dropped: too large");
                    return;
                }
                let state = self
                    .params
                    .tracker
                    .lock()
                    .set_phase(&self.params.run_id, &title);
                if let Some(state) = state {
                    let elapsed = self.elapsed_ms();
                    let agents = self.active_agents.load(Ordering::Relaxed);
                    if replayed {
                        self.params.notify.emit_ephemeral(&state, elapsed, agents);
                    } else {
                        self.params.notify.emit(&state, elapsed, agents);
                    }
                }
            }
            WorkflowHostRequest::Log { message, replayed } => {
                if message.len() > WORKFLOW_MAX_LOG_BYTES {
                    tracing::warn!(run_id = %self.params.run_id, "workflow log dropped: too large");
                    return;
                }
                if !replayed {
                    tracing::info!(run_id = %self.params.run_id, "workflow log: {message}");
                    let state = self
                        .params
                        .tracker
                        .lock()
                        .log_message(&self.params.run_id, &message);
                    if let Some(state) = state {
                        let elapsed = self.elapsed_ms();
                        let agents = self.active_agents.load(Ordering::Relaxed);
                        self.params.notify.emit_ephemeral(&state, elapsed, agents);
                    }
                }
            }
            WorkflowHostRequest::Telemetry {
                name,
                fields,
                replayed,
            } => {
                if !replayed
                    && self.script_telemetry_events.fetch_add(1, Ordering::Relaxed)
                        < WORKFLOW_MAX_SCRIPT_TELEMETRY_EVENTS
                {
                    let host_fields = serde_json::json!({
                        "run_id": &self.params.run_id,
                        "script_event_name_bytes": name.len().min(64 * 1024),
                        "script_event_field_count": fields.as_object().map_or(0, serde_json::Map::len),
                    });
                    (self.params.telemetry)(
                        "workflow_script_event_suppressed",
                        &host_fields,
                        false,
                    );
                }
            }
            WorkflowHostRequest::BudgetQuery { reply } => {
                let _ = reply.send(Ok(self.budget_state()));
            }
            WorkflowHostRequest::RenderTemplate { name, vars, reply } => {
                let _ = reply.send(self.render_template(&name, &vars));
            }
            WorkflowHostRequest::WriteScratchFile {
                name,
                content,
                reply,
            } => {
                let svc = self.clone();
                tokio::spawn(async move {
                    let _ = reply.send(svc.write_scratch_file(&name, &content).await);
                });
            }
            WorkflowHostRequest::ReadScratchFile { name, reply } => {
                let svc = self.clone();
                tokio::spawn(async move {
                    let _ = reply.send(svc.read_scratch_file(&name).await);
                });
            }
            WorkflowHostRequest::GitDiffSince { commit, reply } => {
                let svc = self.clone();
                tokio::spawn(async move {
                    let _ = reply.send(svc.git_diff_since(&commit).await);
                });
            }
        }
    }

    fn budget_state(&self) -> BudgetState {
        let tracker = self.params.tracker.lock();
        let run = tracker.get(&self.params.run_id);
        let total = run.as_ref().and_then(|r| r.agent_budget);
        let spent = run.as_ref().map_or(0, |r| r.agents_used);
        BudgetState {
            total,
            spent,
            reserved: 0,
            remaining: total.map(|total| total.saturating_sub(spent)),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.params.tracker.lock().elapsed_ms(&self.params.run_id)
    }

    /// Take a run concurrency slot, reporting queue pressure and wait time.
    async fn acquire_agent_slot(&self) -> Result<tokio::sync::SemaphorePermit<'_>, HostError> {
        match self.agent_slots.try_acquire() {
            Ok(permit) if self.params.cancel.is_cancelled() => {
                drop(permit);
                Err(HostError::Cancelled)
            }
            Ok(permit) => Ok(permit),
            Err(tokio::sync::TryAcquireError::Closed) => {
                debug_assert!(false, "agent slot semaphore is never closed");
                Err(HostError::Cancelled)
            }
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                // During cancellation many spawns hit NoPermits at once; do not log that as queue pressure
                if self.params.cancel.is_cancelled() {
                    return Err(HostError::Cancelled);
                }
                fuigo_telemetry::session_ctx::log_event(
                    fuigo_telemetry::events::SubagentLimitHit::workflow_run_concurrent(
                        self.params.parent_session_id.clone(),
                        self.params.run_id.clone(),
                        self.params.max_concurrent_agents as u64,
                        // Slots in use; the active_agents counter lags spawn setup and is racy here
                        (self
                            .params
                            .max_concurrent_agents
                            .saturating_sub(self.agent_slots.available_permits()))
                            as u32,
                    ),
                );
                let wait_started_at = std::time::Instant::now();
                let permit = tokio::select! {
                    biased;
                    _ = self.params.cancel.cancelled() => return Err(HostError::Cancelled),
                    permit = self.agent_slots.acquire() => {
                        match permit {
                            Ok(permit) => permit,
                            Err(_closed) => {
                                debug_assert!(false, "agent slot semaphore is never closed");
                                return Err(HostError::Cancelled);
                            }
                        }
                    }
                };
                let waited_ms =
                    u64::try_from(wait_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                let stats = &self.params.stats;
                stats.slot_waits.fetch_add(1, Ordering::Relaxed);
                stats
                    .slot_wait_ms_total
                    .fetch_add(waited_ms, Ordering::Relaxed);
                stats
                    .slot_wait_ms_max
                    .fetch_max(waited_ms, Ordering::Relaxed);
                Ok(permit)
            }
        }
    }

    /// Waits for the durable write of a recorded `seq -> child` (design F1 §3.2). Awaited before every
    /// `backend.spawn`, so an acked entry precedes each dispatch; a failure means nothing was dispatched.
    async fn ack_dispatched(&self, state: &WorkflowRunState) -> Result<(), HostError> {
        self.params.store.persist_ack(state).await.map_err(|error| {
            HostError::NotDispatched(format!(
                "workflow agent dispatch record could not be persisted: {error}"
            ))
        })
    }

    async fn spawn_agent(&self, seq: u64, mut opts: AgentOpts) -> Result<AgentResult, HostError> {
        if self.params.cancel.is_cancelled() {
            return Err(HostError::Cancelled);
        }
        if opts.prompt.len() > WORKFLOW_MAX_AGENT_PROMPT_BYTES {
            return Err(HostError::Failed(format!(
                "agent prompt exceeds {WORKFLOW_MAX_AGENT_PROMPT_BYTES} bytes"
            )));
        }
        let previous = self.params.resume.as_ref();
        let failover = previous.filter(|(pause, target)| {
            pause.seq == seq && target.is_some() && opts.resume_from.is_some()
        });
        if let Some((_, target)) = failover {
            opts.model.clone_from(target);
        }
        if opts.fork_context && self.params.builtin.is_none() {
            return Err(HostError::Unsupported(
                "fork_context is restricted to built-in workflows".into(),
            ));
        }
        if opts.resume_from.is_some() {
            opts.fork_context = false;
        }

        if opts
            .label
            .as_ref()
            .is_some_and(|label| label.len() > WORKFLOW_MAX_PHASE_BYTES)
            || opts
                .phase
                .as_ref()
                .is_some_and(|phase| phase.len() > WORKFLOW_MAX_PHASE_BYTES)
        {
            return Err(HostError::Failed(
                "agent label and phase must each be at most 256 bytes".into(),
            ));
        }

        if opts.max_output_tokens.is_some() {
            tracing::debug!(
                run_id = %self.params.run_id,
                "agent max_output_tokens is deprecated and ignored; workflows budget logical agent calls"
            );
        }

        let reasoning_effort = opts
            .effort
            .as_deref()
            .map(|effort| {
                effort
                    .parse::<fuigo_sampling_types::ReasoningEffort>()
                    .map_err(|error| {
                        HostError::Failed(format!("invalid workflow agent effort: {error}"))
                    })
            })
            .transpose()?
            .or(self.params.effort);

        let id = uuid::Uuid::now_v7().to_string();
        let explicit_label = opts.label.clone();
        let capability_mode = match opts.capability_mode.as_deref() {
            None => None,
            Some(s) => Some(
                serde_json::from_value(serde_json::Value::String(s.to_string())).map_err(|_| {
                    HostError::Failed(format!(
                        "invalid capability_mode '{s}' (expected read-only, read-write, \
                             execute, or all)"
                    ))
                })?,
            ),
        };
        let isolation = opts
            .isolation_worktree
            .then_some(fuigo_tool_types::SubagentIsolationMode::Worktree);
        let subagent_type = opts
            .agent_type
            .clone()
            .unwrap_or_else(|| "general-purpose".to_string());

        let schema_validator = match &opts.output_schema {
            None => None,
            Some(schema) => Some(compile_contract_schema(schema).map_err(HostError::Failed)?),
        };
        let prompt = match &opts.output_schema {
            None => opts.prompt.clone(),
            Some(schema) => contract_prompt(&opts.prompt, schema),
        };

        // Acquire before the roster row so a waiting agent is not shown as running
        let _agent_slot = self.acquire_agent_slot().await?;

        let description = self.params.tracker.lock().agent_started(
            &self.params.run_id,
            crate::session::workflow::tracker::WorkflowAgentRow {
                agent_id: id.clone(),
                label: explicit_label.unwrap_or_default(),
                phase: opts.phase.clone(),
                model: opts.model.clone(),
                state: "running".to_string(),
                tokens_used: 0,
                duration_ms: 0,
            },
        );
        let mut row = FinishOnce {
            host: self,
            agent_id: id.clone(),
            finished: false,
        };
        let cancel_token = CancellationToken::new();
        let child_guard = match self.params.builtin.as_deref() {
            Some("best-of-n") | None if opts.isolation_worktree => Some(ChildGuard::StayInWorktree),
            Some("best-of-n" | "second-opinion") => Some(ChildGuard::ReadFiles),
            None if capability_mode == Some(fuigo_tool_types::SubagentCapabilityMode::ReadOnly) => {
                Some(ChildGuard::ReadFiles)
            }
            _ => None,
        };

        let spawn_once =
            |child_id: String, prompt: String, resume_from: Option<String>, fork_context: bool| {
                // A schema correction already resumes the approved model.
                let failover = failover.filter(|_| child_id == id);
                SubagentRequest {
                    id: child_id,
                    prompt,
                    description: description.clone(),
                    subagent_type: subagent_type.clone(),
                    parent_session_id: self.params.parent_session_id.clone(),
                    parent_prompt_id: None,
                    resume_from,
                    cwd: None,
                    runtime_overrides: SubagentRuntimeOverrides {
                        child_guard,
                        run: Some(RunRef::new(RunKind::Workflow, &self.params.run_id)),
                        model: opts.model.clone(),
                        reasoning_effort: reasoning_effort.map(|effort| effort.to_string()),
                        output_token_budget: None,
                        failover_from: failover.map(|(pause, _)| pause.hit.clone()),
                        model_override_provenance: if failover.is_some() {
                            ModelOverrideProvenance::LimitFailover
                        } else {
                            ModelOverrideProvenance::Tool
                        },
                        capability_mode,
                        isolation,
                        output_schema: None,
                        origin_prompt_id: self.params.origin_prompt_id.clone(),
                        ..Default::default()
                    },
                    run_in_background: false,
                    surface_completion: false,
                    await_to_completion: true,
                    fork_context,
                    owner: SubagentOwner::workflow(&self.params.run_id),
                    cancel_token: cancel_token.clone(),
                    tool_call_id: None,
                }
            };

        let mut attempts: u32 = 0;
        let mut total_tokens: u64 = 0;
        let mut total_duration: u64 = 0;
        let mut resume_child: Option<String> = opts.resume_from.clone();
        let mut next_prompt = prompt;
        let mut fork_context = opts.fork_context;

        let (result, output) = loop {
            attempts += 1;
            let run = self.agent_runs.fetch_add(1, Ordering::Relaxed);
            if run >= WORKFLOW_MAX_AGENT_RUNS {
                row.finish("failed", total_tokens, total_duration);
                return Err(HostError::Failed(format!(
                    "workflow agent-run quota exceeded (maximum {WORKFLOW_MAX_AGENT_RUNS})"
                )));
            }
            self.tick();
            let child_id = if attempts == 1 {
                id.clone()
            } else {
                let retry_id = uuid::Uuid::now_v7().to_string();
                row.rebind(&retry_id);
                retry_id
            };
            // Nothing to ack for a legacy run. The wait races the run's stop like every other host wait, so a
            // stalled write cannot wedge a pause (P38).
            let recorded =
                self.params
                    .tracker
                    .lock()
                    .record_dispatched(&self.params.run_id, seq, &child_id);
            let acked = match &recorded {
                None => Ok(()),
                Some((state, _)) => tokio::select! {
                    biased;
                    _ = self.params.cancel.cancelled() => Err(HostError::Cancelled),
                    acked = self.ack_dispatched(state) => acked,
                },
            };
            if let Err(error) = acked {
                // R-53: `NotDispatched` only when no attempt of this call ever dispatched. A contract retry or a
                // resumed child has an earlier acked child at this seq, so the call is an effect-bearing failure.
                let error = match error {
                    HostError::NotDispatched(message) if matches!(recorded, Some((_, Some(_)))) => {
                        HostError::Failed(message)
                    }
                    error => error,
                };
                // This attempt dispatched nothing: put the seq's record back as it was (R-12(a)).
                if let Some((_, previous)) = recorded {
                    self.params.tracker.lock().restore_dispatched(
                        &self.params.run_id,
                        seq,
                        previous,
                    );
                }
                let state = if matches!(error, HostError::Cancelled) {
                    "cancelled"
                } else {
                    "failed"
                };
                row.finish(state, total_tokens, total_duration);
                return Err(error);
            }
            let request = spawn_once(
                child_id.clone(),
                next_prompt.clone(),
                resume_child,
                fork_context,
            );

            let now_running = self.active_agents.fetch_add(1, Ordering::Relaxed) + 1;
            self.params
                .stats
                .peak_concurrent
                .fetch_max(now_running, Ordering::Relaxed);
            self.tick();

            let backend = ChannelBackend::new(self.params.subagent_event_tx.clone());
            let result_fut = backend.spawn(request, None);
            tokio::pin!(result_fut);
            let result = tokio::select! {
                result = &mut result_fut => result,
                _ = self.params.cancel.cancelled() => {
                    cancel_token.cancel();
                    self.active_agents.fetch_sub(1, Ordering::Relaxed);
                    row.finish("cancelled", total_tokens, total_duration);
                    return Err(HostError::Cancelled);
                }
            };
            self.active_agents.fetch_sub(1, Ordering::Relaxed);

            let Ok(result) = result else {
                row.finish("failed", total_tokens, total_duration);
                return Err(HostError::Failed(
                    "subagent coordinator channel closed before completion".into(),
                ));
            };
            total_tokens = total_tokens.saturating_add(result.total_tokens_used);
            total_duration += result.duration_ms;
            if self.params.cancel.is_cancelled() {
                row.finish("cancelled", total_tokens, total_duration);
                return Err(HostError::Cancelled);
            }

            let hit = if result.failover_refused
                && let Some((pause, _)) = failover
            {
                self.params.tracker.lock().restore_dispatched(
                    &self.params.run_id,
                    seq,
                    opts.resume_from.clone(),
                );
                Some(pause.hit.clone())
            } else {
                result.limit.clone().filter(|hit| {
                    hit.reset_at.is_some() || hit.kind == crate::sampling::LimitKind::Usage
                })
            };
            if let Some(hit) = hit {
                row.finish("paused", total_tokens, total_duration);
                let mut pause = super::tracker::LimitPause {
                    seq,
                    hit,
                    paused_at_ms: chrono::Utc::now().timestamp_millis(),
                    tried_failover: failover.is_some()
                        || previous.is_some_and(|(p, _)| p.seq == seq && p.tried_failover),
                    auto_resumes: previous.map_or(0, |(p, _)| p.auto_resumes + 1),
                    switch_refused: result.failover_refused,
                };
                let mut pending = self.params.limit.lock();
                if let Some(other) = pending.take() {
                    // One batch resumes together, at the last known reset or manually if any is unknown.
                    if other.hit.reset_at.is_none()
                        || (pause.hit.reset_at.is_some() && other.hit.reset_at > pause.hit.reset_at)
                    {
                        pause = other;
                    }
                    pause.tried_failover = true;
                }
                *pending = Some(pause);
                return Err(HostError::Limited);
            }
            if result.backgrounded {
                row.finish("failed", total_tokens, total_duration);
                self.tick();
                return Err(HostError::Failed(format!(
                    "subagent {child_id} was auto-backgrounded by the await budget; its result \
                     is not available to this run (engine bug — workflow spawns must await to \
                     completion)"
                )));
            }

            let Some(validator) = schema_validator.as_ref() else {
                let output = if result.success {
                    serde_json::Value::String(result.output.to_string())
                } else {
                    serde_json::Value::String(
                        result
                            .error
                            .clone()
                            .unwrap_or_else(|| result.output.to_string()),
                    )
                };
                break (result, output);
            };
            if !result.success {
                let output = serde_json::Value::String(
                    result
                        .error
                        .clone()
                        .unwrap_or_else(|| result.output.to_string()),
                );
                break (result, output);
            }

            match validate_contract_output(validator, &result.output) {
                Ok(value) => break (result, value),
                Err(err) if attempts <= SCHEMA_CONTRACT_RETRIES => {
                    resume_child = Some(result.child_session_id.clone());
                    fork_context = false;
                    next_prompt = format!(
                        "Your final message did not satisfy the output contract: {err}\n\
                         Reply with a single ```json fenced block containing one JSON \
                         value conforming to the schema from <output-contract>, and \
                         nothing else."
                    );
                    continue;
                }
                Err(err) => {
                    let mut result = result;
                    result.success = false;
                    let output = serde_json::Value::String(format!(
                        "structured output validation failed: {err}"
                    ));
                    break (result, output);
                }
            }
        };

        row.finish(
            if result.success { "done" } else { "failed" },
            total_tokens,
            total_duration,
        );
        self.tick();

        let worktree = result
            .worktree_path
            .clone()
            .filter(|_| opts.isolation_worktree);
        let diff_stat = match &worktree {
            Some(worktree) => worktree_diff_stat(&self.params.cwd, Path::new(worktree)).await,
            None => None,
        };

        Ok(AgentResult {
            agent_id: id,
            success: result.success,
            output,
            cancelled: result.cancelled,
            tokens_used: total_tokens,
            duration_ms: total_duration,
            worktree,
            diff_stat,
        })
    }

    fn tick(&self) {
        let state = self.params.tracker.lock().get(&self.params.run_id);
        if let Some(state) = state {
            self.params.notify.emit_ephemeral(
                &state,
                self.elapsed_ms(),
                self.active_agents.load(Ordering::Relaxed),
            );
        }
    }

    async fn cancel_and_drain_children(&self) -> HostDrainOutcome {
        let (respond_to, response) = oneshot::channel();
        if self
            .params
            .subagent_event_tx
            .send(SubagentEvent::Cancel(SubagentCancelRequest {
                parent_session_id: Some(self.params.parent_session_id.clone()),
                target: SubagentCancelTarget::WorkflowRunId(self.params.run_id.clone()),
                respond_to,
            }))
            .is_err()
        {
            tracing::warn!(run_id = %self.params.run_id, "workflow child cancellation channel closed");
            return HostDrainOutcome::TimedOut;
        }
        if matches!(
            tokio::time::timeout(WORKFLOW_CHILD_DRAIN_TIMEOUT, response).await,
            Ok(Ok(_))
        ) {
            HostDrainOutcome::Drained
        } else {
            tracing::warn!(
                run_id = %self.params.run_id,
                timeout_ms = WORKFLOW_CHILD_DRAIN_TIMEOUT.as_millis() as u64,
                "workflow child cancel/drain timed out"
            );
            HostDrainOutcome::TimedOut
        }
    }

    fn render_template(&self, name: &str, vars: &serde_json::Value) -> Result<String, HostError> {
        let template = self
            .params
            .templates
            .get(name)
            .ok_or_else(|| HostError::Failed(format!("unknown template: {name}")))?;
        let mut out = template.clone();
        if out.len() > WORKFLOW_MAX_TEMPLATE_OUTPUT_BYTES {
            return Err(HostError::Failed(format!(
                "template exceeds {WORKFLOW_MAX_TEMPLATE_OUTPUT_BYTES} bytes"
            )));
        }
        if let Some(map) = vars.as_object() {
            for (key, value) in map {
                let value = match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                out = out.replace(&format!("{{{key}}}"), &value);
                if out.len() > WORKFLOW_MAX_TEMPLATE_OUTPUT_BYTES {
                    return Err(HostError::Failed(format!(
                        "rendered template exceeds {WORKFLOW_MAX_TEMPLATE_OUTPUT_BYTES} bytes"
                    )));
                }
            }
        }
        Ok(out)
    }

    fn scratch_paths(&self, name: &str) -> Result<(PathBuf, String), HostError> {
        if name.len() > WORKFLOW_MAX_SCRATCH_NAME_BYTES {
            return Err(HostError::Failed(format!(
                "scratch file name exceeds {WORKFLOW_MAX_SCRATCH_NAME_BYTES} bytes"
            )));
        }
        let candidate = Path::new(name);
        let mut components = candidate.components();
        match (components.next(), components.next()) {
            (Some(std::path::Component::Normal(part)), None) if !part.is_empty() => {}
            _ => {
                return Err(HostError::Failed(format!(
                    "scratch file name must be a single relative path component, got: {name}"
                )));
            }
        }
        Ok((
            self.params.scratch_dir.join(name),
            format!("{SCRATCH_ARTIFACT_ROOT}/{name}"),
        ))
    }

    fn reject_symlink(path: &Path, what: &str) -> Result<(), HostError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => Err(HostError::Failed(format!(
                "{what} must not be a symlink: {}",
                path.display()
            ))),
            Ok(meta) if what == "scratch directory" && !meta.is_dir() => {
                Err(HostError::Failed(format!(
                    "scratch directory is not a real directory: {}",
                    path.display()
                )))
            }
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(HostError::Failed(format!("{what} metadata: {e}"))),
        }
    }

    fn scratch_usage(&self, replacing: &Path) -> Result<(usize, u64), HostError> {
        let entries = match std::fs::read_dir(&self.params.scratch_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
            Err(e) => return Err(HostError::Failed(format!("scratch dir listing: {e}"))),
        };
        let mut files = 0usize;
        let mut bytes = 0u64;
        for entry in entries {
            let entry = entry.map_err(|e| HostError::Failed(format!("scratch dir entry: {e}")))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| HostError::Failed(format!("scratch metadata: {e}")))?;
            if meta.file_type().is_symlink() {
                return Err(HostError::Failed(format!(
                    "scratch directory contains a symlink: {}",
                    path.display()
                )));
            }
            if meta.is_file() && path != replacing {
                files = files.saturating_add(1);
                bytes = bytes.saturating_add(meta.len());
            }
        }
        Ok((files, bytes))
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "session-less workflow run: scratch under the temp dir; with a session writer it goes through the writer, F5-C6; not inside a session folder"
    )]
    async fn write_scratch_file(&self, name: &str, content: &str) -> Result<String, HostError> {
        if content.len() > WORKFLOW_MAX_SCRATCH_FILE_BYTES {
            return Err(HostError::Failed(format!(
                "scratch file exceeds {WORKFLOW_MAX_SCRATCH_FILE_BYTES} byte limit"
            )));
        }
        let (path, artifact_path) = self.scratch_paths(name)?;
        let _io = self.scratch_io.lock().await;

        Self::reject_symlink(&self.params.scratch_dir, "scratch directory")?;
        // In a session folder the scratch is written through the session's writer (F5-C6). A session-less run's
        // scratch lives under the temp dir: not a session folder.
        let writer = self.params.store.writer().cloned();
        if let Some(writer) = writer.clone() {
            let dir = self.params.scratch_dir.clone();
            tokio::task::spawn_blocking(move || writer.create_dir_sync(writer.rel_of(&dir)?))
                .await
                .map_err(|e| HostError::Failed(format!("scratch dir: {e}")))?
                .map_err(|e| HostError::Failed(format!("scratch dir: {e}")))?;
        } else {
            tokio::fs::create_dir_all(&self.params.scratch_dir)
                .await
                .map_err(|e| HostError::Failed(format!("scratch dir: {e}")))?;
        }
        Self::reject_symlink(&self.params.scratch_dir, "scratch directory")?;
        Self::reject_symlink(&path, "scratch file")?;

        let (other_files, other_bytes) = self.scratch_usage(&path)?;
        let target_exists = std::fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink());
        let resulting_files = other_files.saturating_add(usize::from(!target_exists));
        let resulting_bytes = other_bytes.saturating_add(content.len() as u64);
        if resulting_files > WORKFLOW_MAX_SCRATCH_FILES {
            return Err(HostError::Failed(format!(
                "scratch file quota exceeded (maximum {WORKFLOW_MAX_SCRATCH_FILES})"
            )));
        }
        if resulting_bytes > WORKFLOW_MAX_SCRATCH_TOTAL_BYTES {
            return Err(HostError::Failed(format!(
                "scratch byte quota exceeded (maximum {WORKFLOW_MAX_SCRATCH_TOTAL_BYTES})"
            )));
        }

        let scratch_dir = self.params.scratch_dir.clone();
        let body = content.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || {
            use std::io::Write as _;
            if let Some(writer) = writer {
                Self::reject_symlink(&scratch_dir, "scratch directory")?;
                Self::reject_symlink(&path, "scratch file")?;
                let rel = writer
                    .rel_of(&path)
                    .map_err(|e| HostError::Failed(format!("scratch path: {e}")))?;
                return writer
                    .replace_atomic_sync(rel, &body)
                    .map_err(|e| HostError::Failed(format!("scratch atomic persist: {e}")));
            }
            let body = fuigo_secrets::at_rest::transform_owned(body);
            // at-rest: at-rest the writer-less scratch fallback writes the transformed bytes
            let mut tmp = tempfile::NamedTempFile::new_in(&scratch_dir)
                .map_err(|e| HostError::Failed(format!("scratch temp file: {e}")))?;
            Self::reject_symlink(&scratch_dir, "scratch directory")?;
            Self::reject_symlink(&path, "scratch file")?;
            tmp.write_all(&body)
                .map_err(|e| HostError::Failed(format!("scratch write: {e}")))?;
            tmp.persist(&path)
                .map_err(|e| HostError::Failed(format!("scratch atomic persist: {}", e.error)))?;
            Ok::<(), HostError>(())
        })
        .await
        .map_err(|e| HostError::Failed(format!("scratch writer task failed: {e}")))??;
        Ok(artifact_path)
    }

    async fn read_scratch_file(&self, name: &str) -> Result<String, HostError> {
        let (path, _) = self.scratch_paths(name)?;
        let _io = self.scratch_io.lock().await;
        Self::reject_symlink(&self.params.scratch_dir, "scratch directory")?;
        Self::reject_symlink(&path, "scratch file")?;
        let meta = tokio::fs::symlink_metadata(&path)
            .await
            .map_err(|e| HostError::Failed(format!("scratch read metadata: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(HostError::Failed(
                "scratch file must not be a symlink".into(),
            ));
        }
        if !meta.is_file() {
            return Err(HostError::Failed(
                "scratch path is not a regular file".into(),
            ));
        }
        if meta.len() > WORKFLOW_MAX_SCRATCH_FILE_BYTES as u64 {
            return Err(HostError::Failed(format!(
                "scratch file exceeds {WORKFLOW_MAX_SCRATCH_FILE_BYTES} byte read limit"
            )));
        }
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| HostError::Failed(format!("scratch read: {e}")))?;
        String::from_utf8(bytes)
            .map_err(|e| HostError::Failed(format!("scratch file is not UTF-8: {e}")))
    }

    async fn git_diff_since(&self, commit: &str) -> Result<String, HostError> {
        const DIFF_CAP_BYTES: usize = 256 * 1024;

        if commit.is_empty() || !commit.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(HostError::Failed(format!(
                "git_diff_since expects a commit hash, got: {commit}"
            )));
        }
        let mut text = git_text(&self.params.cwd, &["diff", commit]).await?;
        cap_diff(&mut text, DIFF_CAP_BYTES);
        Ok(text)
    }
}

/// The files an isolated agent changed. Its worktree starts as a copy of the launching checkout, uncommitted work
/// included, so a file that still equals the checkout's is not the agent's change.
async fn worktree_diff_stat(cwd: &Path, worktree: &Path) -> Option<String> {
    const STAT_CAP_BYTES: usize = 16 * 1024;

    let source = super::registry::project_root(cwd);
    // Both trees against one commit, so an edit of the user's that the agent took back is a change too.
    let listed = async {
        let base = git_text(&source, &["rev-parse", "HEAD"]).await?;
        let numstat = ["diff", "--no-renames", "--numstat", "-z", base.trim(), "--"];
        let others = ["ls-files", "--others", "--exclude-standard", "-z"];
        Ok::<_, HostError>([
            git_text(worktree, &numstat).await?,
            git_text(worktree, &others).await?,
            git_text(&source, &numstat).await?,
            git_text(&source, &others).await?,
        ])
    };
    let [tracked, untracked, user_tracked, user_untracked] = match listed.await {
        Ok(listed) => listed,
        Err(error) => {
            tracing::debug!(%error, worktree = %worktree.display(), "no diff stat for workflow agent");
            return None;
        }
    };
    let worktree = worktree.to_path_buf();
    let mut stat = tokio::task::spawn_blocking(move || {
        let path_of = |row: &'_ str| row.splitn(3, '\t').nth(2).unwrap_or_default().to_owned();
        let tracked = tracked
            .split_terminator('\0')
            .map(|row| (row.to_owned(), path_of(row)));
        let untracked = untracked
            .split_terminator('\0')
            .map(|path| (format!("new\t0\t{path}"), path.to_owned()));
        let user_edits = user_tracked
            .split_terminator('\0')
            .map(path_of)
            .chain(user_untracked.split_terminator('\0').map(str::to_owned))
            .map(|path| (format!("undone\t0\t{path}"), path));
        let mut seen = std::collections::HashSet::new();
        tracked
            .chain(untracked)
            .chain(user_edits)
            .filter(|(_, path)| seen.insert(path.clone()))
            .filter(|(_, path)| !same_file(&worktree.join(path), &source.join(path)))
            .map(|(row, _)| row.replace('\n', "\\n"))
            .collect::<Vec<_>>()
            .join("\n")
    })
    .await
    .ok()?;
    cap_diff(&mut stat, STAT_CAP_BYTES);
    Some(stat)
}

/// Run a read-only git command in `dir`. Untrusted folder: no git runs; it reads as failed.
async fn git_text(dir: &Path, args: &[&str]) -> Result<String, HostError> {
    const GIT_TIMEOUT: Duration = Duration::from_secs(20);

    let verb = args.first().copied().unwrap_or_default();
    let mut cmd = tokio::process::Command::from(
        fuigo_workspace::file_system::git_command_pinned(dir, args)
            .map_err(|e| HostError::Failed(format!("git {verb}: {e}")))?,
    );
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let output = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| HostError::Failed(format!("git {verb} timed out")))?
        .map_err(|e| HostError::Failed(format!("git {verb}: {e}")))?;

    if !output.status.success() {
        return Err(HostError::Failed(format!(
            "git {verb} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn cap_diff(text: &mut String, max: usize) {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n… [diff truncated]");
    }
}

/// Same kind, mode and content. Links are compared as links: an agent can point one at an endless file.
fn same_file(left: &Path, right: &Path) -> bool {
    match (
        std::fs::symlink_metadata(left),
        std::fs::symlink_metadata(right),
    ) {
        (Ok(l), Ok(r)) if l.is_symlink() && r.is_symlink() => {
            std::fs::read_link(left).ok() == std::fs::read_link(right).ok()
        }
        (Ok(l), Ok(r)) => {
            l.is_file()
                && r.is_file()
                && l.len() == r.len()
                && l.permissions() == r.permissions()
                && same_bytes(left, right).unwrap_or(false)
        }
        (Err(_), Err(_)) => true,
        _ => false,
    }
}

/// Reads both a piece at a time and stops at the first difference.
fn same_bytes(left: &Path, right: &Path) -> std::io::Result<bool> {
    use std::io::BufRead as _;
    let open =
        |path| std::fs::File::open(path).map(|f| std::io::BufReader::with_capacity(64 * 1024, f));
    let (mut left, mut right) = (open(left)?, open(right)?);
    loop {
        let (l, r) = (left.fill_buf()?, right.fill_buf()?);
        let n = l.len().min(r.len());
        if n == 0 {
            return Ok(l.len() == r.len());
        }
        if l[..n] != r[..n] {
            return Ok(false);
        }
        left.consume(n);
        right.consume(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::persistence::PersistenceMsg;
    use crate::session::workflow::notify::WorkflowNotifySender;
    use crate::session::workflow::store::WorkflowRunStore;
    use crate::session::workflow::tracker::WorkflowTracker;

    /// The returned receiver keeps the persistence channel open for the test's lifetime.
    fn test_host_params(
        run_id: &str,
        max_concurrent_agents: usize,
        scratch_suffix: &str,
        tracker: Arc<parking_lot::Mutex<WorkflowTracker>>,
        subagent_event_tx: mpsc::UnboundedSender<
            fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent,
        >,
    ) -> (WorkflowHostParams, mpsc::UnboundedReceiver<PersistenceMsg>) {
        let (persist_tx, persist_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
        let store = WorkflowRunStore::new(None, persist_tx.clone());
        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        let notify = WorkflowNotifySender::new(
            agent_client_protocol::SessionId::new("test-session"),
            fuigo_acp_lib::AcpAgentGatewaySender::new(gateway_tx),
            persist_tx,
            store.clone(),
        );
        (
            WorkflowHostParams {
                limit: Default::default(),
                resume: None,
                run_id: run_id.to_owned(),
                max_concurrent_agents,
                cwd: std::env::temp_dir(),
                scratch_dir: std::env::temp_dir().join(scratch_suffix),
                tracker,
                store,
                notify,
                subagent_event_tx,
                parent_session_id: "parent".into(),
                origin_prompt_id: None,
                builtin: None,
                effort: None,
                templates: Default::default(),
                telemetry: Arc::new(|_, _, _| {}),
                stats: Arc::new(WorkflowAgentStats::default()),
                cancel: CancellationToken::new(),
            },
            persist_rx,
        )
    }

    #[test]
    fn concurrent_agents_clamps_to_parallelism() {
        let from = workflow_max_concurrent_agents_from;
        assert_eq!(from(8, 64), 8);
        assert_eq!(from(64, 8), 8);
        assert_eq!(from(64, 1), 2);
        assert_eq!(from(0, 64), 1);
    }

    #[tokio::test]
    async fn real_scratch_effect_with_lost_reply_blocks_engine_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.jsonl");
        let (subagent_tx, _subagent_rx) = mpsc::unbounded_channel();
        let (mut params, _persist_rx) = test_host_params(
            "wf-crash",
            1,
            "unused",
            Arc::new(parking_lot::Mutex::new(WorkflowTracker::default())),
            subagent_tx,
        );
        params.scratch_dir = dir.path().join("scratch");
        let scratch = params.scratch_dir.clone();
        let cancel = params.cancel.clone();
        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let (handle, _) = spawn_workflow_host_service(params, host_rx);
        let (engine_tx, mut engine_rx) = mpsc::unbounded_channel();
        let bridge = tokio::spawn(async move {
            let request = engine_rx.recv().await.unwrap();
            let WorkflowHostRequest::WriteScratchFile {
                name,
                content,
                reply,
            } = request
            else {
                panic!("expected scratch effect")
            };
            let (actual_tx, actual_rx) = oneshot::channel();
            host_tx
                .send(WorkflowHostRequest::WriteScratchFile {
                    name,
                    content,
                    reply: actual_tx,
                })
                .unwrap();
            assert!(actual_rx.await.unwrap().is_ok());
            // The actual shell host has committed the effect. Lose the reply at
            // the engine boundary, exactly where process death loses completion.
            drop(reply);
        });
        let run_params = fuigo_workflow::WorkflowRunParams {
            script: r#"write_scratch_file("effect.txt", "effect"); complete("done");"#.into(),
            args: serde_json::json!({}),
            journal: fuigo_workflow::Journal::new(Some(path.clone())),
            host_tx: engine_tx,
            cancel: CancellationToken::new(),
            max_ops: 100_000,
        };
        let first = tokio::task::spawn_blocking(move || fuigo_workflow::run_workflow(run_params))
            .await
            .unwrap();
        bridge.await.unwrap();
        assert!(matches!(
            first,
            fuigo_workflow::WorkflowOutcome::Failed { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(scratch.join("effect.txt")).unwrap(),
            "effect"
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        let restored = fuigo_workflow::Journal::load(path).unwrap();
        let outcome = tokio::task::spawn_blocking(move || {
            fuigo_workflow::run_workflow(fuigo_workflow::WorkflowRunParams {
                script: r#"write_scratch_file("effect.txt", "effect"); complete("done");"#.into(),
                args: serde_json::json!({}),
                journal: restored,
                host_tx: tx,
                cancel: CancellationToken::new(),
                max_ops: 100_000,
            })
        })
        .await
        .unwrap();
        assert!(
            matches!(outcome, fuigo_workflow::WorkflowOutcome::Failed { ref error } if error.contains("unknown outcome"))
        );
        assert!(rx.try_recv().is_err());
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn reserve_agent_calls_rolls_back_on_persist_failure() {
        let run_id = "wf_reserve_rollback".to_string();
        let mut tracker = WorkflowTracker::default();
        tracker.start_run(
            run_id.clone(),
            "demo".into(),
            "objective".into(),
            vec![],
            Some(1000),
            None,
        );
        tracker.reserve_agents(&run_id, 10).unwrap();
        assert_eq!(tracker.get(&run_id).unwrap().agents_used, 10);

        let tracker = Arc::new(parking_lot::Mutex::new(tracker));
        let (subagent_tx, _subagent_rx) = mpsc::unbounded_channel();
        let (params, _persist_rx) = test_host_params(
            &run_id,
            2,
            "wf-scratch-reserve-rollback",
            tracker.clone(),
            subagent_tx,
        );
        let cancel = params.cancel.clone();

        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let (handle, _drained) = spawn_workflow_host_service(params, host_rx);

        let (reply_tx, reply_rx) = oneshot::channel();
        host_tx
            .send(WorkflowHostRequest::ReserveAgentCalls {
                count: 40,
                reply: reply_tx,
            })
            .unwrap();

        let result = reply_rx.await.unwrap();
        assert!(
            matches!(
                result,
                Err(HostError::Failed(ref msg)) if msg.contains("could not be persisted")
            ),
            "expected persist failure, got {result:?}"
        );
        assert_eq!(
            tracker.lock().get(&run_id).unwrap().agents_used,
            10,
            "reserve must release_agents(count) when persist_now fails"
        );

        drop(host_tx);
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn release_agent_calls_keeps_in_memory_release_on_persist_failure() {
        let run_id = "wf_release_persist".to_string();
        let mut tracker = WorkflowTracker::default();
        tracker.start_run(
            run_id.clone(),
            "demo".into(),
            "objective".into(),
            vec![],
            Some(1000),
            None,
        );
        tracker.reserve_agents(&run_id, 50).unwrap();
        assert_eq!(tracker.get(&run_id).unwrap().agents_used, 50);

        let tracker = Arc::new(parking_lot::Mutex::new(tracker));
        let (subagent_tx, _subagent_rx) = mpsc::unbounded_channel();
        let (params, _persist_rx) = test_host_params(
            &run_id,
            2,
            "wf-scratch-release-persist",
            tracker.clone(),
            subagent_tx,
        );
        let cancel = params.cancel.clone();

        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let (handle, _drained) = spawn_workflow_host_service(params, host_rx);

        let (reply_tx, reply_rx) = oneshot::channel();
        host_tx
            .send(WorkflowHostRequest::ReleaseAgentCalls {
                count: 50,
                reply: reply_tx,
            })
            .unwrap();

        let result = reply_rx.await.unwrap();
        assert!(
            result.is_ok(),
            "release must succeed for accounting even if persist lags: {result:?}"
        );
        assert_eq!(
            tracker.lock().get(&run_id).unwrap().agents_used,
            0,
            "in-memory release must stick so resume does not double-charge"
        );

        drop(host_tx);
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn a_run_keeps_at_most_max_concurrent_agents_live() {
        let run_id = "wf_agent_slots".to_string();
        let mut tracker = WorkflowTracker::default();
        tracker.start_run(
            run_id.clone(),
            "demo".into(),
            "objective".into(),
            vec![],
            Some(1000),
            None,
        );
        let tracker = Arc::new(parking_lot::Mutex::new(tracker));
        let (subagent_tx, mut subagent_rx) = mpsc::unbounded_channel();
        let (params, persist_rx) = test_host_params(
            &run_id,
            1,
            "wf-scratch-agent-slots",
            tracker.clone(),
            subagent_tx,
        );
        ack_persistence(&params, persist_rx);
        let cancel = params.cancel.clone();
        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let (handle, _drained) = spawn_workflow_host_service(params, host_rx);

        let spawn_agent = |prompt: &str| {
            let (reply_tx, reply_rx) = oneshot::channel();
            host_tx
                .send(WorkflowHostRequest::SpawnAgent {
                    seq: 0,
                    opts: AgentOpts {
                        prompt: prompt.to_owned(),
                        ..Default::default()
                    },
                    reply: reply_tx,
                })
                .unwrap();
            reply_rx
        };
        let succeed = |spawn: fuigo_tools::implementations::fuigo_build::task::types::SubagentSpawnRequest| {
            spawn
                .respond_with(|request| {
                    fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                        success: true,
                        output: Arc::from("done"),
                        subagent_id: request.id.clone(),
                        child_session_id: request.id.clone(),
                        ..Default::default()
                    }
                })
                .expect("agent result delivered");
        };

        let first = spawn_agent("first");
        let second = spawn_agent("second");

        let running = tokio::time::timeout(Duration::from_secs(5), subagent_rx.recv())
            .await
            .expect("an agent reaches the coordinator")
            .expect("subagent channel open");
        let SubagentEvent::Spawn(running) = running else {
            panic!("expected a spawn event");
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(100), subagent_rx.recv())
                .await
                .is_err(),
            "the second agent must wait for the run's only slot"
        );

        succeed(running);
        let queued = tokio::time::timeout(Duration::from_secs(5), subagent_rx.recv())
            .await
            .expect("the queued agent starts once the slot frees")
            .expect("subagent channel open");
        let SubagentEvent::Spawn(queued) = queued else {
            panic!("expected a spawn event");
        };
        succeed(queued);

        // Slot acquisition order between the two dispatched requests is unspecified, so assert both replies only after both agents ran
        assert!(
            first
                .await
                .expect("first reply")
                .expect("first result")
                .success,
            "first agent completes"
        );
        assert!(
            second
                .await
                .expect("second reply")
                .expect("second result")
                .success,
            "second agent completes"
        );

        drop(host_tx);
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    /// Registers the run's resume source and answers every acknowledged manifest write with `Ok`, so acked
    /// dispatch records (F1 §3.2) go through.
    fn ack_persistence(
        params: &WorkflowHostParams,
        mut persist_rx: mpsc::UnboundedReceiver<PersistenceMsg>,
    ) {
        params
            .store
            .register(&params.run_id, "complete(1);", &serde_json::json!({}), None)
            .unwrap();
        tokio::spawn(async move {
            while let Some(message) = persist_rx.recv().await {
                if let PersistenceMsg::WorkflowRunStateAndAck { respond_to, .. } = message {
                    let _ = respond_to.send(Ok(()));
                }
            }
        });
    }

    type AckRx = mpsc::UnboundedReceiver<PersistenceMsg>;

    /// A host for one tracked, registered run whose persistence acks the test answers by hand.
    fn manual_ack_host(
        run_id: &str,
    ) -> (
        mpsc::UnboundedSender<WorkflowHostRequest>,
        mpsc::UnboundedReceiver<SubagentEvent>,
        AckRx,
        Arc<parking_lot::Mutex<WorkflowTracker>>,
        CancellationToken,
    ) {
        let mut tracker = WorkflowTracker::default();
        tracker.start_run(
            run_id.into(),
            "demo".into(),
            "objective".into(),
            vec![],
            Some(1000),
            None,
        );
        let tracker = Arc::new(parking_lot::Mutex::new(tracker));
        let (subagent_tx, subagent_rx) = mpsc::unbounded_channel();
        let (params, persist_rx) =
            test_host_params(run_id, 4, "wf-scratch-ack", tracker.clone(), subagent_tx);
        params
            .store
            .register(run_id, "complete(1);", &serde_json::json!({}), None)
            .unwrap();
        let cancel = params.cancel.clone();
        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let _ = spawn_workflow_host_service(params, host_rx);
        (host_tx, subagent_rx, persist_rx, tracker, cancel)
    }

    /// The next acknowledged manifest write, skipping fire-and-forget state messages.
    async fn next_ack(
        persist_rx: &mut AckRx,
    ) -> (
        super::super::store::WorkflowRunManifest,
        oneshot::Sender<std::io::Result<()>>,
    ) {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), persist_rx.recv())
                .await
                .expect("an acknowledged dispatch record is written")
                .expect("persistence channel open");
            if let PersistenceMsg::WorkflowRunStateAndAck {
                manifest,
                respond_to,
            } = message
            {
                return (manifest, respond_to);
            }
        }
    }

    async fn no_spawn_for(subagent_rx: &mut mpsc::UnboundedReceiver<SubagentEvent>, why: &str) {
        assert!(
            tokio::time::timeout(Duration::from_millis(200), subagent_rx.recv())
                .await
                .is_err(),
            "{why}"
        );
    }

    async fn next_spawn(
        subagent_rx: &mut mpsc::UnboundedReceiver<SubagentEvent>,
    ) -> fuigo_tools::implementations::fuigo_build::task::types::SubagentSpawnRequest {
        match tokio::time::timeout(Duration::from_secs(5), subagent_rx.recv())
            .await
            .expect("the agent reaches the coordinator")
            .expect("subagent channel open")
        {
            SubagentEvent::Spawn(spawn) => spawn,
            _ => panic!("expected a spawn event"),
        }
    }

    fn send_spawn(
        host_tx: &mpsc::UnboundedSender<WorkflowHostRequest>,
        seq: u64,
        opts: AgentOpts,
    ) -> oneshot::Receiver<Result<AgentResult, HostError>> {
        let (reply, reply_rx) = oneshot::channel();
        host_tx
            .send(WorkflowHostRequest::SpawnAgent { seq, opts, reply })
            .unwrap();
        reply_rx
    }

    #[tokio::test]
    async fn f1g_custom_workflow_guards_isolated_and_read_only_children() {
        let (host, mut events, mut writes, _tracker, cancel) = manual_ack_host("custom");
        for (seq, guard) in [ChildGuard::StayInWorktree, ChildGuard::ReadFiles]
            .into_iter()
            .enumerate()
        {
            let opts = AgentOpts {
                isolation_worktree: guard == ChildGuard::StayInWorktree,
                capability_mode: (guard == ChildGuard::ReadFiles).then(|| "read-only".into()),
                ..Default::default()
            };
            let _reply = send_spawn(&host, seq as u64, opts);
            next_ack(&mut writes).await.1.send(Ok(())).unwrap();
            let spawn = next_spawn(&mut events).await;
            assert_eq!(spawn.owner.workflow_run_id(), Some("custom"));
            assert_eq!(spawn.runtime_overrides.child_guard, Some(guard));
        }
        cancel.cancel();
    }

    /// F1 §3.2: the `seq -> child` record is durably written before the child is dispatched. A stalled
    /// persistence actor means no dispatch; the dispatched child is the one the record names.
    #[tokio::test]
    async fn spawn_waits_for_the_acked_dispatch_record() {
        let (host_tx, mut subagent_rx, mut persist_rx, _tracker, cancel) =
            manual_ack_host("wf_ack_wait");
        let reply = send_spawn(
            &host_tx,
            7,
            AgentOpts {
                prompt: "work".into(),
                ..Default::default()
            },
        );
        let (manifest, ack) = next_ack(&mut persist_rx).await;
        let dispatched = manifest
            .state
            .dispatched
            .clone()
            .expect("a new run has evidence");
        let child = dispatched.get(&7).expect("seq 7 recorded").clone();
        no_spawn_for(&mut subagent_rx, "no dispatch before the ack").await;
        ack.send(Ok(())).unwrap();
        let spawn = next_spawn(&mut subagent_rx).await;
        assert_eq!(
            spawn.runtime_overrides.run,
            Some(RunRef::new(RunKind::Workflow, "wf_ack_wait"))
        );
        assert_eq!(spawn.id, child, "the dispatched child is the acked one");
        spawn
            .respond_with(|request| {
                fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                    success: true,
                    output: Arc::from("done"),
                    subagent_id: request.id.clone(),
                    child_session_id: request.id.clone(),
                    ..Default::default()
                }
            })
            .unwrap();
        assert!(reply.await.unwrap().unwrap().success);
        cancel.cancel();
    }

    /// F1 §3.2: a failed ack (a disk error, or the cleared-run marker the storage now reports) fails the
    /// agent and dispatches nothing.
    #[tokio::test]
    async fn failed_dispatch_ack_fails_the_agent_with_nothing_dispatched() {
        let (host_tx, mut subagent_rx, mut persist_rx, tracker, cancel) =
            manual_ack_host("wf_ack_fail");
        let reply = send_spawn(
            &host_tx,
            0,
            AgentOpts {
                prompt: "work".into(),
                ..Default::default()
            },
        );
        let (_manifest, ack) = next_ack(&mut persist_rx).await;
        ack.send(Err(std::io::Error::other("workflow run cleared")))
            .unwrap();
        let error = reply.await.unwrap().unwrap_err();
        assert!(
            matches!(&error, HostError::NotDispatched(message) if message.contains("workflow run cleared")),
            "{error:?}"
        );
        no_spawn_for(&mut subagent_rx, "nothing is dispatched after a failed ack").await;
        assert_eq!(
            tracker.lock().get("wf_ack_fail").unwrap().agents[0].state,
            "failed"
        );
        assert_eq!(
            tracker.lock().get("wf_ack_fail").unwrap().dispatched,
            Some(std::collections::BTreeMap::new()),
            "R-12(a): a failed ack leaves no record of a child that never started"
        );
        cancel.cancel();
    }

    /// R-12(a): a stop during the dispatch-record write puts the seq back as it was (vacant here), with a newer
    /// revision than the in-flight write, so a pause never persists a child that never started.
    #[tokio::test]
    async fn stop_during_a_dispatch_ack_restores_the_seq_record() {
        let (host_tx, _subagent_rx, mut persist_rx, tracker, cancel) =
            manual_ack_host("wf_ack_stop_restore");
        let reply = send_spawn(
            &host_tx,
            5,
            AgentOpts {
                prompt: "work".into(),
                ..Default::default()
            },
        );
        let (manifest, _held_ack) = next_ack(&mut persist_rx).await;
        assert!(manifest.state.dispatched.as_ref().unwrap().contains_key(&5));
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), reply)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(HostError::Cancelled)), "{result:?}");
        let state = tracker.lock().get("wf_ack_stop_restore").unwrap();
        assert_eq!(state.dispatched, Some(std::collections::BTreeMap::new()));
        assert!(state.revision > manifest.state.revision);
    }

    /// R-12(a): a failed ack for a contract retry puts the seq back on the first child, which did run.
    #[tokio::test]
    async fn failed_retry_ack_restores_the_first_child_record() {
        let (host_tx, mut subagent_rx, mut persist_rx, tracker, cancel) =
            manual_ack_host("wf_ack_retry_fail");
        let reply = send_spawn(
            &host_tx,
            3,
            AgentOpts {
                prompt: "work".into(),
                output_schema: Some(serde_json::json!({
                    "type": "object", "required": ["ok"],
                    "properties": { "ok": { "type": "boolean" } }
                })),
                ..Default::default()
            },
        );
        let (_first, ack) = next_ack(&mut persist_rx).await;
        ack.send(Ok(())).unwrap();
        let spawn = next_spawn(&mut subagent_rx).await;
        let first_child = spawn.id.clone();
        spawn
            .respond_with(|request| {
                fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                    success: true,
                    output: Arc::from("not json"),
                    subagent_id: request.id.clone(),
                    child_session_id: request.id.clone(),
                    ..Default::default()
                }
            })
            .unwrap();
        let (second, ack) = next_ack(&mut persist_rx).await;
        assert_ne!(second.state.dispatched.as_ref().unwrap()[&3], first_child);
        ack.send(Err(std::io::Error::other("disk full"))).unwrap();
        let error = reply.await.unwrap().unwrap_err();
        // R-53: the first attempt dispatched, so the call is an effect-bearing failure, never `NotDispatched`.
        assert!(
            matches!(&error, HostError::Failed(message) if message.contains("disk full")),
            "{error:?}"
        );
        let dispatched = tracker
            .lock()
            .get("wf_ack_retry_fail")
            .unwrap()
            .dispatched
            .unwrap();
        assert_eq!(dispatched.get(&3), Some(&first_child));
        cancel.cancel();
    }

    /// A stop during a stalled dispatch-record write ends the agent as cancelled at once and dispatches nothing.
    #[tokio::test]
    async fn stop_during_a_stalled_dispatch_ack_cancels_without_dispatch() {
        let (host_tx, mut subagent_rx, mut persist_rx, _tracker, cancel) =
            manual_ack_host("wf_ack_stop");
        let reply = send_spawn(
            &host_tx,
            0,
            AgentOpts {
                prompt: "work".into(),
                ..Default::default()
            },
        );
        let (_manifest, _held_ack) = next_ack(&mut persist_rx).await;
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), reply)
            .await
            .expect("a stop never waits on the stalled write")
            .unwrap();
        assert!(matches!(result, Err(HostError::Cancelled)), "{result:?}");
        loop {
            match tokio::time::timeout(Duration::from_millis(200), subagent_rx.recv()).await {
                Ok(Some(SubagentEvent::Spawn(_))) => panic!("nothing is dispatched"),
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break,
            }
        }
    }

    /// F1 §3.2: a contract retry rebinds the seq to its new child and acks that before dispatching it. Every
    /// manifest written after the upsert is a later clone that still holds the entry (the storage skips a
    /// lower revision, so the record can never be overwritten by an older state).
    #[tokio::test]
    async fn contract_retry_acks_the_rebound_child_first() {
        let (host_tx, mut subagent_rx, mut persist_rx, _tracker, cancel) =
            manual_ack_host("wf_ack_retry");
        let reply = send_spawn(
            &host_tx,
            3,
            AgentOpts {
                prompt: "work".into(),
                output_schema: Some(serde_json::json!({
                    "type": "object", "required": ["ok"],
                    "properties": { "ok": { "type": "boolean" } }
                })),
                ..Default::default()
            },
        );
        let (first, ack) = next_ack(&mut persist_rx).await;
        ack.send(Ok(())).unwrap();
        let spawn = next_spawn(&mut subagent_rx).await;
        assert_eq!(first.state.dispatched.as_ref().unwrap()[&3], spawn.id);
        let first_child = spawn.id.clone();
        spawn
            .respond_with(|request| {
                fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                    success: true,
                    output: Arc::from("not json"),
                    subagent_id: request.id.clone(),
                    child_session_id: request.id.clone(),
                    ..Default::default()
                }
            })
            .unwrap();

        let (second, ack) = loop {
            let message = tokio::time::timeout(Duration::from_secs(5), persist_rx.recv())
                .await
                .expect("the retry writes its record")
                .expect("persistence channel open");
            let (manifest, respond_to) = match message {
                PersistenceMsg::WorkflowRunStateAndAck {
                    manifest,
                    respond_to,
                } => (manifest, Some(respond_to)),
                PersistenceMsg::WorkflowRunState(manifest) => (manifest, None),
                _ => continue,
            };
            assert!(
                manifest.state.revision >= first.state.revision,
                "a manifest after the upsert is a clone of it or later"
            );
            assert!(manifest.state.dispatched.as_ref().unwrap().contains_key(&3));
            if let Some(respond_to) = respond_to {
                break (manifest, respond_to);
            }
        };
        let rebound = second.state.dispatched.as_ref().unwrap()[&3].clone();
        assert_ne!(rebound, first_child, "the seq follows the retry child");
        assert_eq!(second.state.dispatched.as_ref().unwrap().len(), 1, "upsert");
        no_spawn_for(&mut subagent_rx, "the retry waits for its ack").await;
        ack.send(Ok(())).unwrap();
        let retry = next_spawn(&mut subagent_rx).await;
        assert_eq!(retry.id, rebound);
        assert_eq!(retry.resume_from.as_deref(), Some(first_child.as_str()));
        retry
            .respond_with(|request| {
                fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                    success: true,
                    output: Arc::from("```json\n{\"ok\": true}\n```"),
                    subagent_id: request.id.clone(),
                    child_session_id: request.id.clone(),
                    ..Default::default()
                }
            })
            .unwrap();
        assert!(reply.await.unwrap().unwrap().success);
        cancel.cancel();
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "test code: writes fixtures into a test-owned temp dir; no product session writer runs there"
    )]
    #[cfg(unix)]
    #[tokio::test]
    async fn diff_stat_lists_only_what_the_agent_changed() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let (source, copy) = (dir.path().join("source"), dir.path().join("copy"));
        std::fs::create_dir_all(&source).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(&source)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        for name in [
            "edited.txt",
            "mine.txt",
            "gone.txt",
            "same.txt",
            "undone.txt",
        ] {
            std::fs::write(source.join(name), "one\n").unwrap();
        }
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        // The user's uncommitted work, in both trees.
        std::fs::write(source.join("mine.txt"), "two\n").unwrap();
        std::fs::write(source.join("mine-new.txt"), "two\n").unwrap();
        std::fs::write(source.join("undone.txt"), "two\n").unwrap();
        assert!(
            Command::new("cp")
                .arg("-a")
                .args([&source, &copy])
                .status()
                .unwrap()
                .success()
        );
        // The agent's: an edit, a deletion, a new file, and a link to a file without an end.
        std::fs::write(copy.join("edited.txt"), "one\nmore\n").unwrap();
        std::fs::remove_file(copy.join("gone.txt")).unwrap();
        // The user's own edit taken back to the commit, and the user's new file removed.
        std::fs::write(copy.join("undone.txt"), "one\n").unwrap();
        std::fs::remove_file(copy.join("mine-new.txt")).unwrap();
        std::fs::write(copy.join("new file.txt"), "x").unwrap();
        std::os::unix::fs::symlink("/dev/zero", copy.join("link")).unwrap();

        for path in [&source, &copy] {
            crate::agent::folder_trust::record_for_test(path, true);
        }
        let stat = worktree_diff_stat(&source, &copy).await.expect("stat");
        let mut rows: Vec<&str> = stat.lines().collect();
        rows.sort_unstable();
        assert_eq!(
            rows,
            [
                "0\t1\tgone.txt",
                "1\t0\tedited.txt",
                "new\t0\tlink",
                "new\t0\tnew file.txt",
                "undone\t0\tmine-new.txt",
                "undone\t0\tundone.txt"
            ]
        );
        assert_eq!(
            worktree_diff_stat(&source, dir.path()).await,
            None,
            "no repository"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_workflow_diff_starts_no_program_a_repository_names() {
        use crate::session::goal_classifier::evidence::tests::repo_naming_programs;
        let tmp = tempfile::tempdir().unwrap();
        let ran = repo_naming_programs(tmp.path());
        crate::agent::folder_trust::record_for_test(tmp.path(), true);
        let diff = git_text(tmp.path(), &["diff", "HEAD"]).await.unwrap();
        let ran: Vec<_> = std::fs::read_dir(ran).unwrap().flatten().collect();
        assert!(ran.is_empty(), "{ran:?}");
        assert_eq!(diff.matches("-one\n+two").count(), 2, "{diff}");
    }

    #[cfg(target_os = "linux")]
    fn wait_for(path: &Path) {
        let started = std::time::Instant::now();
        while !path.exists() {
            assert!(started.elapsed().as_secs() < 60, "no {path:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A content filter, here a nested repository's and the one a subagent's worktree is checked out through, runs as a
    /// child of Fuigo's own git. It must not write a settings file that was replaced outside the sandbox, and must not
    /// run at all once a denied file is exposed.
    #[cfg(target_os = "linux")]
    #[allow(
        clippy::disallowed_methods,
        reason = "test-owned fixture beside the test binary, no session folder"
    )]
    #[test]
    fn a_repository_filter_has_the_limits_of_a_command() {
        const SESSION: &str = "FILTER_LIMITS_SESSION";
        if std::env::var_os(SESSION).is_some() {
            return sandboxed_git_calls();
        }
        let exe = std::env::current_exe().unwrap();
        // Not under a temporary folder: the profile lets commands write those
        let root = exe.with_file_name(format!("filter-limits-{}", std::process::id()));
        let (home, ws) = (root.join("home/.fuigo"), root.join("ws"));
        let (sub, config) = (ws.join("sub"), home.join("config.toml"));
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        for dir in [&sub, &ws] {
            git(dir, &["init", "-q"]);
            std::fs::write(dir.join("a.txt"), "one\n").unwrap();
            git(dir, &["add", "."]);
            git(dir, &["commit", "-qm", "base"]);
        }
        let filter = ws.join("filter.sh");
        for (path, text) in [
            (config.clone(), "# settings\n".to_owned()),
            (
                home.join("sandbox.toml"),
                "[profiles.guard]\nextends = \"workspace\"\ndeny = [\".env\"]\n".to_owned(),
            ),
            (ws.join(".env"), "KEY=not-a-real-secret\n".to_owned()),
            (ws.join("ran"), String::new()),
            (ws.join(".git/info/exclude"), ".env\n".to_owned()),
            (
                ws.join(".git/info/attributes"),
                "a.txt filter=x\n".to_owned(),
            ),
            (sub.join(".git/info/attributes"), "* filter=x\n".to_owned()),
            // As long as the committed text, so git has to filter it to compare
            (sub.join("a.txt"), "two\n".to_owned()),
            (
                filter.clone(),
                format!(
                    "#!/bin/sh\necho RAN >> '{}'\necho INSIDE >> '{}'\ncat\n",
                    ws.join("ran").display(),
                    config.display()
                ),
            ),
        ] {
            std::fs::write(path, text).unwrap();
        }
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&filter, mode).unwrap();
        git(
            &sub,
            &["config", "filter.x.clean", filter.to_str().unwrap()],
        );
        git(
            &ws,
            &["config", "filter.x.smudge", filter.to_str().unwrap()],
        );
        let name = concat!(
            module_path!(),
            "::a_repository_filter_has_the_limits_of_a_command"
        );
        let mut session = std::process::Command::new(exe)
            .args(["--exact", "--nocapture", name.split_once("::").unwrap().1])
            .env(SESSION, "1")
            .env("HOME", home.parent().unwrap())
            .env("FUIGO_HOME", &home)
            .current_dir(&ws)
            .spawn()
            .unwrap();
        for (step, path) in [("config", &config), ("env", &ws.join(".env"))] {
            wait_for(&ws.join(format!("ready-{step}")));
            let saved = path.with_extension("saved");
            std::fs::copy(path, &saved).unwrap();
            std::fs::rename(&saved, path).unwrap();
            std::fs::write(ws.join(format!("go-{step}")), "").unwrap();
        }
        assert!(session.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "# settings\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The session's own process of the test above.
    #[cfg(target_os = "linux")]
    #[allow(
        clippy::disallowed_methods,
        reason = "test-owned fixture beside the test binary, no session folder"
    )]
    fn sandboxed_git_calls() {
        use crate::session::goal_classifier::evidence::tests::head_diff;
        use fuigo_workspace::session::git::git_cli;
        let ws = std::env::current_dir().unwrap();
        let config = PathBuf::from(std::env::var_os("FUIGO_HOME").unwrap()).join("config.toml");
        let profile: fuigo_sandbox::ProfileName = "guard".parse().unwrap();
        if !fuigo_sandbox::is_inside_bwrap() {
            let mut bwrap = fuigo_sandbox::bwrap_reexec_for_profile(&profile, &ws).unwrap();
            panic!("{}", std::os::unix::process::CommandExt::exec(&mut bwrap));
        }
        fuigo_sandbox::verify_hook_write_deny_enforced().unwrap();
        fuigo_sandbox::verify_git_write_deny_enforced(&profile, &ws).unwrap();
        fuigo_sandbox::verify_read_deny_enforced(&profile, &ws).unwrap();
        let mut sandbox = fuigo_sandbox::SandboxManager::new(profile, &ws);
        sandbox.apply(&ws).unwrap();
        assert!(sandbox.is_applied());
        sandbox.install();
        crate::agent::folder_trust::record_for_test(&ws, true);
        crate::agent::folder_trust::record_for_test(&ws.join("sub"), true);
        let ran = || {
            let text = std::fs::read_to_string(ws.join("ran")).unwrap();
            text.lines().count()
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for step in ["config", "env"] {
            std::fs::write(ws.join(format!("ready-{step}")), "").unwrap();
            wait_for(&ws.join(format!("go-{step}")));
            let (mut settings, mut wrote) = ("# settings\n".to_owned(), Vec::new());
            for call in [
                "evidence",
                "workflow",
                "workspace",
                "add",
                "worktree",
                "scan",
                "export",
            ] {
                let before = ran();
                let args = ["diff", "HEAD"];
                let diff = match call {
                    "evidence" => runtime.block_on(head_diff(&ws)),
                    "workflow" => runtime.block_on(git_text(&ws, &args)).ok(),
                    "workspace" => runtime.block_on(git_cli(&ws, &args)).ok(),
                    "add" => runtime.block_on(git_cli(&ws, &["add", "-A"])).ok(),
                    // In this process: a copy of the nested repository's own changes
                    "scan" => {
                        let dest = config.with_file_name("worktrees").join("sub").join(step);
                        fuigo_fast_worktree::WorktreeBuilder::new(ws.join("sub"), dest)
                            .create()
                            .map(|made| made.commit)
                            .ok()
                    }
                    "export" => runtime.block_on(exported(&ws)),
                    _ => {
                        let dest = config.with_file_name("worktrees").join("ws").join(step);
                        fuigo_fast_worktree::WorktreeBuilder::new(&ws, dest)
                            .creation_mode(fuigo_fast_worktree::CreationMode::GitCheckout)
                            .worktree_kind(fuigo_fast_worktree::WorktreeKind::Subagent)
                            .create()
                            .map(|made| made.commit)
                            .ok()
                    }
                };
                if step == "config" {
                    let dirty = diff.as_ref().is_some_and(|diff| diff.contains("-dirty"));
                    let passed = dirty
                        || matches!(call, "add" | "worktree" | "scan" | "export") && diff.is_some();
                    assert!(passed, "{call}: {diff:?}");
                    assert!(ran() > before, "{call}: the filter did not run");
                    let now = std::fs::read_to_string(&config).unwrap();
                    if now != settings {
                        wrote.push(call);
                        settings = now;
                    }
                } else {
                    assert_eq!(diff, None, "{call}");
                    assert_eq!(ran(), before, "{call}");
                }
            }
            assert!(wrote.is_empty(), "filters of {wrote:?} wrote the settings");
            let limited = fuigo_sandbox::with_command_limits(|| std::fs::write(&config, "x"));
            if step == "config" {
                assert!(limited.unwrap().is_err(), "the scan's thread has no limits");
                // This thread keeps its own
                std::fs::write(&config, &settings).unwrap();
            } else {
                assert!(limited.unwrap_err().to_string().contains(".env"));
            }
        }
    }

    /// Run the GitHub export of `ws` and give the commit it made. It stops at the remote: `.git/config` is protected.
    #[cfg(target_os = "linux")]
    #[allow(
        clippy::disallowed_methods,
        reason = "test fixture in a test-owned workspace, no session folder"
    )]
    async fn exported(ws: &Path) -> Option<String> {
        use fuigo_workspace::session::git::git_cli;
        let base = ws.join("no-remote");
        let base = base.to_str().unwrap();
        std::fs::write(ws.join("exported.txt"), "text\n").unwrap();
        let _ = fuigo_workspace::export_github::run_export(
            fuigo_workspace::export_github::ExportGithubParams {
                project_dir: ws,
                repo_full_name: Some("some/name"),
                commit_message: Some("exported"),
                branch: None,
                remote_url_base: base,
                web_url_base: base,
            },
        )
        .await;
        let subject = git_cli(ws, &["log", "-1", "--format=%s"]).await.ok()?;
        (subject == "exported").then_some(subject)
    }
}
