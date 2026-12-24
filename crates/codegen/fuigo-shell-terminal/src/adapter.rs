//! Implements `fuigo-tools::TerminalBackend` over ACP gateway calls, for bash execution when the client serves the terminal.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::exit_watcher::{poll_for_terminal_exit, release_terminal, watch_for_exit};
use super::output_recorder::{OutputRecorder, read_log_tail};
use agent_client_protocol as acp;
use fuigo_acp_lib::{AcpAgentGatewaySender as GatewaySender, acp_channel_failure};
use fuigo_tools::computer::types::{
    BackgroundHandle, ComputerError, KillOutcome, KillSource, TaskKind, TaskSnapshot,
    TerminalBackend, TerminalRunRequest, TerminalRunResult,
};

/// A snapshot's per-completion fields, grouped to avoid transposed positional args.
#[derive(Clone)]
pub(super) struct SnapshotOutput {
    pub(super) output: String,
    pub(super) truncated: bool,
    pub(super) exit_code: Option<i32>,
    pub(super) signal: Option<String>,
}

pub(super) struct TrackedTask {
    command: String,
    display_command: Option<String>,
    cwd: String,
    output_file: PathBuf,
    start_time: std::time::SystemTime,
    /// Stamped once when the task completes, so repeated snapshots agree.
    end_time: Option<std::time::SystemTime>,
    completed: bool,
    exit_code: Option<i32>,
    signal: Option<String>,
    last_output: String,
    last_truncated: bool,
    block_waited: bool,
    explicitly_killed: bool,
    kill_result_delivered: bool,
    /// In-flight `wait_for_completion` callers.
    /// ACP has no oneshot list; this is the live-waiter count used for kill delivery.
    live_waiters: usize,
    kind: TaskKind,
    owner_session_id: Option<String>,
    description: Option<String>,
    output_byte_limit: usize,
}

/// Hand-written because `SystemTime` has no `Default`; call sites build tasks with `..Default::default()`.
impl Default for TrackedTask {
    fn default() -> Self {
        Self {
            command: String::new(),
            display_command: None,
            cwd: String::new(),
            output_file: PathBuf::new(),
            start_time: std::time::SystemTime::now(),
            end_time: None,
            completed: false,
            exit_code: None,
            signal: None,
            last_output: String::new(),
            last_truncated: false,
            block_waited: false,
            explicitly_killed: false,
            kill_result_delivered: false,
            live_waiters: 0,
            kind: TaskKind::Bash,
            owner_session_id: None,
            description: None,
            output_byte_limit: crate::DEFAULT_OUTPUT_BYTE_LIMIT,
        }
    }
}

impl TrackedTask {
    pub(super) fn mark_completed(&mut self, out: SnapshotOutput) {
        self.completed = true;
        self.end_time = Some(std::time::SystemTime::now());
        self.exit_code = out.exit_code;
        self.signal = out.signal;
        self.last_output = out.output;
        self.last_truncated = out.truncated;
    }

    pub(super) fn to_snapshot(&self, task_id: &str, out: SnapshotOutput) -> TaskSnapshot {
        let completed = self.completed || out.exit_code.is_some() || out.signal.is_some();
        TaskSnapshot {
            task_id: task_id.to_string(),
            command: self.command.clone(),
            display_command: self.display_command.clone(),
            cwd: self.cwd.clone(),
            start_time: self.start_time,
            end_time: self
                .end_time
                .or_else(|| completed.then(std::time::SystemTime::now)),
            output: out.output,
            output_file: self.output_file.clone(),
            truncated: out.truncated,
            exit_code: out.exit_code,
            signal: out.signal,
            completed,
            block_waited: self.block_waited,
            explicitly_killed: self.explicitly_killed,
            kill_result_delivered: self.kill_result_delivered,
            kind: self.kind,
            owner_session_id: self.owner_session_id.clone(),
            description: self.description.clone(),
            // ACP tracked tasks are only registered via run_background.
            is_backgrounded: true,
            output_total_bytes: 0,
        }
    }
}

pub(super) type TaskMap = Arc<Mutex<HashMap<String, TrackedTask>>>;

#[must_use]
struct LiveWaiter<'a> {
    tasks: TaskMap,
    task_id: &'a str,
    /// Set on the normal return path so Drop does not treat this wait as cancelled.
    /// A cancelled wait must clear `block_waited` immediately.
    /// ClientUi kill only clears it after the kill RPC, and the exit watcher can emit `TaskCompleted` in that gap.
    finished: bool,
}

