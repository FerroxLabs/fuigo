use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fuigo_sampling_types::ReasoningEffort;
use fuigo_tools::implementations::fuigo_build::workflow::{WorkflowControl, WorkflowLaunchAck};
use fuigo_workflow::{Journal, WorkflowOutcome, WorkflowRunParams};
use futures::FutureExt as _;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::host_service::{
    HostDrainOutcome, TelemetryHook, WorkflowHostParams, spawn_workflow_host_service,
};
use super::notify::WorkflowNotifySender;
use super::registry::{ResolvedWorkflow, WorkflowSource};
use super::store::WorkflowRunStore;
use super::tracker::{WorkflowRunState, WorkflowRunStatus, WorkflowTracker};

#[path = "limits.rs"]
mod limits;
use limits::LimitTimers;

pub(crate) const WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION: usize = 4;
pub(crate) const WORKFLOW_DEFAULT_AGENT_BUDGET: u64 = fuigo_workflow::DEFAULT_AGENT_BUDGET;

struct ActiveRun {
    cancel: CancellationToken,
    pause_intent: Arc<AtomicBool>,
    done: RunDone,
}

pub(crate) struct LaunchSpec {
    pub objective: String,
    pub args: serde_json::Value,
    pub agent_budget: Option<u64>,
    pub effort: Option<ReasoningEffort>,
    pub resume_run_id: Option<String>,
    /// Design A7: the launching turn's client prompt; the run's agents name it as their origin.
    pub origin_prompt_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LaunchError {
    #[error("workflow run not found: {0}")]
    UnknownRun(String),
    #[error("journal error: {0}")]
    Journal(String),
    #[error("workflow store error: {0}")]
    Store(String),
    #[error("run is not resumable (status: {0})")]
    NotResumable(String),
    #[error(
        "run is budget-limited at {used} of {limit} agents; resume it \
         with an agent_budget above {used}"
    )]
    BudgetNotRaised { used: u64, limit: u64 },
    #[error(
        "session already has the maximum of {WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION} active workflow runs"
    )]
    TooManyActiveRuns,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ControlError {
    #[error("no workflow run in this session matches '{0}'")]
    UnknownRun(String),
    #[error("run '{name}' is {} and cannot be {}", status.as_str(), match control {
        WorkflowControl::Pause => "paused",
        WorkflowControl::Stop => "stopped",
    })]
    NotApplicable {
        name: String,
        status: WorkflowRunStatus,
        control: WorkflowControl,
    },
}

/// Resolves when a run's watcher is done with it.
pub(crate) type RunDone = futures::future::Shared<oneshot::Receiver<()>>;

pub(crate) struct WorkflowManager {
    timers: Option<LimitTimers>,
    session_id: String,
    session_dir: Option<PathBuf>,
    cwd: PathBuf,
    tracker: Arc<parking_lot::Mutex<WorkflowTracker>>,
    store: WorkflowRunStore,
    notify: WorkflowNotifySender,
    subagent_event_tx: mpsc::UnboundedSender<
        fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent,
    >,
    telemetry: TelemetryHook,
    session_cmd_tx: mpsc::UnboundedSender<crate::session::commands::SessionCommand>,
    templates: HashMap<String, String>,
    active: HashMap<String, ActiveRun>,
    retiring: Vec<(String, RunDone)>,
    max_concurrent_agents: usize,
}