impl Drop for LiveWaiter<'_> {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(task) = tasks.get_mut(self.task_id)
        {
            task.live_waiters = task.live_waiters.saturating_sub(1);
            if task.live_waiters == 0 && !self.finished {
                task.block_waited = false;
            }
        }
    }
}

fn wrap_command(command: &str) -> Result<String, ComputerError> {
    #[cfg(not(unix))]
    {
        let _ = command;
        Ok(command.to_string())
    }
    #[cfg(unix)]
    {
        let quoted = shlex::try_quote(command).map_err(|_| ComputerError::CommandNotQuoted)?;
        Ok(format!("{} -lc {quoted}", crate::default_shell_path()))
    }
}

/// The `terminal/create` env: the request's own variables, plus (u37, Windows only) the `PATH` the classifier
/// judged when Fuigo's own would carry an empty segment into the client's shell. For a call approved without a
/// grant, that environment is first judged as the local runner judges its own child, and the call is refused when it
/// steers (`checked_client_terminal_env`), so the client runs only what was judged.
fn to_env(request: &TerminalRunRequest) -> Result<Vec<acp::EnvVariable>, ComputerError> {
    let check =
        request
            .approved_without_grant
            .then(|| fuigo_tools::sandbox_launch::ClientTerminalCheck {
                command: &request.command,
                dir: &request.working_directory,
                request_cwd: request.request_cwd.as_deref(),
            });
    Ok(
        fuigo_tools::sandbox_launch::checked_client_terminal_env(request.env.clone(), check)?
            .into_iter()
            .map(|(name, value)| acp::EnvVariable::new(name, value))
            .collect(),
    )
}

pub(super) fn parse_exit(
    status: &Option<acp::TerminalExitStatus>,
) -> (Option<i32>, Option<String>) {
    match status {
        Some(e) => (e.exit_code.map(|v| v as i32), e.signal.clone()),
        None => (None, None),
    }
}

async fn kill_and_release(
    gateway: &GatewaySender,
    session_id: &acp::SessionId,
    id: &acp::TerminalId,
) {
    // Together, so a kill the client never answers does not hold back the release.
    let kill = gateway.send_request(acp::KillTerminalRequest::new(
        session_id.clone(),
        id.clone(),
    ));
    let _ = futures::future::join(kill, release_terminal(gateway, session_id, id)).await;
}

/// How long a live `terminal/output` poll of a task snapshot, and then the read of its log file, may each take.
const LIVE_OUTPUT_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// Code Mode batch terminals by owner session. Never locked across a client request.
#[derive(Default)]
struct BatchTerminals {
    next_create: u64,
    /// `terminal/create` requests the client has not answered; a batch end removes its own.
    /// The receiver resolves once the create's task has finished, including any late kill and release.
    creating: HashMap<u64, (Option<String>, tokio::sync::oneshot::Receiver<()>)>,
    active: HashMap<acp::TerminalId, Option<String>>,
    /// Ordinary (non-batch) foreground commands in flight, by owner. Kept apart from `active` so a batch end never
    /// reaches them; only [`AcpTerminalAdapter::kill_foreground_commands_after_batch`] does.
    foreground: HashMap<acp::TerminalId, Option<String>>,
    /// Ordinary `terminal/create` requests the client has not answered. Only the create's own task removes an entry; a
    /// batch end sets [`Fate::Kill`], a normal Stop sets [`Fate::Forget`].
    foreground_creating: HashMap<u64, ForegroundCreate>,
}

/// What the answer to an ordinary command's `terminal/create` is to do.
#[derive(Clone, Copy, PartialEq)]
enum Fate {
    /// Remember the command as a foreground command, as when the answer is in time.
    Keep,
    /// A batch ended with this turn's create unanswered: kill and release the command once the client answers.
    Kill,
    /// A normal Stop: left to the client, as on main. Sends nothing.
    Forget,
}

struct ForegroundCreate {
    owner: Option<String>,
    fate: Fate,
    /// Resolves once the create's task has finished, including any late kill and release.
    finished: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// Whether a background command that has not completed holds `id`.
fn running_task(tasks: &TaskMap, id: &acp::TerminalId) -> bool {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(id.0.as_ref())
        .is_some_and(|task| !task.completed)
}

/// Wraps fuigo-shell's ACP gateway to satisfy fuigo-tools' TerminalBackend.
pub struct AcpTerminalAdapter {
    gateway: GatewaySender,
    session_id: acp::SessionId,
    tasks: TaskMap,
    batch_terminals: Arc<Mutex<BatchTerminals>>,
}

impl AcpTerminalAdapter {
    pub fn new(gateway: GatewaySender, session_id: acp::SessionId) -> Self {
        Self {
            gateway,
            session_id,
            tasks: Arc::new(Mutex::new(HashMap::new())),
            batch_terminals: Default::default(),
        }
    }

    async fn create_terminal(
        &self,
        command: String,
        request: &TerminalRunRequest,
    ) -> Result<acp::CreateTerminalResponse, ComputerError> {
        let create = self.create_request(command, request)?;
        self.gateway
            .send_request(create)
            .await
            .map_err(|e| ComputerError::io(e.to_string()))
    }

    fn create_request(
        &self,
        command: String,
        request: &TerminalRunRequest,
    ) -> Result<acp::CreateTerminalRequest, ComputerError> {
        Ok(
            acp::CreateTerminalRequest::new(self.session_id.clone(), command)
                .args(vec![])
                .env(to_env(request)?)
                .cwd(Some(request.working_directory.clone()))
                .output_byte_limit(Some(request.output_byte_limit as u64)),
        )
    }

    async fn create_batch_terminal(
        &self,
        command: String,
        request: &TerminalRunRequest,
    ) -> Result<acp::CreateTerminalResponse, ComputerError> {
        let create = self.create_request(command, request)?;
        let owner = request.owner_session_id.clone();
        let (answered, finished) = tokio::sync::oneshot::channel::<()>();
        let key = {
            let mut terminals = self
                .batch_terminals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            terminals.next_create += 1;
            let key = terminals.next_create;
            terminals.creating.insert(key, (owner.clone(), finished));
            key
        };
        let terminals = self.batch_terminals.clone();
        let gateway = self.gateway.clone();
        let session_id = self.session_id.clone();
        let tasks = self.tasks.clone();
        // Keep the terminal ID even if the command's waiter is dropped during terminal/create.
        // A client that never answers keeps this task waiting; it holds only the request and ends with the connection.
        tokio::spawn(fuigo_acp_lib::PromptScope::inherit(async move {
            let _answered = answered;
            let response = gateway
                .send_request(create)
                .await
                .map_err(|error| ComputerError::io(error.to_string()));
            let busy = response
                .as_ref()
                .is_ok_and(|response| running_task(&tasks, &response.terminal_id));
            let (ended, reused) = {
                let mut terminals = terminals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let ended = terminals.creating.remove(&key).is_none();
                let mut reused = false;
                if let Ok(response) = &response {
                    let id = &response.terminal_id;
                    if !ended {
                        terminals.active.insert(id.clone(), owner);
                    } else {
                        reused = busy
                            || terminals.active.contains_key(id)
                            || terminals.foreground.contains_key(id);
                    }
                }
                (ended, reused)
            };
            let response = response?;
            if ended {
                // The batch ended while the client was creating it: the command must not outlive the batch.
                // A client that gave the same id to a newer running command is left alone: killing it would kill that one.
                if !reused {
                    let _ = tokio::time::timeout(
                        fuigo_tools::batch::END_BOUND,
                        kill_and_release(&gateway, &session_id, &response.terminal_id),
                    )
                    .await;
                }
                return Err(ComputerError::io("the Code Mode batch ended"));
            }
            Ok(response)
        }))
        .await
        .map_err(|error| ComputerError::io(error.to_string()))?
    }