impl WorkflowManager {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        session_id: String,
        session_dir: Option<PathBuf>,
        cwd: PathBuf,
        tracker: Arc<parking_lot::Mutex<WorkflowTracker>>,
        store: WorkflowRunStore,
        notify: WorkflowNotifySender,
        subagent_event_tx: mpsc::UnboundedSender<
            fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent,
        >,
        telemetry: TelemetryHook,
        session_cmd_tx: mpsc::UnboundedSender<crate::session::commands::SessionCommand>,
        templates: HashMap<String, String>,
        max_concurrent_agents: usize,
    ) -> Self {
        Self {
            timers: None,
            session_id,
            session_dir,
            cwd,
            tracker,
            store,
            notify,
            subagent_event_tx,
            telemetry,
            session_cmd_tx,
            templates,
            active: HashMap::new(),
            retiring: Vec::new(),
            max_concurrent_agents: super::host_service::workflow_max_concurrent_agents(
                max_concurrent_agents,
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_set_max_concurrent_agents(&mut self, n: usize) {
        self.max_concurrent_agents = n.max(1);
    }

    pub(crate) fn tracker(&self) -> Arc<parking_lot::Mutex<WorkflowTracker>> {
        self.tracker.clone()
    }

    pub(crate) fn launch(
        &mut self,
        resolved: ResolvedWorkflow,
        spec: LaunchSpec,
    ) -> Result<(String, oneshot::Receiver<WorkflowOutcome>), LaunchError> {
        self.launch_with_failover(resolved, spec, None)
    }

    fn launch_with_failover(
        &mut self,
        resolved: ResolvedWorkflow,
        mut spec: LaunchSpec,
        auto_resume: Option<(super::tracker::LimitPause, Option<String>)>,
    ) -> Result<(String, oneshot::Receiver<WorkflowOutcome>), LaunchError> {
        self.reap_terminal_runs();
        if self.active.len().saturating_add(self.retiring.len())
            >= WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION
        {
            return Err(LaunchError::TooManyActiveRuns);
        }

        let mut execution_script = resolved.script;
        let (run_id, journal, state) = match &spec.resume_run_id {
            Some(run_id) => {
                let existing = self
                    .tracker
                    .lock()
                    .get(run_id)
                    .ok_or_else(|| LaunchError::UnknownRun(run_id.clone()))?;
                if !existing.status.is_resumable() {
                    return Err(LaunchError::NotResumable(
                        existing.status.as_str().to_string(),
                    ));
                }
                if existing.status
                    == crate::session::workflow::tracker::WorkflowRunStatus::BudgetLimited
                    && existing.agents_used >= fuigo_workflow::MAX_AGENT_BUDGET
                {
                    return Err(LaunchError::NotResumable(
                        "maximum agent budget reached; start a new run".into(),
                    ));
                }
                let original_args = self.store.args_for(run_id).ok_or_else(|| {
                    LaunchError::Store("immutable launch args are missing".into())
                })?;
                spec.effort = self.store.effort_for(run_id);
                if original_args != spec.args {
                    return Err(LaunchError::Store(
                        "workflow launch args are immutable across resume".into(),
                    ));
                }
                execution_script = self.store.script_for(run_id).ok_or_else(|| {
                    LaunchError::Store("immutable workflow script is missing".into())
                })?;
                let mut journal = match existing
                    .journal_path
                    .as_ref()
                    .and_then(|p| self.session_dir.as_ref().map(|d| (d, p)))
                {
                    Some((session_dir, relative)) => {
                        let expected = format!("workflows/{run_id}/journal.jsonl");
                        if relative != &expected {
                            return Err(LaunchError::Journal(
                                "persisted journal path does not match its workflow run".into(),
                            ));
                        }
                        Journal::load(session_dir.join(relative))
                            .map_err(|e| LaunchError::Journal(e.to_string()))?
                    }
                    None => Journal::new(None),
                };
                // Recomputed on every load from the escaped range the failure recorded; a failure recorded
                // before R-40 has none and keeps trailing-only recovery.
                match existing.escaped.clone() {
                    Some(escaped) => journal.recover_escaped(
                        escaped,
                        &existing
                            .dispatched
                            .iter()
                            .flatten()
                            .map(|(seq, _)| *seq)
                            .collect(),
                    ),
                    None if existing.status
                        == crate::session::workflow::tracker::WorkflowRunStatus::Failed =>
                    {
                        journal.prune_trailing_host_error(
                            existing.pause_message.as_deref().unwrap_or(""),
                        )
                    }
                    None => Ok(false),
                }
                .map_err(|e| LaunchError::Journal(e.to_string()))?;
                // F1 §3.2: unmatched intents reconcile on the acked `dispatched` evidence, but only when no child of
                // this run can still be live (its last execution has fully drained, or it was restored from disk).
                let child_may_be_live = self.active.contains_key(run_id)
                    || self.retiring.iter().any(|(retiring, _)| retiring == run_id);
                if !child_may_be_live {
                    journal.enable_reconcile(existing.dispatched.as_ref().map(|dispatched| {
                        dispatched
                            .iter()
                            .map(|(seq, child)| {
                                (
                                    *seq,
                                    self.child_session_on_disk(child).then(|| child.clone()),
                                )
                            })
                            .collect()
                    }));
                }
                let state = {
                    let mut tracker = self.tracker.lock();
                    tracker.reconcile_agents_used(run_id, journal.agent_reservation_count());
                    tracker.resume_run(run_id, spec.agent_budget)
                }
                .ok_or_else(|| {
                    if existing.status
                        == crate::session::workflow::tracker::WorkflowRunStatus::BudgetLimited
                    {
                        LaunchError::BudgetNotRaised {
                            used: existing.agents_used,
                            limit: existing.agent_budget.unwrap_or(0),
                        }
                    } else {
                        LaunchError::NotResumable(existing.status.as_str().into())
                    }
                })?;

                (run_id.clone(), journal, state)
            }
            None => {
                if resolved.source == WorkflowSource::Builtin {
                    super::registry::fill_advisor_model(
                        &resolved.meta.name,
                        &mut spec.args,
                        crate::config::workflows_advisor_model,
                    );
                }
                let run_id = format!("wf_{}", uuid::Uuid::now_v7().simple());
                let agent_budget = spec.agent_budget.unwrap_or(WORKFLOW_DEFAULT_AGENT_BUDGET);
                self.store
                    .register(&run_id, &execution_script, &spec.args, spec.effort)
                    .map_err(|error| LaunchError::Store(error.to_string()))?;
                let journal_rel = format!("workflows/{run_id}/journal.jsonl");
                // Write the v2 header now, at creation: it is the positive evidence that lets a run
                // paused or stopped before its first journaled step resume as a fresh start instead
                // of loading as a legacy journal (`Journal::create`).
                let journal = match self.session_dir.as_ref().map(|d| d.join(&journal_rel)) {
                    Some(path) => Journal::create(path).map_err(|error| {
                        self.store.remove(&run_id);
                        LaunchError::Journal(error.to_string())
                    })?,
                    None => Journal::new(None),
                };
                let state = self.tracker.lock().start_run(
                    run_id.clone(),
                    resolved.meta.name.clone(),
                    spec.objective.clone(),
                    resolved.meta.phases,
                    Some(agent_budget),
                    self.session_dir.as_ref().map(|_| journal_rel),
                );
                let state = if resolved.source == WorkflowSource::Builtin {
                    self.tracker
                        .lock()
                        .set_builtin(&run_id, resolved.meta.name)
                        .unwrap_or(state)
                } else {
                    state
                };
                (run_id, journal, state)
            }
        };

        if let Err(error) = self.store.persist_now(&state) {
            if spec.resume_run_id.is_some() {
                if let Some(interrupted) = self.tracker.lock().interrupt(
                    &run_id,
                    "workflow state persistence failed before resume; start a new run",
                ) && let Err(persist_error) = self.store.persist(&interrupted)
                {
                    tracing::warn!(run_id = %run_id, %persist_error, "failed to queue interrupted workflow state");
                }
            } else {
                self.tracker.lock().clear_run(&run_id);
                self.store.remove(&run_id);
            }
            return Err(LaunchError::Store(error.to_string()));
        }
        self.notify
            .emit(&state, self.tracker.lock().elapsed_ms(&run_id), 0);

        let active = fuigo_telemetry::activity::WORKFLOW_RUNS_ACTIVE.enter();
        debug_assert!(
            fuigo_telemetry::activity::WORKFLOW_RUNS_ACTIVE.get() >= 1,
            "WorkflowRunStarted must stamp a self-inclusive count"
        );
        log_run_started(
            &run_id,
            &self.session_id,
            &resolved.source,
            &state,
            self.max_concurrent_agents,
            spec.resume_run_id.is_some(),
        );

        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let scratch_dir = self
            .session_dir
            .clone()
            .unwrap_or_else(std::env::temp_dir)
            .join("workflows")
            .join(&run_id)
            .join("scratch");

        let agent_stats = Arc::new(super::host_service::WorkflowAgentStats::default());
        let limit = Arc::new(parking_lot::Mutex::new(None));
        let timers = self.timers.clone();
        let (host_service, host_drained) = spawn_workflow_host_service(
            WorkflowHostParams {
                limit: limit.clone(),
                resume: auto_resume,
                run_id: run_id.clone(),
                max_concurrent_agents: self.max_concurrent_agents,
                cwd: self.cwd.clone(),
                scratch_dir,
                tracker: self.tracker.clone(),
                store: self.store.clone(),
                notify: self.notify.clone(),
                subagent_event_tx: self.subagent_event_tx.clone(),
                parent_session_id: self.session_id.clone(),
                origin_prompt_id: spec.origin_prompt_id.clone(),
                builtin: state.builtin.clone(),
                effort: spec.effort,
                templates: self.templates.clone(),
                telemetry: self.telemetry.clone(),
                stats: agent_stats.clone(),
                cancel: cancel.clone(),
            },
            host_rx,
        );

        let script = execution_script;
        let args = spec.args;
        let exec_cancel = cancel.clone();
        let exec = tokio::task::spawn_blocking(move || {
            fuigo_workflow::engine::run_workflow_escaped(WorkflowRunParams {
                script,
                args,
                journal,
                host_tx,
                cancel: exec_cancel,
                max_ops: WorkflowRunParams::DEFAULT_MAX_OPS,
            })
        });

        let pause_intent = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = oneshot::channel();
        self.active.insert(
            run_id.clone(),
            ActiveRun {
                cancel: cancel.clone(),
                pause_intent: pause_intent.clone(),
                done: done_rx.shared(),
            },
        );

        let (outcome_tx, outcome_rx) = oneshot::channel();
        let tracker = self.tracker.clone();
        let store = self.store.clone();
        let notify = self.notify.clone();
        let session_cmd_tx = self.session_cmd_tx.clone();
        let watcher_run_id = run_id.clone();
        let watcher_origin = spec.origin_prompt_id;
        let watcher_cancel = cancel.clone();
        let watcher_session_id = self.session_id.clone();
        let watcher_agent_stats = agent_stats;
        let execution_epoch = self.tracker.lock().execution_epoch(&run_id).unwrap_or(0);
        tokio::spawn(async move {
            let _active = active;
            let (mut outcome, escaped) = exec.await.unwrap_or_else(|e| {
                (
                    WorkflowOutcome::Failed {
                        error: format!("workflow executor panicked: {e}"),
                    },
                    0..0,
                )
            });
            if !host_service.is_finished() {
                watcher_cancel.cancel();
            }
            let host_drain =
                tokio::time::timeout(std::time::Duration::from_secs(25), host_drained).await;
            let drain_failed = !matches!(host_drain, Ok(Ok(HostDrainOutcome::Drained)));
            if drain_failed {
                host_service.abort();
            }
            let _ = host_service.await;
            if drain_failed {
                tracing::warn!(run_id = %watcher_run_id, "workflow host/child drain did not complete before lifecycle update");
                outcome = WorkflowOutcome::Failed {
                    error:
                        "workflow cleanup did not complete; run is interrupted and cannot resume"
                            .into(),
                };
            }
            let mut arm = None;
            let copies = if state.builtin.as_deref() == Some("best-of-n") {
                let id = watcher_run_id.clone();
                tokio::task::spawn_blocking(move || super::copies::find(&id))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            // Epoch check and lifecycle mutation stay under one lock, or a quick resume could let this stale watcher stomp the successor
            let (epoch_matches, state) = {
                let mut tracker = tracker.lock();
                if tracker.execution_epoch(&watcher_run_id) != Some(execution_epoch) {
                    (false, None)
                } else {
                    if let Some(copies) = copies {
                        let best = match &outcome {
                            WorkflowOutcome::Completed { result } => result["winner"].as_str(),
                            _ => None,
                        };
                        tracker.set_copies(&watcher_run_id, copies, best);
                    }
                    if let Some(pause) = limit.lock().take()
                        && matches!(outcome, WorkflowOutcome::Cancelled)
                        && !drain_failed
                        && !pause_intent.load(Ordering::Relaxed)
                        && tracker
                            .get(&watcher_run_id)
                            .is_some_and(|run| run.status == WorkflowRunStatus::Active)
                    {
                        let wait = timers
                            .as_ref()
                            .is_some_and(|timers| timers.can_wait(&pause));
                        let message = super::listing::limit_message(&pause, wait);
                        outcome = WorkflowOutcome::Paused {
                            kind: fuigo_workflow::PauseKind::BackOff,
                            message: message.clone(),
                        };
                        (true, tracker.pause_limit(&watcher_run_id, pause, message))
                    } else {
                        (
                            true,
                            settle_finished_run(
                                &mut tracker,
                                &watcher_run_id,
                                drain_failed,
                                pause_intent.load(Ordering::Relaxed),
                                &outcome,
                                escaped,
                            ),
                        )
                    }
                }
            };
            if !epoch_matches {
                // A quick resume took over; close this episode as superseded (cumulative fields may reflect the successor)
                let (elapsed, agents_used, agent_budget) = {
                    let tracker = tracker.lock();
                    let run = tracker.get(&watcher_run_id);
                    (
                        tracker.elapsed_ms(&watcher_run_id),
                        run.as_ref().map(|run| run.agents_used).unwrap_or_default(),
                        run.as_ref().and_then(|run| run.agent_budget),
                    )
                };
                log_run_ended(
                    RunEndMetadata {
                        run_id: &watcher_run_id,
                        parent_session_id: &watcher_session_id,
                        status: fuigo_telemetry::events::WorkflowRunEndStatus::Superseded,
                        duration_ms: elapsed,
                        agents_used,
                        agent_budget,
                    },
                    &watcher_agent_stats,
                );
                let _ = done_tx.send(());
                let _ = outcome_tx.send(outcome);
                return;
            }
            if state.is_none() {
                // The run left the tracker; close the episode so its `workflow_run_started` is not orphaned
                log_run_ended(
                    RunEndMetadata {
                        run_id: &watcher_run_id,
                        parent_session_id: &watcher_session_id,
                        status: fuigo_telemetry::events::WorkflowRunEndStatus::Interrupted,
                        duration_ms: 0,
                        agents_used: 0,
                        agent_budget: None,
                    },
                    &watcher_agent_stats,
                );
            }
            if let Some(mut state) = state {
                let mut persisted = true;
                // A run cleared under its finishing watcher has no state left to write; it still ended as it
                // reports. Its source is unregistered before the storage tombstones it.
                if let Err(error) = store.persist_ack(&state).await
                    && store.script_for(&watcher_run_id).is_some()
                {
                    tracing::warn!(run_id = %watcher_run_id, %error, "workflow terminal manifest was not durably written");
                    outcome = WorkflowOutcome::Failed {
                        error: format!(
                            "workflow terminal state could not be persisted: {error}; run is interrupted"
                        ),
                    };
                    state = tracker
                        .lock()
                        .interrupt(
                            &watcher_run_id,
                            format!(
                                "workflow terminal state could not be persisted: {error}; start a new run"
                            ),
                        )
                        .unwrap_or(state);
                    if let Err(interrupt_error) = store.persist_ack(&state).await {
                        persisted = false;
                        tracing::error!(run_id = %watcher_run_id, %interrupt_error, "failed to persist workflow interruption marker");
                    }
                }
                // Emit before the persist-failure return: every start event gets an end event
                let elapsed = tracker.lock().elapsed_ms(&watcher_run_id);
                log_run_ended(
                    RunEndMetadata {
                        run_id: &watcher_run_id,
                        parent_session_id: &watcher_session_id,
                        status: run_ended_status(state.status),
                        duration_ms: elapsed,
                        agents_used: state.agents_used,
                        agent_budget: state.agent_budget,
                    },
                    &watcher_agent_stats,
                );
                if !persisted {
                    let _ = done_tx.send(());
                    let _ = outcome_tx.send(outcome);
                    return;
                }
                notify.broadcast(&state, elapsed, 0, true);
                if state.status == WorkflowRunStatus::BackOffPaused && state.limit_pause.is_some() {
                    arm = Some(state);
                } else if state.status.is_completion_reportable() {
                    let _ = session_cmd_tx.send(
                        crate::session::commands::SessionCommand::WorkflowCompletionTurn {
                            run_id: watcher_run_id.clone(),
                            revision: state.revision,
                            origin_prompt_id: watcher_origin,
                        },
                    );
                }
            }
            let _ = done_tx.send(());
            let _ = outcome_tx.send(outcome);
            if let (Some(timers), Some(state)) = (timers, arm) {
                timers.arm(state);
            }
        });

        Ok((run_id, outcome_rx))
    }

    #[cfg(test)]
    pub(crate) fn test_bundle() -> (
        Arc<tokio::sync::Mutex<WorkflowManager>>,
        Arc<parking_lot::Mutex<WorkflowTracker>>,
    ) {
        Self::test_bundle_with_session_dir(None)
    }

    #[cfg(test)]
    pub(crate) fn test_bundle_with_session_dir(
        session_dir: Option<PathBuf>,
    ) -> (
        Arc<tokio::sync::Mutex<WorkflowManager>>,
        Arc<parking_lot::Mutex<WorkflowTracker>>,
    ) {
        let tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::default()));
        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        let (persist_tx, _persist_rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::new(
            crate::session::workflow::store::test_writer_for(session_dir.clone()),
            persist_tx.clone(),
        );
        let notify = super::notify::WorkflowNotifySender::new(
            agent_client_protocol::SessionId::new("test-session"),
            fuigo_acp_lib::AcpAgentGatewaySender::new(gateway_tx),
            persist_tx,
            store.clone(),
        );
        let manager = Arc::new(tokio::sync::Mutex::new(WorkflowManager::new(
            "test-session".into(),
            session_dir,
            std::env::temp_dir(),
            tracker.clone(),
            store,
            notify,
            mpsc::unbounded_channel().0,
            Arc::new(|_, _, _| {}),
            mpsc::unbounded_channel().0,
            std::collections::HashMap::new(),
            super::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
        )));
        (manager, tracker)
    }

    /// Whether `child` left a finished session record under this session, the same record `resume_from` continues
    /// from (`agent/subagent/mod.rs` `durable_resume_source_for`), and the child session it names is on disk
    /// (its `summary.json`, the first file the resume copy reads). A crashed child's `running` record is
    /// healed to `cancelled` when the session loads; until then it is not evidence.
    fn child_session_on_disk(&self, child: &str) -> bool {
        let Some(session_dir) = &self.session_dir else {
            return false;
        };
        let safe_id = |id: &str| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        if !safe_id(child) {
            return false;
        }
        let Ok(bytes) = std::fs::read(session_dir.join("subagents").join(child).join("meta.json"))
        else {
            return false;
        };
        let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return false;
        };
        let Some(child_session_id) = meta
            .get("child_session_id")
            .and_then(|v| v.as_str())
            .filter(|id| safe_id(id))
        else {
            return false;
        };
        let child_session = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new(child_session_id),
            cwd: meta
                .get("child_cwd")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        };
        let child_dir = crate::session::persistence::session_dir(&child_session);
        meta.get("parent_session_id").and_then(|v| v.as_str()) == Some(self.session_id.as_str())
            && matches!(
                meta.get("status").and_then(|v| v.as_str()),
                Some("completed" | "failed" | "cancelled")
            )
            && child_dir.join(crate::session::storage::SUMMARY_FILE).is_file()
            // The same check the resume makes (`agent/subagent/mod.rs`): a transcript that loads and is not empty.
            && crate::session::storage::jsonl::JsonlStorageAdapter::with_root(
                crate::util::fuigo_home::fuigo_home(),
            )
            .load_chat_history_from_dir(&child_dir, None)
            .is_ok_and(|items| !items.is_empty())
    }

    fn reap_terminal_runs(&mut self) {
        // A drained pause has no live child and must reconcile from the journal even without a restart.
        self.active
            .retain(|_, run| run.done.clone().now_or_never().is_none());
        let terminal: Vec<String> = self
            .active
            .keys()
            .filter(|run_id| {
                self.tracker
                    .lock()
                    .get(run_id)
                    .is_some_and(|state| state.status.is_terminal())
            })
            .cloned()
            .collect();
        for run_id in terminal {
            if let Some(run) = self.active.remove(&run_id) {
                self.retiring.push((run_id.to_owned(), run.done));
            }
        }

        self.retiring
            .retain(|(_, done)| done.clone().now_or_never().is_none());
    }

    fn reap_if_terminal(&mut self, run_id: &str) -> bool {
        let terminal = self
            .tracker
            .lock()
            .get(run_id)
            .is_some_and(|s| s.status.is_terminal());
        if terminal && let Some(run) = self.active.remove(run_id) {
            self.retiring.push((run_id.to_owned(), run.done));
        }
        terminal
    }

    /// Resolves once the stopped or paused run's agents have ended, the creation of their copies included, and its state
    /// names the copies. `None` when nothing of the run is left to wait for.
    pub(crate) fn run_done(&self, run_id: &str) -> Option<RunDone> {
        let retiring = self.retiring.iter().rev();
        retiring
            .clone()
            .find(|(id, _)| id == run_id)
            .map(|(_, done)| done.clone())
            .or_else(|| self.active.get(run_id).map(|run| run.done.clone()))
    }

    fn cancel_children_for_run(&self, run_id: &str) -> bool {
        let (respond_to, _response) = oneshot::channel();
        self.subagent_event_tx
            .send(
                fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent::Cancel(
                    fuigo_tools::implementations::fuigo_build::task::types::SubagentCancelRequest {
                        parent_session_id: Some(self.session_id.clone()),
                        target: fuigo_tools::implementations::fuigo_build::task::types::SubagentCancelTarget::WorkflowRunId(
                            run_id.to_owned(),
                        ),
                        respond_to,
                    },
                ),
            )
            .is_ok()
    }

    pub(crate) fn pause(&mut self, run_id: &str) -> bool {
        if self.reap_if_terminal(run_id) {
            return false;
        }
        let Some(run) = self.active.remove(run_id) else {
            return false;
        };
        run.pause_intent.store(true, Ordering::Relaxed);
        run.cancel.cancel();
        let _ = self.cancel_children_for_run(run_id);
        self.retiring.push((run_id.to_owned(), run.done));
        let paused = {
            let mut tracker = self.tracker.lock();
            let active = tracker
                .get(run_id)
                .is_some_and(|state| !state.status.is_terminal());
            if active {
                let state = tracker.pause_user(run_id, None);
                state.map(|state| (state, tracker.elapsed_ms(run_id)))
            } else {
                None
            }
        };
        if let Some((state, elapsed)) = paused {
            self.notify.emit(&state, elapsed, 0);
        }
        true
    }

    pub(crate) fn cancel(&mut self, run_id: &str) -> bool {
        if self.reap_if_terminal(run_id) {
            return false;
        }
        if let Some(run) = self.active.remove(run_id) {
            run.cancel.cancel();
            let _ = self.cancel_children_for_run(run_id);
            self.retiring.push((run_id.to_owned(), run.done));
            let state = {
                let mut tracker = self.tracker.lock();
                match tracker.get(run_id) {
                    Some(state) if !state.status.is_terminal() => {
                        tracker.apply_outcome(run_id, &WorkflowOutcome::Cancelled)
                    }
                    _ => None,
                }
            };
            if state.is_some() {
                let (state, elapsed) = {
                    let tracker = self.tracker.lock();
                    (
                        tracker.get(run_id).expect("run still tracked"),
                        tracker.elapsed_ms(run_id),
                    )
                };
                self.notify.emit(&state, elapsed, 0);
            }
            return true;
        }
        let _ = self.cancel_children_for_run(run_id);
        let state = {
            let mut tracker = self.tracker.lock();
            match tracker.get(run_id) {
                Some(state) if !state.status.is_terminal() => {
                    tracker.apply_outcome(run_id, &WorkflowOutcome::Cancelled)
                }
                _ => None,
            }
        };
        match state {
            Some(_) => {
                let (state, elapsed) = {
                    let tracker = self.tracker.lock();
                    (
                        tracker.get(run_id).expect("run still tracked"),
                        tracker.elapsed_ms(run_id),
                    )
                };
                self.notify.emit(&state, elapsed, 0);
                true
            }
            None => false,
        }
    }

    /// Pause or stop the run whose id or display name is `key`, returning its
    /// state as of before the op.
    pub(crate) fn control_run(
        &mut self,
        key: &str,
        control: WorkflowControl,
    ) -> Result<WorkflowRunState, ControlError> {
        let run = {
            let tracker = self.tracker.lock();
            tracker
                .find_run_id(key)
                .and_then(|run_id| tracker.get(&run_id))
        }
        .ok_or_else(|| ControlError::UnknownRun(key.to_owned()))?;
        let not_applicable = |status: WorkflowRunStatus| ControlError::NotApplicable {
            name: run.name.clone(),
            status,
            control,
        };
        if !run.status.accepts(control) {
            return Err(not_applicable(run.status));
        }
        let applied = match control {
            WorkflowControl::Pause => self.pause(&run.run_id),
            WorkflowControl::Stop => self.cancel(&run.run_id),
        };
        if applied {
            Ok(run)
        } else {
            // The run finished between the gate and the op; report the status it reached.
            let status = self
                .tracker
                .lock()
                .get(&run.run_id)
                .map_or(run.status, |state| state.status);
            Err(not_applicable(status))
        }
    }

    /// The workflow tool's pause/stop: [`Self::control_run`] as a launch ack.
    /// The tool already reports the stop. A slash stop normally needs a completion
    /// wake unless its reply included the retained copies.
    pub(crate) fn control_ack(&mut self, key: &str, control: WorkflowControl) -> WorkflowLaunchAck {
        match self.control_run(key, control) {
            Ok(run) => {
                if control == WorkflowControl::Stop {
                    self.tracker.lock().mark_completion_reported(&run.run_id);
                }
                WorkflowLaunchAck::Controlled {
                    run_id: run.run_id,
                    name: run.name,
                    control,
                }
            }
            Err(e @ ControlError::UnknownRun(_)) => WorkflowLaunchAck::Rejected {
                code: "workflow_control_unknown_run",
                detail: e.to_string(),
            },
            Err(e @ ControlError::NotApplicable { .. }) => WorkflowLaunchAck::Rejected {
                code: "workflow_control_not_applicable",
                detail: e.to_string(),
            },
        }
    }

    pub(crate) async fn cancel_all_and_drain(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<(), Vec<String>> {
        if let Some(timers) = self.timers.take() {
            timers.shutdown.cancel();
        }
        let active: Vec<(String, ActiveRun)> = self.active.drain().collect();
        for (run_id, run) in &active {
            run.cancel.cancel();
            let _ = self.cancel_children_for_run(run_id);
        }
        let mut pending: Vec<(Option<String>, RunDone)> = active
            .into_iter()
            .map(|(run_id, run)| (Some(run_id), run.done))
            .collect();
        pending.extend(
            self.retiring
                .drain(..)
                .map(|(run_id, done)| (Some(run_id), done)),
        );

        let mut timed_out = Vec::new();
        let deadline = tokio::time::Instant::now() + timeout;
        let mut pending = pending.into_iter();
        while let Some((run_id, done)) = pending.next() {
            if tokio::time::timeout_at(deadline, done).await.is_err() {
                if let Some(run_id) = run_id {
                    timed_out.push(run_id);
                }
                timed_out.extend(pending.filter_map(|(run_id, _)| run_id));
                break;
            }
        }
        if timed_out.is_empty() {
            return Ok(());
        }

        tracing::warn!(
            run_ids = ?timed_out,
            "workflow shutdown drain timed out; marking runs interrupted"
        );
        for run_id in &timed_out {
            if self
                .tracker
                .lock()
                .get(run_id)
                .is_some_and(|s| s.status.is_terminal() || s.status.is_paused())
            {
                continue;
            }
            let state = {
                let mut tracker = self.tracker.lock();
                tracker.interrupt(
                    run_id,
                    "session shutdown timed out before workflow cleanup completed; the run cannot resume",
                )
            };
            if let Some(state) = state {
                if let Err(error) = self.store.persist_now(&state) {
                    tracing::error!(%run_id, %error, "failed to persist workflow shutdown interruption");
                }
                let elapsed = self.tracker.lock().elapsed_ms(run_id);
                self.notify.broadcast(&state, elapsed, 0, true);
            }
        }
        Err(timed_out)
    }

    #[cfg(test)]
    pub(crate) fn test_insert_active_run(&mut self, run_id: String, done: oneshot::Receiver<()>) {
        self.active.insert(
            run_id,
            ActiveRun {
                cancel: CancellationToken::new(),
                pause_intent: Arc::new(AtomicBool::new(false)),
                done: done.shared(),
            },
        );
    }

    pub(crate) fn script_copy_for(&self, run_id: &str) -> Option<String> {
        self.store.script_for(run_id)
    }

    pub(crate) fn script_copy_path(&self, run_id: &str) -> Option<std::path::PathBuf> {
        self.store.script_copy_path(run_id)
    }

    pub(crate) fn args_copy_for(&self, run_id: &str) -> serde_json::Value {
        self.store
            .args_for(run_id)
            .unwrap_or(serde_json::Value::Null)
    }
}

/// The lifecycle a finished run settles into, from the engine's outcome and the manager's pause intent.
///
/// A paused run ends `Cancelled` (the pause fires the run's stop signal) or, if the script reached its
/// own pause first, `Paused`; either way the user's pause wins. This relies on the engine reporting a
/// host request lost to the stop's teardown as `Cancelled`, not `Failed` (P38-F): a `Failed` here would
/// overwrite the eager `UserPaused` below.
fn settle_finished_run(
    tracker: &mut WorkflowTracker,
    run_id: &str,
    drain_failed: bool,
    pause_intent: bool,
    outcome: &WorkflowOutcome,
    escaped: std::ops::Range<u64>,
) -> Option<WorkflowRunState> {
    if drain_failed {
        tracker.interrupt(
            run_id,
            "workflow cleanup timed out or could not be acknowledged; start a new run",
        )
    } else if pause_intent
        && matches!(
            outcome,
            WorkflowOutcome::Cancelled | WorkflowOutcome::Paused { .. }
        )
    {
        tracker.pause_user(run_id, None)
    } else {
        tracker.apply_outcome_escaped(run_id, outcome, Some(escaped))
    }
}

fn log_run_started(
    run_id: &str,
    parent_session_id: &str,
    source: &WorkflowSource,
    state: &crate::session::workflow::tracker::WorkflowRunState,
    max_concurrent_agents: usize,
    resumed: bool,
) {
    use fuigo_telemetry::events::{WorkflowRunStarted, WorkflowSourceKind};
    fuigo_telemetry::session_ctx::log_event(WorkflowRunStarted {
        run_id: run_id.to_owned(),
        parent_session_id: parent_session_id.to_owned(),
        source: match source {
            WorkflowSource::Builtin => WorkflowSourceKind::Builtin,
            WorkflowSource::Inline => WorkflowSourceKind::Inline,
            WorkflowSource::File(_) => WorkflowSourceKind::File,
        },
        // Only built-in workflow names leave the machine; user script names and paths stay local
        workflow_name: (*source == WorkflowSource::Builtin).then(|| state.name.clone()),
        agent_budget: state.agent_budget,
        max_concurrent_agents: u32::try_from(max_concurrent_agents).unwrap_or(u32::MAX),
        resumed,
    });
}

struct RunEndMetadata<'a> {
    run_id: &'a str,
    parent_session_id: &'a str,
    status: fuigo_telemetry::events::WorkflowRunEndStatus,
    duration_ms: u64,
    agents_used: u64,
    agent_budget: Option<u64>,
}

fn log_run_ended(episode: RunEndMetadata<'_>, stats: &super::host_service::WorkflowAgentStats) {
    fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::WorkflowRunEnded {
        run_id: episode.run_id.to_owned(),
        parent_session_id: episode.parent_session_id.to_owned(),
        status: episode.status,
        duration_ms: episode.duration_ms,
        agents_used: episode.agents_used,
        agent_budget: episode.agent_budget,
        agents_failed: stats.agents_failed.load(Ordering::Relaxed),
        peak_concurrent_agents: stats.peak_concurrent.load(Ordering::Relaxed),
        slot_waits: stats.slot_waits.load(Ordering::Relaxed),
        slot_wait_ms_total: stats.slot_wait_ms_total.load(Ordering::Relaxed),
        slot_wait_ms_max: stats.slot_wait_ms_max.load(Ordering::Relaxed),
    });
}