    /// An ordinary command's `terminal/create`. It runs in its own task so that, when the turn is aborted before the
    /// client answers, the answer is still taken: a batch end then kills and releases the command (see [`Fate`]).
    /// Without a batch ending, and with Code Mode off, nothing more is sent and Stop behaves as on main: the command
    /// is left to the client. A client that never answers keeps the task waiting; it ends with the connection.
    async fn create_foreground_terminal(
        &self,
        command: String,
        request: &TerminalRunRequest,
    ) -> Result<acp::CreateTerminalResponse, ComputerError> {
        let create = self.create_request(command, request)?;
        let owner = request.owner_session_id.clone();
        let (answered, finished) = tokio::sync::oneshot::channel::<()>();
        let key = {
            let mut terminals = self
                .batch_terminals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            terminals.next_create += 1;
            let key = terminals.next_create;
            terminals.foreground_creating.insert(
                key,
                ForegroundCreate {
                    owner: owner.clone(),
                    fate: Fate::Keep,
                    finished: Some(finished),
                },
            );
            key
        };
        let terminals = self.batch_terminals.clone();
        let gateway = self.gateway.clone();
        let session_id = self.session_id.clone();
        let tasks = self.tasks.clone();
        tokio::spawn(fuigo_acp_lib::PromptScope::inherit(async move {
            let _answered = answered;
            let response = gateway
                .send_request(create)
                .await
                .map_err(|error| ComputerError::io(error.to_string()));
            let busy = response
                .as_ref()
                .is_ok_and(|response| running_task(&tasks, &response.terminal_id));
            let (fate, reused) = {
                let mut terminals = terminals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let fate = terminals
                    .foreground_creating
                    .remove(&key)
                    .map_or(Fate::Forget, |entry| entry.fate);
                let mut reused = false;
                if let Ok(response) = &response {
                    let id = &response.terminal_id;
                    match fate {
                        Fate::Keep => {
                            terminals.foreground.insert(id.clone(), owner);
                        }
                        Fate::Kill => {
                            reused = busy
                                || terminals.active.contains_key(id)
                                || terminals.foreground.contains_key(id);
                        }
                        Fate::Forget => {}
                    }
                }
                (fate, reused)
            };
            let response = response?;
            if fate == Fate::Kill {
                // A client that gave the same id to a newer running command is left alone: killing it would kill that one.
                if !reused {
                    let _ = tokio::time::timeout(
                        fuigo_tools::batch::END_BOUND,
                        kill_and_release(&gateway, &session_id, &response.terminal_id),
                    )
                    .await;
                }
                return Err(ComputerError::io("the turn was stopped"));
            }
            Ok(response)
        }))
        .await
        .map_err(|error| ComputerError::io(error.to_string()))?
    }

    async fn release_foreground_terminal(&self, id: &acp::TerminalId, batch: bool) {
        let _ = tokio::time::timeout(
            crate::acp_terminal::CLIENT_CALL_DEADLINE,
            release_terminal(&self.gateway, &self.session_id, id),
        )
        .await;
        let mut terminals = self
            .batch_terminals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if batch {
            terminals.active.remove(id);
        } else {
            terminals.foreground.remove(id);
        }
    }

    /// Kills and releases `ids` and waits for the creates still in flight, for at most [`fuigo_tools::batch::END_BOUND`];
    /// past it the requests go on without a waiter.
    async fn kill_terminals_bounded(
        &self,
        ids: Vec<acp::TerminalId>,
        creating: Vec<tokio::sync::oneshot::Receiver<()>>,
    ) {
        let gateway = self.gateway.clone();
        let session_id = self.session_id.clone();
        let settled = tokio::spawn(fuigo_acp_lib::PromptScope::inherit(async move {
            let kills = ids
                .iter()
                .map(|id| kill_and_release(&gateway, &session_id, id));
            futures::future::join(
                futures::future::join_all(kills),
                futures::future::join_all(creating),
            )
            .await;
        }));
        let _ = tokio::time::timeout(fuigo_tools::batch::END_BOUND, settled).await;
    }

    /// Kills and releases the batch terminals of `owner` (all with `None`), including any the client is still creating.
    /// Waits at most [`fuigo_tools::batch::END_BOUND`] for the client; past it the requests go on without a waiter.
    async fn kill_batch_terminals(&self, owner: Option<&str>) {
        let owned = |session: &Option<String>| owner.is_none() || session.as_deref() == owner;
        let (ids, creating) = {
            let mut terminals = self
                .batch_terminals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ids: Vec<_> = terminals
                .active
                .iter()
                .filter(|(_, session)| owned(session))
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ids {
                terminals.active.remove(id);
            }
            let keys: Vec<_> = terminals
                .creating
                .iter()
                .filter(|(_, (session, _))| owned(session))
                .map(|(key, _)| *key)
                .collect();
            let creating: Vec<_> = keys
                .into_iter()
                .filter_map(|key| terminals.creating.remove(&key))
                .map(|(_, finished)| finished)
                .collect();
            (ids, creating)
        };
        if ids.is_empty() && creating.is_empty() {
            return;
        }
        self.kill_terminals_bounded(ids, creating).await;
    }

    fn terminal_id(&self, task_id: &str) -> acp::TerminalId {
        acp::TerminalId::new(task_id)
    }
}

#[async_trait::async_trait]
impl TerminalBackend for AcpTerminalAdapter {
    fn runs_on_client(&self) -> bool {
        true
    }

    async fn run(&self, request: TerminalRunRequest) -> Result<TerminalRunResult, ComputerError> {
        let command = wrap_command(&request.command)?;
        let batch = fuigo_tools::batch::FOREGROUND_ONLY.try_with(|_| ()).is_ok();
        let create_res = if batch {
            self.create_batch_terminal(command, &request).await?
        } else {
            self.create_foreground_terminal(command, &request).await?
        };

        let timed_out = match tokio::time::timeout(
            request.timeout,
            self.gateway
                .send_request(acp::WaitForTerminalExitRequest::new(
                    self.session_id.clone(),
                    create_res.terminal_id.clone(),
                )),
        )
        .await
        {
            Ok(Ok(_)) => false,
            Ok(Err(e)) => {
                self.release_foreground_terminal(&create_res.terminal_id, batch)
                    .await;
                return Err(ComputerError::io(e.to_string()));
            }
            Err(_) => {
                let _ = tokio::time::timeout(
                    crate::acp_terminal::CLIENT_CALL_DEADLINE,
                    self.gateway.send_request(acp::KillTerminalRequest::new(
                        self.session_id.clone(),
                        create_res.terminal_id.clone(),
                    )),
                )
                .await;
                true
            }
        };

        let output = match tokio::time::timeout(
            crate::acp_terminal::CLIENT_CALL_DEADLINE,
            self.gateway.send_request(acp::TerminalOutputRequest::new(
                self.session_id.clone(),
                create_res.terminal_id.clone(),
            )),
        )
        .await
        {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => {
                self.release_foreground_terminal(&create_res.terminal_id, batch)
                    .await;
                return Err(ComputerError::io(e.to_string()));
            }
            Err(_) => {
                self.release_foreground_terminal(&create_res.terminal_id, batch)
                    .await;
                return Err(ComputerError::io(
                    "the client did not return the terminal output".to_string(),
                ));
            }
        };

        self.release_foreground_terminal(&create_res.terminal_id, batch)
            .await;

        let (exit_code, signal) = parse_exit(&output.exit_status);
        let total_bytes = output.output.len();

        let mut recorder = OutputRecorder::new(
            request.output_file.clone(),
            request.output_byte_limit,
            request.output_log,
        );
        recorder.initialize().await;
        if let Err(e) = recorder.append(&output.output).await {
            tracing::warn!(error = %e, "output recorder failed to write foreground output");
        }

        Ok(TerminalRunResult {
            cwd_after: None,
            combined_output: output.output,
            exit_code,
            truncated: output.truncated,
            signal,
            timed_out,
            output_file: request.output_file,
            total_bytes,
            pid: None,
        })
    }

    async fn run_background(
        &self,
        request: TerminalRunRequest,
    ) -> Result<BackgroundHandle, ComputerError> {
        let command = wrap_command(&request.command)?;
        let notification_handle = request.notification_handle.clone();
        let display_command = request.display_command.clone();
        let cwd = request.working_directory.to_string_lossy().to_string();
        let output_file = request.output_file.clone();

        let create_res = self.create_terminal(command.clone(), &request).await?;
        let task_id = create_res.terminal_id.0.to_string();
        let description = request.description;

        {
            let mut tasks = self.tasks.lock().unwrap();
            tasks.insert(
                task_id.clone(),
                TrackedTask {
                    command,
                    display_command,
                    cwd,
                    output_file: output_file.clone(),
                    kind: request.kind,
                    owner_session_id: request.owner_session_id.clone(),
                    description,
                    output_byte_limit: request.output_byte_limit,
                    ..Default::default()
                },
            );
        }

        let recorder = OutputRecorder::new(
            output_file.clone(),
            request.output_byte_limit,
            request.output_log,
        );
        recorder.initialize().await;
        // Prompt scope (1.0.48): the watcher's terminal/* requests belong to the prompt that started the task.
        tokio::spawn(fuigo_acp_lib::PromptScope::inherit(watch_for_exit(
            self.gateway.clone(),
            self.session_id.clone(),
            task_id.clone(),
            Arc::clone(&self.tasks),
            notification_handle,
            recorder,
        )));

        Ok(BackgroundHandle {
            task_id,
            output_file,
            pid: None,
        })
    }