/// Exhaustive so a new tracker status forces a decision here.
fn run_ended_status(
    status: crate::session::workflow::tracker::WorkflowRunStatus,
) -> fuigo_telemetry::events::WorkflowRunEndStatus {
    use crate::session::workflow::tracker::WorkflowRunStatus as S;
    use fuigo_telemetry::events::WorkflowRunEndStatus as E;
    match status {
        S::Active => E::Active,
        S::UserPaused => E::UserPaused,
        S::BackOffPaused => E::BackOffPaused,
        S::NoProgressPaused => E::NoProgressPaused,
        S::InfraPaused => E::InfraPaused,
        S::Blocked => E::Blocked,
        S::BudgetLimited => E::BudgetLimited,
        S::Interrupted => E::Interrupted,
        S::Complete => E::Complete,
        S::Failed => E::Failed,
        S::Cancelled => E::Cancelled,
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::persistence::PersistenceMsg;
    use crate::session::workflow::registry::resolve_inline;

    type SubagentEventRx = mpsc::UnboundedReceiver<
        fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent,
    >;
    type CancelLog = Arc<
        parking_lot::Mutex<
            Vec<fuigo_tools::implementations::fuigo_build::task::types::SubagentCancelTarget>,
        >,
    >;
    /// How the test persistence answers the first manifest write that records a dispatched seq (once each).
    #[derive(Clone, Copy)]
    enum AckFault {
        Fail,
        Hold,
    }
    type AckFaults = Arc<parking_lot::Mutex<std::collections::BTreeMap<u64, AckFault>>>;

    /// How long a test waits on a workflow channel before it declares the run wedged.
    ///
    /// Deliberately longer than the watcher's own 25 s host-drain bound, so a slow drain
    /// surfaces as the run's own `Failed { .. }` outcome and only a run that never reports
    /// at all trips this. Every healthy wait in this module completes in milliseconds;
    /// the bound is not a tuning knob, it converts "wedged forever" into a named failure.
    const WORKFLOW_TEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(40);

    /// Run one workflow test on its own current-thread runtime.
    ///
    /// Not `#[tokio::test]`, for one reason: dropping a runtime WAITS, unboundedly, for its
    /// `spawn_blocking` tasks, and a workflow's engine runs on exactly such a thread. Measured
    /// at the accepted baseline `2eb306e`: `active_run_admission_is_bounded_per_session` had
    /// PASSED its body and then sat in `BlockingPool::shutdown` for half an hour, because the
    /// engine thread it left behind was parked in `release_agent_calls`. A wedged run therefore
    /// turned even a bounded wait into a hang at teardown, with the diagnosis never printed
    /// (libtest holds a test's captured output until the test returns).
    ///
    /// Here teardown is bounded, and a blocking thread that outlives the bound FAILS the test
    /// (naming how many), instead of being waited for or silently leaked.
    fn run_workflow_test<F: std::future::Future<Output = ()>>(test: F) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // `spawn_blocking` threads are the only threads a current-thread runtime starts, so
        // started-minus-stopped is exactly the number of engine threads still alive.
        let alive = Arc::new(AtomicUsize::new(0));
        let (on_start, on_stop) = (alive.clone(), alive.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .on_thread_start(move || {
                on_start.fetch_add(1, Ordering::SeqCst);
            })
            .on_thread_stop(move || {
                on_stop.fetch_sub(1, Ordering::SeqCst);
            })
            .build()
            .expect("test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(test);
        }));
        // Drop the runtime exactly as a `#[tokio::test]` would (scheduler shutdown first, which
        // drops the host service and so releases any engine thread waiting on it, then a wait
        // for the blocking pool), but on a helper thread, so the wait can be bounded.
        // `Runtime::shutdown_timeout` is NOT equivalent: it waits for the blocking pool BEFORE
        // the scheduler has dropped its tasks, so every healthy engine thread would time out.
        let grace = shutdown_grace();
        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let teardown = std::thread::Builder::new()
            .name("workflow-test-runtime-drop".into())
            .spawn(move || {
                drop(runtime);
                let _ = dropped_tx.send(());
            })
            .expect("spawn runtime teardown thread");
        let torn_down = dropped_rx.recv_timeout(grace).is_ok();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
        assert!(
            torn_down,
            "workflow test `{}` finished, but its runtime could not be torn down within {}s: \
             {} blocking thread(s) were still running, so a workflow engine thread is wedged \
             (most likely parked in `release_agent_calls`, waiting for a reply the host will \
             never send). Teardown is bounded so this is a named failure and not a hang \
             (R012 section 9b).",
            std::thread::current().name().unwrap_or("<unnamed>"),
            grace.as_secs_f32(),
            alive.load(Ordering::SeqCst),
        );
        teardown.join().expect("runtime teardown thread");
    }

    /// Healthy tests release their blocking threads in milliseconds; this only bounds a wedge.
    const RUNTIME_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

    thread_local! {
        /// Lets the test that proves the bound shorten it; nothing else may.
        static DEADLINE_OVERRIDE: std::cell::Cell<Option<std::time::Duration>> =
            const { std::cell::Cell::new(None) };
        static SHUTDOWN_GRACE_OVERRIDE: std::cell::Cell<Option<std::time::Duration>> =
            const { std::cell::Cell::new(None) };
    }

    fn shutdown_grace() -> std::time::Duration {
        SHUTDOWN_GRACE_OVERRIDE
            .with(std::cell::Cell::get)
            .unwrap_or(RUNTIME_SHUTDOWN_GRACE)
    }

    fn workflow_test_deadline() -> std::time::Duration {
        DEADLINE_OVERRIDE
            .with(std::cell::Cell::get)
            .unwrap_or(WORKFLOW_TEST_DEADLINE)
    }

    /// Everything the manager knows about why a run has not reported, for a failure message.
    fn stall_diagnosis(manager: &WorkflowManager, waiting_for: &str, site: &str) -> String {
        let thread = std::thread::current();
        let mut runs = Vec::new();
        let tracker = manager.tracker.lock();
        for (run_id, active) in &manager.active {
            let state = tracker.get(run_id);
            runs.push(format!(
                "active {run_id}: tracker_status={} agents_used={:?} cancelled={} pause_intent={}",
                state
                    .as_ref()
                    .map(|s| s.status.as_str())
                    .unwrap_or("<absent>"),
                state.as_ref().map(|s| s.agents_used),
                active.cancel.is_cancelled(),
                active.pause_intent.load(Ordering::Relaxed),
            ));
        }
        for (run_id, _) in &manager.retiring {
            runs.push(format!(
                "retiring {run_id}: tracker_status={}",
                tracker
                    .get(run_id)
                    .map(|s| s.status.as_str())
                    .unwrap_or("<absent>"),
            ));
        }
        format!(
            "workflow test wedged: test `{}` at {site} waited {}s for {waiting_for} and it never \
             arrived. The wait is bounded so a wedged workflow fails with this diagnosis rather \
             than hanging the suite (a hang produces no failing set). Manager state: [{}]. Either \
             the workflow executor never finished (blocked in run_workflow), the host service \
             never drained, or the terminal-state persist was never acknowledged.",
            thread.name().unwrap_or("<unnamed>"),
            workflow_test_deadline().as_secs_f32(),
            runs.join("; "),
        )
    }

    async fn await_outcome(
        manager: &WorkflowManager,
        rx: oneshot::Receiver<WorkflowOutcome>,
        site: &str,
    ) -> Result<WorkflowOutcome, oneshot::error::RecvError> {
        match tokio::time::timeout(workflow_test_deadline(), rx).await {
            Ok(result) => result,
            Err(_) => panic!(
                "{}",
                stall_diagnosis(manager, "the run's WorkflowOutcome", site)
            ),
        }
    }

    async fn next_event(
        manager: &WorkflowManager,
        rx: &mut SubagentEventRx,
        what: &str,
        site: &str,
    ) -> fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent {
        match tokio::time::timeout(workflow_test_deadline(), rx.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => panic!("{what}: subagent event channel closed before it arrived ({site})"),
            Err(_) => panic!(
                "{}",
                stall_diagnosis(manager, &format!("the subagent event `{what}`"), site)
            ),
        }
    }

    /// The run's outcome; a wedged run or a dropped sender is a named failure.
    macro_rules! outcome_of {
        ($manager:expr, $rx:expr) => {
            await_outcome(&$manager, $rx, concat!(file!(), ":", line!()))
                .await
                .expect("workflow watcher dropped its outcome sender without reporting")
        };
    }
    /// Wait for the run to settle and discard how; still bounded.
    macro_rules! settled_of {
        ($manager:expr, $rx:expr) => {
            let _ = await_outcome(&$manager, $rx, concat!(file!(), ":", line!())).await;
        };
    }
    macro_rules! event_of {
        ($manager:expr, $rx:expr, $what:expr) => {
            next_event(&$manager, &mut $rx, $what, concat!(file!(), ":", line!())).await
        };
    }

    fn test_manager(session_dir: Option<PathBuf>) -> (WorkflowManager, SubagentEventRx) {
        let (manager, events, _cancels) = test_manager_with_cancels(session_dir);
        (manager, events)
    }

    fn test_manager_with_cancels(
        session_dir: Option<PathBuf>,
    ) -> (WorkflowManager, SubagentEventRx, CancelLog) {
        test_manager_with_ack_faults(session_dir, AckFaults::default())
    }

    fn test_manager_with_ack_faults(
        session_dir: Option<PathBuf>,
        faults: AckFaults,
    ) -> (WorkflowManager, SubagentEventRx, CancelLog) {
        restored_test_manager(session_dir, faults, Vec::new())
    }

    fn restored_test_manager(
        session_dir: Option<PathBuf>,
        faults: AckFaults,
        restored: Vec<crate::session::workflow::store::RestoredWorkflowRun>,
    ) -> (WorkflowManager, SubagentEventRx, CancelLog) {
        use fuigo_tools::implementations::fuigo_build::task::types::{
            SubagentCancelOutcome, SubagentEvent,
        };

        let (subagent_tx, mut raw_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let cancels: CancelLog = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let cancels_stub = cancels.clone();
        tokio::spawn(async move {
            while let Some(event) = raw_rx.recv().await {
                match event {
                    SubagentEvent::Cancel(request) => {
                        cancels_stub.lock().push(request.target.clone());
                        let _ = request.respond_to.send(SubagentCancelOutcome::Cancelled);
                    }
                    other => {
                        if event_tx.send(other).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let (persist_tx, mut persist_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(message) = persist_rx.recv().await {
                if let PersistenceMsg::WorkflowRunStateAndAck {
                    manifest,
                    respond_to,
                } = message
                {
                    let fault = manifest.state.dispatched.as_ref().and_then(|dispatched| {
                        let mut faults = faults.lock();
                        dispatched.keys().find_map(|seq| faults.remove(seq))
                    });
                    match fault {
                        None => {
                            let _ = respond_to.send(Ok(()));
                        }
                        Some(AckFault::Fail) => {
                            let _ = respond_to.send(Err(std::io::Error::other("disk full")));
                        }
                        Some(AckFault::Hold) => held.push(respond_to),
                    }
                }
            }
        });
        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        let (store, snapshots) = WorkflowRunStore::from_restored(
            crate::session::workflow::store::test_writer_for(session_dir.clone()),
            persist_tx.clone(),
            restored,
        );
        let notify = WorkflowNotifySender::new(
            agent_client_protocol::SessionId::new("test-session"),
            fuigo_acp_lib::AcpAgentGatewaySender::new(gateway_tx),
            persist_tx,
            store.clone(),
        );
        let tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::from_snapshot(
            snapshots,
        )));
        let manager = WorkflowManager::new(
            "test-session".into(),
            session_dir,
            std::env::temp_dir(),
            tracker,
            store,
            notify,
            subagent_tx,
            Arc::new(|_, _, _| {}),
            mpsc::unbounded_channel().0,
            HashMap::new(),
            crate::session::workflow::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
        );
        (manager, event_rx, cancels)
    }

    fn spec() -> LaunchSpec {
        LaunchSpec {
            objective: "obj".into(),
            args: serde_json::json!({}),
            agent_budget: None,
            effort: None,
            resume_run_id: None,
            origin_prompt_id: None,
        }
    }

    fn parallel_n_script(n: usize) -> String {
        format!(
            "let meta = #{{ name: \"t\", description: \"d\" }};\n\
             let jobs = [];\n\
             let i = 0;\n\
             while i < {n} {{\n\
                 jobs.push(#{{ prompt: \"work \" + i.to_string() }});\n\
                 i += 1;\n\
             }}\n\
             let results = parallel(jobs);\n\
             complete(results.len());"
        )
    }

    /// The next subagent event, which must be a spawn. Bounded by the module's wedge deadline like every other must-arrive
    /// wait here. It used to be a fixed 2 s, which a loaded host exceeds before the engine's blocking thread compiles the
    /// script and dispatches its first agent ("expected spawn, timed out").
    async fn recv_spawn(
        manager: &WorkflowManager,
        rx: &mut SubagentEventRx,
        site: &str,
    ) -> fuigo_tools::implementations::fuigo_build::task::types::SubagentSpawnRequest {
        use fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent;
        match next_event(manager, rx, "spawn", site).await {
            SubagentEvent::Spawn(req) => req,
            _ => panic!("expected spawn, got a non-spawn event ({site})"),
        }
    }

    macro_rules! spawn_of {
        ($manager:expr, $rx:expr) => {
            recv_spawn(&$manager, &mut $rx, concat!(file!(), ":", line!())).await
        };
    }

    mod limit_tests {
        use super::*;
        use crate::agent::folder_trust::record_for_test;
        use crate::session::acp_session::sampler_turn::{
            bind_refusal_prompt, user_turn_cleared_hold,
        };
        use fuigo_sampling_types::refusal::{PromptSM, PromptState};
        use fuigo_tools::implementations::fuigo_build::task::types::{
            SubagentEvent, SubagentResult,
        };

        async fn wait_for_pause(
            tracker: &parking_lot::Mutex<WorkflowTracker>,
            id: &str,
            reason: &str,
        ) {
            tokio::time::timeout(workflow_test_deadline(), async {
                while !tracker
                    .lock()
                    .get(id)
                    .unwrap()
                    .pause_message
                    .is_some_and(|msg| msg.contains(reason))
                {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("limit pause reason did not arrive");
        }

        fn write_limited_child(dir: &std::path::Path, child: &str, parent: &str) {
            write_child_session(dir, child);
            let meta = dir.join("subagents").join(child).join("meta.json");
            let mut record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
            record["parent_session_id"] = parent.into();
            std::fs::write(meta, record.to_string()).unwrap();
        }

        fn failover_models() -> crate::agent::models::ModelsManager {
            use crate::agent::config::{Config, default_model_entries};
            let models = crate::agent::models::ModelsManager::default();
            let mut cfg = Config::default();
            cfg.limits.failover_model = Some("alternate".into());
            let mut entry = default_model_entries(&cfg.endpoints)
                .into_values()
                .next()
                .unwrap();
            entry.info.model = "alternate".into();
            entry.info.base_url = "https://other.invalid".into();
            entry.info.hidden = false;
            entry.info.user_selectable = true;
            entry.info.supported_in_api = true;
            entry.api_base_url = None;
            models.apply_config(cfg);
            models.insert_test_entry("alternate", entry);
            models
        }

        #[test]
        fn disk_restart_honors_grandparent_stop_pause_trust_cancel_and_expiry() {
            use crate::session::acp_session::{
                CallRole, ParkGate, held_wakes::HeldWakes, support::create_test_actor,
            };
            use crate::session::quiesce::SessionGuard;
            use crate::session::storage::{Access, JsonlStorageAdapter, StorageAdapter};
            use agent_client_protocol as acp;
            use fuigo_test_support::{MockInferenceServer, ScriptedResponse};
            let test = async {
                for (status, case) in [
                    (402, "resume"),
                    (429, "resume"),
                    (402, "stop"),
                    (429, "trust"),
                    (429, "expired"),
                    (402, "expired-failover"),
                    (402, "unknown-failover"),
                ] {
                    let dir = tempfile::tempdir().unwrap();
                    let info = crate::session::info::Info {
                        id: acp::SessionId::new(uuid::Uuid::now_v7().to_string()),
                        cwd: dir.path().to_string_lossy().into_owned(),
                    };
                    let parent = info.id.to_string();
                    let root = format!("root-{parent}");
                    let root_dir = dir.path().join("ancestor");
                    let root_writer =
                        crate::session::workflow::store::test_writer_for(Some(root_dir.clone()))
                            .unwrap();
                    let server = Arc::new(MockInferenceServer::start().await.unwrap());
                    let client = |gate: ParkGate| {
                        fuigo_sampler::SamplingClient::new(fuigo_sampler::SamplerConfig {
                            model: "test".into(),
                            base_url: server.url(),
                            flux_base_url: Some(server.url()),
                            api_backend: fuigo_sampler::ApiBackend::Responses,
                            dispatch_gate: Some(Arc::new(gate)),
                            ..Default::default()
                        })
                        .unwrap()
                    };
                    {
                        let prompt = Arc::new(std::sync::Mutex::new(PromptSM::new(false)));
                        bind_refusal_prompt(&root, &prompt);
                        let gate = ParkGate::new(
                            root.clone(),
                            CallRole::Main,
                            Some((Default::default(), root_writer.clone())),
                        );
                        server.enqueue_response(
                            "/v1/responses",
                            ScriptedResponse::json(
                                status,
                                serde_json::json!({"error":{"message":"refused"}}),
                            ),
                        );
                        assert!(
                            client(gate)
                                .conversation_stream_responses(
                                    fuigo_sampling_types::ConversationRequest::new()
                                )
                                .await
                                .is_err()
                        );
                        assert_eq!(server.request_count(), 1);
                    }
                    let storage = JsonlStorageAdapter::with_explicit_session_dir(dir.path().into());
                    storage
                        .init_session(&info, acp::ModelId::new("model"))
                        .await
                        .unwrap();
                    drop(storage);
                    let (mut original, mut rx) = test_manager(Some(dir.path().into()));
                    original.session_id.clone_from(&parent);
                    let script = r#"let meta = #{name:"test", description:"d"}; agent("work"); complete("done");"#;
                    let (id, done) = original
                        .launch(resolve_inline(script.into()).unwrap(), spec())
                        .unwrap();
                    let child = spawn_of!(original, rx);
                    let source = child.id.clone();
                    write_limited_child(dir.path(), &source, &parent);
                    let mut result = limited(Some(
                        chrono::Utc::now() + chrono::Duration::milliseconds(200),
                    ));
                    if case == "unknown-failover" {
                        let hit = result.limit.as_mut().unwrap();
                        hit.kind = crate::sampling::LimitKind::Usage;
                        hit.reset_at = None;
                    }
                    child.result_tx.send(result).unwrap();
                    assert!(matches!(
                        outcome_of!(original, done),
                        WorkflowOutcome::Paused { .. }
                    ));
                    let mut state = original.tracker.lock().get(&id).unwrap();
                    if case.starts_with("expired") {
                        let pause = state.limit_pause.as_mut().unwrap();
                        let reset = chrono::Utc::now() - chrono::Duration::days(7);
                        pause.hit.reset_at = Some(reset);
                        pause.paused_at_ms = reset.timestamp_millis() - 1000;
                        state.resume_at_ms = Some(reset.timestamp_millis());
                    }
                    original.store.persist_now(&state).unwrap();
                    drop(original);
                    drop(rx);
                    let storage = JsonlStorageAdapter::with_explicit_session_dir(dir.path().into());
                    let restored = storage
                        .load_session(&info, Access::Reader)
                        .await
                        .unwrap()
                        .workflow_runs;
                    assert_eq!(restored.len(), 1);
                    drop(storage);
                    let (mut manager, mut rx, _) = restored_test_manager(
                        Some(dir.path().into()),
                        Default::default(),
                        restored,
                    );
                    manager.session_id.clone_from(&parent);
                    manager.cwd = dir.path().into();
                    record_for_test(dir.path(), true);
                    let _root = SessionGuard::new(&root, None);
                    let middle = format!("middle-{parent}");
                    let _middle = SessionGuard::new(&middle, Some(&root));
                    let _parent = SessionGuard::new(
                        &parent,
                        Some(if status == 429 { &middle } else { &root }),
                    );
                    let mut actor = create_test_actor(
                        0,
                        100_000,
                        85,
                        mpsc::unbounded_channel().0,
                        mpsc::unbounded_channel().0,
                    )
                    .await;
                    actor.session_info.id = acp::SessionId::new(root.clone());
                    let held = HeldWakes::load(&root_dir, &root_writer).unwrap();
                    assert!(held.terminal);
                    *actor.refusal_prompt.lock().unwrap() = held.refusal_prompt();
                    *actor.held_wakes.lock().unwrap() = held;
                    Arc::get_mut(&mut actor.rebuild_spec)
                        .unwrap()
                        .session_writer = Some(root_writer.clone());
                    bind_refusal_prompt(&root, &actor.refusal_prompt);
                    let tracker = manager.tracker();
                    let manager = Arc::new(tokio::sync::Mutex::new(manager));
                    let child_server = server.clone();
                    let worker = tokio::task::spawn_local(async move {
                        while let Some(SubagentEvent::Spawn(req)) = rx.recv().await {
                            assert_eq!(req.resume_from.as_deref(), Some(source.as_str()));
                            let _child = SessionGuard::new(&req.id, Some(&parent));
                            let sampler =
                                fuigo_sampler::SamplingClient::new(fuigo_sampler::SamplerConfig {
                                    model: "test".into(),
                                    base_url: child_server.url(),
                                    api_backend: fuigo_sampler::ApiBackend::Responses,
                                    dispatch_gate: Some(Arc::new(ParkGate::new(
                                        req.id.clone(),
                                        CallRole::Main,
                                        None,
                                    ))),
                                    ..Default::default()
                                })
                                .unwrap();
                            assert!(
                                sampler
                                    .conversation_stream_responses(
                                        fuigo_sampling_types::ConversationRequest::new()
                                    )
                                    .await
                                    .is_ok()
                            );
                            complete_spawn(req);
                        }
                    });
                    let models = if case.ends_with("failover") {
                        failover_models()
                    } else {
                        Default::default()
                    };
                    let metrics = tokio::runtime::Handle::current().metrics();
                    let tasks = metrics.num_alive_tasks();
                    WorkflowManager::arm_limits(&manager, models).await;
                    if case == "unknown-failover" {
                        assert_eq!(metrics.num_alive_tasks(), tasks, "armed with no reset");
                    }
                    wait_for_pause(
                        &tracker,
                        &id,
                        if case.starts_with("expired") {
                            "expired"
                        } else if case == "unknown-failover" {
                            "reset time unknown"
                        } else {
                            "user turn"
                        },
                    )
                    .await;
                    assert_eq!(server.request_count(), 1);
                    assert_eq!(
                        tracker.lock().get(&id).unwrap().resume_at_ms,
                        state.resume_at_ms
                    );
                    if case == "stop" {
                        assert!(manager.lock().await.cancel(&id));
                    }
                    if case == "trust" {
                        record_for_test(dir.path(), false);
                    }
                    #[allow(
                        clippy::arc_with_non_send_sync,
                        reason = "handle_prompt requires Arc on the local actor thread"
                    )]
                    let actor = Arc::new(actor);
                    let _ = actor
                        .handle_prompt(
                            "user-turn",
                            vec![acp::ContentBlock::Text(acp::TextContent::new("go"))],
                            crate::session::plan_mode::PromptMode::Agent,
                            None,
                            None,
                            None,
                            None,
                            false,
                            false,
                            None,
                            None,
                            None,
                        )
                        .await;
                    assert!(!HeldWakes::load(&root_dir, &root_writer).unwrap().terminal);
                    if case == "trust" {
                        wait_for_pause(&tracker, &id, "trust").await;
                    }
                    if case == "resume" {
                        tokio::time::timeout(workflow_test_deadline(), async {
                            while tracker.lock().get(&id).unwrap().status
                                != WorkflowRunStatus::Complete
                            {
                                assert!(!worker.is_finished());
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                    } else {
                        tokio::task::yield_now().await;
                        assert_eq!(
                            tracker.lock().get(&id).unwrap().status,
                            if case == "stop" {
                                WorkflowRunStatus::Cancelled
                            } else {
                                WorkflowRunStatus::BackOffPaused
                            }
                        );
                    }
                    drop(manager);
                    tokio::time::timeout(workflow_test_deadline(), worker)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(server.request_count(), if case == "resume" { 2 } else { 1 });
                }
            };
            run_workflow_test(tokio::task::LocalSet::new().run_until(test));
        }

        fn limited(reset: Option<chrono::DateTime<chrono::Utc>>) -> SubagentResult {
            SubagentResult {
                limit: Some(crate::sampling::LimitHit {
                    reset_at: reset,
                    provider_id: "first.invalid".into(),
                    model_id: "model".into(),
                    kind: crate::sampling::LimitKind::Rate,
                }),
                ..Default::default()
            }
        }

        #[test]
        fn plain_429_fails_one_parallel_agent_without_pausing() {
            run_workflow_test(async {
                let (mut manager, mut rx) = test_manager(None);
                let script = r#"let meta = #{name:"test", description:"d"};
                    let a = parallel([#{prompt:"limited"}, #{prompt:"ok"}]);
                    complete([a[0].success, a[1].success]);"#;
                let (_, done) = manager
                    .launch(resolve_inline(script.into()).unwrap(), spec())
                    .unwrap();
                for _ in 0..2 {
                    let child = spawn_of!(manager, rx);
                    if child.prompt == "limited" {
                        let error = fuigo_sampling_types::SamplingError::Api {
                            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                            message: "busy".into(),
                            model_metadata: None,
                            retry_after_secs: None,
                            should_retry: None,
                            error_code: None,
                            upstream_state: None,
                            upstream_type: None,
                            upstream_details: fuigo_sampling_types::error::UpstreamError {
                                flux_routed: true,
                                ..Default::default()
                            }
                            .with_body(429, b"{}"),
                        };
                        let hit = fuigo_sampler::retry::limit_hit(
                            &fuigo_sampler::SamplingErrorInfo::from(&error),
                            "flux",
                            "model",
                        )
                        .unwrap();
                        assert_eq!(hit.kind, crate::sampling::LimitKind::Rate);
                        child
                            .result_tx
                            .send(SubagentResult {
                                limit: Some(hit),
                                ..Default::default()
                            })
                            .unwrap();
                    } else {
                        complete_spawn(child);
                    }
                }
                assert!(
                    matches!(outcome_of!(manager, done), WorkflowOutcome::Completed { result } if result == serde_json::json!([false, true]))
                );
            });
        }

        #[test]
        fn two_parallel_limits_drain_siblings_and_resume_only_the_two_at_the_later_reset() {
            run_workflow_test(async {
                let dir = tempfile::tempdir().unwrap();
                let (mut manager, mut rx, cancels) =
                    test_manager_with_cancels(Some(dir.path().into()));
                let script = r#"let meta = #{name:"test", description:"d"};
                    let a = parallel([#{prompt:"early"}, #{prompt:"late"}, #{prompt:"drain"}]);
                    complete([a[0].success, a[1].success, a[2].success]);"#;
                let (id, done) = manager
                    .launch(resolve_inline(script.into()).unwrap(), spec())
                    .unwrap();
                let mut children = HashMap::new();
                for _ in 0..3 {
                    let child = spawn_of!(manager, rx);
                    children.insert(child.prompt.clone(), child);
                }
                let reset = chrono::Utc::now() + chrono::Duration::minutes(1);
                let mut ids = std::collections::BTreeSet::new();
                for (name, minutes) in [("early", 0), ("late", 1)] {
                    let child = children.remove(name).unwrap();
                    write_child_session(dir.path(), &child.id);
                    ids.insert(child.id.clone());
                    child
                        .result_tx
                        .send(limited(Some(reset + chrono::Duration::minutes(minutes))))
                        .unwrap();
                    tokio::time::timeout(workflow_test_deadline(), async {
                        while !manager
                            .tracker
                            .lock()
                            .get(&id)
                            .unwrap()
                            .agents
                            .iter()
                            .any(|a| a.agent_id == child.request.id && a.state == "paused")
                        {
                            assert!(!children["drain"].cancel_token.is_cancelled());
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                }
                assert!(!children["drain"].cancel_token.is_cancelled());
                assert!(cancels.lock().is_empty());
                complete_spawn(children.remove("drain").unwrap());
                assert!(matches!(
                    outcome_of!(manager, done),
                    WorkflowOutcome::Paused { .. }
                ));
                assert_eq!(
                    manager.tracker.lock().get(&id).unwrap().resume_at_ms,
                    Some(reset.timestamp_millis() + 60000)
                );
                let (_, resumed) = manager
                    .launch(resolve_inline(script.into()).unwrap(), resume_spec(&id))
                    .unwrap();
                for _ in 0..2 {
                    let child = spawn_of!(manager, rx);
                    assert!(ids.remove(child.resume_from.as_ref().unwrap()));
                    complete_spawn(child);
                }
                assert!(
                    matches!(outcome_of!(manager, resumed), WorkflowOutcome::Completed { result } if result == serde_json::json!([true,true,true]))
                );
                assert!(rx.try_recv().is_err());
                assert_eq!(manager.tracker.lock().get(&id).unwrap().agents_used, 3);
            });
        }

        #[test]
        fn repeated_short_limits_stop_after_three_automatic_resumes() {
            run_workflow_test(async {
                let dir = tempfile::tempdir().unwrap();
                let (mut manager, mut rx) = test_manager(Some(dir.path().into()));
                manager.cwd = dir.path().into();
                record_for_test(dir.path(), true);
                let tracker = manager.tracker();
                let manager = Arc::new(tokio::sync::Mutex::new(manager));
                WorkflowManager::arm_limits(&manager, Default::default()).await;
                let script = r#"let meta = #{name:"test", description:"d"}; agent("work");"#;
                let (id, _) = manager
                    .lock()
                    .await
                    .launch(resolve_inline(script.into()).unwrap(), spec())
                    .unwrap();
                for _ in 0..=3 {
                    let Some(SubagentEvent::Spawn(child)) =
                        tokio::time::timeout(workflow_test_deadline(), rx.recv())
                            .await
                            .unwrap()
                    else {
                        panic!()
                    };
                    write_child_session(dir.path(), &child.id);
                    child
                        .result_tx
                        .send(limited(Some(
                            chrono::Utc::now() + chrono::Duration::milliseconds(80),
                        )))
                        .unwrap();
                }
                tokio::select! {
                    _ = rx.recv() => panic!("fourth automatic resume"),
                    () = wait_for_pause(&tracker, &id, "cap reached") => {}
                }
                assert_eq!(
                    tracker.lock().get(&id).unwrap().status,
                    WorkflowRunStatus::BackOffPaused
                );
            });
        }

        #[test]
        fn limit_timer_replays_only_unfinished_child_and_obeys_restored_parent() {
            run_workflow_test(async {
                for case in ["live", "restart", "stop", "untrusted", "far", "unknown"] {
                    let dir = tempfile::tempdir().unwrap();
                    let (mut manager, mut rx) = test_manager(Some(dir.path().into()));
                    manager.session_id = uuid::Uuid::now_v7().to_string();
                    manager.cwd = dir.path().into();
                    record_for_test(dir.path(), true);
                    let prompt = Arc::new(std::sync::Mutex::new(PromptSM::new(false)));
                    bind_refusal_prompt(&manager.session_id, &prompt);
                    let tracker = manager.tracker();
                    let manager = Arc::new(tokio::sync::Mutex::new(manager));
                    if case == "live" {
                        WorkflowManager::arm_limits(&manager, Default::default()).await;
                    }
                    let script = r#"let meta = #{ name: "test", description: "d" };
                agent("first"); agent("limited"); complete("done");"#;
                    let (id, outcome) = manager
                        .lock()
                        .await
                        .launch(resolve_inline(script.into()).unwrap(), spec())
                        .unwrap();
                    let handle = manager.lock().await;
                    complete_spawn(spawn_of!(handle, rx));
                    let child = spawn_of!(handle, rx);
                    let child_id = child.id.clone();
                    write_limited_child(dir.path(), &child_id, &handle.session_id);
                    let reset_at = (case != "unknown").then(|| {
                        chrono::Utc::now()
                            + if case == "far" {
                                chrono::Duration::hours(13)
                            } else {
                                chrono::Duration::milliseconds(150)
                            }
                    });
                    child
                        .result_tx
                        .send(SubagentResult {
                            limit: Some(fuigo_sampling_types::limit::LimitHit {
                                reset_at,
                                provider_id: "a".into(),
                                model_id: "model".into(),
                                kind: fuigo_sampling_types::limit::LimitKind::Usage,
                            }),
                            ..Default::default()
                        })
                        .unwrap();
                    assert!(matches!(
                        outcome_of!(handle, outcome),
                        WorkflowOutcome::Paused {
                            kind: fuigo_workflow::PauseKind::BackOff,
                            ..
                        }
                    ));
                    let paused = tracker.lock().get(&id).unwrap();
                    assert_eq!(paused.status, WorkflowRunStatus::BackOffPaused);
                    assert_eq!(
                        paused.resume_at_ms,
                        reset_at.map(|reset| reset.timestamp_millis())
                    );
                    assert!(
                        paused
                            .pause_message
                            .as_deref()
                            .unwrap()
                            .contains("usage limit")
                    );
                    if case != "live" {
                        let snapshot = serde_json::to_value(tracker.lock().snapshot()).unwrap();
                        *tracker.lock() = WorkflowTracker::from_snapshot(
                            serde_json::from_value(snapshot).unwrap(),
                        );
                        prompt.lock().unwrap().state = PromptState::Terminal;
                        drop(handle);
                        WorkflowManager::arm_limits(&manager, Default::default()).await;
                    } else {
                        drop(handle);
                    }
                    if case != "live" {
                        if matches!(case, "restart" | "stop" | "untrusted") {
                            wait_for_pause(&tracker, &id, "user turn").await;
                        }
                        assert!(rx.try_recv().is_err());
                        let waiting = tracker.lock().get(&id).unwrap();
                        assert_eq!(waiting.status, WorkflowRunStatus::BackOffPaused);
                        assert_eq!(waiting.resume_at_ms, paused.resume_at_ms);
                        if case == "stop" {
                            assert!(manager.lock().await.cancel(&id));
                        }
                        if case == "untrusted" {
                            record_for_test(dir.path(), false);
                        }
                        *prompt.lock().unwrap() = PromptSM::new(false);
                        user_turn_cleared_hold();
                        user_turn_cleared_hold();
                    }
                    if matches!(case, "restart" | "live") {
                        let Some(SubagentEvent::Spawn(req)) =
                            tokio::time::timeout(workflow_test_deadline(), rx.recv())
                                .await
                                .unwrap()
                        else {
                            panic!()
                        };
                        assert_eq!(req.resume_from.as_deref(), Some(child_id.as_str()));
                        complete_spawn(req);
                        tokio::time::timeout(workflow_test_deadline(), async {
                            while tracker.lock().get(&id).unwrap().status
                                == WorkflowRunStatus::Active
                            {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        assert_eq!(
                            tracker.lock().get(&id).unwrap().status,
                            WorkflowRunStatus::Complete
                        );
                        assert!(rx.try_recv().is_err());
                    } else {
                        if case == "untrusted" {
                            wait_for_pause(&tracker, &id, "trust").await;
                        }
                        tokio::task::yield_now().await;
                        assert!(rx.try_recv().is_err());
                        let run = tracker.lock().get(&id).unwrap();
                        assert_eq!(
                            run.status,
                            if case == "stop" {
                                WorkflowRunStatus::Cancelled
                            } else {
                                WorkflowRunStatus::BackOffPaused
                            }
                        );
                        if case == "untrusted" {
                            assert!(run.pause_message.unwrap().contains("trust"));
                        }
                    }
                }
            });
        }

        #[test]
        fn limit_failover_waits_for_parent_runs_auto_hook_and_never_chains() {
            use crate::session::commands::{ModelSwitchOrigin, SessionCommand};
            use fuigo_tools::implementations::fuigo_build::task::types::ModelOverrideProvenance;

            let test = async {
                for decision in ["allow", "deny", "ask"] {
                    let dir = tempfile::tempdir().unwrap();
                    let (mut manager, mut rx) = test_manager(Some(dir.path().into()));
                    manager.cwd = dir.path().into();
                    record_for_test(dir.path(), true);
                    let prompt = Arc::new(std::sync::Mutex::new(PromptSM::new(false)));
                    manager.session_id = uuid::Uuid::now_v7().to_string();
                    bind_refusal_prompt(&manager.session_id, &prompt);
                    let (tx, mut commands) = mpsc::unbounded_channel();
                    let (parent, mut parent_commands) = mpsc::unbounded_channel();
                    manager.session_cmd_tx = parent;
                    let models = failover_models();
                    let mut hit = crate::sampling::LimitHit {
                        reset_at: None,
                        model_id: "model".into(),
                        provider_id: "other.invalid".into(),
                        kind: crate::sampling::LimitKind::Usage,
                    };
                    assert!(
                        models
                            .failover_model(&hit.model_id, &hit.provider_id)
                            .is_none()
                    );
                    hit.provider_id = "original.invalid".into();
                    assert_eq!(
                        models
                            .failover_model(&hit.model_id, &hit.provider_id)
                            .as_deref(),
                        Some("alternate")
                    );
                    let tracker = manager.tracker();
                    let manager = Arc::new(tokio::sync::Mutex::new(manager));
                    WorkflowManager::arm_limits(&manager, models.clone()).await;
                    let script = r#"let meta = #{ name: "test", description: "d" };
                    agent("limited"); complete("done");"#;
                    let mut handle = manager.lock().await;
                    let (id, outcome) = handle
                        .launch(resolve_inline(script.into()).unwrap(), spec())
                        .unwrap();
                    let child = spawn_of!(handle, rx);
                    let child_id = child.id.clone();
                    write_limited_child(dir.path(), &child_id, &handle.session_id);
                    prompt.lock().unwrap().state = PromptState::Terminal;
                    child
                        .result_tx
                        .send(SubagentResult {
                            limit: Some(hit.clone()),
                            ..Default::default()
                        })
                        .unwrap();
                    settled_of!(handle, outcome);
                    drop(handle);
                    assert_eq!(
                        tracker.lock().get(&id).unwrap().status,
                        WorkflowRunStatus::BackOffPaused
                    );
                    wait_for_pause(&tracker, &id, "user turn").await;
                    assert!(commands.try_recv().is_err());
                    assert!(rx.try_recv().is_err());
                    *prompt.lock().unwrap() = PromptSM::new(false);
                    // A session that lost its own model keeps the run paused until a model is set.
                    let parent = manager.lock().await.session_id.clone();
                    crate::session::quiesce::hold_for_own_model(&parent);
                    user_turn_cleared_hold();
                    for _ in 0..50 {
                        tokio::task::yield_now().await;
                    }
                    assert!(rx.try_recv().is_err(), "a run resumed on a stand-in");
                    assert!(crate::session::quiesce::release_for_own_model(&parent));
                    let Some(SubagentEvent::Spawn(req)) =
                        tokio::time::timeout(workflow_test_deadline(), rx.recv())
                            .await
                            .unwrap()
                    else {
                        panic!()
                    };
                    assert_eq!(req.resume_from.as_deref(), Some(child_id.as_str()));
                    assert_eq!(req.runtime_overrides.model.as_deref(), Some("alternate"));
                    assert_eq!(
                        req.runtime_overrides.model_override_provenance,
                        ModelOverrideProvenance::LimitFailover
                    );
                    assert!(parent_commands.try_recv().is_err());
                    let approval = crate::agent::subagent::approve_workflow_failover(
                        &tx,
                        &req.request,
                        &models,
                        dir.path(),
                    );
                    tokio::pin!(approval);
                    let command = tokio::select! {
                        _ = &mut approval => panic!("missing child hook"),
                        command = commands.recv() => command,
                    };
                    let Some(SessionCommand::PreModelSwitch {
                        switch,
                        responds_to,
                        ..
                    }) = command
                    else {
                        panic!()
                    };
                    assert!(matches!(switch.origin, ModelSwitchOrigin::Auto));
                    assert_eq!(switch.to_model, "alternate");
                    if decision != "allow" {
                        let mut actor = crate::session::acp_session::support::create_test_actor(
                            0,
                            100_000,
                            85,
                            mpsc::unbounded_channel().0,
                            mpsc::unbounded_channel().0,
                        )
                        .await;
                        actor.session_info.id =
                            agent_client_protocol::SessionId::new(req.id.clone());
                        actor.hook_resolved_workspace_root =
                            dir.path().to_string_lossy().into_owned();
                        let output = serde_json::json!({"hookSpecificOutput":{"permissionDecision":decision}});
                        let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value_with_dir(
                            &serde_json::json!({"PreModelSwitch":[{"hooks":[{"type":"command","command":format!("echo '{output}'")}]}]}),
                            "agent:child",
                            dir.path(),
                        );
                        assert!(errors.is_empty());
                        let mut registry = fuigo_hooks::discovery::HookRegistry::default();
                        registry.append_specs(specs);
                        *actor.hook_registry.borrow_mut() = Some(Arc::new(registry));
                        let error = actor.handle_pre_model_switch(switch).await.unwrap_err();
                        let reason = error.data.as_ref().unwrap()["message"].as_str().unwrap();
                        assert!(reason.contains(if decision == "ask" {
                            "cannot ask"
                        } else {
                            "blocked"
                        }));
                        responds_to.send(Err(error)).unwrap();
                        assert!(!approval.await);
                        assert!(commands.try_recv().is_err());
                        req.result_tx
                            .send(SubagentResult {
                                failover_refused: true,
                                ..Default::default()
                            })
                            .unwrap();
                        wait_for_pause(&tracker, &id, "refused").await;
                        assert_eq!(
                            tracker
                                .lock()
                                .get(&id)
                                .unwrap()
                                .dispatched
                                .unwrap()
                                .values()
                                .next(),
                            Some(&child_id)
                        );
                        assert!(rx.try_recv().is_err());
                        assert!(
                            tracker
                                .lock()
                                .get(&id)
                                .unwrap()
                                .pause_message
                                .unwrap()
                                .contains("refused")
                        );
                        continue;
                    }
                    responds_to.send(Ok(())).unwrap();
                    assert!(approval.await);
                    assert!(matches!(
                        commands.try_recv(),
                        Ok(SessionCommand::PostModelSwitch { .. })
                    ));
                    req.result_tx
                        .send(SubagentResult {
                            limit: Some(hit),
                            ..Default::default()
                        })
                        .unwrap();
                    tokio::time::timeout(workflow_test_deadline(), async {
                        while tracker.lock().get(&id).unwrap().status == WorkflowRunStatus::Active {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    assert!(
                        tracker
                            .lock()
                            .get(&id)
                            .unwrap()
                            .limit_pause
                            .unwrap()
                            .tried_failover
                    );
                    assert!(commands.try_recv().is_err());
                }
            };
            run_workflow_test(tokio::task::LocalSet::new().run_until(test));
        }
    }

    fn complete_spawn(
        req: fuigo_tools::implementations::fuigo_build::task::types::SubagentSpawnRequest,
    ) {
        use fuigo_tools::implementations::fuigo_build::task::types::SubagentResult;
        let id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("ok"),
            subagent_id: id.clone(),
            child_session_id: id,
            ..Default::default()
        });
    }

    #[test]
    fn launch_completes_and_updates_tracker() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\ncomplete(\"done\");".into(),
            )
            .unwrap();
            let (run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

            let outcome = outcome_of!(manager, outcome_rx);
            assert!(matches!(outcome, WorkflowOutcome::Completed { .. }));
            let state = manager.tracker.lock().get(&run_id).unwrap();
            assert_eq!(
                state.status,
                crate::session::workflow::tracker::WorkflowRunStatus::Complete
            );
            assert_eq!(state.result_summary.as_deref(), Some("done"));
            assert!(
                dir.path()
                    .join("workflows")
                    .join(&run_id)
                    .join("script.rhai")
                    .exists()
            );
        });
    }

    #[test]
    fn plain_resume_uses_immutable_script_not_edited_projection() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\nawait_user(\"user\", \"pause\");\ncomplete(\"original\");";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Paused { .. }
            ));
            std::fs::write(
                manager.script_copy_path(&run_id).unwrap(),
                "let meta = #{ name: \"t\", description: \"d\" };\ncomplete(\"edited\");",
            )
            .unwrap();

            let (_same_id, outcome_rx) = manager
            .launch(
                resolve_inline(
                    "let meta = #{ name: \"t\", description: \"d\" };\ncomplete(\"caller copy\");"
                        .into(),
                )
                .unwrap(),
                LaunchSpec {
                    resume_run_id: Some(run_id),
                    ..spec()
                },
            )
            .unwrap();
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(result, serde_json::json!("original"));
                }
                other => panic!("expected Completed, got {other:?}"),
            }
        });
    }

    #[test]
    fn resume_reuses_immutable_launch_effort() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent;

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      await_user(\"user\", \"pause\");\n\
                      let r = agent(\"after resume\");\n\
                      complete(r.output);";
            let (run_id, first_outcome) = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        effort: Some(ReasoningEffort::High),
                        ..spec()
                    },
                )
                .unwrap();
            assert!(matches!(
                outcome_of!(manager, first_outcome),
                WorkflowOutcome::Paused { .. }
            ));

            let (_same_id, resumed_outcome) = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        effort: None,
                        resume_run_id: Some(run_id),
                        ..spec()
                    },
                )
                .unwrap();
            let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "resumed spawn") else {
                panic!("expected resumed spawn event");
            };
            assert_eq!(
                req.runtime_overrides.reasoning_effort.as_deref(),
                Some("high")
            );
            complete_spawn(req);
            assert!(matches!(
                outcome_of!(manager, resumed_outcome),
                WorkflowOutcome::Completed { .. }
            ));
        });
    }

    #[test]
    fn pause_eagerly_marks_user_paused() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
            let run_id = "wf_pause_eager".to_string();
            manager
                .store
                .register(
                    &run_id,
                    "let meta = #{ name: \"t\", description: \"d\" };",
                    &serde_json::json!({}),
                    None,
                )
                .unwrap();
            manager.tracker.lock().start_run(
                run_id.clone(),
                "t".into(),
                "obj".into(),
                Vec::new(),
                None,
                None,
            );
            let (_done_tx, done_rx) = oneshot::channel();
            manager.test_insert_active_run(run_id.clone(), done_rx);

            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                crate::session::workflow::tracker::WorkflowRunStatus::Active,
            );
            assert!(manager.pause(&run_id));
            let state = manager.tracker.lock().get(&run_id).unwrap();
            assert_eq!(
                state.status,
                crate::session::workflow::tracker::WorkflowRunStatus::UserPaused,
                "pause() must eagerly mark UserPaused so status is not still Active"
            );
            assert!(!manager.active.contains_key(&run_id));
        });
    }

    #[test]
    fn control_ack_stops_by_name_without_a_completion_wake_and_rejects_inapplicable_or_unknown() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
            let run_id = "wf_ctrl".to_string();
            manager
                .store
                .register(
                    &run_id,
                    "let meta = #{ name: \"t\", description: \"d\" };",
                    &serde_json::json!({}),
                    None,
                )
                .unwrap();
            manager.tracker.lock().start_run(
                run_id.clone(),
                "review-changes".into(),
                "obj".into(),
                Vec::new(),
                None,
                None,
            );
            let (_done_tx, done_rx) = oneshot::channel();
            manager.test_insert_active_run(run_id.clone(), done_rx);

            let unknown = manager.control_ack("nope", WorkflowControl::Stop);
            assert!(
                matches!(
                    unknown,
                    WorkflowLaunchAck::Rejected {
                        code: "workflow_control_unknown_run",
                        ..
                    }
                ),
                "{unknown:?}"
            );

            let stopped = manager.control_ack("review-changes", WorkflowControl::Stop);
            assert!(
                matches!(
                    &stopped,
                    WorkflowLaunchAck::Controlled { run_id: id, name, control: WorkflowControl::Stop }
                        if id == &run_id && name == "review-changes"
                ),
                "{stopped:?}"
            );
            let stopped_state = manager.tracker.lock().get(&run_id).unwrap();
            assert_eq!(stopped_state.status, WorkflowRunStatus::Cancelled);
            assert!(
                !manager
                    .tracker
                    .lock()
                    .is_unreported_completion(&run_id, stopped_state.revision),
                "a tool-initiated stop must not queue a completion wake turn"
            );
            assert!(!manager.active.contains_key(&run_id));

            let paused = manager.control_ack(&run_id, WorkflowControl::Pause);
            assert!(
                matches!(
                    &paused,
                    WorkflowLaunchAck::Rejected { code: "workflow_control_not_applicable", detail }
                        if detail == "run 'review-changes' is cancelled and cannot be paused"
                ),
                "{paused:?}"
            );
        });
    }

    #[test]
    fn control_ack_pauses_an_active_run_by_run_id_and_keeps_the_completion_wake() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
            let run_id = "wf_ctrl_pause".to_string();
            manager
                .store
                .register(
                    &run_id,
                    "let meta = #{ name: \"t\", description: \"d\" };",
                    &serde_json::json!({}),
                    None,
                )
                .unwrap();
            manager.tracker.lock().start_run(
                run_id.clone(),
                "review-changes".into(),
                "obj".into(),
                Vec::new(),
                None,
                None,
            );
            let (_done_tx, done_rx) = oneshot::channel();
            manager.test_insert_active_run(run_id.clone(), done_rx);

            let paused = manager.control_ack(&run_id, WorkflowControl::Pause);
            assert!(
                matches!(
                    &paused,
                    WorkflowLaunchAck::Controlled { run_id: id, name, control: WorkflowControl::Pause }
                        if id == &run_id && name == "review-changes"
                ),
                "{paused:?}"
            );
            let state = manager.tracker.lock().get(&run_id).unwrap();
            assert_eq!(state.status, WorkflowRunStatus::UserPaused);
            assert!(!manager.active.contains_key(&run_id));

            // Only a stop opts out of the completion wake; a pause is not a completion.
            let (_restored, fresh) = manager.tracker.lock().take_unreported_terminal_runs();
            assert!(fresh.is_empty(), "{fresh:?}");
        });
    }

    #[test]
    fn control_run_refuses_to_stop_a_budget_limited_run_so_resume_still_needs_a_raised_cap() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let r = agent(\"work\");\ncomplete(r.output);";
            let (run_id, _outcome) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let _child = spawn_of!(manager, subagent_rx);
            manager.tracker.lock().apply_outcome(
                &run_id,
                &WorkflowOutcome::BudgetExceeded {
                    message: "budget".into(),
                },
            );

            assert_eq!(
                manager
                    .control_run(&run_id, WorkflowControl::Stop)
                    .unwrap_err(),
                ControlError::NotApplicable {
                    name: "t".to_owned(),
                    status: WorkflowRunStatus::BudgetLimited,
                    control: WorkflowControl::Stop,
                }
            );
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                WorkflowRunStatus::BudgetLimited
            );
            let resume = LaunchSpec {
                resume_run_id: Some(run_id.clone()),
                ..spec()
            };
            assert!(matches!(
                manager
                    .launch(resolve_inline(script.into()).unwrap(), resume)
                    .unwrap_err(),
                LaunchError::BudgetNotRaised { .. }
            ));
        });
    }

    #[test]
    fn control_run_refuses_to_pause_an_engine_paused_run() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let r = agent(\"work\");\ncomplete(r.output);";
            let (run_id, _outcome) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let _child = spawn_of!(manager, subagent_rx);
            manager.tracker.lock().apply_outcome(
                &run_id,
                &WorkflowOutcome::Paused {
                    kind: fuigo_workflow::PauseKind::BackOff,
                    message: "backing off".into(),
                },
            );

            // The run is still in `active`, so a bare pause() would report success without changing anything.
            assert_eq!(
                manager
                    .control_run(&run_id, WorkflowControl::Pause)
                    .unwrap_err(),
                ControlError::NotApplicable {
                    name: "t".to_owned(),
                    status: WorkflowRunStatus::BackOffPaused,
                    control: WorkflowControl::Pause,
                }
            );
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                WorkflowRunStatus::BackOffPaused
            );
        });
    }

    #[test]
    fn pause_marks_user_paused_and_resume_rejects_unknown_effect() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet r = agent(\"work\");\ncomplete(r.output);";
            let resolved = resolve_inline(script.into()).unwrap();
            let (run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

            let _spawn = spawn_of!(manager, subagent_rx);
            assert!(manager.pause(&run_id));
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                crate::session::workflow::tracker::WorkflowRunStatus::UserPaused,
                "pause() must mark UserPaused immediately"
            );
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), outcome_rx)
                .await
                .expect("pause did not drain")
                .unwrap();
            assert!(matches!(outcome, WorkflowOutcome::Cancelled));
            let state = manager.tracker.lock().get(&run_id).unwrap();
            assert_eq!(
                state.status,
                crate::session::workflow::tracker::WorkflowRunStatus::UserPaused,
                "pause intent must map Cancelled → UserPaused"
            );

            let resolved = resolve_inline(script.into()).unwrap();
            let (_run_id2, outcome_rx) = manager
                .launch(
                    resolved,
                    LaunchSpec {
                        resume_run_id: Some(run_id.clone()),
                        ..spec()
                    },
                )
                .unwrap();
            // The first child was dispatched, but its result is unknown. V2 journals
            // must not blindly replay that effect, even after a clean user pause.
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), outcome_rx)
                .await
                .expect("resume did not report its outcome")
                .unwrap();
            match outcome {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("unknown outcome"), "{error}");
                }
                other => panic!("expected unknown-outcome failure, got {other:?}"),
            }
            assert!(
                subagent_rx.try_recv().is_err(),
                "unknown effect must not respawn"
            );
        });
    }

    /// The journal of a run that has not journaled a step: the v2 header written at creation and an
    /// empty dispatch sidecar. Asserting it proves the run stopped before its first journaled step.
    fn assert_nothing_journaled(dir: &std::path::Path, run_id: &str) {
        let journal = dir.join("workflows").join(run_id).join("journal.jsonl");
        assert_eq!(
            std::fs::read_to_string(&journal).unwrap(),
            "{\"fuigo_workflow_journal_version\":2}\n",
            "the run must have stopped before its first journaled step"
        );
        assert_eq!(
            std::fs::read_to_string(journal.with_extension("dispatch-v2.jsonl")).unwrap(),
            "",
            "the run must have stopped before dispatching anything"
        );
    }

    /// P45: a run paused before its first journaled step resumes as a fresh start of the same run.
    /// Before the fix its journal file was never written, loaded as legacy, and the resume failed
    /// with `LegacyBoundary` at its first dispatch.
    #[test]
    fn pause_before_the_first_journaled_step_resumes_as_a_fresh_start() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent;

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            // A pure-compute prologue (about a second unoptimised): the pause lands in it, before any
            // host call, unless this thread is descheduled for longer than the loop runs. If it ever
            // lands later, `assert_nothing_journaled` fails by name rather than the test passing
            // vacuously. (No hook exists to hold the engine before its first host call.)
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let i = 0;\n\
                      while i < 3000000 { i += 1; }\n\
                      let r = agent(\"work\");\n\
                      complete(r.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            assert!(manager.pause(&run_id));
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Cancelled
            ));
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                crate::session::workflow::tracker::WorkflowRunStatus::UserPaused
            );
            assert_nothing_journaled(dir.path(), &run_id);
            assert!(subagent_rx.try_recv().is_err(), "nothing was spawned");

            let (same_id, outcome_rx) = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        resume_run_id: Some(run_id.clone()),
                        ..spec()
                    },
                )
                .unwrap();
            assert_eq!(same_id, run_id);
            let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "spawn after resume")
            else {
                panic!("expected the resumed run's first spawn");
            };
            complete_spawn(req);
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(result, serde_json::json!("ok"));
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                crate::session::workflow::tracker::WorkflowRunStatus::Complete
            );
            let journal = Journal::load(
                dir.path()
                    .join("workflows")
                    .join(&run_id)
                    .join("journal.jsonl"),
            )
            .unwrap();
            assert_eq!(journal.len(), 1, "the fresh start journals its one spawn");
        });
    }

    /// P45, the stopped variant: a run that hits its agent cap before its first journaled step (the
    /// reservation is refused before any dispatch) resumes with a raised cap as a fresh start.
    #[test]
    fn budget_stop_before_the_first_journaled_step_resumes_as_a_fresh_start() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent;

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let r = agent(\"work\");\n\
                      complete(r.output);";
            let (run_id, outcome_rx) = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        agent_budget: Some(0),
                        ..spec()
                    },
                )
                .unwrap();
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::BudgetExceeded { .. } => {}
                other => panic!("expected BudgetExceeded, got {other:?}"),
            }
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                crate::session::workflow::tracker::WorkflowRunStatus::BudgetLimited
            );
            assert_nothing_journaled(dir.path(), &run_id);
            assert!(subagent_rx.try_recv().is_err(), "nothing was spawned");

            let (_same_id, outcome_rx) = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        agent_budget: Some(1),
                        resume_run_id: Some(run_id.clone()),
                        ..spec()
                    },
                )
                .unwrap();
            let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "spawn after resume")
            else {
                panic!("expected the resumed run's first spawn");
            };
            complete_spawn(req);
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(result, serde_json::json!("ok"));
                }
                other => panic!("expected Completed, got {other:?}"),
            }
        });
    }

    #[test]
    fn resume_reconciles_agents_used_from_journal_no_double_charge() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent;

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet r = agent(\"work\");\ncomplete(r.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();

            let SubagentEvent::Spawn(_first) = event_of!(manager, subagent_rx, "first spawn")
            else {
                panic!("expected spawn event");
            };
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().agents_used,
                1,
                "the live agent reserves one slot before it spawns"
            );

            assert!(manager.pause(&run_id));
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Cancelled
            ));
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().agents_used,
                1,
                "cancel tears the host down before the release lands, so the reserved slot leaks in memory"
            );

            let (_resumed_id, outcome_rx) = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        resume_run_id: Some(run_id.clone()),
                        ..spec()
                    },
                )
                .unwrap();
            // The spawn was journaled as dispatched with no recorded result. The bounded
            // engine refuses to replay an effect with an unknown outcome, so resume fails
            // instead of respawning (see pause_marks_user_paused_and_resume_rejects_unknown_effect).
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), outcome_rx)
                .await
                .expect("resume did not report its outcome")
                .unwrap();
            match outcome {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("unknown outcome"), "{error}");
                }
                other => panic!("expected unknown-outcome failure, got {other:?}"),
            }
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(200), subagent_rx.recv())
                    .await
                    .is_err(),
                "unknown effect must not respawn"
            );

            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().agents_used,
                0,
                "resume reconciles agents_used from the journal (0 recorded reservations) and the \
             refused replay reserves nothing; without the reconcile the slot leaked at pause would \
             stay charged and any later re-reservation would double-charge"
            );
        });
    }

    #[test]
    fn failed_run_resumes_and_reexecutes_failed_host_call_live() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let content = read_scratch_file(\"data.txt\");\n\
                      complete(content);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("scratch"), "{error}");
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                crate::session::workflow::tracker::WorkflowRunStatus::Failed
            );
            let journal_path = dir
                .path()
                .join("workflows")
                .join(&run_id)
                .join("journal.jsonl");
            assert!(
                std::fs::read_to_string(&journal_path)
                    .unwrap()
                    .contains("__fuigo_workflow_host_error"),
                "the uncaught host error must be journaled as a trailing sentinel"
            );

            let scratch = dir.path().join("workflows").join(&run_id).join("scratch");
            std::fs::create_dir_all(&scratch).unwrap();
            std::fs::write(scratch.join("data.txt"), "hello").unwrap();

            let (_same_id, outcome_rx) = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        resume_run_id: Some(run_id.clone()),
                        ..spec()
                    },
                )
                .unwrap();
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(
                        result,
                        serde_json::json!("hello"),
                        "the failed host call must go live instead of replaying the sentinel"
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                crate::session::workflow::tracker::WorkflowRunStatus::Complete
            );
            assert!(
                !std::fs::read_to_string(&journal_path)
                    .unwrap()
                    .contains("__fuigo_workflow_host_error"),
                "the trailing sentinel must be pruned and replaced by the live result"
            );
        });
    }

    #[test]
    fn completed_and_interrupted_runs_are_not_resumable() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::{
                SubagentEvent, SubagentResult,
            };

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet a = agent(\"step one\");\ncomplete(a.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "first spawn") else {
                panic!("expected spawn event");
            };
            let id = req.id.clone();
            let _ = req.result_tx.send(SubagentResult {
                success: true,
                output: std::sync::Arc::from("one"),
                subagent_id: id,
                ..Default::default()
            });
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Completed { .. }
            ));

            let state = manager.tracker.lock().get(&run_id).unwrap();
            for status in [
                crate::session::workflow::tracker::WorkflowRunStatus::Complete,
                crate::session::workflow::tracker::WorkflowRunStatus::Interrupted,
            ] {
                let mut restored = state.clone();
                restored.status = status;
                let original_tracker = manager.tracker.clone();
                manager.tracker = Arc::new(parking_lot::Mutex::new(
                    WorkflowTracker::from_snapshot(vec![restored]),
                ));
                let err = manager
                    .launch(
                        resolve_inline(script.into()).unwrap(),
                        LaunchSpec {
                            resume_run_id: Some(run_id.clone()),
                            ..spec()
                        },
                    )
                    .unwrap_err();
                manager.tracker = original_tracker;
                assert!(
                    matches!(err, LaunchError::NotResumable(_)),
                    "{status:?}: {err}"
                );
            }

            let mut cancelled = state.clone();
            cancelled.status = crate::session::workflow::tracker::WorkflowRunStatus::Cancelled;
            manager.tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::from_snapshot(
                vec![cancelled],
            )));
            manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        resume_run_id: Some(run_id.clone()),
                        ..spec()
                    },
                )
                .expect("cancelled /workflow stop runs stay resumable from the journal");
        });
    }

    #[test]
    fn shutdown_timeout_marks_active_run_interrupted() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
            let run_id = "wf_timeout".to_string();
            manager
                .store
                .register(
                    &run_id,
                    "let meta = #{ name: \"t\", description: \"d\" };",
                    &serde_json::json!({}),
                    None,
                )
                .unwrap();
            manager.tracker.lock().start_run(
                run_id.clone(),
                "t".into(),
                "obj".into(),
                Vec::new(),
                None,
                None,
            );
            let (_done_tx, done_rx) = oneshot::channel();
            manager.test_insert_active_run(run_id.clone(), done_rx);

            let result = manager
                .cancel_all_and_drain(std::time::Duration::from_millis(1))
                .await;
            assert_eq!(result.unwrap_err(), vec![run_id.clone()]);
            let state = manager.tracker.lock().get(&run_id).unwrap();
            assert_eq!(
                state.status,
                crate::session::workflow::tracker::WorkflowRunStatus::Interrupted
            );
            assert!(!state.status.is_paused());
        });
    }

    #[test]
    fn workflow_spawns_await_to_completion() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::{
                SubagentEvent, SubagentResult,
            };

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\");\n\
             complete(r.output);"
                    .into(),
            )
            .unwrap();
            let (_run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

            let spawn_req = event_of!(manager, subagent_rx, "spawn event");
            let SubagentEvent::Spawn(req) = spawn_req else {
                panic!("expected spawn event");
            };
            assert!(
                req.await_to_completion,
                "workflow agent spawns must disable the ordinary task-tool await budget"
            );
            assert!(
                req.owner.is_workflow(),
                "workflow agent spawns must carry run lifecycle ownership"
            );
            assert_eq!(
            req.runtime_overrides.model_override_provenance,
            fuigo_tools::implementations::fuigo_build::task::types::ModelOverrideProvenance::Tool,
            "script model overrides are untrusted tool provenance"
        );
            assert_eq!(req.runtime_overrides.reasoning_effort, None);
            let id = req.id.clone();
            let _ = req.result_tx.send(SubagentResult {
                success: true,
                output: std::sync::Arc::from("slow but done"),
                subagent_id: id,
                ..Default::default()
            });
            let outcome = outcome_of!(manager, outcome_rx);
            assert!(matches!(outcome, WorkflowOutcome::Completed { .. }));
        });
    }

    #[test]
    fn launch_effort_applies_to_children_and_child_override_wins() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent;

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             let results = parallel([\n\
                 #{ prompt: \"inherits\" },\n\
                 #{ prompt: \"overrides\", effort: \"LoW\" },\n\
             ]);\n\
             complete(results.len());"
                    .into(),
            )
            .unwrap();
            let (_run_id, outcome_rx) = manager
                .launch(
                    resolved,
                    LaunchSpec {
                        effort: Some(ReasoningEffort::High),
                        ..spec()
                    },
                )
                .unwrap();

            let mut efforts = HashMap::new();
            for _ in 0..2 {
                let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "spawn") else {
                    panic!("expected spawn event");
                };
                efforts.insert(
                    req.request.prompt.clone(),
                    req.request.runtime_overrides.reasoning_effort.clone(),
                );
                complete_spawn(req);
            }
            assert_eq!(
                efforts.get("inherits").and_then(Option::as_deref),
                Some("high")
            );
            assert_eq!(
                efforts.get("overrides").and_then(Option::as_deref),
                Some("low")
            );
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Completed { .. }
            ));
        });
    }

    #[test]
    fn agent_rejects_invalid_effort_before_spawning() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             agent(\"work\", #{ effort: \"turbo\" });"
                    .into(),
            )
            .unwrap();
            let (_run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("invalid workflow agent effort"), "{error}");
                    assert!(error.contains("turbo"), "{error}");
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            assert!(
                subagent_rx.try_recv().is_err(),
                "invalid effort must not reach the coordinator"
            );
        });
    }

    #[test]
    fn parallel_nulls_invalid_child_effort_without_spawning() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             let results = parallel([#{ prompt: \"work\", effort: \"turbo\" }]);\n\
             complete(results);"
                    .into(),
            )
            .unwrap();
            let (_run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(result, serde_json::json!([null]));
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert!(
                subagent_rx.try_recv().is_err(),
                "invalid effort must not reach the coordinator"
            );
        });
    }

    #[test]
    fn active_run_admission_is_bounded_per_session() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let r = agent(\"work\");\ncomplete(r.output);";
            let mut outcomes = Vec::new();
            let mut spawned = Vec::new();
            for _ in 0..WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION {
                let (_, outcome) = manager
                    .launch(resolve_inline(script.into()).unwrap(), spec())
                    .unwrap();
                outcomes.push(outcome);
                spawned.push(event_of!(manager, subagent_rx, "spawn event"));
            }
            let error = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap_err();
            assert!(matches!(error, LaunchError::TooManyActiveRuns));
            drop(spawned);
            let _ = manager
                .cancel_all_and_drain(std::time::Duration::from_secs(1))
                .await;
            drop(outcomes);
        });
    }

    #[test]
    fn retiring_runs_still_consume_session_admission() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, _subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let mut done_senders = Vec::new();
            for index in 0..WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION {
                let (done_tx, done_rx) = oneshot::channel();
                manager
                    .retiring
                    .push((format!("retiring-{index}"), done_rx.shared()));
                done_senders.push(done_tx);
                assert_eq!(manager.retiring.len(), index + 1);
            }

            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\ncomplete(\"done\");".into(),
            )
            .unwrap();
            assert!(matches!(
                manager.launch(resolved, spec()).unwrap_err(),
                LaunchError::TooManyActiveRuns
            ));

            done_senders.pop().unwrap().send(()).unwrap();
            manager.reap_terminal_runs();
            assert_eq!(
                manager.retiring.len(),
                WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION - 1
            );
            assert!(
                manager.active.len().saturating_add(manager.retiring.len())
                    < WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION
            );
            drop(done_senders);
        });
    }

    #[test]
    fn untrusted_workflow_cannot_fork_parent_context() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\", #{ fork_context: true });\n\
             complete(r.output);"
                    .into(),
            )
            .unwrap();
            let (_run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("fork_context is restricted to built-in workflows"));
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            assert!(
                subagent_rx.try_recv().is_err(),
                "rejected fork_context must not reach the coordinator"
            );
        });
    }

    #[test]
    fn output_schema_stays_host_side_with_one_corrective_retry() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::{
                SubagentEvent, SubagentResult,
            };

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"scan\", #{ output_schema: #{ \"type\": \"object\", \
             \"required\": [\"ok\"], \"properties\": #{ \"ok\": #{ \"type\": \"boolean\" } } } });\n\
             complete(r.output.ok);"
                .into(),
        )
        .unwrap();
            let (_run_id, outcome_rx) = manager
                .launch(
                    resolved,
                    LaunchSpec {
                        agent_budget: Some(5),
                        ..spec()
                    },
                )
                .unwrap();

            let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "first spawn") else {
                panic!("expected spawn event");
            };
            assert!(
                req.runtime_overrides.output_schema.is_none(),
                "schema must not be passed to the child runtime"
            );
            assert!(
                req.prompt.contains("<output-contract>"),
                "prompt must carry the schema contract"
            );
            assert!(req.resume_from.is_none());
            assert_eq!(req.runtime_overrides.output_token_budget, None);
            let first_id = req.id.clone();
            let _ = req.result_tx.send(SubagentResult {
                success: true,
                output: std::sync::Arc::from("All files scanned, nothing found."),
                subagent_id: first_id.clone(),
                child_session_id: first_id.clone(),
                tokens_used: 100,
                output_tokens_used: 100,
                total_tokens_used: 100,
                ..Default::default()
            });

            let SubagentEvent::Spawn(retry) = event_of!(manager, subagent_rx, "corrective retry")
            else {
                panic!("expected retry spawn event");
            };
            assert_eq!(retry.resume_from.as_deref(), Some(first_id.as_str()));
            assert!(retry.prompt.contains("did not satisfy the output contract"));
            assert_eq!(retry.runtime_overrides.output_token_budget, None);
            let retry_id = retry.id.clone();
            let _ = retry.result_tx.send(SubagentResult {
                success: true,
                output: std::sync::Arc::from("```json\n{\"ok\": true}\n```"),
                subagent_id: retry_id.clone(),
                child_session_id: retry_id,
                tokens_used: 50,
                output_tokens_used: 50,
                total_tokens_used: 50,
                ..Default::default()
            });

            let outcome = outcome_of!(manager, outcome_rx);
            match outcome {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(result, serde_json::json!(true));
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            let state = manager.tracker.lock().list().into_iter().next().unwrap();
            assert_eq!(state.agents_used, 1, "schema retry is one logical agent");
            assert_eq!(state.agent_budget, Some(5));
        });
    }

    #[test]
    fn explicit_max_output_tokens_is_ignored_and_run_charges_totals() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::{
                SubagentEvent, SubagentResult,
            };

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\", #{ max_output_tokens: 900 });\n\
             complete(r.output);"
                    .into(),
            )
            .unwrap();
            let (run_id, outcome_rx) = manager
                .launch(
                    resolved,
                    LaunchSpec {
                        agent_budget: Some(2),
                        ..spec()
                    },
                )
                .unwrap();
            let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "spawn") else {
                panic!("expected spawn");
            };
            assert_eq!(req.runtime_overrides.output_token_budget, None);
            let id = req.id.clone();
            let _ = req.result_tx.send(SubagentResult {
                success: true,
                output: std::sync::Arc::from("done"),
                subagent_id: id.clone(),
                child_session_id: id,
                output_tokens_used: 120,
                total_tokens_used: 120,
                ..Default::default()
            });
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Completed { .. }
            ));
            let state = manager.tracker.lock().get(&run_id).unwrap();
            assert_eq!(state.agents_used, 1);
            assert_eq!(state.agent_budget, Some(2));
        });
    }

    #[test]
    fn children_spawn_without_output_clamp() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::{
                SubagentEvent, SubagentResult,
            };

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\");\ncomplete(r.output);"
                    .into(),
            )
            .unwrap();
            let (_run_id, _outcome_rx) = manager.launch(resolved, spec()).unwrap();
            let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "spawn") else {
                panic!("expected spawn");
            };
            assert_eq!(req.runtime_overrides.output_token_budget, None);
            let id = req.id.clone();
            let _ = req.result_tx.send(SubagentResult {
                success: true,
                output: std::sync::Arc::from("done"),
                subagent_id: id.clone(),
                child_session_id: id,
                output_tokens_used: 1,
                ..Default::default()
            });
        });
    }

    #[test]
    fn cancellation_uses_run_owned_cancel_event_without_parent_detach() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::{
                SubagentCancelTarget, SubagentEvent,
            };

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx, cancels) =
                test_manager_with_cancels(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\");\ncomplete(r.output);"
                    .into(),
            )
            .unwrap();
            let (run_id, outcome_rx) = manager
                .launch(
                    resolved,
                    LaunchSpec {
                        agent_budget: Some(100),
                        ..spec()
                    },
                )
                .unwrap();
            let SubagentEvent::Spawn(req) = event_of!(manager, subagent_rx, "spawn") else {
                panic!("expected spawn");
            };
            assert!(req.owner.is_workflow());
            assert!(manager.cancel(&run_id));
            settled_of!(manager, outcome_rx);
            assert!(
                req.cancel_token.is_cancelled(),
                "run cancel must cancel the child token, not silently detach the receiver"
            );
            assert!(
                cancels.lock().iter().any(|target| matches!(
                    target,
                    SubagentCancelTarget::WorkflowRunId(id) if id == &run_id
                )),
                "cancellation must emit an explicit run-owned cancel event"
            );
        });
    }

    #[test]
    fn backgrounded_stub_fails_loudly() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::{
                SubagentEvent, SubagentResult,
            };

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = resolve_inline(
                "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\");\n\
             complete(r.output);"
                    .into(),
            )
            .unwrap();
            let (run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

            let spawn_req = event_of!(manager, subagent_rx, "spawn event");
            let SubagentEvent::Spawn(req) = spawn_req else {
                panic!("expected spawn event");
            };
            let id = req.id.clone();
            let _ = req.result_tx.send(SubagentResult {
                backgrounded: true,
                subagent_id: id,
                ..Default::default()
            });
            let outcome = outcome_of!(manager, outcome_rx);
            match outcome {
                WorkflowOutcome::Failed { error } => {
                    assert!(
                        error.contains("auto-backgrounded"),
                        "distinct engine-bug message expected, got: {error}"
                    );
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            let state = manager.tracker.lock().get(&run_id).unwrap();
            assert_eq!(
                state.status,
                crate::session::workflow::tracker::WorkflowRunStatus::Failed
            );
        });
    }

    #[test]
    fn parallel_panel_respects_concurrency_cap() {
        run_workflow_test(async {
            const CAP: usize = 2;
            const N: usize = 6;

            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            manager.test_set_max_concurrent_agents(CAP);
            let (_run_id, outcome_rx) = manager
                .launch(resolve_inline(parallel_n_script(N)).unwrap(), spec())
                .unwrap();

            let mut live = Vec::new();
            for _ in 0..CAP {
                live.push(spawn_of!(manager, subagent_rx));
            }
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(150), subagent_rx.recv())
                    .await
                    .is_err(),
                "more than {CAP} children were live"
            );

            let mut completed = 0usize;
            while completed + live.len() < N {
                complete_spawn(live.remove(0));
                completed += 1;
                live.push(spawn_of!(manager, subagent_rx));
            }
            for req in live {
                complete_spawn(req);
            }

            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => assert_eq!(result, serde_json::json!(N)),
                other => panic!("expected Completed, got {other:?}"),
            }
        });
    }

    #[test]
    fn cancel_drops_queued_spawns_before_coordinator() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            manager.test_set_max_concurrent_agents(1);
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(parallel_n_script(4)).unwrap(), spec())
                .unwrap();

            let first = spawn_of!(manager, subagent_rx);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(150), subagent_rx.recv())
                    .await
                    .is_err(),
                "queued agents reached the coordinator before cancel"
            );

            assert!(manager.cancel(&run_id));
            settled_of!(manager, outcome_rx);
            assert!(first.cancel_token.is_cancelled());
            assert!(subagent_rx.try_recv().is_err());
        });
    }

    /// The hang P35 documented (R012 §9b): a workflow that never reports used to park the test
    /// forever on an unbounded `outcome_rx.await`, which produces no failing set at all. The
    /// wait is now bounded and fails with a named diagnosis. Virtual time keeps this instant.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_never_reports_fails_with_a_named_diagnosis_instead_of_hanging() {
        let (mut manager, _events) = test_manager(None);
        let (_done_tx, done_rx) = oneshot::channel();
        manager.test_insert_active_run("wf_wedged".into(), done_rx);
        // `_outcome_tx` stays alive and never sends: exactly a watcher that never finishes.
        let (_outcome_tx, outcome_rx) = oneshot::channel::<WorkflowOutcome>();

        let started = tokio::time::Instant::now();
        let message = {
            let manager = &manager;
            let waited = std::panic::AssertUnwindSafe(async move {
                let _ = await_outcome(manager, outcome_rx, "test-site:1").await;
            });
            let payload = futures::FutureExt::catch_unwind(waited)
                .await
                .expect_err("an unreported outcome must fail, not resolve");
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .expect("panic payload is a string")
        };

        assert_eq!(
            started.elapsed(),
            WORKFLOW_TEST_DEADLINE,
            "it must give up at the deadline, not earlier and not never"
        );
        for needle in [
            "workflow test wedged",
            "a_run_that_never_reports_fails_with_a_named_diagnosis_instead_of_hanging",
            "test-site:1",
            "the run's WorkflowOutcome",
            "active wf_wedged",
            "run_workflow",
        ] {
            assert!(
                message.contains(needle),
                "diagnosis lacks `{needle}`: {message}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_subagent_event_that_never_arrives_fails_with_a_named_diagnosis() {
        let (manager, mut events) = test_manager(None);
        let message = {
            let manager = &manager;
            let events = &mut events;
            let waited = std::panic::AssertUnwindSafe(async move {
                let _ = next_event(manager, events, "first spawn", "test-site:2").await;
            });
            let payload = futures::FutureExt::catch_unwind(waited)
                .await
                .expect_err("a missing event must fail, not resolve");
            payload
                .downcast_ref::<String>()
                .cloned()
                .expect("panic payload is a String")
        };
        assert!(message.contains("workflow test wedged"), "{message}");
        assert!(
            message.contains("the subagent event `first spawn`"),
            "{message}"
        );
    }

    /// The wedge for real, end to end. A live run that never reports (its child is never
    /// completed, so its engine thread stays parked in `run_workflow`) used to park
    /// `outcome_rx.await` forever. It must now fail, naming the run and its state, and the
    /// runtime teardown must not then hang on the engine's blocking thread.
    #[test]
    fn a_wedged_run_fails_with_its_diagnosis_and_leaves_no_hang_behind() {
        let started = std::time::Instant::now();
        let failure = std::panic::catch_unwind(|| {
            run_workflow_test(async {
                let (mut manager, mut subagent_rx) = test_manager(None);
                let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                              let r = agent(\"work\");\ncomplete(r.output);";
                let (_run_id, outcome_rx) = manager
                    .launch(resolve_inline(script.into()).unwrap(), spec())
                    .unwrap();
                // The child is dispatched and then left running: nothing will ever complete it.
                let _child = event_of!(manager, subagent_rx, "first spawn");

                DEADLINE_OVERRIDE.with(|d| d.set(Some(std::time::Duration::from_millis(400))));
                let _ = outcome_of!(manager, outcome_rx);
                unreachable!("a run with a live, never-completed child cannot report an outcome");
            });
        })
        .expect_err("a wedged run must fail the test");
        let message = failure
            .downcast_ref::<String>()
            .cloned()
            .expect("the failure is a formatted diagnosis");

        for needle in [
            "workflow test wedged",
            "a_wedged_run_fails_with_its_diagnosis_and_leaves_no_hang_behind",
            "the run's WorkflowOutcome",
            "active wf_",
            "tracker_status=active",
            "cancelled=false",
        ] {
            assert!(
                message.contains(needle),
                "diagnosis lacks `{needle}`: {message}"
            );
        }
        // Detected at the (shortened) bound and torn down within the grace period, not stalled.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "took {:?}",
            started.elapsed()
        );
    }

    /// `run_workflow_test` exists because a dropped runtime waits for `spawn_blocking` tasks.
    /// Prove the premise and the remedy: a blocking thread nothing will ever release must not
    /// hold the test forever, and must not pass silently either.
    #[test]
    fn a_stuck_blocking_thread_fails_the_test_instead_of_hanging_its_teardown() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        SHUTDOWN_GRACE_OVERRIDE.with(|g| g.set(Some(std::time::Duration::from_secs(1))));
        let started = std::time::Instant::now();
        let failure = std::panic::catch_unwind(|| {
            run_workflow_test(async move {
                let (running_tx, running_rx) = oneshot::channel();
                let _stuck = tokio::task::spawn_blocking(move || {
                    let _ = running_tx.send(());
                    // Blocks until `release_tx` is dropped by the test thread, after teardown.
                    let _ = release_rx.recv();
                });
                running_rx.await.unwrap();
            });
        })
        .expect_err("a blocking thread that outlives teardown must fail the test");
        let elapsed = started.elapsed();
        SHUTDOWN_GRACE_OVERRIDE.with(|g| g.set(None));

        let message = failure
            .downcast_ref::<String>()
            .cloned()
            .expect("the failure is a formatted diagnosis");
        assert!(
            message.contains("1 blocking thread(s) were still running"),
            "{message}"
        );
        assert!(message.contains("release_agent_calls"), "{message}");
        assert!(
            elapsed >= std::time::Duration::from_secs(1),
            "gave up early: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "teardown was not bounded: {elapsed:?}"
        );
        drop(release_tx);
    }

    // P38-F: a pause or stop that lands while a host request is stranded by the host's teardown (P38).
    // The engine runs for real against the P38 stranding host (see `fuigo-workflow`'s engine tests),
    // the stop goes through the real `pause()` / `cancel()`, and the finished run settles through the
    // watcher's own `settle_finished_run`.

    #[derive(Clone, Copy, Debug)]
    enum Stranded {
        Reservation,
        AgentHostCall,
    }

    #[derive(Clone, Copy, Debug)]
    enum UserStop {
        Pause,
        Stop,
    }

    async fn user_stop_during_stranded_request(
        stop: UserStop,
        stranded: Stranded,
    ) -> (WorkflowOutcome, WorkflowRunStatus) {
        use fuigo_workflow::WorkflowHostRequest as R;

        let (mut manager, _events) = test_manager(None);
        let run_id = format!("wf_p38f_{stop:?}_{stranded:?}").to_lowercase();
        manager.tracker.lock().start_run(
            run_id.clone(),
            run_id.clone(),
            "obj".into(),
            vec![],
            Some(10),
            None,
        );
        let cancel = CancellationToken::new();
        let pause_intent = Arc::new(AtomicBool::new(false));
        let (_done_tx, done_rx) = oneshot::channel();
        manager.active.insert(
            run_id.clone(),
            ActiveRun {
                cancel: cancel.clone(),
                pause_intent: pause_intent.clone(),
                done: done_rx.shared(),
            },
        );

        // The P38 stranding host: serve until the selected request arrives, report it held, wait for the
        // user's stop, then stop serving and keep the request (and its reply sender) until the channel's
        // last sender is gone, the lifetime tokio gives a request stranded by a send racing `Rx::drop`.
        let (host_tx, mut host_rx) = mpsc::unbounded_channel::<R>();
        let senders = host_tx.downgrade();
        let (held_tx, held_rx) = oneshot::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let host = std::thread::spawn(move || {
            let request = loop {
                let Some(request) = host_rx.blocking_recv() else {
                    return;
                };
                match (stranded, request) {
                    (Stranded::Reservation, request @ R::ReserveAgentCalls { .. })
                    | (Stranded::AgentHostCall, request @ R::SpawnAgent { .. }) => break request,
                    (
                        _,
                        R::ReserveAgentCalls { reply, .. } | R::ReleaseAgentCalls { reply, .. },
                    ) => {
                        let _ = reply.send(Ok(()));
                    }
                    _ => {}
                }
            };
            let _ = held_tx.send(());
            let _ = go_rx.recv();
            drop(host_rx);
            while senders.upgrade().is_some() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            drop(request);
        });

        // A plain thread, not `spawn_blocking`: a wedged engine must fail this test by name, not hold the
        // runtime's shutdown.
        let (outcome_tx, outcome_rx) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = outcome_tx.send(fuigo_workflow::run_workflow(WorkflowRunParams {
                script: "let meta = #{ name: \"t\", description: \"d\" };\n\
                         let r = agent(\"work\");\ncomplete(r.output);"
                    .into(),
                args: serde_json::json!({}),
                journal: Journal::new(None),
                host_tx,
                cancel,
                max_ops: WorkflowRunParams::DEFAULT_MAX_OPS,
            }));
        });

        tokio::time::timeout(std::time::Duration::from_secs(20), held_rx)
            .await
            .expect("the engine never sent the request to strand")
            .expect("stranding host ended early");
        match stop {
            UserStop::Pause => assert!(manager.pause(&run_id)),
            UserStop::Stop => assert!(manager.cancel(&run_id)),
        }
        go_tx.send(()).expect("stranding host gone");
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(20), outcome_rx)
            .await
            .unwrap_or_else(|_| {
                panic!("{stop:?} during a stranded {stranded:?}: the engine wedged (P38)")
            })
            .expect("engine thread panicked");
        host.join().expect("stranding host panicked");
        let status = settle_finished_run(
            &mut manager.tracker.lock(),
            &run_id,
            false,
            pause_intent.load(Ordering::Relaxed),
            &outcome,
            0..0,
        )
        .expect("run is tracked")
        .status;
        (outcome, status)
    }

    #[tokio::test]
    async fn pause_during_a_stranded_reservation_leaves_the_run_user_paused() {
        let (outcome, status) =
            user_stop_during_stranded_request(UserStop::Pause, Stranded::Reservation).await;
        assert!(matches!(outcome, WorkflowOutcome::Cancelled), "{outcome:?}");
        assert_eq!(
            status,
            WorkflowRunStatus::UserPaused,
            "engine outcome {outcome:?}"
        );
    }

    #[tokio::test]
    async fn pause_during_a_stranded_agent_host_call_leaves_the_run_user_paused() {
        let (outcome, status) =
            user_stop_during_stranded_request(UserStop::Pause, Stranded::AgentHostCall).await;
        assert!(matches!(outcome, WorkflowOutcome::Cancelled), "{outcome:?}");
        assert_eq!(
            status,
            WorkflowRunStatus::UserPaused,
            "engine outcome {outcome:?}"
        );
    }

    #[tokio::test]
    async fn stop_during_a_stranded_reservation_leaves_the_run_cancelled() {
        let (outcome, status) =
            user_stop_during_stranded_request(UserStop::Stop, Stranded::Reservation).await;
        // The tracker ignores outcomes once `cancel()` marked it `Cancelled`, so the status alone would
        // not show a `Failed`; the outcome the watcher reports and logs must be `Cancelled` too.
        assert!(matches!(outcome, WorkflowOutcome::Cancelled), "{outcome:?}");
        assert_eq!(
            status,
            WorkflowRunStatus::Cancelled,
            "engine outcome {outcome:?}"
        );
    }

    #[tokio::test]
    async fn stop_during_a_stranded_agent_host_call_leaves_the_run_cancelled() {
        let (outcome, status) =
            user_stop_during_stranded_request(UserStop::Stop, Stranded::AgentHostCall).await;
        assert!(matches!(outcome, WorkflowOutcome::Cancelled), "{outcome:?}");
        assert_eq!(
            status,
            WorkflowRunStatus::Cancelled,
            "engine outcome {outcome:?}"
        );
    }

    /// The finished child record `resume_from` reads after a restart (the session load heals a crashed child's
    /// `running` record to `cancelled`). Returns the folder of the child's own session, which it names.
    fn write_child_meta(dir: &std::path::Path, child: &str) -> PathBuf {
        let meta = dir.join("subagents").join(child);
        std::fs::create_dir_all(&meta).unwrap();
        let child_cwd = dir.join("child-cwd").to_string_lossy().into_owned();
        std::fs::write(
            meta.join("meta.json"),
            serde_json::json!({
                "parent_session_id": "test-session",
                "status": "cancelled",
                "child_session_id": child,
                "child_cwd": child_cwd,
            })
            .to_string(),
        )
        .unwrap();
        crate::session::persistence::session_dir(&crate::session::info::Info {
            id: agent_client_protocol::SessionId::new(child),
            cwd: child_cwd,
        })
    }

    /// The child record plus the child's own session (`summary.json`, the first file a resume reads).
    fn write_child_session(dir: &std::path::Path, child: &str) {
        let session = write_child_meta(dir, child);
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("summary.json"), "{}").unwrap();
        let item = serde_json::to_string(
            &fuigo_sampling_types::conversation::ConversationItem::user("work"),
        )
        .unwrap();
        std::fs::write(
            session.join(crate::session::storage::CHAT_HISTORY_FILE),
            format!("{item}\n"),
        )
        .unwrap();
    }

    /// Simulates a crash of a live run: keeps the state as the last acked manifest had it (Active), lets the old
    /// executor go without journaling anything more, and restores a fresh tracker from that state.
    async fn crash_and_restore(
        manager: &mut WorkflowManager,
        run_id: &str,
        outcome_rx: oneshot::Receiver<WorkflowOutcome>,
        edit: impl FnOnce(&mut WorkflowRunState),
    ) {
        let mut state = manager.tracker.lock().get(run_id).unwrap();
        assert_eq!(state.status, WorkflowRunStatus::Active);
        assert!(manager.cancel(run_id));
        settled_of!(manager, outcome_rx);
        edit(&mut state);
        manager.tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::from_snapshot(
            vec![state],
        )));
        assert_eq!(
            manager.tracker.lock().get(run_id).unwrap().status,
            WorkflowRunStatus::InfraPaused
        );
    }

    fn resume_spec(run_id: &str) -> LaunchSpec {
        LaunchSpec {
            resume_run_id: Some(run_id.to_owned()),
            ..spec()
        }
    }

    /// F1 §3.2: after a restart a completed agent replays from the journal (no respawn), an in-flight agent whose
    /// acked child has a session on disk continues that child, and a seq the acked map lacks spawns fresh.
    #[test]
    fn restart_resume_reconciles_in_flight_agents_on_acked_evidence() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                          let a = agent(\"one\");\n\
                          let rs = parallel([#{ prompt: \"p1\" }, #{ prompt: \"p2\" }]);\n\
                          complete(rs.len());";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            complete_spawn(spawn_of!(manager, subagent_rx));
            let held = [
                spawn_of!(manager, subagent_rx),
                spawn_of!(manager, subagent_rx),
            ];
            let dispatched = manager
                .tracker
                .lock()
                .get(&run_id)
                .unwrap()
                .dispatched
                .unwrap();
            assert_eq!(
                dispatched.len(),
                3,
                "every dispatch is acked: {dispatched:?}"
            );
            let in_flight = dispatched[&1].clone();
            write_child_session(dir.path(), &in_flight);
            crash_and_restore(&mut manager, &run_id, outcome_rx, |state| {
                // The crash fell between seq 2's journal intent and its acked record.
                state.dispatched.as_mut().unwrap().remove(&2);
            })
            .await;
            drop(held);

            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            let mut spawns = [
                spawn_of!(manager, subagent_rx),
                spawn_of!(manager, subagent_rx),
            ];
            spawns.sort_by_key(|spawn| spawn.resume_from.is_none());
            assert_eq!(spawns[0].resume_from.as_deref(), Some(in_flight.as_str()));
            assert_eq!(
                spawns[0].prompt,
                fuigo_workflow::engine::RESUME_INTERRUPTED_PROMPT
            );
            assert_eq!(spawns[1].resume_from, None, "never started: spawn fresh");
            assert_eq!(spawns[1].prompt, "p2");
            let fresh = spawns[1].id.clone();
            for spawn in spawns {
                complete_spawn(spawn);
            }
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => assert_eq!(result, serde_json::json!(2)),
                other => panic!("expected Completed, got {other:?}"),
            }
            assert!(
                subagent_rx.try_recv().is_err(),
                "the completed agent never respawns"
            );
            let dispatched = manager
                .tracker
                .lock()
                .get(&run_id)
                .unwrap()
                .dispatched
                .unwrap();
            assert_eq!(dispatched[&2], fresh, "the fresh child is acked too");
        });
    }

    /// F1 §3.2: no durable evidence, no re-run. An acked child with no session on disk, and an in-flight agent of a
    /// 1.0.50 state (`dispatched: None`), stay `UnknownOutcome`.
    #[test]
    fn restart_resume_without_evidence_stays_unknown_outcome() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet r = agent(\"work\");\ncomplete(r.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let held = spawn_of!(manager, subagent_rx);
            let child = held.id.clone();
            crash_and_restore(&mut manager, &run_id, outcome_rx, |_| {}).await;
            drop(held);
            let snapshot = manager.tracker.lock().get(&run_id).unwrap();

            for legacy in [false, true] {
                let mut state = snapshot.clone();
                if legacy {
                    write_child_session(dir.path(), &child);
                    state.dispatched = None;
                }
                manager.tracker = Arc::new(parking_lot::Mutex::new(
                    WorkflowTracker::from_snapshot(vec![state]),
                ));
                let (_, outcome_rx) = manager
                    .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                    .unwrap();
                match outcome_of!(manager, outcome_rx) {
                    WorkflowOutcome::Failed { error } => {
                        assert!(
                            error.contains("unknown outcome"),
                            "legacy={legacy}: {error}"
                        )
                    }
                    other => panic!("legacy={legacy}: expected unknown outcome, got {other:?}"),
                }
                assert!(
                    subagent_rx.try_recv().is_err(),
                    "legacy={legacy}: no respawn"
                );
            }
        });
    }

    /// A surviving child record whose own session is gone is not evidence. The resume refuses with
    /// `UnknownOutcome` and dispatches nothing, instead of a resume that fails in the backend.
    #[test]
    fn restart_resume_with_child_record_but_no_child_session_stays_unknown_outcome() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet r = agent(\"work\");\ncomplete(r.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let held = spawn_of!(manager, subagent_rx);
            let session = write_child_meta(dir.path(), &held.id);
            assert!(!session.exists());
            crash_and_restore(&mut manager, &run_id, outcome_rx, |_| {}).await;
            drop(held);
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("unknown outcome"), "{error}")
                }
                other => panic!("expected unknown outcome, got {other:?}"),
            }
            assert!(subagent_rx.try_recv().is_err(), "no resume is dispatched");
        });
    }

    /// A surviving `summary.json` without a resumable child history is not evidence either: the resume
    /// reader rejects an empty transcript, so the run stays `UnknownOutcome` and dispatches nothing.
    #[test]
    fn restart_resume_with_summary_but_no_child_history_stays_unknown_outcome() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet r = agent(\"work\");\ncomplete(r.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let held = spawn_of!(manager, subagent_rx);
            let session = write_child_meta(dir.path(), &held.id);
            std::fs::create_dir_all(&session).unwrap();
            std::fs::write(session.join("summary.json"), "{}").unwrap();
            crash_and_restore(&mut manager, &run_id, outcome_rx, |_| {}).await;
            drop(held);
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("unknown outcome"), "{error}")
                }
                other => panic!("expected unknown outcome, got {other:?}"),
            }
            assert!(subagent_rx.try_recv().is_err(), "no resume is dispatched");
        });
    }

    /// A child history the full loader repairs to nothing is not resume evidence: an
    /// unreadable line plus only orphan tool results, and orphan tool results beside an earlier load's `.corrupt`
    /// copy. A readable history is (the control).
    #[test]
    fn child_history_repaired_to_empty_is_not_on_disk() {
        run_workflow_test(async {
            let orphan = serde_json::to_string(
                &fuigo_sampling_types::conversation::ConversationItem::tool_result("call-1", "out"),
            )
            .unwrap();
            for (lines, quarantine) in [
                (format!("not json\n{orphan}\n"), false),
                (format!("{orphan}\n"), true),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (manager, _subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
                write_child_session(dir.path(), "child-ok");
                assert!(manager.child_session_on_disk("child-ok"));
                let session = write_child_meta(dir.path(), "child-1");
                std::fs::create_dir_all(&session).unwrap();
                std::fs::write(session.join("summary.json"), "{}").unwrap();
                let history = session.join(crate::session::storage::CHAT_HISTORY_FILE);
                std::fs::write(&history, lines).unwrap();
                if quarantine {
                    std::fs::write(history.with_extension("jsonl.corrupt"), "x\n").unwrap();
                }
                assert!(
                    !manager.child_session_on_disk("child-1"),
                    "quarantine: {quarantine}"
                );
            }
        });
    }

    /// A caught NotDispatched (seq 0) followed by a successful retry (seq 1) is not
    /// re-dispatched when a later call (seq 2) fails with the same message: only the call that escaped is recovered.
    #[test]
    fn resume_recovers_only_the_escaped_call_not_a_caught_not_dispatched() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let faults = AckFaults::default();
            faults
                .lock()
                .extend([(0, AckFault::Fail), (2, AckFault::Fail)]);
            let (mut manager, mut subagent_rx, _) =
                test_manager_with_ack_faults(Some(dir.path().to_path_buf()), faults);
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                          let first = \"\";\n\
                          try { first = agent(\"x\").output; } catch (e) { first = agent(\"x\").output; }\n\
                          let later = agent(\"later\");\n\
                          complete(first + later.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let retry = spawn_of!(manager, subagent_rx);
            assert_eq!(retry.prompt, "x");
            complete_spawn(retry);
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("disk full"), "{error}")
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            let fresh = spawn_of!(manager, subagent_rx);
            assert_eq!(
                fresh.prompt, "later",
                "the caught seq 0 must not be re-dispatched"
            );
            complete_spawn(fresh);
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(result, serde_json::json!("okok"))
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert!(
                subagent_rx.try_recv().is_err(),
                "nothing else is dispatched"
            );
        });
    }

    /// With a budget of 3, `[NotDispatched, ok, ok]` resumes within budget. The entry a
    /// resume re-dispatches is not counted as a reservation as well, so the host's budget check admits its replacement.
    #[test]
    fn resume_of_not_dispatched_job_fits_the_reservation_budget() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let faults = AckFaults::default();
            faults.lock().insert(0, AckFault::Fail);
            let (mut manager, mut subagent_rx, _) =
                test_manager_with_ack_faults(Some(dir.path().to_path_buf()), faults);
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                          let rs = parallel([#{ prompt: \"p0\" }, #{ prompt: \"p1\" }, #{ prompt: \"p2\" }]);\n\
                          complete(rs[0].output + rs[1].output + rs[2].output);";
            let (run_id, outcome_rx) = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        agent_budget: Some(3),
                        ..spec()
                    },
                )
                .unwrap();
            complete_spawn(spawn_of!(manager, subagent_rx));
            complete_spawn(spawn_of!(manager, subagent_rx));
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("disk full"), "{error}")
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            let fresh = spawn_of!(manager, subagent_rx);
            assert_eq!(fresh.prompt, "p0");
            complete_spawn(fresh);
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(result, serde_json::json!("okokok"))
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert_eq!(manager.tracker.lock().get(&run_id).unwrap().agents_used, 3);
        });
    }

    /// A crash after the resume went Active but before the replacement was acked keeps the
    /// recovery: the next resume after the restart re-dispatches the escaped job instead of replaying its failure.
    #[test]
    fn crash_between_resume_and_replacement_still_recovers_after_restore() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let faults = AckFaults::default();
            faults.lock().insert(0, AckFault::Fail);
            let (mut manager, mut subagent_rx, _) =
                test_manager_with_ack_faults(Some(dir.path().to_path_buf()), faults.clone());
            // The failed job is not the last entry, so the resume keeps it in the journal (not a truncation).
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                          let rs = parallel([#{ prompt: \"p0\" }, #{ prompt: \"p1\" }]);\n\
                          complete(rs[0].output + rs[1].output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            complete_spawn(spawn_of!(manager, subagent_rx));
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("disk full"), "{error}")
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            faults.lock().insert(0, AckFault::Hold);
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            let deadline = tokio::time::Instant::now() + workflow_test_deadline();
            while !faults.lock().is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                faults.lock().is_empty(),
                "the replacement's ack was never sent"
            );
            crash_and_restore(&mut manager, &run_id, outcome_rx, |state| {
                // The replacement's record was never acked, so the last durable manifest lacks it.
                state.dispatched.as_mut().unwrap().remove(&0);
            })
            .await;
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            let fresh = spawn_of!(manager, subagent_rx);
            assert_eq!(fresh.prompt, "p0");
            complete_spawn(fresh);
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => {
                    assert_eq!(result, serde_json::json!("okok"))
                }
                other => panic!("expected Completed, got {other:?}"),
            }
        });
    }

    /// R-53 (round-7 High, all three reviewers), on the real host: `x` fails before dispatch; the handler runs `y` with
    /// an output schema, whose first child is acked and runs, and whose correction attempt's ack fails; the handler
    /// rethrows `x`. `y`'s call went out, so a resume never continues `y`'s child as a later call `z`.
    #[test]
    fn failed_correction_ack_in_the_handler_never_continues_ys_child_as_z() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::{
                SubagentEvent, SubagentResult,
            };
            let dir = tempfile::tempdir().unwrap();
            let faults = AckFaults::default();
            faults.lock().insert(0, AckFault::Fail);
            let (mut manager, mut subagent_rx, _) =
                test_manager_with_ack_faults(Some(dir.path().to_path_buf()), faults.clone());
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                          try { agent(\"x\"); } catch (e) {\n\
                          try { agent(\"y\", #{ output_schema: #{ \"type\": \"object\", \
                          \"required\": [\"ok\"], \"properties\": #{ \"ok\": #{ \"type\": \"boolean\" } } } }); } \
                          catch (_err) {}\n\
                          throw e;\n\
                          }\n\
                          let z = agent(\"z\");\n\
                          complete(z.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let first = spawn_of!(manager, subagent_rx);
            assert!(
                first.prompt.contains("<output-contract>"),
                "{}",
                first.prompt
            );
            let y_child = first.id.clone();
            // The next manifest naming seq 1 is the correction attempt's dispatch record: its ack fails.
            faults.lock().insert(1, AckFault::Fail);
            let _ = first.result_tx.send(SubagentResult {
                success: true,
                output: std::sync::Arc::from("not json"),
                subagent_id: y_child.clone(),
                child_session_id: y_child.clone(),
                ..Default::default()
            });
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("disk full"), "{error}")
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            assert!(faults.lock().is_empty(), "the correction ack was refused");
            assert_eq!(
                manager
                    .tracker
                    .lock()
                    .get(&run_id)
                    .unwrap()
                    .dispatched
                    .unwrap()
                    .get(&1),
                Some(&y_child),
                "y's first child ran and stays acked at seq 1"
            );
            write_child_session(dir.path(), &y_child);

            let (_, mut outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            let outcome = loop {
                tokio::select! {
                    outcome = &mut outcome_rx => break outcome.expect("outcome sender dropped"),
                    event = subagent_rx.recv() => {
                        let Some(SubagentEvent::Spawn(spawn)) = event else {
                            panic!("expected a spawn event");
                        };
                        assert_ne!(
                            spawn.resume_from.as_deref(),
                            Some(y_child.as_str()),
                            "a later call must never continue y's child (prompt {:?})",
                            spawn.prompt
                        );
                        assert_ne!(spawn.prompt, fuigo_workflow::engine::RESUME_INTERRUPTED_PROMPT);
                        complete_spawn(spawn);
                    }
                    _ = tokio::time::sleep(workflow_test_deadline()) => panic!("resume wedged"),
                }
            };
            // y's call is an effect past the escaped range, so nothing is recovered and nothing runs twice.
            assert!(
                matches!(outcome, WorkflowOutcome::Failed { .. }),
                "expected Failed, got {outcome:?}"
            );
            assert!(subagent_rx.try_recv().is_err(), "nothing is dispatched");
        });
    }

    /// R-53, on the real host: a RESUMED child's re-dispatch ack fails. The seq already has an acked
    /// child, so the call is an effect-bearing `Failed`, never `NotDispatched`, and the child record is put back.
    #[test]
    fn failed_ack_of_a_resumed_child_is_failed_and_restores_the_record() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let faults = AckFaults::default();
            let (mut manager, mut subagent_rx, _) =
                test_manager_with_ack_faults(Some(dir.path().to_path_buf()), faults.clone());
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                          let a = agent(\"one\");\n\
                          complete(a.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let held = spawn_of!(manager, subagent_rx);
            let child = manager
                .tracker
                .lock()
                .get(&run_id)
                .unwrap()
                .dispatched
                .unwrap()[&0]
                .clone();
            write_child_session(dir.path(), &child);
            crash_and_restore(&mut manager, &run_id, outcome_rx, |_| {}).await;
            drop(held);

            faults.lock().insert(0, AckFault::Fail);
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { error } => {
                    assert!(error.contains("disk full"), "{error}")
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            assert!(
                faults.lock().is_empty(),
                "the resumed child's ack was refused"
            );
            assert_eq!(
                manager
                    .tracker
                    .lock()
                    .get(&run_id)
                    .unwrap()
                    .dispatched
                    .unwrap()
                    .get(&0),
                Some(&child),
                "the acked child record is put back"
            );
            assert!(subagent_rx.try_recv().is_err(), "nothing is dispatched");
            // An effect-bearing failure, not a NotDispatched mark: a second resume re-dispatches nothing.
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Failed { .. } => {}
                other => panic!("expected Failed, got {other:?}"),
            }
            assert!(
                subagent_rx.try_recv().is_err(),
                "a second resume dispatches nothing"
            );
        });
    }

    /// A run cleared while its last agent finishes still reports Completed. The terminal write that
    /// finds it cleared is not a persistence failure.
    #[test]
    fn terminal_ack_of_a_cleared_run_reports_completed() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet r = agent(\"work\");\ncomplete(r.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let held = spawn_of!(manager, subagent_rx);
            manager.store.remove(&run_id);
            complete_spawn(held);
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { .. } => {}
                other => panic!("expected Completed, got {other:?}"),
            }
        });
    }

    /// F1 §3.2/§10: a 1.0.50 run (`dispatched: None`) keeps working after resume and stays `None` for life: its new
    /// spawns record nothing.
    #[test]
    fn legacy_run_spawns_without_evidence_and_stays_none() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                          let a = agent(\"one\");\n\
                          await_user(\"user\", \"check\");\n\
                          let b = agent(\"two\");\n\
                          complete(b.output);";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().dispatched,
                Some(Default::default()),
                "a new run starts with empty evidence"
            );
            complete_spawn(spawn_of!(manager, subagent_rx));
            settled_of!(manager, outcome_rx);
            let mut state = manager.tracker.lock().get(&run_id).unwrap();
            assert!(state.status.is_resumable(), "{:?}", state.status);
            state.dispatched = None;
            manager.tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::from_snapshot(
                vec![state],
            )));
            let (_, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), resume_spec(&run_id))
                .unwrap();
            let spawn = spawn_of!(manager, subagent_rx);
            assert_eq!(spawn.prompt, "two");
            complete_spawn(spawn);
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Completed { .. }
            ));
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().dispatched,
                None
            );
        });
    }

    /// F1 §3.2 (ASTRA round 2): the display roster is not evidence. In a 1,024-job batch the completed rows are
    /// evicted from `agents` long before the batch journals; after a crash every job still continues its own
    /// child and none spawns fresh.
    #[test]
    #[ignore = "R-7(b): heavy; the lane and wave gates run it by name with --ignored --exact"]
    fn crash_mid_batch_resumes_every_child_even_after_roster_eviction() {
        run_workflow_test(async {
            const N: usize = fuigo_workflow::MAX_PARALLEL;
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            manager.test_set_max_concurrent_agents(32);
            let script = parallel_n_script(N);
            let (run_id, outcome_rx) = manager
                .launch(
                    resolve_inline(script.clone()).unwrap(),
                    LaunchSpec {
                        agent_budget: Some(N as u64),
                        ..spec()
                    },
                )
                .unwrap();
            let mut last = None;
            for i in 0..N {
                let spawn = spawn_of!(manager, subagent_rx);
                write_child_session(dir.path(), &spawn.id);
                if i + 1 == N {
                    last = Some(spawn);
                } else {
                    complete_spawn(spawn);
                }
            }
            let state = manager.tracker.lock().get(&run_id).unwrap();
            assert!(
                state.agents.len() <= super::super::tracker::WORKFLOW_AGENT_ROWS_MAX,
                "completed rows were evicted"
            );
            let dispatched = state.dispatched.clone().unwrap();
            assert_eq!(dispatched.len(), N, "evidence is never evicted");
            crash_and_restore(&mut manager, &run_id, outcome_rx, |_| {}).await;
            drop(last);

            let (_, outcome_rx) = manager
                .launch(
                    resolve_inline(script).unwrap(),
                    LaunchSpec {
                        agent_budget: Some(N as u64),
                        ..resume_spec(&run_id)
                    },
                )
                .unwrap();
            let mut resumed = std::collections::BTreeSet::new();
            for _ in 0..N {
                let spawn = spawn_of!(manager, subagent_rx);
                let source = spawn
                    .resume_from
                    .clone()
                    .expect("every job continues its own child; none spawns fresh");
                resumed.insert(source);
                complete_spawn(spawn);
            }
            assert_eq!(
                resumed,
                dispatched
                    .values()
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>()
            );
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => assert_eq!(result, serde_json::json!(N)),
                other => panic!("expected Completed, got {other:?}"),
            }
        });
    }

    /// P-4: stopping one workflow child returns a failed agent result to the script, and the run continues.
    #[test]
    fn stopping_one_workflow_child_fails_that_agent_and_the_run_continues() {
        run_workflow_test(async {
            use fuigo_tools::implementations::fuigo_build::task::types::SubagentResult;
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
            let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                          let a = agent(\"one\");\n\
                          let b = agent(\"two\");\n\
                          complete(#{ first: a.success, cancelled: a.cancelled, second: b.success });";
            let (run_id, outcome_rx) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            let stopped = spawn_of!(manager, subagent_rx);
            let id = stopped.id.clone();
            let _ = stopped.result_tx.send(SubagentResult {
                success: false,
                cancelled: true,
                error: Some("stopped by user".into()),
                subagent_id: id.clone(),
                child_session_id: id,
                ..Default::default()
            });
            let next = spawn_of!(manager, subagent_rx);
            assert_eq!(
                manager.tracker.lock().get(&run_id).unwrap().status,
                WorkflowRunStatus::Active
            );
            complete_spawn(next);
            match outcome_of!(manager, outcome_rx) {
                WorkflowOutcome::Completed { result } => assert_eq!(
                    result,
                    serde_json::json!({ "first": false, "cancelled": true, "second": true })
                ),
                other => panic!("expected Completed, got {other:?}"),
            }
        });
    }

    /// `second-opinion` forks the conversation, read-only, on the model asked for; a resume before it was dispatched,
    /// which arrives as an inline copy of the stored script, still may.
    #[test]
    fn second_opinion_forks_read_only_and_still_forks_after_a_resume() {
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut rx) = test_manager(Some(dir.path().to_path_buf()));
            let resolved = || {
                crate::session::workflow::registry::resolve_by_name("second-opinion", None).unwrap()
            };
            let launch = || LaunchSpec {
                args: serde_json::json!({"question": "q", "model": "other-vendor"}),
                ..spec()
            };
            let check = |req: &fuigo_tools::implementations::fuigo_build::task::types::SubagentSpawnRequest| {
                assert!(req.fork_context);
                assert_eq!(
                    req.runtime_overrides.child_guard,
                    Some(fuigo_tools::implementations::fuigo_build::task::types::ChildGuard::ReadFiles)
                );
                assert_eq!(
                    req.runtime_overrides.model.as_deref(),
                    Some("other-vendor")
                );
                assert_eq!(
                    req.runtime_overrides.capability_mode,
                    Some(fuigo_tool_types::SubagentCapabilityMode::ReadOnly)
                );
            };
            let (_, outcome_rx) = manager.launch(resolved(), launch()).unwrap();
            let req = spawn_of!(manager, rx);
            check(&req);
            complete_spawn(req);
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Completed { .. }
            ));

            // Paused before its first step, then resumed from the stored script.
            let (run_id, outcome_rx) = manager.launch(resolved(), launch()).unwrap();
            assert!(manager.pause(&run_id));
            settled_of!(manager, outcome_rx);
            while rx.try_recv().is_ok() {}
            let stored = manager.script_copy_for(&run_id).unwrap();
            // The same text from anyone else gives no right to the conversation.
            let (_, outcome_rx) = manager
                .launch(resolve_inline(stored.clone()).unwrap(), launch())
                .unwrap();
            let outcome = outcome_of!(manager, outcome_rx);
            assert!(
                matches!(&outcome, WorkflowOutcome::Failed { error } if error.contains("fork_context")),
                "{outcome:?}"
            );
            // The right is the run's: it survives a new version of the bundled script and a restart.
            let saved = manager.tracker.lock().get(&run_id).unwrap();
            let saved: WorkflowRunState =
                serde_json::from_value(serde_json::to_value(saved).unwrap()).unwrap();
            assert_eq!(saved.builtin.as_deref(), Some("second-opinion"));
            let (_, outcome_rx) = manager
                .launch(
                    resolve_inline(stored).unwrap(),
                    LaunchSpec {
                        resume_run_id: Some(run_id.clone()),
                        ..launch()
                    },
                )
                .unwrap();
            let req = spawn_of!(manager, rx);
            check(&req);
            complete_spawn(req);
            assert!(matches!(
                outcome_of!(manager, outcome_rx),
                WorkflowOutcome::Completed { .. }
            ));
        });
    }

    #[test]
    fn best_of_n_restart_replays_copies_and_resumes_only_the_constrained_judge() {
        use fuigo_tools::implementations::fuigo_build::task::types::{ChildGuard, SubagentResult};
        run_workflow_test(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut manager, mut rx) = test_manager(Some(dir.path().to_path_buf()));
            let args = serde_json::json!({"task": "do it", "n": 2});
            let workflow = super::super::registry::resolve_by_name("best-of-n", None).unwrap();
            let (id, outcome) = manager
                .launch(
                    workflow,
                    LaunchSpec {
                        args: args.clone(),
                        ..spec()
                    },
                )
                .unwrap();
            let mut paths = Vec::new();
            for _ in 0..2 {
                let candidate = spawn_of!(manager, rx);
                assert_eq!(
                    candidate.runtime_overrides.child_guard,
                    Some(ChildGuard::StayInWorktree)
                );
                let path = dir.path().join(&candidate.id);
                std::fs::create_dir(&path).unwrap();
                paths.push(path.display().to_string());
                candidate
                    .respond_with(|req| SubagentResult {
                        success: true,
                        worktree_path: paths.last().cloned(),
                        output: "done".into(),
                        subagent_id: req.id.clone(),
                        child_session_id: req.id.clone(),
                        ..Default::default()
                    })
                    .unwrap();
            }
            let judge = spawn_of!(manager, rx);
            assert!(paths.iter().all(|path| judge.prompt.contains(path)));
            write_child_session(dir.path(), &judge.id);
            crash_and_restore(&mut manager, &id, outcome, |state| {
                *state = serde_json::from_slice(&serde_json::to_vec(state).unwrap()).unwrap();
            })
            .await;
            let stored = manager.script_copy_for(&id).unwrap();
            let (_, outcome) = manager
                .launch(
                    resolve_inline(stored).unwrap(),
                    LaunchSpec {
                        args,
                        ..resume_spec(&id)
                    },
                )
                .unwrap();
            let resumed = spawn_of!(manager, rx);
            assert_eq!(resumed.resume_from.as_deref(), Some(judge.id.as_str()));
            assert_eq!(
                resumed.runtime_overrides.child_guard,
                Some(ChildGuard::ReadFiles)
            );
            resumed
                .respond_with(|req| SubagentResult {
                    success: true,
                    output: "```json\n{\"winner\":1,\"reasons\":\"works\"}\n```".into(),
                    subagent_id: req.id.clone(),
                    child_session_id: req.id.clone(),
                    ..Default::default()
                })
                .unwrap();
            let result = outcome_of!(manager, outcome);
            let WorkflowOutcome::Completed { result } = result else {
                panic!("{result:?}")
            };
            let report = result["report"].as_str().unwrap();
            assert!(paths.iter().all(|path| report.contains(path)), "{report}");
            assert!(report.contains("The judge's words: works"));
            assert!(rx.try_recv().is_err());
        });
    }
}