    async fn get_task(&self, task_id: &str) -> Option<TaskSnapshot> {
        // Astra r2 NEW-5: a client that does not answer `terminal/output` (the connection of a parked session
        // holds it until the unpark) must not stall the caller, which is the session actor for a task list:
        // after the bound the snapshot comes from the task's log file, like any failed live poll.
        let live = tokio::time::timeout(
            LIVE_OUTPUT_BOUND,
            self.gateway.send_request(acp::TerminalOutputRequest::new(
                self.session_id.clone(),
                self.terminal_id(task_id),
            )),
        )
        .await
        .ok()
        .and_then(Result::ok);

        // The std Mutex guard cannot be held across the await below, so resolve under the lock and read the log file after releasing it
        enum Resolved {
            Ready(TaskSnapshot),
            FromLog {
                snapshot: TaskSnapshot,
                output_file: PathBuf,
                limit: usize,
            },
            Missing,
        }
        let resolved = {
            let tasks = self.tasks.lock().unwrap();
            match (live, tasks.get(task_id)) {
                (Some(output), Some(tracked)) => {
                    let (exit_code, signal) = parse_exit(&output.exit_status);
                    Resolved::Ready(tracked.to_snapshot(
                        task_id,
                        SnapshotOutput {
                            output: output.output,
                            truncated: output.truncated,
                            exit_code,
                            signal,
                        },
                    ))
                }
                (Some(output), None) => {
                    let (exit_code, signal) = parse_exit(&output.exit_status);
                    Resolved::Ready(TrackedTask::default().to_snapshot(
                        task_id,
                        SnapshotOutput {
                            output: output.output,
                            truncated: output.truncated,
                            exit_code,
                            signal,
                        },
                    ))
                }
                // Live poll failed: a completed task keeps its authoritative last_output; only a still-running task falls back to the log
                (None, Some(tracked)) => {
                    let snapshot = tracked.to_snapshot(
                        task_id,
                        SnapshotOutput {
                            output: tracked.last_output.clone(),
                            truncated: tracked.last_truncated,
                            exit_code: tracked.exit_code,
                            signal: tracked.signal.clone(),
                        },
                    );
                    if snapshot.completed {
                        Resolved::Ready(snapshot)
                    } else {
                        Resolved::FromLog {
                            snapshot,
                            output_file: tracked.output_file.clone(),
                            limit: tracked.output_byte_limit,
                        }
                    }
                }
                (None, None) => Resolved::Missing,
            }
        };

        match resolved {
            Resolved::Ready(snapshot) => Some(snapshot),
            Resolved::Missing => None,
            Resolved::FromLog {
                mut snapshot,
                output_file,
                limit,
            } => {
                // Astra r3 F9: the log read answers under the same bound as the live poll (a log on a stalled
                // mount must not stall the session actor that lists tasks); past it the snapshot keeps what it has.
                let tail =
                    tokio::time::timeout(LIVE_OUTPUT_BOUND, read_log_tail(&output_file, limit))
                        .await
                        .ok()
                        .flatten();
                if let Some(tail) = tail {
                    snapshot.output = tail.text;
                    snapshot.truncated = tail.truncated;
                }
                Some(snapshot)
            }
        }
    }

    async fn kill_task(&self, task_id: &str) -> KillOutcome {
        self.kill_task_with_source(task_id, KillSource::ModelTool)
            .await
    }

    async fn kill_task_with_source(&self, task_id: &str, source: KillSource) -> KillOutcome {
        #[derive(Copy, Clone)]
        enum Tracked {
            Running,
            Completed,
            Unknown,
        }
        let tracked = {
            let mut tasks = self.tasks.lock().unwrap();
            match tasks.get_mut(task_id) {
                Some(task) if task.completed => Tracked::Completed,
                Some(task) => {
                    task.explicitly_killed = true;
                    // ModelTool/Teardown suppress auto-wake immediately (`marks_result_delivered(false)` is true)
                    // ClientUi waits until after the kill RPC so a cancelled waiter is visible
                    // Setting only `explicitly_killed` here would let the exit watcher emit TaskCompleted with `kill_result_delivered` still false
                    if source.marks_result_delivered(false) {
                        task.kill_result_delivered = true;
                    }
                    if task.live_waiters == 0 {
                        task.block_waited = false;
                    }
                    Tracked::Running
                }
                None => Tracked::Unknown,
            }
        };

        match tracked {
            Tracked::Completed => return KillOutcome::AlreadyExited,
            Tracked::Running => {}
            Tracked::Unknown => {
                let probe = self
                    .gateway
                    .send_request(acp::TerminalOutputRequest::new(
                        self.session_id.clone(),
                        self.terminal_id(task_id),
                    ))
                    .await;
                match probe {
                    Err(err) if acp_channel_failure(&err).is_none() => {
                        return KillOutcome::NotFound;
                    }
                    Err(_) => {}
                    Ok(output) if output.exit_status.is_some() => {
                        return KillOutcome::AlreadyExited;
                    }
                    Ok(_) => {}
                }
            }
        }

        let outcome = match self
            .gateway
            .send_request(acp::KillTerminalRequest::new(
                self.session_id.clone(),
                self.terminal_id(task_id),
            ))
            .await
        {
            Ok(_) => KillOutcome::Killed,
            Err(_) => KillOutcome::NotFound,
        };
        // ClientUi: sample waiters after the RPC so a wait cancelled at its own `.await` (Drop of `LiveWaiter`) is not still counted as delivered
        // ACP has no oneshot list; this is the closest we get to local's `reply.send(...).is_ok()`
        // ModelTool/Teardown already marked delivered under the first lock
        if matches!(tracked, Tracked::Running)
            && !source.marks_result_delivered(false)
            && let Ok(mut tasks) = self.tasks.lock()
            && let Some(task) = tasks.get_mut(task_id)
        {
            let any_delivered = task.live_waiters > 0;
            task.kill_result_delivered = any_delivered;
            if !any_delivered {
                task.block_waited = false;
            }
        }
        outcome
    }

    async fn wait_for_completion(
        &self,
        task_id: &str,
        timeout: Option<Duration>,
    ) -> Option<TaskSnapshot> {
        let timeout = timeout.unwrap_or(Duration::from_secs(30));

        enum WaitStart {
            Immediate,
            Block,
            ProbeThenMaybeBlock,
        }
        let start = {
            let mut tasks = self.tasks.lock().unwrap();
            match tasks.get_mut(task_id) {
                Some(task) => {
                    task.block_waited = true;
                    if task.completed {
                        WaitStart::Immediate
                    } else {
                        task.live_waiters = task.live_waiters.saturating_add(1);
                        WaitStart::Block
                    }
                }
                None => WaitStart::ProbeThenMaybeBlock,
            }
        };
        match start {
            WaitStart::Immediate => return self.get_task(task_id).await,
            WaitStart::ProbeThenMaybeBlock => {
                // Not tracked as running: one output probe
                // A dead or unknown terminal must not burn the wait budget on WaitForTerminalExit
                // Match kill's untracked probe: `get_task` maps every TerminalOutput error to None
                // So a transport/channel blip on a still-live resumed terminal must not look like not-found
                // Only a client that answered and disowned the id is a definitive miss
                let probe = self
                    .gateway
                    .send_request(acp::TerminalOutputRequest::new(
                        self.session_id.clone(),
                        self.terminal_id(task_id),
                    ))
                    .await;
                match probe {
                    Err(err) if acp_channel_failure(&err).is_none() => return None,
                    Err(_) => {}
                    Ok(output) if output.exit_status.is_some() => {
                        let (exit_code, signal) = parse_exit(&output.exit_status);
                        return Some(TrackedTask::default().to_snapshot(
                            task_id,
                            SnapshotOutput {
                                output: output.output,
                                truncated: output.truncated,
                                exit_code,
                                signal,
                            },
                        ));
                    }
                    Ok(_) => {}
                }
            }
            WaitStart::Block => {}
        }
        let mut live_waiter = LiveWaiter {
            tasks: self.tasks.clone(),
            task_id,
            finished: false,
        };

        let gateway_result = tokio::time::timeout(
            timeout,
            self.gateway
                .send_request(acp::WaitForTerminalExitRequest::new(
                    self.session_id.clone(),
                    self.terminal_id(task_id),
                )),
        )
        .await;

        match &gateway_result {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                let completed_meanwhile = {
                    let tasks = self.tasks.lock().unwrap();
                    tasks.get(task_id).is_some_and(|task| task.completed)
                };
                if !completed_meanwhile {
                    tracing::warn!(task_id, error = %e, "gateway error waiting for terminal exit, falling back to polling");
                    let deadline = tokio::time::Instant::now() + timeout;
                    poll_for_terminal_exit(
                        &self.gateway,
                        &self.session_id,
                        &self.terminal_id(task_id),
                        Some(deadline),
                    )
                    .await;
                }
            }
            Err(_) => {
                tracing::debug!(task_id, "timeout waiting for terminal exit");
                let mut tasks = self.tasks.lock().unwrap();
                if let Some(task) = tasks.get_mut(task_id) {
                    task.block_waited = false;
                }
            }
        }

        let snapshot = self.get_task(task_id).await;
        live_waiter.finished = true;
        snapshot
    }

    async fn live_task_count(&self) -> Option<usize> {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(tasks.values().filter(|t| !t.completed).count())
    }

    async fn list_tasks(&self) -> Vec<TaskSnapshot> {
        let task_ids: Vec<String> = {
            let tasks = self.tasks.lock().unwrap();
            tasks.keys().cloned().collect()
        };
        // Concurrently, so an unanswering client costs one bound, not one per task.
        futures::future::join_all(task_ids.iter().map(|task_id| self.get_task(task_id)))
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    async fn kill_all_background_tasks(&self) {
        let task_ids: Vec<String> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .iter()
                .filter(|(_, t)| !t.completed)
                .map(|(id, _)| id.clone())
                .collect()
        };
        for task_id in task_ids {
            self.kill_task_with_source(&task_id, KillSource::Teardown)
                .await;
        }
    }

    async fn kill_foreground_commands(&self) {
        // Forgotten, not killed: a normal Stop leaves a client terminal's ordinary command to the client, as on main.
        {
            let mut terminals = self
                .batch_terminals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            terminals.foreground.clear();
            for create in terminals.foreground_creating.values_mut() {
                if create.fate == Fate::Keep {
                    create.fate = Fate::Forget;
                }
            }
        }
        self.kill_batch_terminals(None).await;
        let session_id = self.session_id.0.to_string();
        crate::kill_and_release_all_for_session(&session_id).await;
    }

    async fn settle_foreground_commands_by_owner(&self, owner_session_id: &str) {
        self.kill_batch_terminals(Some(owner_session_id)).await;
    }

    async fn kill_foreground_commands_by_owner(&self, owner_session_id: &str) {
        // A subagent's normal Stop: forgotten, not killed, as on main; only a batch end's owner kill reaches them.
        let mut terminals = self
            .batch_terminals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        terminals
            .foreground
            .retain(|_, owner| owner.as_deref() != Some(owner_session_id));
        for create in terminals.foreground_creating.values_mut() {
            if create.fate == Fate::Keep && create.owner.as_deref() == Some(owner_session_id) {
                create.fate = Fate::Forget;
            }
        }
    }

    async fn kill_foreground_commands_after_batch(&self, owner_session_id: &str) {
        let (ids, creating) = {
            let mut terminals = self
                .batch_terminals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ids: Vec<_> = terminals
                .foreground
                .iter()
                .filter(|(_, owner)| owner.as_deref() == Some(owner_session_id))
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ids {
                terminals.foreground.remove(id);
            }
            // Creates still unanswered: the create's task kills and releases the command when the answer comes.
            let creating: Vec<_> = terminals
                .foreground_creating
                .values_mut()
                .filter(|create| {
                    create.fate == Fate::Keep && create.owner.as_deref() == Some(owner_session_id)
                })
                .filter_map(|create| {
                    create.fate = Fate::Kill;
                    create.finished.take()
                })
                .collect();
            (ids, creating)
        };
        if !ids.is_empty() || !creating.is_empty() {
            self.kill_terminals_bounded(ids, creating).await;
        }
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "adapter_tests.rs"]
mod tests;
