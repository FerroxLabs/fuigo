use super::attempt_runner::{
    InitialChildPromptReadiness, OneTurnAttemptInput, OneTurnAttemptOutcome, OneTurnTraceCapture,
    OneTurnUsageInput, capture_and_fold_one_turn_usage, run_one_turn_attempt,
    wait_initial_child_prompt_readiness,
};
use super::prompt_turn_receipt::{
    ACTIVE_MESSAGE_RECEIPT_CAPACITY, AdmissionSettlement, FinalPromptTurnReceipt,
    PromptTurnReceiptDrain, PromptTurnReceiptOutcome, PromptTurnSettlementInput,
    reduce_prompt_turn_settlement,
};
use super::*;
use crate::agent::models::catalog_names_model;
use crate::upload::trace::PromptMetadataParams;
use fuigo_sampling_types::ReasoningEffort;
use fuigo_telemetry::region::Parent;
use fuigo_telemetry::subagent_spawn::{SubagentSpawnPhase, phase_region};
use fuigo_telemetry::{instrument_task, region};
use fuigo_tools::implementations::fuigo_build::task::types::ChildGuard;
use fuigo_tools::implementations::{fuigo_build, opencode};
/// Bounds each parent-side await in the child completion path. The parent's
/// biased select polls its event channels ahead of `cmd_rx`, so a busy turn
/// can starve `cmd_rx` and park a completed child (leaking its session
/// thread, fs watchers, and fds) forever.
pub(super) const PARENT_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// `PARENT_ACK_TIMEOUT`-bounded acks in the completion path: usage fold,
/// not-applied mark, list_tasks snapshot, notification reparent.
const PARENT_ACK_SITES: u128 = 4;
const _: () = assert!(
    PARENT_ACK_SITES * PARENT_ACK_TIMEOUT.as_millis()
        <= crate::session::acp_session::SUBAGENT_USAGE_DRAIN.as_millis(),
    "sequential parent acks must fit the turn-freeze usage drain; a new \
     PARENT_ACK_TIMEOUT-bounded await must bump PARENT_ACK_SITES"
);
/// Bounds each read of the child session's own actors (chat state, signals)
/// in the completion path. They are spawned on the child session's
/// current-thread runtime, so a tool synchronously blocking that thread
/// freezes them together with the session actor; teardown must still reach
/// Shutdown on the cheap fallbacks.
pub(super) const CHILD_ACTOR_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// One bounded query against a child-session actor, degrading to `fallback`
/// when the actor never answers.
/// Context a `SubagentStart` hook returned, handed from the parent's hook dispatch to the child before its first turn.
/// A dropped sender means "no context".
type StartContextSlots = std::sync::Mutex<
    std::collections::HashMap<
        (String, String),
        oneshot::Sender<Vec<fuigo_sampling_types::ConversationItem>>,
    >,
>;
static START_CONTEXT: std::sync::LazyLock<StartContextSlots> =
    std::sync::LazyLock::new(Default::default);

pub(crate) fn expect_start_context(
    parent_session_id: &str,
    subagent_id: &str,
) -> oneshot::Receiver<Vec<fuigo_sampling_types::ConversationItem>> {
    let (tx, rx) = oneshot::channel();
    START_CONTEXT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((parent_session_id.to_string(), subagent_id.to_string()), tx);
    rx
}

/// The parent's side: takes the child's slot (the child stops waiting when this is dropped unsent).
pub(crate) fn take_start_context(
    parent_session_id: &str,
    subagent_id: &str,
) -> Option<oneshot::Sender<Vec<fuigo_sampling_types::ConversationItem>>> {
    START_CONTEXT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(parent_session_id.to_string(), subagent_id.to_string()))
}

pub(super) async fn child_actor_query<T>(
    what: &'static str,
    query: impl std::future::Future<Output = T>,
    fallback: T,
) -> T {
    match tokio::time::timeout(CHILD_ACTOR_ACK_TIMEOUT, query).await {
        Ok(value) => value,
        Err(_) => {
            tracing::warn!(
                query = what,
                "child actor did not answer in time; using fallback"
            );
            fallback
        }
    }
}
/// Fallback when the usage fold missed: ask the parent session to mark the
/// bill incomplete (sticky + pin-aware ledger marks); if the parent doesn't
/// ack, mark the shared coordinator's report-level sticky directly.
/// A merely-slow parent can later apply both the queued fold and this mark;
/// both are idempotent, so the worst case is a conservative incomplete flag,
/// never a double-count.
/// (Distinct from `SessionActor::mark_subagent_usage_not_applied`, which is
/// the parent-side coordinator-only mark.)
pub(super) async fn mark_child_usage_not_applied_with_fallback(
    parent_cmd_tx: Option<&mpsc::UnboundedSender<SessionCommand>>,
    subagent_event_tx: &mpsc::UnboundedSender<SubagentEvent>,
    parent_session_id: &str,
    parent_prompt_id: Option<String>,
) {
    let marked_by_parent = if let Some(cmd_tx) = parent_cmd_tx {
        let (respond_to, ack) = oneshot::channel();
        if cmd_tx
            .send(SessionCommand::MarkSubagentUsageNotApplied {
                parent_prompt_id: parent_prompt_id.clone(),
                respond_to,
            })
            .is_ok()
        {
            matches!(
                tokio::time::timeout(PARENT_ACK_TIMEOUT, ack).await,
                Ok(Ok(()))
            )
        } else {
            false
        }
    } else {
        false
    };
    if !marked_by_parent && let Some(pid) = parent_prompt_id {
        let (respond_to, ack) = oneshot::channel();
        if subagent_event_tx
            .send(SubagentEvent::MarkUsageNotApplied(
                SubagentMarkUsageNotAppliedRequest {
                    parent_session_id: parent_session_id.to_string(),
                    prompt_id: pid,
                    respond_to,
                },
            ))
            .is_ok()
        {
            let _ = ack.await;
        }
    }
}
/// Bounded turn-message take from the child's chat state. A take the actor
/// never answers — wedged (timeout) or gone (dropped channel) — is a recorded
/// miss; `complete_prompt_trace` must not mistake it for a genuinely empty
/// turn.
pub(super) async fn take_child_turn_messages(
    cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
    upload_deadline: tokio::time::Instant,
) -> crate::upload::turn::TurnMessages {
    use crate::upload::turn::{MissingTurnMessages, TurnMessages};
    let (tx, rx) = tokio::sync::oneshot::channel();
    if cmd_tx
        .send(SessionCommand::TakeTurnMessages { respond_to: tx })
        .is_err()
    {
        return TurnMessages::Missing(MissingTurnMessages::ChannelDropped);
    }
    match tokio::time::timeout(
        crate::upload::trace::blocking_attempt_budget(upload_deadline),
        rx,
    )
    .await
    {
        Ok(Ok(taken)) => taken.into(),
        Ok(Err(_)) => {
            tracing::warn!("TakeTurnMessages responder dropped; recording the miss");
            TurnMessages::Missing(MissingTurnMessages::ChannelDropped)
        }
        Err(_) => {
            tracing::warn!("TakeTurnMessages not answered in time; recording the miss");
            TurnMessages::Missing(MissingTurnMessages::TakeTimedOut)
        }
    }
}
/// Bounded out-of-band streaming-capture take: a wedged child actor skips the
/// capture instead of parking teardown.
pub(super) async fn take_child_streaming_partial(
    cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
    upload_deadline: tokio::time::Instant,
    prompt_id: String,
    committed: bool,
    model_id: Option<String>,
) -> Option<crate::session::acp_session::StreamingTurnCapture> {
    tokio::time::timeout(
        crate::upload::trace::blocking_attempt_budget(upload_deadline),
        crate::upload::turn::take_streaming_partial(cmd_tx, prompt_id, committed, model_id),
    )
    .await
    .unwrap_or_else(|_| {
        tracing::warn!("TakeStreamingCapture not answered in time; skipping capture");
        None
    })
}
/// Bounded conversation-global resolved-model read for `turn_result.json`,
/// falling back to `configured` when the child actor is wedged or has served
/// no assistant turn.
pub(super) async fn resolve_child_model(
    cmd_tx: &mpsc::UnboundedSender<SessionCommand>,
    upload_deadline: tokio::time::Instant,
    configured: Option<String>,
) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let resolved = if cmd_tx
        .send(SessionCommand::GetModelMetadata { responds_to: tx })
        .is_ok()
    {
        match tokio::time::timeout(
            crate::upload::trace::blocking_attempt_budget(upload_deadline),
            rx,
        )
        .await
        {
            Ok(meta) => meta.unwrap_or_default().resolved_model_id,
            Err(_) => {
                tracing::warn!("GetModelMetadata not answered in time; using configured model");
                None
            }
        }
    } else {
        None
    };
    resolved.or(configured)
}
/// Snapshot goal-internal task ids, tag them goal-turn origin, then reparent
/// surviving background tasks (monitors, bg commands) from the child to the
/// parent's notification bridge. Both awaits ride the parent terminal actor's
/// channel and are bounded so the child Shutdown stays reachable behind a
/// starved actor.
pub(super) async fn reparent_surviving_child_tasks(
    parent_tb: &std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend>,
    parent_notif_handle: &fuigo_tools::notification::types::ToolNotificationHandle,
    parent_cmd_tx: Option<&mpsc::UnboundedSender<SessionCommand>>,
    child_session_id: &str,
    parent_session_id: &str,
    surface_completion: bool,
) {
    if !surface_completion {
        match tokio::time::timeout(PARENT_ACK_TIMEOUT, parent_tb.list_tasks()).await {
            Ok(tasks) => {
                let reparented_task_ids: Vec<String> = tasks
                    .into_iter()
                    .filter(|t| {
                        !t.completed && t.owner_session_id.as_deref() == Some(child_session_id)
                    })
                    .map(|t| t.task_id)
                    .collect();
                if !reparented_task_ids.is_empty()
                    && let Some(cmd_tx) = parent_cmd_tx
                {
                    let _ = cmd_tx.send(SessionCommand::RecordGoalTurnTaskIds {
                        task_ids: reparented_task_ids,
                    });
                }
            }
            Err(_) => {
                tracing::warn!(
                    child_session_id = %child_session_id,
                    parent_session_id = %parent_session_id,
                    "list_tasks not answered in time; skipping goal-turn task-id recording"
                );
            }
        }
    }
    let parent_backend_weak = std::sync::Arc::downgrade(parent_tb);
    if tokio::time::timeout(
        PARENT_ACK_TIMEOUT,
        parent_tb.reparent_notifications(
            child_session_id,
            parent_session_id,
            parent_notif_handle.clone(),
            parent_backend_weak,
        ),
    )
    .await
    .is_err()
    {
        tracing::warn!(
            child_session_id = %child_session_id,
            parent_session_id = %parent_session_id,
            "reparent_notifications not acked in time; proceeding to child shutdown"
        );
    }
}
/// Create a subagent's isolated worktree. On a typed abort (tracked-file copy failure or full disk),
/// reclaim `dest` and its registration before returning, but only when `dest` did not exist before
/// this create (a stat error counts as "not ours"). Blocking.
pub(super) fn create_isolated_worktree(
    source: &Path,
    dest: &Path,
    create: impl FnOnce() -> anyhow::Result<fuigo_fast_worktree::WorktreeReport>,
) -> anyhow::Result<fuigo_fast_worktree::WorktreeReport> {
    let dest_absent = matches!(dest.try_exists(), Ok(false));
    let result = create();
    if let Err(e) = &result
        && dest_absent
        && fuigo_fast_worktree::is_copy_abort(e)
    {
        let _ = fuigo_fast_worktree::remove_worktree(dest);
        fuigo_fast_worktree::remove_stale_worktree_registration(source, dest);
    }
    result
}

/// Heads the result of a subagent that was to have its own worktree and ran in the shared folder instead.
pub(super) const SHARED_FOLDER_NOTE: &str = "[This subagent did not get its own worktree, so it worked in the shared \
     folder. Any edits it made are there.]";

/// The subagent's clean failure for a typed worktree abort; `None` keeps the shared-workspace fallback.
pub(super) fn isolated_worktree_abort_message(e: &anyhow::Error) -> Option<String> {
    fuigo_fast_worktree::is_copy_abort(e).then(|| {
        format!(
            "Couldn't create this subagent's isolated worktree: {e}. Nothing ran. Free disk space or fix the \
             file and retry, or use isolation=\"none\"."
        )
    })
}

const INITIAL_PROMPT_ADMISSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const CHILD_COMPLETION_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
pub(super) fn task_model_override_error(
    requested: Option<&str>,
    provenance: ModelOverrideProvenance,
    is_resume: bool,
    available: &indexmap::IndexMap<String, crate::agent::config::ModelEntry>,
    is_session_auth: bool,
) -> Option<String> {
    if provenance != ModelOverrideProvenance::Tool || is_resume {
        return None;
    }
    let requested = requested?;
    crate::agent::models::task_model_error_for_catalog(requested, available, is_session_auth)
}
/// F1/E: a fork runs on the parent's model unless the caller named one; a role or persona model does not count.
pub(super) fn fork_pins_parent_model(request: &fuigo_build::task::types::SubagentRequest) -> bool {
    request.fork_context && request.runtime_overrides.model.is_none()
}
/// F1/E: a fork onto another backend drops the parent's reasoning blocks; the immutable prefix shrinks by those it held.
pub(super) fn strip_fork_reasoning(
    items: Vec<fuigo_sampling_types::conversation::ConversationItem>,
    prefix_len: usize,
) -> (
    Vec<fuigo_sampling_types::conversation::ConversationItem>,
    usize,
) {
    let in_prefix = items
        .iter()
        .take(prefix_len)
        .filter(|i| {
            matches!(
                i,
                fuigo_sampling_types::conversation::ConversationItem::Reasoning(_)
            )
        })
        .count();
    (
        fuigo_chat_state::compaction_utils::strip_reasoning_blocks(items),
        prefix_len - in_prefix,
    )
}
/// F1/E: only task-tool children nest; a workflow-owned child has its run's agent budget instead.
pub(super) fn child_may_nest(
    child_depth: u32,
    max_depth: u32,
    owner: &fuigo_build::task::types::SubagentOwner,
) -> bool {
    child_depth < max_depth && !owner.is_internal()
}
/// F1/E: spawns charged to each nested spawner. Keyed on `spawned_by`, since the coordinator reparents a nested
/// spawn to the root. shortcut: entries live until the process exits (one short id per nested spawner, and only under
/// `max_depth >= 2`); move the count onto the spawner's session state if long-lived nested sessions ever matter.
static NESTED_SPAWNS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, u32>>,
> = std::sync::LazyLock::new(Default::default);
/// F1/E (R-18 c): one charged spawn. Dropping it refunds the charge; [`SpawnCharge::keep`] makes it final.
#[must_use]
pub(super) struct SpawnCharge(Option<String>);
impl SpawnCharge {
    pub(super) fn keep(mut self) {
        self.0 = None;
    }
}
impl Drop for SpawnCharge {
    fn drop(&mut self) {
        if let Some(spawner) = self.0.take()
            && let Some(used) = NESTED_SPAWNS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&spawner)
        {
            *used = used.saturating_sub(1);
        }
    }
}
/// F1/E: charge one spawn to a spawner at depth >= 1 and refuse it past `limit` (read only when charged). Depth-0
/// sessions (top level and loop children) are not capped.
pub(super) fn charge_spawn_budget(
    spawned_by: Option<&str>,
    child_depth: u32,
    limit: impl FnOnce() -> u32,
) -> Result<SpawnCharge, String> {
    let Some(spawner) = spawned_by.filter(|_| child_depth >= 2) else {
        return Ok(SpawnCharge(None));
    };
    let limit = limit();
    let mut counts = NESTED_SPAWNS.lock().unwrap_or_else(|e| e.into_inner());
    let used = counts.entry(spawner.to_owned()).or_default();
    if *used >= limit {
        return Err(format!(
            "spawn budget exhausted after {limit} spawns (subagents.max_spawns_per_agent); do the remaining work directly"
        ));
    }
    *used += 1;
    Ok(SpawnCharge(Some(spawner.to_owned())))
}
/// F1/E: a workflow child whose request asks for isolation fails instead of sharing the source tree; task children
/// and requests without isolation fall back (R-18 a).
pub(super) fn workflow_isolation_unavailable(
    request: &fuigo_build::task::types::SubagentRequest,
    isolation: fuigo_tool_types::SubagentIsolationMode,
    why: &str,
) -> Option<String> {
    (request.owner.is_workflow() && isolation != fuigo_tool_types::SubagentIsolationMode::None)
        .then(|| format!("isolated worktree unavailable: {why}"))
}
/// F1/E (R-18 b): a fork drops the parent's reasoning when the backend differs or the model family changes. The family
/// test is the one the model switch uses (`agent/handlers/model_switch.rs`, `is_family_switch`).
pub(super) fn fork_drops_reasoning(
    ctx: &SubagentSpawnContext,
    parent: (&fuigo_sampler::SamplerConfig, &acp::ModelId),
    child: (&fuigo_sampler::SamplerConfig, &acp::ModelId),
) -> bool {
    let models = ctx.models_manager.models();
    let family = |id: &acp::ModelId| {
        crate::agent::config::find_model_by_id(&models, &id.0)
            .and_then(|e| e.info.model_family.clone())
    };
    parent.0.api_backend != child.0.api_backend
        || matches!((family(parent.1), family(child.1)), (Some(a), Some(b)) if a != b)
}
/// F1/E: a workflow child's root must not equal, lie inside or contain the source workspace. Path rule only, no git probe.
pub(super) fn isolation_root_overlap(root: &Path, sources: &[&Path]) -> Option<String> {
    let canon = |p: &Path| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let root = canon(root);
    sources
        .iter()
        .map(|s| canon(s))
        .find(|s| root.starts_with(s) || s.starts_with(&root))
        .map(|s| {
            format!(
                "isolated worktree unavailable: {} overlaps the source workspace {}",
                root.display(),
                s.display()
            )
        })
}
/// The subagent type of an `agent` hook's child. The type gives nothing: only a request owned by `SubagentOwner::Hook`,
/// which no task call or client can make, gets the hook child's treatment.
pub(crate) const HOOK_AGENT_TYPE: &str = "fuigo-hook-agent";
/// The most turns an `agent` hook's child may take (F4 B6).
const HOOK_AGENT_MAX_TURNS: u32 = 50;

/// The built-in read-only explorer, never a user's, project's or plugin's agent of that name.
fn hook_agent_definition() -> fuigo_agent::config::AgentDefinition {
    let mut definition = fuigo_agent::config::AgentDefinition::explore();
    definition.max_turns = Some(HOOK_AGENT_MAX_TURNS);
    // System text, as for a `prompt` hook, so the event in the user message stays apart from it.
    definition.prompt_body = Some(format!(
        "{}\n\n{}",
        definition.prompt_body.unwrap_or_default(),
        fuigo_hooks::runner::prompt::MODEL_HOOK_INSTRUCTIONS
    ));
    definition
}

/// An `agent` hook's child reads, searches and lists, and nothing else: no shell, writes, web, MCP, skills or memory. It
/// runs no hooks, so a hook cannot set off another. Runs after the harness flavour is applied, which can swap file tools.
fn lock_down_hook_agent(
    definition: &mut fuigo_agent::config::AgentDefinition,
    ctx: &mut SubagentSpawnContext,
) {
    limit_to_reading_files(definition, ctx);
    // An empty registry, not `None`: a child without one would load the hooks from disk.
    ctx.hook_registry = Some(std::sync::Arc::default());
    ctx.client_hooks = Default::default();
    // Roles, personas and model pins are keyed by type name, and a project may define some: none may set this child's
    // model, instructions or isolation.
    ctx.subagent_roles.clear();
    ctx.subagent_personas.clear();
    ctx.subagent_model_overrides.clear();
}

/// Leaves a child that reads, searches and lists files, and nothing else: no writes, shell, web, MCP, skills, memory,
/// images or child agents. Runs after the harness flavour is applied, which can swap file tools; the builder applies
/// `only_reads_files` again after its own additions and on every rebuild.
fn limit_to_reading_files(
    definition: &mut fuigo_agent::config::AgentDefinition,
    ctx: &mut SubagentSpawnContext,
) {
    definition.only_reads_files = true;
    definition.skills.clear();
    definition.discover_skills = false;
    definition.inherit_skills = false;
    definition.mcp_servers.clear();
    definition.mcp_inheritance = fuigo_agent::config::McpInheritance::None;
    definition.memory = None;
    ctx.parent_mcp_configs = Vec::new();
    ctx.memory_config = None;
    ctx.disable_web_search = true;
    ctx.backend_tools_enabled = false;
}

#[tracing::instrument(
    name = "subagent.handle_request",
    skip_all,
    fields(
        subagent_id = %run.request.id,
        parent_session_id = %ctx.parent_session_id,
        subagent_type = %run.request.subagent_type,
    )
)]
pub(crate) async fn run_shell_child(
    run: fuigo_build::task::coordinator::ChildRunRequest<ShellChildRuntime>,
    mut ctx: SubagentSpawnContext,
    gateway: GatewaySender,
) -> ChildRunOutput<ShellCompletionData> {
    let fuigo_build::task::coordinator::ChildRunRequest {
        mut request,
        cancellation: cancel_token,
        reporter,
        queued_for,
        session_running,
        parent_writer,
    } = run;
    let start = std::time::Instant::now();
    let spawn_timer = fuigo_telemetry::subagent_spawn::SubagentSpawnTimer::new_shared();
    if let Some(queued) = queued_for {
        spawn_timer.record(SubagentSpawnPhase::QueueWait, queued);
    }
    let spawn_prepare_span = phase_region(SubagentSpawnPhase::SpawnPrepare);
    crate::waterfall::mark(&request.id, crate::waterfall::stage::CHILD_ENTER);
    let mut completion_data = ShellCompletionData::from_context(&ctx);
    // Before the first notice or early return: a woken child still has the scope of the prompt that spawned it.
    let prompt_scope = crate::session::prompt_scope::bind_subagent(
        &ctx.parent_session_id,
        request.parent_prompt_id.as_deref(),
        request.runtime_overrides.origin_prompt_id.as_deref(),
        &request.id,
    );
    if request.owner.is_workflow() && cancel_token.is_cancelled() {
        return child_run_output(
            cancelled_result(&request, "Subagent was cancelled"),
            completion_data,
            None,
        );
    }
    let hook_agent = request.owner == fuigo_build::task::types::SubagentOwner::Hook;
    let definition = if hook_agent {
        Some(hook_agent_definition())
    } else {
        resolve_agent_definition(&request.subagent_type, &ctx)
    };
    let Some(mut definition) = definition else {
        let msg = format!("Unknown subagent type: {}", request.subagent_type);
        return child_run_output(failure_result(&request, &msg), completion_data, None);
    };
    match gate_subagent_type(&request.subagent_type, &ctx) {
        // The gates bound what a model may spawn; the user's hook is not a model's spawn.
        _ if hook_agent => {}
        SubagentValidateTypeOutcome::Disabled => {
            let msg = format!(
                "Subagent '{}' is disabled via [subagents.toggle] in config.toml",
                request.subagent_type
            );
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
        SubagentValidateTypeOutcome::NotAllowed { allowed } => {
            let msg = format!(
                "agent can only spawn: {}; '{}' not allowed",
                allowed.join(", "),
                request.subagent_type
            );
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
        SubagentValidateTypeOutcome::Ok => {}
        _ => {
            let msg = format!("Cannot validate subagent '{}'", request.subagent_type);
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
    }
    resolve_subagent_toolset(
        &request.subagent_type,
        request.runtime_overrides.harness_agent_type.as_deref(),
        &ctx,
        &mut definition,
    );
    if hook_agent {
        lock_down_hook_agent(&mut definition, &mut ctx);
        // The model the session chose for the hook, or a failure: the resolver below would use the session's own.
        if let Some(model) = request.runtime_overrides.model.as_deref()
            && resolve_model_override_to_config(model, &ctx).is_none()
        {
            let msg = format!("model '{model}' cannot run a hook's agent in this session");
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
    }
    let cwd = ctx.parent_session_info.as_ref().map(|i| i.cwd_path());
    let mut effective_runtime = fuigo_subagent_resolution::resolve_runtime_config(
        &request.subagent_type,
        &request.runtime_overrides,
        &ctx.subagent_roles,
        &ctx.subagent_personas,
        cwd.as_deref(),
        &definition,
    );
    let prompt = request.prompt.clone();
    if let Some(ref err) = effective_runtime.persona_error {
        tracing::error!(
            subagent_id = %request.id,
            error = err,
            "Persona resolution failed, aborting subagent spawn"
        );
        return child_run_output(failure_result(&request, err), completion_data, None);
    }
    if let Some(ref warn) = effective_runtime.role_prompt_warning {
        tracing::warn!(
            subagent_id = %request.id,
            warning = warn,
            "Role prompt_file degraded, continuing without role prompt"
        );
    }
    let mut hook_owned = false;
    let resume_source = if let Some(resume_id) = request
        .resume_from
        .as_deref()
        .filter(|s| is_valid_resume_id(s))
    {
        let durable = durable_resume_source_for(resume_id, &ctx.parent_session_id, &ctx.parent_cwd);
        let info = match reporter
            .resume_source(resume_id, &ctx.parent_session_id)
            .await
        {
            SubagentResumeLookup::Active => {
                let error = format!(
                    "Cannot resume from subagent '{resume_id}': it is still running. \
                     Wait for it to complete before resuming."
                );
                return child_run_output(failure_result(&request, &error), completion_data, None);
            }
            SubagentResumeLookup::Completed(mut info) => {
                if let Some((saved, true)) = durable {
                    hook_owned = true;
                    info.worktree_path = saved.worktree_path;
                }
                *info
            }
            SubagentResumeLookup::Missing => {
                let Some((info, owned)) = durable else {
                    let error = format!(
                        "Cannot resume from subagent '{resume_id}': not found. \
                         The subagent may have been evicted or the ID is invalid."
                    );
                    return child_run_output(
                        failure_result(&request, &error),
                        completion_data,
                        None,
                    );
                };
                hook_owned = owned;
                info
            }
        };
        let guard = &mut request.runtime_overrides.child_guard;
        if *guard != Some(ChildGuard::ReadFiles) {
            *guard = info.child_guard.or(*guard);
        }
        let stored = match info.owner {
            Some(SubagentOwner::Task | SubagentOwner::Hook) => None,
            Some(SubagentOwner::Workflow { run_id }) => Some(run_id),
            None => Some(String::new()), // A legacy workflow marker without a provable run.
        }
        .map(|run_id| WorkflowChild {
            run_id,
            child_guard: info.child_guard,
        });
        let caller = WorkflowChild::from_request(&request);
        if let Err(reason) = check_activation(stored.as_ref(), Activation::Open(caller.as_ref())) {
            let error = format!("Cannot resume from subagent '{resume_id}': {reason}");
            return child_run_output(failure_result(&request, &error), completion_data, None);
        }
        Some(ResumeSourceData {
            subagent_id: info.subagent_id,
            child_session_id: info.child_session_id,
            child_cwd: info.child_cwd,
            worktree_path: info.worktree_path.map(PathBuf::from),
            snapshot_ref: info.snapshot_ref,
            subagent_type: info.subagent_type,
            persona: info.persona,
            model_id: info.model_id,
            capability_mode: info.capability_mode,
        })
    } else {
        None
    };
    let failover = request.owner.is_workflow()
        && request.runtime_overrides.model_override_provenance
            == ModelOverrideProvenance::LimitFailover;
    if request.runtime_overrides.child_guard == Some(ChildGuard::ReadFiles) {
        limit_to_reading_files(&mut definition, &mut ctx);
    }
    if let Some(ref source) = resume_source {
        if !failover && request.runtime_overrides.model.is_some() {
            tracing::debug!(
                subagent_id = %request.id,
                "Ignoring caller model override on resume; source model will be pinned"
            );
        }
        effective_runtime.model = None;
        if let Err(e) = fuigo_subagent_resolution::validate_resume_identity(
            &request.subagent_type,
            request.runtime_overrides.persona.as_deref(),
            source,
        ) {
            return child_run_output(
                failure_result(&request, &e.to_string()),
                completion_data,
                None,
            );
        }
    }
    if let Some(error) = task_model_override_error(
        request.runtime_overrides.model.as_deref(),
        request.runtime_overrides.model_override_provenance,
        resume_source.is_some(),
        &ctx.available_models,
        ctx.auth_manager
            .current_or_expired()
            .is_some_and(|a| a.is_session_auth()),
    ) {
        return child_run_output(failure_result(&request, &error), completion_data, None);
    }
    // The unavailable model of an agent file, when the child runs on the parent's instead.
    let mut not_used = None;
    if fork_pins_parent_model(&request)
        || (request.runtime_overrides.child_guard.is_some()
            && request.runtime_overrides.model.is_none())
    {
        effective_runtime.model = Some(ctx.model_id.0.to_string());
    } else if resume_source.is_none()
        && let Some(asked) = effective_runtime
            .model
            .as_ref()
            .or_else(|| ctx.subagent_model_overrides.get(&request.subagent_type))
            .or(match &definition.model {
                ModelOverride::Override(model) => Some(model),
                ModelOverride::Inherit => None,
            })
    {
        // Check the winning choice before a lower-priority pin or the parent can take its place.
        let mut listed = catalog_names_model(&ctx.available_models, asked);
        if !listed {
            if ctx.models_manager.model_lists_incomplete(asked) {
                ctx.models_manager.adopt_cached_list(asked);
            }
            let mut wait = std::pin::pin!(ctx.models_manager.wait_for_model(asked));
            if futures::poll!(wait.as_mut()).is_pending() {
                tracing::debug!("subagent waiting for the model list");
                wait.await;
            }
            ctx.available_models = ctx.models_manager.models();
            if let Some((_, effort)) = ctx.models_manager.effort_variant(asked) {
                effective_runtime.reasoning_effort = Some(effort.to_string());
                listed = true;
            } else {
                listed = catalog_names_model(&ctx.available_models, asked);
            }
        }
        let reason = match crate::agent::config::find_model_by_id(&ctx.available_models, asked) {
            Some(entry) if listed && entry.info.user_selectable => None,
            Some(_) if listed => Some("not_allowed"),
            _ if ctx.models_manager.model_lists_incomplete(asked) => Some("list_failed"),
            _ => Some("not_listed"),
        };
        // Agent files written for other tools name models such as `sonnet`: those agents still run.
        if reason.is_some()
            && effective_runtime.model.is_none()
            && !ctx
                .subagent_model_overrides
                .contains_key(&request.subagent_type)
        {
            not_used = Some(asked.clone());
            definition.model = ModelOverride::Inherit;
        } else if let Some(reason) = reason {
            let error = crate::acp_error::model_unavailable(asked, reason);
            let msg = format!(
                "Cannot start subagent '{}'. {} The parent uses '{}'.",
                request.subagent_type, error.message, ctx.model_id.0
            );
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
    }
    // Charged before admission, so a refused spawn leaves nothing behind. A wake or in-place resume (`resume_from` is
    // its own id) is not a new spawn. The charge is refunded if admission or the worktree step fails below.
    let spawn_charge = match charge_spawn_budget(
        request
            .runtime_overrides
            .spawned_by
            .as_deref()
            .filter(|_| request.resume_from.as_deref() != Some(request.id.as_str())),
        request
            .runtime_overrides
            .spawn_depth
            .unwrap_or(ctx.parent_depth + 1),
        crate::config::SubagentsConfig::max_spawns_per_agent,
    ) {
        Ok(charge) => charge,
        Err(msg) => {
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
    };
    // Admission precedes mutating worktree/bootstrap preparation, not merely
    // the child's first model request.
    let execution_parent_grant = if let Some(parent) = &ctx.execution_parent {
        match parent
            .grant_child(
                &request.id,
                request.resume_from.clone(),
                request.run_in_background || definition.background.unwrap_or(false),
            )
            .await
        {
            Ok(grant) => Some(grant),
            Err(_) => {
                return child_run_output(
                    failure_result(
                        &request,
                        "Durable parent execution grant unavailable; child was not dispatched.",
                    ),
                    completion_data,
                    None,
                );
            }
        }
    } else {
        None
    };
    // Set only when this request's builder ran against a destination that did not exist yet.
    let mut created_into_absent_dest = false;
    // When a worktree is copied for this child below, the copy time its project files are judged from.
    let mut worktree_copied_at: Option<std::time::SystemTime> = None;
    let isolated = effective_runtime.isolation != fuigo_tool_types::SubagentIsolationMode::None;
    let wanted_worktree = isolated
        || resume_source
            .as_ref()
            .is_some_and(|source| source.worktree_path.is_some());
    let worktree_path = if let Some(ref source) = resume_source {
        if effective_runtime.isolation != fuigo_tool_types::SubagentIsolationMode::None
            && source.worktree_path.is_none()
        {
            if let Some(msg) = workflow_isolation_unavailable(
                &request,
                effective_runtime.isolation,
                "the resumed source had no worktree",
            ) {
                return child_run_output(failure_result(&request, &msg), completion_data, None);
            }
            tracing::info!(
                subagent_id = %request.id,
                "Ignoring isolation=worktree override: resumed source had no worktree"
            );
        }
        match source.worktree_path.as_deref() {
            None => None,
            Some(dest) => {
                let checked = dest.to_path_buf();
                let owner = match crate::session::worktree::on_agent_pool(move || {
                    crate::session::worktree::open_db()?.hook_path(&checked)
                })
                .await
                {
                    Ok(owner) => owner,
                    Err(e) => {
                        return child_run_output(
                            failure_result(&request, &e.to_string()),
                            completion_data,
                            None,
                        );
                    }
                };
                hook_owned |= owner.is_some();
                let action = if hook_owned {
                    if !owner
                        .as_ref()
                        .is_some_and(|owner| owner.is_original_folder())
                    {
                        return child_run_output(
                            failure_result(
                                &request,
                                "WorktreeCreate folder missing or changed; recreate it with the hook",
                            ),
                            completion_data,
                            None,
                        );
                    }
                    ResumeWorktreeAction::Reuse
                } else {
                    resume_worktree_action(dest.is_dir(), source.snapshot_ref.as_deref())
                };
                // A restore deletes what is there, and so does the end of a run that reuses it
                if !hook_owned
                    && action != ResumeWorktreeAction::Shared
                    && !crate::session::worktree::is_subagent_worktree_place(dest)
                {
                    let error = format!(
                        "isolated worktree unavailable: {} is not in a worktree folder of Fuigo",
                        dest.display()
                    );
                    return child_run_output(
                        failure_result(&request, &error),
                        completion_data,
                        None,
                    );
                }
                match action {
                    ResumeWorktreeAction::Reuse => {
                        Some(owner.map_or_else(|| dest.to_path_buf(), |owner| owner.path))
                    }
                    ResumeWorktreeAction::Rehydrate => {
                        let snapshot_ref = source.snapshot_ref.clone().unwrap_or_default();
                        let source_repo = resolve_subagent_source_repo(&ctx);
                        match crate::session::worktree::rehydrate_subagent_worktree(
                            dest,
                            &source_repo,
                            &snapshot_ref,
                            Some(source.subagent_id.as_str()),
                        )
                        .await
                        {
                            Ok(path) => {
                                tracing::info!(
                                    subagent_id = %request.id,
                                    worktree_path = %path.display(),
                                    snapshot_ref = %snapshot_ref,
                                    "Rehydrated subagent worktree from snapshot for resume"
                                );
                                Some(path)
                            }
                            Err(e) => {
                                if let Some(msg) = workflow_isolation_unavailable(
                                    &request,
                                    effective_runtime.isolation,
                                    &format!("rehydrate failed: {e}"),
                                ) {
                                    return child_run_output(
                                        failure_result(&request, &msg),
                                        completion_data,
                                        None,
                                    );
                                }
                                tracing::warn!(
                                    subagent_id = %request.id,
                                    error = %e,
                                    "Failed to rehydrate subagent worktree, falling back to shared workspace"
                                );
                                None
                            }
                        }
                    }
                    ResumeWorktreeAction::Shared => {
                        if let Some(msg) = workflow_isolation_unavailable(
                            &request,
                            effective_runtime.isolation,
                            "the resumed worktree is gone and has no snapshot",
                        ) {
                            return child_run_output(
                                failure_result(&request, &msg),
                                completion_data,
                                None,
                            );
                        }
                        tracing::warn!(
                            subagent_id = %request.id,
                            worktree = %dest.display(),
                            "Resumed subagent worktree dir missing with no snapshot; using shared workspace"
                        );
                        None
                    }
                }
            }
        }
    } else if isolated
        && let Some(hooks) =
            crate::extensions::worktree::WorktreeHooks::for_parent(&ctx, &parent_source_cwd(&ctx))
        && let Some(created) = match hooks
            .create(Some(&format!("subagent-{}", request.id)), None)
            .await
        {
            Ok(created) => created,
            Err(e) => {
                return child_run_output(
                    failure_result(&request, &format!("WorktreeCreate failed: {e}")),
                    completion_data,
                    None,
                );
            }
        }
    {
        hook_owned = created.hook_owned;
        Some(PathBuf::from(created.worktree_path))
    } else if isolated {
        let source_cwd = parent_source_cwd(&ctx);
        let dest = match crate::session::worktree::worktree_base_dir_for_source(&source_cwd) {
            Ok(base) => base.join(format!("subagent-{}", request.id)),
            Err(e) => {
                tracing::warn!(
                    subagent_id = %request.id,
                    error = %e,
                    "Could not resolve worktree base dir, using temp dir for subagent worktree"
                );
                crate::session::worktree::subagent_temp_worktrees().join(&request.id)
            }
        };
        // Refuse before the builder runs, so a refused workflow candidate leaves nothing on disk.
        if request.owner.is_workflow()
            && let Some(msg) =
                isolation_root_overlap(&dest, &[&source_cwd, &resolve_subagent_source_repo(&ctx)])
        {
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
        created_into_absent_dest = matches!(dest.try_exists(), Ok(false));
        let source_clone = source_cwd;
        let subagent_id = request.id.clone();
        let candidate_run = request
            .owner
            .workflow_run_id()
            .filter(|_| request.runtime_overrides.child_guard == Some(ChildGuard::StayInWorktree))
            .map(str::to_owned);
        let creation_mode: fuigo_fast_worktree::CreationMode = ctx.worktree_type.into();
        let btrfs_delegate = crate::session::worktree::btrfs_delegate_from_env();
        let worktree_create_span = region!(
            "subagent_spawn.worktree_create",
            Parent::Explicit(spawn_prepare_span.span())
        );
        let created = match tokio::task::spawn_blocking(move || {
            let mut builder = fuigo_fast_worktree::WorktreeBuilder::new(&source_clone, &dest)
                .working_tree_mode(fuigo_fast_worktree::WorkingTreeMode::PreserveWorkingTree)
                .creation_mode(creation_mode)
                .worktree_kind(fuigo_fast_worktree::WorktreeKind::Subagent)
                .session_id(subagent_id.clone());
            if let Some(run) = candidate_run {
                builder = builder
                    .worktree_id(format!("candidate-{subagent_id}"))
                    .metadata(serde_json::json!({"workflow_run_id": run}));
            }
            if let Some(delegate) = btrfs_delegate {
                builder = builder.btrfs_delegate(delegate);
            }
            create_isolated_worktree(&source_clone, &dest, || builder.create())
        })
        .await
        {
            Ok(Ok(report)) => {
                tracing::info!(
                    subagent_id = %request.id,
                    worktree_path = %report.worktree_path.display(),
                    commit = %report.commit,
                    "Created isolated worktree for subagent"
                );
                worktree_copied_at = Some(std::time::SystemTime::now());
                // Match the registry's canonical path when selecting the copy to keep.
                let path = report.worktree_path;
                Some(
                    if request.runtime_overrides.child_guard == Some(ChildGuard::StayInWorktree) {
                        dunce::canonicalize(&path).unwrap_or(path)
                    } else {
                        path
                    },
                )
            }
            Ok(Err(e)) => {
                if let Some(msg) = isolated_worktree_abort_message(&e) {
                    tracing::warn!(
                        subagent_id = %request.id,
                        error = %e,
                        "Isolated worktree creation aborted (copy failure or full disk); failing the subagent"
                    );
                    worktree_create_span.close();
                    return child_run_output(failure_result(&request, &msg), completion_data, None);
                }
                if let Some(msg) = workflow_isolation_unavailable(
                    &request,
                    effective_runtime.isolation,
                    &e.to_string(),
                ) {
                    worktree_create_span.close();
                    return child_run_output(failure_result(&request, &msg), completion_data, None);
                }
                tracing::warn!(
                    subagent_id = %request.id,
                    error = %e,
                    "Failed to create worktree, falling back to shared workspace"
                );
                None
            }
            Err(e) => {
                if let Some(msg) = workflow_isolation_unavailable(
                    &request,
                    effective_runtime.isolation,
                    "worktree creation panicked",
                ) {
                    worktree_create_span.close();
                    return child_run_output(failure_result(&request, &msg), completion_data, None);
                }
                tracing::warn!(
                    subagent_id = %request.id,
                    error = %e,
                    "Worktree creation task panicked, falling back to shared workspace"
                );
                None
            }
        };
        worktree_create_span.close();
        created
    } else {
        None
    };
    let sources = [parent_source_cwd(&ctx), resolve_subagent_source_repo(&ctx)];
    if request.owner.is_workflow()
        && let Some(root) = worktree_path.as_deref()
        && let Some(msg) = isolation_root_overlap(root, &[&sources[0], &sources[1]])
    {
        // Remove only a worktree this request just made, and never one that holds a source tree.
        let canon = |p: &Path| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if created_into_absent_dest
            && !hook_owned
            && !sources.iter().any(|s| canon(s).starts_with(canon(root)))
            && let Err(e) = crate::session::worktree::remove_subagent_worktree(root).await
        {
            tracing::warn!(subagent_id = %request.id, error = %e, "could not remove the refused worktree");
        }
        return child_run_output(failure_result(&request, &msg), completion_data, None);
    }
    let worktree_freshly_created =
        !hook_owned && resume_source.is_none() && worktree_path.is_some();
    if let Some(raw_cwd) = request.cwd.as_deref() {
        match sanitize_cwd_value(raw_cwd) {
            Some(cwd_path) => {
                // Audit X2-F4: a relative `cwd` names a folder under the parent's, not under the process's.
                let cwd_path = resolve_task_cwd(&cwd_path, &ctx.parent_cwd);
                if worktree_path.is_none() && resume_source.is_none() {
                    let p = fuigo_paths::path_from_key(&cwd_path);
                    if !p.is_dir() {
                        let msg = if p.exists() {
                            format!("cwd \"{cwd_path}\" exists but is not a directory")
                        } else {
                            format!("cwd \"{cwd_path}\" does not exist")
                        };
                        return child_run_output(
                            failure_result(&request, &msg),
                            completion_data,
                            None,
                        );
                    }
                }
                request.cwd = Some(cwd_path);
            }
            None => request.cwd = None,
        }
    }
    if effective_runtime.reasoning_effort.is_some() || effective_runtime.capability_mode.is_some() {
        tracing::info!(
            subagent_id = %request.id,
            reasoning_effort = ?effective_runtime.reasoning_effort,
            capability_mode = ?effective_runtime.capability_mode,
            "Resolved runtime overrides for subagent"
        );
    }
    effective_runtime.capability_mode = fuigo_subagent_resolution::intersect_capability_modes(
        effective_runtime.capability_mode,
        definition.capability_mode,
    );
    // A nested child is re-parented to the root, so only its own record still knows its spawner's limit.
    effective_runtime.capability_mode = fuigo_subagent_resolution::intersect_capability_modes(
        effective_runtime.capability_mode,
        resume_source.as_ref().and_then(|s| s.capability_mode),
    );
    // The builder enforces the mode on the finished tool list and passes it on to nested children.
    definition.capability_mode = effective_runtime.capability_mode;
    let child_depth = request
        .runtime_overrides
        .spawn_depth
        .unwrap_or(ctx.parent_depth + 1);
    let tools_before_policy = definition.tool_config.tools.len();
    let allow_nested_subagents =
        child_may_nest(child_depth, ctx.subagents_max_depth, &request.owner);
    fuigo_subagent_resolution::apply_child_tool_policy(
        &mut definition,
        effective_runtime.capability_mode,
        allow_nested_subagents,
    );
    if let Some(mode) = effective_runtime.capability_mode {
        tracing::info!(
            subagent_id = %request.id,
            capability_mode = ?mode,
            tools_remaining = definition.tool_config.tools.len(),
            "Applied capability mode filter to agent tool config"
        );
    }
    if !allow_nested_subagents && definition.tool_config.tools.len() < tools_before_policy {
        tracing::info!(
            subagent_id = %request.id,
            child_depth,
            "Stripped task tool from child at max depth or owned by a workflow"
        );
    }
    if request.owner.is_workflow() {
        definition.tool_config.tools.retain(|tool| {
            !matches!(
                tool.id.rsplit(':').next(),
                Some("scheduler_create" | "scheduler_list" | "scheduler_delete")
            )
        });
    }
    let (mut effective_sampling_config, mut effective_model_id) = resolve_effective_model_config(
        effective_runtime.model.as_deref(),
        &request.subagent_type,
        &definition.model,
        &ctx,
    )
    .await;
    let subagent_max_turns = resolve_subagent_max_turns(definition.max_turns, ctx.parent_max_turns);
    {
        let model_str = &effective_sampling_config.model;
        let model_unknown = !model_str.is_empty()
            && !ctx.available_models.is_empty()
            && !ctx.available_models.contains_key(model_str)
            && !ctx
                .available_models
                .values()
                .any(|e| e.info().has_model_id(model_str));
        if model_unknown {
            let (parent_config, parent_mid) = read_parent_sampling_config(&ctx).await;
            tracing::warn!(
                subagent_id = %request.id,
                resolved_model = %model_str,
                parent_model = %parent_config.model,
                "Resolved subagent model not found in available models — \
                 falling back to parent model"
            );
            effective_sampling_config = parent_config;
            effective_model_id = parent_mid;
        }
    }
    if let Some(ref source) = resume_source
        && let Some(source_model) = (if failover {
            request.runtime_overrides.model.as_ref()
        } else {
            source.model_id.as_ref()
        })
        && effective_model_id.0.as_ref() != source_model.as_str()
    {
        if let Some(refusal) = subagent_model_policy_refusal(source_model, &ctx) {
            let msg = format!(
                "Cannot resume from subagent '{}': source {refusal}.",
                source.subagent_id,
            );
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
        if let Some(resolved) = resolve_model_override_to_config(source_model, &ctx) {
            tracing::info!(
                subagent_id = %request.id,
                resolved_model = %effective_model_id.0,
                source_model = source_model,
                "Pinning resumed child to source model"
            );
            effective_sampling_config = resolved.0;
            effective_model_id = resolved.1;
        } else {
            let msg = format!(
                "Cannot resume from subagent '{}': source model '{source_model}' \
                 is no longer available in the model catalogue.",
                source.subagent_id,
            );
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
    }
    if let Some(raw) = effective_runtime.reasoning_effort.as_deref()
        && ctx
            .models_manager
            .model_supports_reasoning_effort(effective_model_id.0.as_ref())
    {
        match raw.parse::<ReasoningEffort>() {
            Ok(eff) => ctx.models_manager.apply_supported_effort(
                &mut effective_sampling_config,
                Some(eff),
                &acp::SessionId::new(request.id.clone()),
                crate::agent::mvp_agent::reasoning_effort::EffortTarget::NewSession,
            ),
            Err(err) => {
                tracing::warn!(
                    value = raw,
                    error = %err,
                    "subagent reasoning_effort: parse failed, ignoring override"
                )
            }
        }
    }
    let subagent_model_id = effective_sampling_config.model.clone();
    let auto_compact_threshold = ctx.resolve_auto_compact_threshold(&effective_model_id.0);
    let subagent_id = request.id.clone();
    let child_session_id = acp::SessionId::new(subagent_id.clone());
    let override_cwd = select_override_cwd(resume_source.as_ref(), request.cwd.as_deref());
    let effective_cwd = fuigo_paths::path_key(&resolve_child_cwd(
        worktree_path.as_deref(),
        override_cwd,
        &ctx.parent_cwd,
    ));
    let child_session_info = SessionInfo {
        id: child_session_id.clone(),
        cwd: effective_cwd,
    };
    // The child's cutoffs, decided once here from its live parent's and recorded on its summary. A child resumed
    // from a stored copy keeps what that copy recorded.
    let child_cutoffs = (resume_source.is_none()).then(|| {
        child_rule_cutoffs(
            &ctx.parent_session_id,
            worktree_copied_at,
            &child_session_info.cwd,
            &ctx.parent_cwd,
        )
    });
    let child_session_dir = session::persistence::session_dir(&child_session_info);
    // F12: with session persistence off the child writes nothing, so its cwd bucket is not made either.
    if !fuigo_session_writer::persistence_disabled()
        && let Err(e) = crate::util::fuigo_home::ensure_sessions_cwd_dir(&child_session_info.cwd)
    {
        tracing::warn!(?e, "failed to ensure sessions cwd dir for subagent session");
    }
    let parent_session_dir = session::persistence::session_dir(&SessionInfo {
        id: acp::SessionId::new(ctx.parent_session_id.clone()),
        cwd: fuigo_paths::path_key(&ctx.parent_cwd),
    });
    // F5 (design §5.5): the records in the parent's folder go through the parent's writer from the envelope
    // when it is that session's, else to the parent actor; never by path. The clone drops after the last record write.
    let subagent_records = super::SubagentRecords::new(
        &parent_session_dir,
        &request.parent_session_id,
        &subagent_id,
        parent_writer,
        ctx.parent_cmd_tx.as_ref(),
    );
    // F5 (design §5.5): the child's writer, claimed before `bootstrap_initial_context` and before `SubagentSpawned`,
    // then moved into the child's thread. A wake of a child still closing here waits up to 10 s, then fails the spawn.
    let child_writer = match crate::session::session_writer_lock::claim_writer(
        &child_session_info.id.0,
        child_session_dir.clone(),
    )
    .await
    {
        Ok(writer) => writer,
        Err(error) => {
            tracing::warn!(subagent_id = %request.id, error = %error.message, "subagent child session is not free");
            return child_run_output(
                failure_result(&request, &error.message),
                completion_data,
                None,
            );
        }
    };
    let strip_reasoning =
        if request.fork_context && resume_source.is_none() && !fork_pins_parent_model(&request) {
            let (parent_config, parent_model_id) = read_parent_sampling_config(&ctx).await;
            fork_drops_reasoning(
                &ctx,
                (&parent_config, &parent_model_id),
                (&effective_sampling_config, &effective_model_id),
            )
        } else {
            false
        };
    let InitialContext {
        source: context_source,
        copy_error: fork_copy_error,
        prefix_len: inherited_prefix_len,
        conversation: forked_conversation,
        force_compact: force_compact_on_first_turn,
        verbatim_fork: context_verbatim_fork,
    } = match bootstrap_initial_context(
        &request,
        resume_source.as_ref(),
        &ctx,
        &child_session_info,
        &child_session_dir,
        Some(&child_writer),
        effective_model_id.0.as_ref(),
        strip_reasoning,
        super::resume_window::ResumeWindowPolicy::new(
            effective_sampling_config.context_window,
            &auto_compact_threshold,
            ctx.parent_non_interactive,
        ),
    )
    .await
    {
        BootstrapInitialContext::Ready(ctx) => ctx,
        BootstrapInitialContext::ResumeAbort(msg) => {
            tracing::error!(
                subagent_id = %request.id,
                error = %msg,
                "Resume-copy failed, aborting subagent spawn"
            );
            return child_run_output(failure_result(&request, &msg), completion_data, None);
        }
    };
    let verbatim_mirror_fork =
        context_source == InitialContextSource::Forked && context_verbatim_fork;
    let task_prompt_text = prompt.clone();
    let (mut forked_conversation, mut inherited_prefix_len) =
        (forked_conversation, inherited_prefix_len.unwrap_or(0));
    if context_source == InitialContextSource::Forked && strip_reasoning {
        (forked_conversation, inherited_prefix_len) =
            strip_fork_reasoning(forked_conversation, inherited_prefix_len);
    }
    if context_source != InitialContextSource::Resumed
        && !verbatim_mirror_fork
        && let Some(ref pi) = effective_runtime.persona_instructions
    {
        let reminder = fuigo_sampling_types::conversation::ConversationItem::system_reminder(
            format!("<system-reminder>\n{pi}\n</system-reminder>"),
        );
        let insert_at = inherited_prefix_len.min(forked_conversation.len());
        forked_conversation.insert(insert_at, reminder);
        inherited_prefix_len += 1;
    }
    let effective_source_str = match &context_source {
        InitialContextSource::New => "new",
        InitialContextSource::Forked => "forked",
        InitialContextSource::Resumed => "resumed",
    };
    let worktree_name = worktree_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let mut subagent_meta = SubagentMeta {
        workflow_owned: request.owner.is_workflow(),
        workflow_run_id: request.owner.workflow_run_id().map(str::to_owned),
        child_guard: request.runtime_overrides.child_guard,
        subagent_id: subagent_id.clone(),
        parent_session_id: ctx.parent_session_id.clone(),
        child_session_id: child_session_id.0.to_string(),
        subagent_type: request.subagent_type.clone(),
        description: request.description.clone(),
        prompt: request.prompt.clone(),
        status: "running".to_string(),
        started_at: chrono::Utc::now(),
        completed_at: None,
        duration_ms: None,
        tool_calls: None,
        turns: None,
        error: None,
        effective_context_source: Some(effective_source_str.to_string()),
        context_normalized: fork_context_normalized(&context_source, context_verbatim_fork),
        fork_copy_error: fork_copy_error.clone(),
        persona: effective_runtime.persona.clone(),
        resumed_from: request.resume_from.clone(),
        child_cwd: Some(child_session_info.cwd.clone()),
        worktree_path: worktree_name.clone().filter(|_| !hook_owned),
        hook_worktree_path: worktree_name.clone().filter(|_| hook_owned),
        snapshot_ref: None,
        // A crash during the child hook must not pin an unapproved target on the next resume.
        effective_model_id: if failover {
            resume_source
                .as_ref()
                .and_then(|source| source.model_id.clone())
        } else {
            Some(effective_model_id.0.to_string())
        },
        capability_mode: effective_runtime.capability_mode,
    };
    let saved = write_subagent_meta(&subagent_records, &subagent_meta);
    if let Some(path) = subagent_meta.hook_worktree_path.as_deref()
        && (!saved || !hook_path_saved(&subagent_records, path).await)
    {
        return child_run_output(
            failure_result(
                &request,
                "Could not save WorktreeCreate path before dispatch",
            ),
            completion_data,
            None,
        );
    }
    spawn_charge.keep();
    if let (Some(bucket_url), Some(upload_method)) = (&ctx.gcs_bucket_url, &ctx.gcs_upload_method) {
        let gcs_meta = SubagentSessionMetadata::from_meta(
            &subagent_meta,
            Some(&*effective_model_id.0),
            Some(&child_session_info.cwd),
            None,
            None,
            None,
            effective_runtime.reasoning_effort.as_deref(),
            effective_runtime.role_name.as_deref(),
            request.parent_prompt_id.as_deref(),
            0,
        );
        let bucket = bucket_url.clone();
        let method = upload_method.clone();
        let auth_for_spawn = ctx.auth_manager.clone();
        tokio::spawn(instrument_task!(
            debug,
            "subagent.metadata_upload",
            Parent::Root,
            async move {
                upload_subagent_metadata(&gcs_meta, &bucket, method, auth_for_spawn).await;
            }
        ));
    }
    let gcs_upload_ctx = GcsUploadContext {
        bucket_url: ctx.gcs_bucket_url.clone(),
        upload_method: ctx.gcs_upload_method.clone(),
        model_id: Some(effective_model_id.0.to_string()),
        cwd: Some(child_session_info.cwd.clone()),
        reasoning_effort: effective_runtime.reasoning_effort.clone(),
        role_name: effective_runtime.role_name.clone(),
        parent_prompt_id: request.parent_prompt_id.clone(),
        auth_manager: ctx.auth_manager.clone(),
        isolation_mode: Some(format!("{:?}", effective_runtime.isolation)),
        capability_mode: effective_runtime
            .capability_mode
            .as_ref()
            .map(|m| format!("{m:?}")),
        depth: child_depth,
    };
    // An `agent` hook's child is announced to no one: the parent fires SubagentStart on this notice, and without it the
    // finish notice is not sent either.
    // Registered before the notice, which is what makes the parent run the SubagentStart hooks; no hook, no wait.
    let start_context_rx = (!hook_agent
        && ctx.parent_cmd_tx.is_some()
        && ctx.hook_registry.as_ref().is_some_and(|registry| {
            registry
                .has_enabled_hooks_for_canonical(fuigo_hooks::event::HookEventName::SubagentStart)
        }))
    .then(|| expect_start_context(&ctx.parent_session_id, &subagent_id));
    completion_data.spawned_notification_emitted = !hook_agent;
    if !hook_agent {
        emit_subagent_notification(
            &gateway,
            &ctx.parent_session_id,
            SessionUpdate::SubagentSpawned {
                background: request.run_in_background,
                worktree_path: worktree_name.clone(),
                subagent_id: subagent_id.clone(),
                child_session_id: child_session_id.0.to_string(),
                parent_session_id: ctx.parent_session_id.clone(),
                spawned_by: request
                    .runtime_overrides
                    .spawned_by
                    .clone()
                    .filter(|spawner| *spawner != ctx.parent_session_id),
                parent_prompt_id: request.parent_prompt_id.clone(),
                subagent_type: request.subagent_type.clone(),
                description: request.description.clone(),
                effective_context_source: Some(effective_source_str.to_string()),
                context_normalized: fork_context_normalized(&context_source, context_verbatim_fork),
                capability_mode: effective_runtime
                    .capability_mode
                    .and_then(|m| serde_json::to_value(m).ok())
                    .and_then(|v| v.as_str().map(String::from)),
                persona: effective_runtime.persona.clone(),
                role: effective_runtime.role_name.clone(),
                model: Some(effective_model_id.0.to_string()),
                resumed_from: request.resume_from.clone(),
                workflow_run_id: request.owner.workflow_run_id().map(str::to_string),
                tool_call_id: request.tool_call_id.clone(),
            },
            ctx.parent_cmd_tx.as_ref(),
        );
    }
    // Once per parent and model: a workflow with many children would fill the view with it.
    static SAID: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    > = std::sync::LazyLock::new(Default::default);
    if let Some(asked) = not_used
        && SAID
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((ctx.parent_session_id.clone(), asked.clone()))
    {
        // On the child's session: on the parent's a client would take it for a switch of the parent.
        let reason = format!(
            "Model \"{asked}\" is not available for the subagent \"{}\". It uses \"{}\".",
            request.subagent_type, effective_model_id.0
        );
        emit_subagent_notification(
            &gateway,
            &child_session_id.0,
            SessionUpdate::ModelAutoSwitched {
                previous_model_id: asked,
                new_model_id: effective_model_id.0.to_string(),
                reason,
            },
            None,
        );
    }
    let early_gcs_ctx = GcsUploadContext {
        bucket_url: ctx.gcs_bucket_url.clone(),
        upload_method: ctx.gcs_upload_method.clone(),
        model_id: None,
        cwd: None,
        isolation_mode: None,
        capability_mode: None,
        reasoning_effort: effective_runtime.reasoning_effort.clone(),
        role_name: effective_runtime.role_name.clone(),
        parent_prompt_id: request.parent_prompt_id.clone(),
        depth: 0,
        auth_manager: ctx.auth_manager.clone(),
    };
    let sampling_client = match crate::sampling::Client::new(effective_sampling_config.clone()) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("Sampling client error: {e}");
            let result = fail_subagent(
                &msg,
                &subagent_id,
                &child_session_id,
                &subagent_records,
                0,
                &early_gcs_ctx,
            );
            return child_run_output(result, completion_data, None);
        }
    };
    let persistence = match session::persistence::new_with_explicit_dir(
        &child_session_info,
        WorkflowChild::from_request(&request),
        effective_model_id.clone(),
        sampling_client,
        effective_sampling_config.model.clone(),
        child_writer.clone(),
        child_cutoffs
            .clone()
            .map(|cutoffs| (ctx.parent_session_id.as_str(), cutoffs)),
        crate::auth::is_launch_run().then(|| ctx.auth_manager.clone()),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("Persistence error: {e}");
            let result = fail_subagent(
                &msg,
                &subagent_id,
                &child_session_id,
                &subagent_records,
                0,
                &early_gcs_ctx,
            );
            return child_run_output(result, completion_data, None);
        }
    };
    let notice_scope = fuigo_config::key_naming::NoticeScope::new();
    let _notice_scope_closer = notice_scope.close_on_drop();
    use crate::session::tool_policy::ToolPolicy;
    if matches!(persistence.tool_policy, ToolPolicy::Pending) {
        definition = notice_scope.run(ToolPolicy::interrupted);
    } else if let Some(grant) = persistence.tool_policy.grant() {
        grant.constrain(&mut definition);
    }
    if let Err(e) = persistence.bind_tools(&mut definition, &child_writer).await {
        let msg = format!("Cannot persist child tool policy: {e}");
        let result = fail_subagent(
            &msg,
            &subagent_id,
            &child_session_id,
            &subagent_records,
            0,
            &early_gcs_ctx,
        );
        return child_run_output(result, completion_data, None);
    }
    let child_cwd = resolve_child_cwd(worktree_path.as_deref(), override_cwd, &ctx.parent_cwd);
    // Item 4: the child's plugins come from its own folder on its own verdict, built off the session actors.
    let child_plugin_registry = {
        let handle = ctx.plugin_registry_handle.clone();
        let cwd = child_cwd.clone();
        match tokio::task::spawn_blocking(move || build_child_plugin_registry(&handle, &cwd)).await
        {
            Ok(registry) => registry,
            Err(error) => {
                tracing::warn!(subagent_id = %request.id, %error, "child plugin registry build failed; spawning without plugins");
                None
            }
        }
    };
    let covered_by_parent = fuigo_fsnotify::watch_root_covers(&ctx.parent_cwd, &child_cwd);
    let subagent_fs_watch = FsWatchCapabilities {
        hunk_tracking: ctx.hunk_tracking_enabled && !covered_by_parent,
        ..FsWatchCapabilities::none()
    };
    let child_cwd_abs = fuigo_paths::AbsPathBuf::new(child_cwd).unwrap_or_else(|_| {
        fuigo_paths::AbsPathBuf::new(std::env::current_dir().unwrap_or_default())
            .expect("current_dir should be absolute")
    });
    let mut tool_ctx = ToolContext::with_preloaded_env(
        child_cwd_abs,
        Some(gateway.clone()),
        Some(child_session_id.clone()),
        ctx.fs.clone(),
        ctx.terminal.clone(),
        ctx.hunk_tracker_handle.clone(),
        (*ctx.session_env).clone(),
    )
    .with_hunk_tracking_enabled(ctx.hunk_tracking_enabled);
    tool_ctx.subagent_event_tx = Some(ctx.subagent_event_tx.clone());
    let task_output_budget = request
        .runtime_overrides
        .output_token_budget
        .map(crate::tools::tool_context::TaskOutputTokenBudget::limited);
    tool_ctx.task_output_token_budget = task_output_budget.clone();
    tool_ctx.sampler_retry_only_before_output = task_output_budget.is_some();
    tool_ctx.monitor_event_buffer = Some(MonitorEventBuffer::default());
    tool_ctx.subagent_depth = child_depth;
    // S6.1: a subagent spawned by a peer-influenced session inherits the state.
    if request.runtime_overrides.child_guard == Some(ChildGuard::StayInWorktree) {
        let (Some(handle), Some(root)) = (&ctx.permission_handle, &worktree_path) else {
            let msg = "isolated worktree or parent permissions unavailable";
            return child_run_output(failure_result(&request, msg), completion_data, None);
        };
        let confined = handle.confined_to(root);
        ctx.parent_peer_influence = confined.peer_influence();
        ctx.permission_handle = Some(confined);
    }
    tool_ctx.peer_influence = ctx.parent_peer_influence.clone();
    // A subagent of an unattended turn of an armed /ship or /steward session may not merge either.
    tool_ctx.ship_guard = ctx
        .parent_ship_guard
        .for_child(request.parent_prompt_id.as_deref());
    tool_ctx.lsp = ctx.lsp.clone();
    tool_ctx.process_scope = ctx.process_scope.clone();
    let parent_traceparent = fuigo_file_utils::trace_context::current_traceparent();
    let tracker_child_cwd = child_session_info.cwd.clone();
    let tracker_model_id = effective_model_id.0.to_string();
    let initial_child_tokens = fuigo_chat_state::estimate_conversation_tokens(&forked_conversation);
    let model_entry = crate::agent::config::find_model_by_id(
        &ctx.available_models,
        effective_model_id.0.as_ref(),
    );
    let model_has_own_creds = model_entry.is_some_and(|entry| entry.has_own_credentials());
    let inherited_auth_type = subagent_auth_type(model_entry, &ctx.auth_method_id);
    let credentials = fuigo_chat_state::Credentials {
        api_key: effective_sampling_config.api_key.clone(),
        auth_type: inherited_auth_type,
        alpha_test_key: ctx.alpha_test_key.clone(),
        client_version: effective_sampling_config.client_version.clone(),
    };
    fuigo_telemetry::unified_log::info(
        "subagent spawn credentials",
        None,
        Some(serde_json::json!({
            "subagent_id": &request.id,
            "subagent_type": &request.subagent_type,
            "effective_model": effective_model_id.0.as_ref(),
            "effective_model_raw": &effective_sampling_config.model,
            "base_url": &effective_sampling_config.base_url,
            "key_prefix": key_prefix(&effective_sampling_config.api_key),
            "auth_type": format!("{:?}", inherited_auth_type),
            "model_has_own_creds": model_has_own_creds,
            "auth_method_id": ctx.auth_method_id.0.as_ref(),
            "parent_model": ctx.model_id.0.as_ref(),
            "parent_key_prefix": key_prefix(&ctx.sampling_config.api_key),
            "context_window": effective_sampling_config.context_window,
        })),
    );
    let attribution_callback: Option<fuigo_sampler::SharedAttributionCallback> =
        effective_sampling_config.attribution_callback.clone();
    // A parent with memory off (`--no-memory`, `memory.enabled = false`: `ctx.memory_config` is `None`) must not
    // hand a child persistent agent memory either: no memory write tools, no MEMORY.md injection, no storage.
    // Project/local memory folders linked outside the project are refused as a store (no tools, no injection).
    let agent_memory_scope = definition
        .memory
        .filter(|_| ctx.memory_config.is_some())
        .filter(|scope| scope.memory_dir_contained(&definition.name, &ctx.parent_cwd));
    if definition.memory.is_some()
        && ctx.memory_config.is_some()
        && !fuigo_agent::discovery::is_valid_agent_name(&definition.name)
        && let Some(parent_cmd_tx) = ctx.parent_cmd_tx.as_ref()
    {
        let notice = format!(
            "Agent {:?} runs without its `memory:` notes, because `name: {:?}` cannot be used as a folder name. \
             Change it to a plain name without `/`, `\\` or `:`.",
            request.subagent_type, definition.name
        );
        let _ = parent_cmd_tx.send(SessionCommand::NotifyConfigNoticeIfNew { notice });
    }
    definition.memory = agent_memory_scope;
    let agent_name_for_memory = definition.name.clone();
    let is_plugin_agent = definition.plugin_name.is_some();
    let yolo_policy_block = fuigo_workspace::permission::resolution::yolo_disabled_by_policy();
    let agent_permission_mode = resolve_subagent_permission_mode(
        definition.permission_mode.clone(),
        is_plugin_agent,
        yolo_policy_block,
    );
    if agent_permission_mode != definition.permission_mode {
        if is_plugin_agent {
            tracing::warn!(
                agent = %definition.name,
                plugin = ?definition.plugin_name,
                "ignoring permissionMode on plugin agent (not supported for security)"
            );
        } else {
            tracing::warn!(
                agent = %definition.name,
                "ignoring subagent permissionMode=bypassPermissions: always-approve is locked off"
            );
        }
    }
    if let Some(notice) =
        subagent_bypass_notice(&definition.name, &agent_permission_mode, ctx.yolo_mode)
    {
        tracing::warn!(agent = %definition.name, "subagent runs with always-approve while the parent session asks");
        if let Some(parent_cmd_tx) = ctx.parent_cmd_tx.as_ref() {
            let _ = parent_cmd_tx.send(SessionCommand::NotifyConfigNoticeIfNew { notice });
        }
    }
    if let Some(scope) = agent_memory_scope {
        let memory_tools: Vec<fuigo_tools::registry::types::ToolConfig> = vec![
            (&fuigo_build::ReadFileTool).into(),
            (&fuigo_build::SearchReplaceTool).into(),
            (&opencode::OpenCodeWriteTool).into(),
        ];
        for tc in memory_tools {
            if !definition.tool_config.tools.iter().any(|t| t.id == tc.id) {
                definition.tool_config.tools.push(tc);
            }
        }
        // Project/local memory is read only from inside the project folder (contained read); user memory follows links.
        if let Some((memory_dir, content)) =
            scope.read_memory_md(&agent_name_for_memory, &ctx.parent_cwd)
        {
            let memory_dir = &memory_dir;
            const MAX_LINES: usize = 200;
            const MAX_BYTES: usize = 25 * 1024;
            let truncated: String = content
                .lines()
                .take(MAX_LINES)
                .collect::<Vec<_>>()
                .join("\n");
            let truncated =
                fuigo_tools::util::truncate::truncate_str(&truncated, MAX_BYTES).to_string();
            if !truncated.is_empty() {
                let injection = format!(
                    "\n\n<agent-memory>\nMemory directory: {}\n\n{truncated}\n</agent-memory>",
                    memory_dir.display()
                );
                definition.prompt_body =
                    Some(definition.prompt_body.unwrap_or_default() + injection.as_str());
            }
        }
    }
    let is_plugin_agent = definition.plugin_name.is_some();
    // P148 (S16): the refusals of `FUIGO_API_KEY` references this definition's inline hooks and MCP servers record are
    // this spawn's, and the session that spawned it is told (C1: they reached neither that session nor a note).
    if let Some(ref hooks_config) = definition.hooks {
        if is_plugin_agent {
            tracing::warn!(
                agent = %definition.name,
                plugin = ?definition.plugin_name,
                "ignoring hooks on plugin agent (not supported for security)"
            );
        } else if !crate::agent::folder_trust::agent_hooks_allowed(|| {
            crate::agent::folder_trust::project_scope_allowed(&ctx.parent_cwd)
        }) {
            tracing::warn!(
                agent = %definition.name,
                "ignoring agent hooks: folder not trusted (re-run with --trust)"
            );
        } else {
            let hooks_val = hooks_config.as_value();
            let (mut specs, errors) = notice_scope.run(|| {
                fuigo_hooks::config::parse_hooks_from_value_with_dir(
                    &hooks_val,
                    &format!(
                        "{}{}",
                        fuigo_hooks::config::AGENT_HOOK_PREFIX,
                        definition.name
                    ),
                    &ctx.parent_cwd,
                )
            });
            for e in &errors {
                tracing::warn!(agent = %definition.name, error = ?e, "agent hook parse error");
            }
            crate::session::SessionActor::mark_project_agent_hooks(
                &definition,
                &ctx.parent_cwd,
                &mut specs,
            );
            if !specs.is_empty() {
                let specs: Vec<_> = specs
                    .into_iter()
                    .map(|mut s| {
                        if s.event == fuigo_hooks::event::HookEventName::Stop {
                            s.event = fuigo_hooks::event::HookEventName::SubagentStop;
                        }
                        s
                    })
                    .collect();
                let mut registry = ctx
                    .hook_registry
                    .as_ref()
                    .map(|r| (**r).clone())
                    .unwrap_or_default();
                registry.append_specs(specs);
                ctx.hook_registry = Some(std::sync::Arc::new(registry));
            }
        }
    }
    // Resolved against the parent's merge; the kill switch and managed policy are judged at the parent's cwd.
    // MC-03: an inline server replacing one of the parent's takes its approval key, so it is held until approved.
    let agent_mcp_servers = crate::session::agent_mcp::materialize_subagent_mcp_servers(
        &definition,
        &ctx.parent_mcp_configs,
        &ctx.parent_session_id,
        &ctx.parent_cwd,
        notice_scope,
    );
    let parent_mcp_pool =
        resolve_inherited_mcp_pool(ctx.parent_mcp_pool.take(), &definition.mcp_inheritance);
    let mcp_inherited_count = parent_mcp_pool
        .as_ref()
        .map(|p| p.len() as u32)
        .unwrap_or(0);
    if mcp_inherited_count > 0 {
        tracing::info!(
            subagent_id = %request.id,
            mcp_count = mcp_inherited_count,
            "Subagent inherited MCP servers from parent pool"
        );
    }
    let inherit_skills = definition.inherit_skills;
    let definition_background = definition.background.unwrap_or(false);
    if inherit_skills && ctx.parent_skills.is_none() {
        ctx.parent_skills = Some(
            list_parent_skills(
                &ctx.parent_cwd,
                &ctx.parent_skills_config,
                ctx.plugin_registry.as_deref(),
                ctx.parent_compat,
            )
            .await,
        );
    }
    let skills_inherited_count = if inherit_skills {
        ctx.parent_skills
            .as_ref()
            .map(|s| s.len() as u32)
            .unwrap_or(0)
    } else {
        0
    };
    if skills_inherited_count > 0 {
        tracing::info!(
            subagent_id = %request.id,
            skills_count = skills_inherited_count,
            "Subagent inherited skills from parent"
        );
    }
    let mcp_owned_count = agent_mcp_servers.len() as u32;
    let _active = fuigo_telemetry::activity::SUBAGENTS_ACTIVE.enter();
    debug_assert!(
        fuigo_telemetry::activity::SUBAGENTS_ACTIVE.get() >= 1,
        "SubagentLaunched must stamp a self-inclusive count"
    );
    fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::SubagentLaunched {
        subagent_id: request.id.clone(),
        parent_session_id: request.parent_session_id.clone(),
        subagent_type: request.subagent_type.clone(),
        owner: telemetry_owner_kind(&request),
        workflow_run_id: request.owner.workflow_run_id().map(str::to_string),
        queued_ms: queued_for.map(|queued| u64::try_from(queued.as_millis()).unwrap_or(u64::MAX)),
        session_running: u32::try_from(session_running).unwrap_or(u32::MAX),
        persona: request.runtime_overrides.persona.clone(),
        fork_context: matches!(context_source, InitialContextSource::Forked),
        resume_from: request.resume_from.clone(),
        isolated_worktree: worktree_path.is_some(),
        mcp_inherited_count,
        mcp_owned_count,
        skills_inherited_count,
    });
    let subagent_session_default_agent_profile = Some(definition.name.clone());
    if hook_agent {
        // Titled before its first prompt, and no title is asked for with the hook's input.
        use crate::session::persistence::PersistenceMsg;
        let _ = persistence.tx.send(PersistenceMsg::SkipTitleRequest);
        let title = PersistenceMsg::GeneratedTitle(request.description.clone());
        let _ = persistence.tx.send(title);
    }
    let _ = persistence
        .tx
        .send(crate::session::persistence::PersistenceMsg::CurrentModel {
            respond_to: None,
            model_id: Some(effective_model_id.clone()),
            agent_name: Some(definition.name.clone()),
            reasoning_effort: Some(effective_sampling_config.reasoning_effort),
            context_window: None,
        });
    crate::waterfall::mark(&request.id, crate::waterfall::stage::SESSION_SPAWN);
    spawn_timer.record(SubagentSpawnPhase::SpawnPrepare, start.elapsed());
    spawn_prepare_span.close();
    let session_bootstrap_span = phase_region(SubagentSpawnPhase::SessionBootstrap);
    let spawn_phase_parent = session_bootstrap_span.span().clone();
    let bootstrap_started_at = std::time::Instant::now();
    let pins = ctx.compaction_pins_for_child(&definition.user_message_template);
    let spawn = session::spawn_session_on_thread(
        child_session_info,
        gateway.clone(),
        effective_sampling_config,
        credentials,
        crate::agent::auth_method::new_shared_auth_method_id(Some(ctx.auth_method_id.clone())),
        Some(ctx.auth_manager.clone()),
        attribution_callback,
        tool_ctx,
        agent_mcp_servers,
        Default::default(),
        Default::default(),
        parent_mcp_pool,
        Vec::new(),
        true,
        false,
        None,
        persistence,
        forked_conversation,
        None,
        None,
        initial_child_tokens,
        crate::session::StartupHints {
            execution_parent_grant,
            fresh_child: context_source == InitialContextSource::New,
            inherited_prefix_len: Some(inherited_prefix_len),
            is_subagent: true,
            hook_agent,
            run: request.runtime_overrides.run.clone(),
            background: request.run_in_background,
            worktree: worktree_name,
            non_interactive: ctx.parent_non_interactive,
            parent_session_id: Some(ctx.parent_session_id.clone()),
            rule_cutoffs: child_cutoffs,
            subagent_type: Some(request.subagent_type.clone()),
            preserve_inherited_system: verbatim_mirror_fork,
            parent_cwd: Some(ctx.parent_cwd.clone()),
            ..Default::default()
        },
        fuigo_workspace::permission::ClientType::Generic,
        auto_compact_threshold,
        fuigo_agent::DEFAULT_SYSTEM_PROMPT_LABEL.to_string(),
        pins.mode,
        ctx.resolve_compaction_verbatim_input(),
        ctx.resolve_compaction_tool_choice(),
        pins.two_pass,
        None,
        None,
        std::sync::Arc::new(parking_lot::Mutex::new(
            fuigo_workspace::file_system::CodebaseIndexManager::new(),
        )),
        false,
        subagent_fs_watch,
        ctx.child_caps.clone(),
        None,
        None,
        None,
        None,
        false,
        false,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        definition,
        subagent_session_default_agent_profile,
        if inherit_skills {
            ctx.parent_skills_config.clone()
        } else {
            fuigo_agent::prompt::skills::SkillsConfig::default()
        },
        if inherit_skills {
            ctx.parent_skills.take()
        } else {
            None
        },
        ctx.parent_compat,
        false,
        None,
        None,
        None,
        Vec::new(),
        None,
        if verbatim_mirror_fork {
            None
        } else if let Some(scope) = agent_memory_scope {
            ctx.memory_config.as_ref().map(|mc| {
                let mut c = mc.clone();
                let resolved = scope.resolve_dir(&agent_name_for_memory, &ctx.parent_cwd);
                c.enabled = true;
                c.root_dir_override = Some(resolved.path);
                c.flat_memory_root = resolved.is_project_scoped;
                c
            })
        } else {
            ctx.memory_config.clone()
        },
        false,
        Default::default(),
        ctx.managed_mcp_state.clone(),
        ctx.managed_mcp_proxy_base_url.clone(),
        effective_model_id,
        ctx.yolo_mode
            || matches!(
                agent_permission_mode,
                fuigo_agent::config::PermissionMode::BypassPermissions
            ),
        false,
        None,
        ctx.inference_idle_timeout_secs,
        None,
        ctx.resolve_subagent_rate_limit_max_attempts(&subagent_model_id),
        ctx.web_search_sampling_config.clone(),
        ctx.web_fetch_config.clone(),
        ctx.image_gen_config.clone(),
        ctx.video_gen_config.clone(),
        ctx.app_builder_deployer_config.clone(),
        ctx.write_file_enabled,
        false,
        // A child that may itself spawn keeps the parent's model lock.
        ctx.resolve_subagent_model_inheritance_enabled(),
        ctx.goal_enabled,
        ctx.background_workflows_enabled,
        true,
        ctx.subagents_max_depth,
        ctx.workflow_max_concurrent_agents,
        ctx.media_gen_batch_limits,
        ctx.ask_user_question_enabled,
        ctx.client_hooks.clone(),
        None,
        std::collections::HashMap::new(),
        Vec::new(),
        fuigo_agent::prompt::context::PromptAudience::Subagent,
        effective_runtime.role_prompt.clone(),
        None,
        ctx.disable_web_search,
        ctx.backend_tools_enabled,
        ctx.respect_gitignore,
        ctx.path_not_found_hints,
        std::mem::take(&mut ctx.tool_params_json),
        child_plugin_registry,
        None,
        ctx.models_manager.clone(),
        parent_traceparent,
        ctx.permission_handle.clone(),
        ctx.api_key_provider.clone(),
        ctx.image_description_model.clone(),
        ctx.hook_registry.clone().map(|r| (r, Vec::new())),
        ctx.workspace_ops.clone(),
        vec![],
        // 1.0.36 item a: a child that builds its own actor keeps the parent's launch policy.
        ctx.permission_handle
            .as_ref()
            .and_then(|h| h.launch_policy()),
        ctx.todo_gate,
        std::mem::take(&mut ctx.remote_settings),
        std::mem::take(&mut ctx.laziness_debug_log),
        ctx.parent_terminal_backend.clone(),
        if request.owner.is_workflow() {
            None
        } else {
            ctx.parent_scheduler_handle.clone()
        },
        subagent_max_turns,
        if verbatim_mirror_fork && !request.owner.is_workflow() {
            std::mem::take(&mut ctx.parent_tool_definitions)
        } else {
            None
        },
        false,
        Some(fuigo_telemetry::subagent_spawn::SpawnPhaseContext {
            timer: spawn_timer.clone(),
            parent: spawn_phase_parent,
        }),
        Some(ctx.subagent_sampling_semaphore.clone()),
        child_writer,
    );
    let spawn_result = notice_scope.scoped(spawn).await;
    if let Some(parent_cmd_tx) = ctx.parent_cmd_tx.as_ref() {
        for notice in notice_scope.notes() {
            let _ = parent_cmd_tx.send(SessionCommand::NotifyConfigNotice { notice });
        }
    }
    crate::waterfall::mark(&request.id, crate::waterfall::stage::SESSION_UP);
    spawn_timer.record(
        SubagentSpawnPhase::SessionBootstrap,
        bootstrap_started_at.elapsed(),
    );
    session_bootstrap_span.close();
    let session_ready_at = std::time::Instant::now();
    let (child_handle, mut permission_rx, _system_prompt, child_thread) = match spawn_result {
        Ok(r) => r,
        Err(e) => {
            let msg = format!(
                "Failed to spawn child session: {}",
                crate::sampling::error::acp_error_text(&e)
            );
            let result = fail_subagent(
                &msg,
                &subagent_id,
                &child_session_id,
                &subagent_records,
                start.elapsed().as_millis() as u64,
                &gcs_upload_ctx,
            );
            return child_run_output(result, completion_data, None);
        }
    };
    let ready_to_first_turn_span = phase_region(SubagentSpawnPhase::ReadyToFirstTurn);
    let (receipt_sink, receipt_stream) = mpsc::channel(ACTIVE_MESSAGE_RECEIPT_CAPACITY);
    let receipt_drain = PromptTurnReceiptDrain::start(
        receipt_stream,
        child_handle.cmd_tx.clone(),
        cancel_token.clone(),
    );
    // SubagentStart context lands ahead of the task prompt. A hook that fails, times out or is late adds nothing.
    if let Some(rx) = start_context_rx {
        tokio::select! {
            () = cancel_token.cancelled() => {}
            waited = tokio::time::timeout(crate::session::acp_session::SESSION_START_CONTEXT_WAIT, rx) => {
                match waited {
                    Ok(Ok(items)) => {
                        for item in items {
                            child_handle.chat_state_handle.push_user_message(item);
                        }
                    }
                    Ok(Err(_)) => {}
                    Err(_) => tracing::warn!(%subagent_id, "SubagentStart hook context was not ready in time; starting without it"),
                }
            }
        }
        drop(take_start_context(&ctx.parent_session_id, &subagent_id));
    }
    let (prompt_admitted, prompt_admitted_rx) = oneshot::channel();
    super::resume_window::arm_force_compact(
        &child_handle.force_compact,
        force_compact_on_first_turn,
    );
    let mut attempt = Box::pin(run_one_turn_attempt(OneTurnAttemptInput {
        child_handle: &child_handle,
        request: &request,
        worktree_path: worktree_path.as_deref(),
        task_prompt_text: &task_prompt_text,
        inherited_tool_overrides: ctx.inherited_tool_overrides.clone(),
        gcs_bucket_url: ctx.gcs_bucket_url.as_deref(),
        gcs_upload_method: ctx.gcs_upload_method.as_ref(),
        cancel_token: cancel_token.clone(),
        child_run_started_at: start,
        prompt_admitted,
    }));
    let refused = failover
        && !approve_workflow_failover(
            &child_handle.cmd_tx,
            &request,
            &ctx.models_manager,
            &ctx.parent_cwd,
        )
        .await;
    if failover && !refused {
        subagent_meta.effective_model_id = Some(tracker_model_id.clone());
        write_subagent_meta(&subagent_records, &subagent_meta);
    }
    let readiness = if refused {
        InitialChildPromptReadiness::Cancelled
    } else {
        wait_initial_child_prompt_readiness(
            cancel_token.cancelled(),
            prompt_admitted_rx,
            &mut attempt,
            INITIAL_PROMPT_ADMISSION_TIMEOUT,
        )
        .await
    };
    let unpromoted_disposition = if refused {
        UnpromotedChildDisposition::FailoverRefused
    } else {
        readiness.unpromoted_disposition()
    };
    let mut completed_before_ack = None;
    let promoted = match readiness {
        InitialChildPromptReadiness::Admitted => {
            reporter
                .started(StartedChild {
                    child_session_id: child_session_id.0.to_string(),
                    persona: effective_runtime.persona.clone(),
                    resumed_from: request.resume_from.clone(),
                    child_cwd: tracker_child_cwd,
                    worktree_path: worktree_path
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned()),
                    effective_model_id: tracker_model_id.clone(),
                    child_guard: request.runtime_overrides.child_guard,
                    capability_mode: effective_runtime.capability_mode,
                    definition_background,
                    control: ShellChildRuntime {
                        child_cmd_tx: child_handle.cmd_tx.clone(),
                        message_delivery: child_handle.message_delivery(),
                        active_message_target_session_id: child_session_id.0.to_string(),
                        child_signals: child_handle.signals_handle.clone(),
                        _child_thread: None,
                        receipt_sink,
                        #[cfg(test)]
                        force_queue_envelope: false,
                        active_message_parent_session_id: ctx.parent_session_id.clone(),
                        active_message_parent_prompt_index: ctx
                            .active_message_parent_prompt_index
                            .clone(),
                    },
                })
                .await
        }
        InitialChildPromptReadiness::AttemptCompleted(outcome) => {
            drop(receipt_sink);
            completed_before_ack = Some(outcome);
            false
        }
        InitialChildPromptReadiness::Cancelled | InitialChildPromptReadiness::TimedOut => {
            drop(receipt_sink);
            false
        }
    };
    if !promoted && completed_before_ack.is_none() {
        ready_to_first_turn_span.close();
        let result = cancel_pending_shell_child(
            &child_handle.cmd_tx,
            child_thread,
            &ctx.workspace_ops,
            &subagent_id,
            &child_session_id,
            &subagent_records,
            worktree_path.as_deref(),
            worktree_freshly_created,
            start.elapsed().as_millis() as u64,
            &gcs_upload_ctx,
            UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT,
            unpromoted_disposition,
        )
        .await;
        return child_run_output(result, completion_data, None);
    }
    let _child_thread = child_thread;
    let _progress_publisher = (!hook_agent).then(|| {
        spawn_progress_publisher(
            child_handle.signals_handle.clone(),
            gateway.clone(),
            ctx.parent_session_id.clone(),
            request.id.clone(),
            child_session_id.0.to_string(),
            start,
            cancel_token.clone(),
            goal_tick_cmd_tx(ctx.goal_enabled, ctx.parent_cmd_tx.as_ref()),
            prompt_scope,
        )
    });
    spawn_timer.record(
        SubagentSpawnPhase::ReadyToFirstTurn,
        session_ready_at.elapsed(),
    );
    ready_to_first_turn_span.close();
    let attempt = match completed_before_ack {
        Some(outcome) => outcome,
        None => attempt.as_mut().await,
    };
    crate::waterfall::mark(&request.id, crate::waterfall::stage::TURN_DONE);
    let OneTurnAttemptOutcome {
        mut result,
        trace,
        mut cancellation_may_hide_usage,
    } = attempt;
    let OneTurnTraceCapture {
        before_copy_rx,
        child_prompt_id,
        turn_started_at,
        turn_token_totals,
    } = trace;
    let admission = if promoted && !reporter.finalizing().await {
        AdmissionSettlement::Uncertain
    } else {
        AdmissionSettlement::Settled
    };
    let receipt_settlement = receipt_drain.settle(admission).await;
    let receipt_disposition = receipt_settlement.disposition;
    let mut final_prompt_id = child_prompt_id;
    let mut final_turn_tokens = turn_token_totals;
    let mut final_receipt = None;
    let mut final_receipt_telemetry = None;
    if let Some(FinalPromptTurnReceipt {
        prompt_id,
        outcome,
        telemetry,
    }) = receipt_settlement.final_receipt
    {
        final_prompt_id = prompt_id;
        final_receipt_telemetry = Some(telemetry);
        if let PromptTurnReceiptOutcome::Settled(receipt) = outcome {
            final_receipt = Some(*receipt);
        }
    }
    if let Some(Ok(Ok(crate::session::commands::PromptTurnOk {
        turn_snapshot: Some(snapshot),
        ..
    }))) = final_receipt.as_ref()
    {
        final_turn_tokens = Some((
            snapshot.turn_input_tokens,
            snapshot.turn_cached_input_tokens,
            snapshot.turn_output_tokens,
        ));
    }
    let child_stop_reason: Option<acp::StopReason> = final_receipt
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .and_then(|r| r.as_ref().ok())
        .map(|ok| ok.stop_reason);
    let final_text = if final_receipt.is_some() {
        child_actor_query(
            "trailing_assistant_report",
            child_handle
                .chat_state_handle
                .get_trailing_assistant_report(),
            None,
        )
        .await
        .unwrap_or_default()
    } else {
        String::new()
    };
    let folded_settlement = reduce_prompt_turn_settlement(PromptTurnSettlementInput {
        result,
        disposition: receipt_disposition,
        final_receipt,
        final_text,
        was_cancelled: cancel_token.is_cancelled(),
    });
    result = folded_settlement.result;
    if hook_agent && let Some(error) = &mut result.error {
        fuigo_telemetry::sent_credentials::scrub_in_place(error);
    }
    super::prompt_turn_result::take_turn_limit(&mut result, &child_handle.tool_context.turn_limit);
    cancellation_may_hide_usage |= folded_settlement.cancellation_may_hide_usage;
    crate::session::telemetry::record_settlement(
        final_receipt_telemetry,
        folded_settlement.settlement_status,
    )
    .await;
    let trace_token_totals = child_actor_query(
        "session_usage",
        child_handle.chat_state_handle.try_get_session_usage(),
        Err(()),
    )
    .await
    .ok()
    .map(|usage| usage.totals);
    result.tokens_used = trace_token_totals
        .as_ref()
        .map(fuigo_chat_state::UsageTotals::total_tokens)
        .unwrap_or(0);
    let (tool_calls, turns) = signals_snapshot_counts(&child_handle)
        .await
        .unwrap_or((0, 0));
    result.tool_calls = tool_calls;
    result.turns = turns;
    result.duration_ms = start.elapsed().as_millis() as u64;
    if let Some(trace_gcs_config) = gcs_upload_ctx.upload_method.as_ref().map(|method| {
        crate::session::repo_changes::TraceExportConfig {
            bucket_url: gcs_upload_ctx.bucket_url.clone(),
            service_account_key: None,
            prefix_dir: None,
            gcs_prefix: Some(format!("{}/turn_0", child_session_id.0)),
            absolute_paths: false,
            archive_name_override: None,
            upload_method: method.clone(),
        }
    }) {
        let upload_deadline =
            tokio::time::Instant::now() + crate::util::config::load_blocking_upload_config_sync().1;
        let upload_wait = crate::upload::turn::UploadWait::Defer {
            deadline: upload_deadline,
        };
        let (copy_tx, session_copy_rx) = tokio::sync::oneshot::channel();
        let _ = child_handle.cmd_tx.send(SessionCommand::CopyFile {
            respond_to: copy_tx,
        });
        let turn_messages = take_child_turn_messages(&child_handle.cmd_tx, upload_deadline).await;
        let child_committed = child_stop_reason
            .map(crate::upload::turn::stop_reason_commits_turn)
            .unwrap_or(result.success);
        let streaming_partial = take_child_streaming_partial(
            &child_handle.cmd_tx,
            upload_deadline,
            final_prompt_id.clone(),
            child_committed,
            gcs_upload_ctx.model_id.clone(),
        )
        .await
        .map(|mut cap| {
            cap.reason = Some(if result.cancelled {
                "subagent_cancel".to_string()
            } else {
                "subagent_non_completed".to_string()
            });
            cap
        });
        let mut permission_events = Vec::new();
        while let Ok(event) = permission_rx.try_recv() {
            permission_events.push(event);
        }
        let trace_ctx = PromptTraceContext {
            gcs_config: trace_gcs_config,
            session_info: child_handle.info.clone(),
            turn_number: 0,
            session_handle: child_handle.clone(),
            session_registry_enabled: false,
            memory_enabled: false,
            upload_queue: None,
            artifact_tracker: crate::upload::manifest::new_artifact_tracker(),
            auth_manager: ctx.auth_manager.clone(),
        };
        let session_dir = crate::session::persistence::session_dir(&child_handle.info);
        if let Ok(prompt_bytes) = std::fs::read(session_dir.join("system_prompt.txt")) {
            let gcs_path = format!("{}/system_prompt.txt", child_session_id.0);
            crate::upload::trace::upload_small_artifact(
                &trace_ctx,
                &prompt_bytes,
                &gcs_path,
                "text/plain",
                "system_prompt",
                upload_wait,
            )
            .await;
        }
        if let Ok(ctx_bytes) = std::fs::read(session_dir.join("prompt_context.json")) {
            let gcs_path = format!("{}/prompt_context.json", child_session_id.0);
            crate::upload::trace::upload_small_artifact(
                &trace_ctx,
                &ctx_bytes,
                &gcs_path,
                "application/json",
                "prompt_context",
                upload_wait,
            )
            .await;
        }
        upload_session_state(&trace_ctx, "before", before_copy_rx, upload_wait).await;
        let subagent_auth = ctx.auth_manager.current();
        let metadata = PromptMetadata::new(PromptMetadataParams {
            schema_version: GCS_SCHEMA_VERSION.to_string(),
            session_id: child_session_id.0.to_string(),
            turn_number: 0,
            request_id: final_prompt_id.clone(),
            turn_started_at: turn_started_at.clone(),
            user_id: subagent_auth.as_ref().map(|a| a.user_id.clone()),
            user_email: subagent_auth.as_ref().and_then(|a| a.email.clone()),
            team_id: subagent_auth.as_ref().and_then(|a| a.team_id.clone()),
            client_source: Some("subagent".to_string()),
            client_version: ctx.sampling_config.client_version.clone(),
            model: gcs_upload_ctx.model_id.clone().unwrap_or_default(),
            reasoning_effort: child_handle
                .reasoning_effort
                .map(|e| e.as_str().to_string()),
            host_os: std::env::consts::OS.to_string(),
            host_arch: std::env::consts::ARCH.to_string(),
            prompt_has_image: Some(false),
            prompt_was_truncated: Some(false),
            prompt_verbatim: Some(true),
            cwd: Some(child_handle.info.cwd.clone()),
            agent_type: Some(request.subagent_type.clone()),
            shell_version: Some(fuigo_version::VERSION.to_string()),
            sandbox: local_sandbox_telemetry(),
            ..Default::default()
        });
        upload_metadata(&trace_ctx, metadata, upload_wait).await;
        let resolved_model = resolve_child_model(
            &child_handle.cmd_tx,
            upload_deadline,
            gcs_upload_ctx.model_id.clone(),
        )
        .await;
        let turn_result_meta = TurnResultMetadata {
            schema_version: "1",
            request_id: final_prompt_id,
            completed: child_committed,
            stop_reason: child_stop_reason.map(|sr| format!("{sr:?}")),
            total_tokens: trace_token_totals
                .as_ref()
                .map(fuigo_chat_state::UsageTotals::total_tokens),
            input_tokens: final_turn_tokens.map(|tokens| tokens.0),
            cached_input_tokens: final_turn_tokens.map(|tokens| tokens.1),
            output_tokens: final_turn_tokens.map(|tokens| tokens.2),
            error: result.error.clone(),
            finished_at: chrono::Utc::now().to_rfc3339(),
            signals: None,
            turn_delta: None,
            start_prompt_mode: Some(crate::session::plan_mode::PromptMode::Agent.to_string()),
            end_prompt_mode: Some(crate::session::plan_mode::PromptMode::Agent.to_string()),
            resolved_model,
            subagents_spawned: vec![],
        };
        upload_turn_result(&trace_ctx, &turn_result_meta, upload_wait).await;
        match complete_prompt_trace(
            trace_ctx,
            permission_events,
            session_copy_rx,
            turn_messages,
            streaming_partial,
            upload_wait,
        )
        .await
        {
            Ok(_) => {
                tracing::debug!(
                    subagent_id = %request.id,
                    child_session_id = %child_session_id.0,
                    "Subagent trace artifacts uploaded"
                );
            }
            Err(e) => {
                tracing::warn!(
                    subagent_id = %request.id,
                    error = %e,
                    "Subagent trace upload failed (non-fatal)"
                );
            }
        }
    }
    if worktree_path.is_none() && wanted_worktree && !request.owner.is_workflow() {
        result.output = format!("{SHARED_FOLDER_NOTE}\n\n{}", result.output).into();
    }
    completion_data.set_persisted_output_dir(persist_subagent_output(&subagent_records, &result));
    persist_subagent_completion(&subagent_records, &result, &gcs_upload_ctx);
    let final_status = result.status().to_string();
    let snapshot_dispose_enabled =
        ctx.resolve_subagent_worktree_snapshot_enabled() && !request.owner.is_workflow();
    let telemetry_tokens = if result.tool_calls > 0 || result.success {
        child_actor_query(
            "total_tokens",
            child_handle.chat_state_handle.get_total_tokens(),
            0,
        )
        .await
    } else {
        0
    };
    completion_data.telemetry_tokens = telemetry_tokens;
    let fold_acked = capture_and_fold_one_turn_usage(
        &mut result,
        OneTurnUsageInput {
            child_handle: &child_handle,
            task_budget_usage: task_output_budget.as_ref().map(|budget| budget.usage()),
            cancellation_may_hide_usage,
            parent_cmd_tx: ctx.parent_cmd_tx.as_ref(),
            parent_prompt_id: request.parent_prompt_id.as_deref(),
        },
    )
    .await;
    if !fold_acked {
        tracing::warn!(
            subagent_id = %request.id,
            parent_prompt_id = ?request.parent_prompt_id,
            "subagent usage fold unacked; marking parent bill incomplete via fallback"
        );
        mark_child_usage_not_applied_with_fallback(
            ctx.parent_cmd_tx.as_ref(),
            &ctx.subagent_event_tx,
            &ctx.parent_session_id,
            request.parent_prompt_id.clone(),
        )
        .await;
    }
    let outcome = if result.success {
        fuigo_telemetry::events::Outcome::Completed
    } else if result.cancelled {
        fuigo_telemetry::events::Outcome::Cancelled
    } else {
        fuigo_telemetry::events::Outcome::Error
    };
    let mut completed = fuigo_telemetry::events::SubagentCompleted {
        subagent_id: request.id.clone(),
        parent_session_id: request.parent_session_id.clone(),
        owner: telemetry_owner_kind(&request),
        workflow_run_id: request.owner.workflow_run_id().map(str::to_string),
        outcome,
        duration_ms: result.duration_ms,
        tool_calls: result.tool_calls,
        tokens_used: if telemetry_tokens > 0 {
            Some(telemetry_tokens)
        } else {
            None
        },
        queue_wait_ms: None,
        spawn_prepare_ms: None,
        session_bootstrap_ms: None,
        agent_build_ms: None,
        tool_setup_ms: None,
        ready_to_first_turn_ms: None,
    };
    spawn_timer.write_event_phases(&mut completed);
    fuigo_telemetry::session_ctx::log_event(completed);
    match (
        &ctx.parent_terminal_backend,
        &ctx.parent_notification_handle,
    ) {
        (Some(parent_tb), Some(parent_notif_handle)) => {
            reparent_surviving_child_tasks(
                parent_tb,
                parent_notif_handle,
                ctx.parent_cmd_tx.as_ref(),
                &child_session_id.0,
                &ctx.parent_session_id,
                request.surface_completion,
            )
            .await;
        }
        (Some(_), None) | (None, Some(_)) => {
            tracing::warn!(
                child_session_id = %child_session_id.0,
                parent_session_id = %ctx.parent_session_id,
                has_terminal_backend = ctx.parent_terminal_backend.is_some(),
                has_notification_handle = ctx.parent_notification_handle.is_some(),
                "skipping reparent_notifications: parent_terminal_backend and \
                 parent_notification_handle must both be Some"
            );
        }
        (None, None) => {}
    }
    {
        let (respond_to, ack) = oneshot::channel();
        if child_handle
            .cmd_tx
            .send(SessionCommand::FlushComplete { respond_to })
            .is_ok()
        {
            match tokio::time::timeout(CHILD_COMPLETION_FLUSH_TIMEOUT, ack).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => {
                    tracing::warn!(
                        subagent_id = %request.id,
                        %error,
                        "child transcript flush failed before completion"
                    )
                }
                Ok(Err(_)) => {
                    tracing::warn!(
                        subagent_id = %request.id,
                        "child session dropped the transcript flush ack before completion"
                    )
                }
                Err(_) => {
                    tracing::warn!(
                        subagent_id = %request.id,
                        "child transcript flush timed out before completion"
                    )
                }
            }
        }
    }
    crate::waterfall::mark(&request.id, crate::waterfall::stage::FLUSH_DONE);
    let _ = child_handle.cmd_tx.send(SessionCommand::Shutdown(
        crate::session::ShutdownKind::Graceful,
    ));
    ctx.workspace_ops
        .end_local_session(child_session_id.0.as_ref());
    let mut disposed_snapshot_ref: Option<String> = None;
    let mut worktree_removed = false;
    if let Some(ref wt_path) = worktree_path {
        if snapshot_dispose_enabled && !hook_owned {
            let disposal = dispose_worktree_after_completion(
                wt_path,
                &resolve_subagent_source_repo(&ctx),
                &subagent_records,
                &final_status,
                &request.id,
            )
            .await;
            worktree_removed = disposal.worktree_removed();
            disposed_snapshot_ref = disposal.snapshot_ref().map(str::to_owned);
        } else {
            tracing::info!(
                subagent_id = %request.id,
                worktree_path = %wt_path.display(),
                "Worktree preserved for review"
            );
        }
    }
    // The last record write of this run is behind us: the parent's writer clone goes now, not with the task.
    drop(subagent_records);
    if worktree_removed {
        result.worktree_path = None;
    }
    let success = result.success && !result.cancelled;
    let preview = fuigo_telemetry::sent_credentials::truncate_chars(&result.output, 200).0;
    let level_fn = if success {
        fuigo_telemetry::unified_log::info
    } else {
        fuigo_telemetry::unified_log::error
    };
    level_fn(
        if success {
            "subagent completed"
        } else {
            "subagent failed"
        },
        None,
        Some(serde_json::json!({
            "subagent_id": &request.id,
            "subagent_type": &request.subagent_type,
            "effective_model": tracker_model_id,
            "success": success,
            "cancelled": result.cancelled,
            "duration_ms": result.duration_ms,
            "turns": result.turns,
            "tool_calls": result.tool_calls,
            "output_preview": preview,
            "error": &result.error,
        })),
    );
    crate::waterfall::mark(&request.id, crate::waterfall::stage::CHILD_DONE);
    child_run_output(result, completion_data, disposed_snapshot_ref)
}
pub(crate) enum Disposal {
    Kept,
    Snapshotted {
        snapshot_ref: String,
        worktree_removed: bool,
    },
}
impl Disposal {
    pub(crate) fn worktree_removed(&self) -> bool {
        matches!(
            self,
            Disposal::Snapshotted {
                worktree_removed: true,
                ..
            }
        )
    }
    pub(crate) fn snapshot_ref(&self) -> Option<&str> {
        match self {
            Disposal::Kept => None,
            Disposal::Snapshotted { snapshot_ref, .. } => Some(snapshot_ref),
        }
    }
}
#[tracing::instrument(skip_all)]
pub(crate) async fn dispose_worktree_after_completion(
    worktree: &std::path::Path,
    source_repo: &std::path::Path,
    records: &super::SubagentRecords,
    final_status: &str,
    subagent_id: &str,
) -> Disposal {
    if keep_hook_worktree(worktree).await {
        return Disposal::Kept;
    }
    let ref_name = format!("refs/fuigo/subagents/{subagent_id}");
    let snapshot_ref = match crate::session::worktree::snapshot_subagent_worktree(
        worktree,
        source_repo,
        &ref_name,
    )
    .await
    {
        Ok(snapshot_ref) => snapshot_ref,
        Err(e) => {
            tracing::warn!(
                subagent_id = %subagent_id,
                worktree_path = %worktree.display(),
                error = %e,
                "Failed to snapshot subagent worktree; preserving for review"
            );
            return Disposal::Kept;
        }
    };
    let checked_path = worktree.to_path_buf();
    let checked_source_repo = source_repo.to_path_buf();
    let checked_snapshot = snapshot_ref.clone();
    let reclaim_span = region!("worktree.reclaim_check", Parent::Inherit);
    let reclaim = tokio::task::spawn_blocking(move || {
        fuigo_fast_worktree::reclaimable_after_snapshot(
            &checked_path,
            Some(&checked_source_repo),
            &checked_snapshot,
        )
    })
    .await;
    reclaim_span.close();
    match reclaim {
        Ok(fuigo_fast_worktree::Reclaim::Now { .. }) => {}
        Ok(fuigo_fast_worktree::Reclaim::Keep(reason)) => {
            tracing::info!(
                subagent_id = %subagent_id,
                worktree_path = %worktree.display(),
                %reason,
                "subagent worktree kept: removal would not preserve every byte"
            );
            return Disposal::Kept;
        }
        Ok(fuigo_fast_worktree::Reclaim::Unnamed(error)) => {
            tracing::warn!(
                subagent_id = %subagent_id,
                worktree_path = %worktree.display(),
                %error,
                "the discarded commits were not named; preserving the worktree"
            );
            return Disposal::Kept;
        }
        Err(error) => {
            tracing::warn!(
                subagent_id = %subagent_id,
                worktree_path = %worktree.display(),
                %error,
                "the safety check did not finish; preserving the worktree"
            );
            return Disposal::Kept;
        }
    }
    if !update_subagent_meta_snapshot_ref(records, &snapshot_ref, final_status) {
        tracing::warn!(
            subagent_id = %subagent_id,
            worktree_path = %worktree.display(),
            "snapshot_ref not persisted; preserving worktree for resume"
        );
        return Disposal::Kept;
    }
    let worktree_removed = match crate::session::worktree::remove_subagent_worktree(worktree).await
    {
        Ok(()) => {
            tracing::info!(
                subagent_id = %subagent_id,
                worktree_path = %worktree.display(),
                "snapshotted and removed subagent worktree"
            );
            true
        }
        Err(e) => {
            tracing::warn!(
                subagent_id = %subagent_id,
                worktree_path = %worktree.display(),
                error = %e,
                "snapshotted subagent worktree but removal failed; ref persisted for resume"
            );
            false
        }
    };
    Disposal::Snapshotted {
        snapshot_ref,
        worktree_removed,
    }
}

/// A new child's recorded cutoffs: its live parent's, with the copy time of a worktree made for it for project
/// files (rooted at the child's own project), and the parent's project cutoff when it works in the parent's
/// own folder.
fn child_rule_cutoffs(
    parent_session_id: &str,
    worktree_copied_at: Option<std::time::SystemTime>,
    child_cwd: &str,
    parent_cwd: &std::path::Path,
) -> crate::session::agent_rebuild::SessionCutoffs {
    let child_cwd: &std::path::Path = &fuigo_paths::path_from_key(child_cwd);
    crate::session::agent_rebuild::SessionCutoffs::for_child(
        crate::session::agent_rebuild::live_session_cutoffs(parent_session_id),
        worktree_copied_at.map(|at| (at, fuigo_agent::prompt::agents_md::project_root(child_cwd))),
        child_cwd == parent_cwd,
    )
}

pub(crate) use crate::session::agent_mcp::inline_agent_mcp_server;
#[cfg(test)]
#[path = "handle_request_f1e_tests.rs"]
mod f1e_tests;

#[cfg(test)]
mod r98_tests {
    use crate::session::agent_rebuild::{SessionCutoffs, session_cutoffs};

    /// The wiring `handle_request` uses for a child made in a harness worktree: home rules from its live parent's
    /// cutoff, project files from the copy time; in the parent's own folder, the parent's project cutoff.
    #[test]
    fn a_worktree_child_gets_its_parents_rules_and_the_copy_time() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let tmp = tempfile::tempdir().unwrap();
        let hour = std::time::Duration::from_secs(3600);
        let now = std::time::SystemTime::now();
        let parent = SessionCutoffs {
            rules: now - 3 * hour,
            project: now - 2 * hour,
            project_root: Some(tmp.path().to_path_buf()),
        };
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("r98-wiring-parent"),
            cwd: tmp.path().to_string_lossy().into_owned(),
        };
        let writer =
            fuigo_session_writer::SessionWriter::try_claim("r98-wiring-parent", tmp.path())
                .unwrap();
        let hints = crate::session::acp_types::StartupHints {
            rule_cutoffs: Some(parent.clone()),
            ..Default::default()
        };
        // Registers the parent as live in this process, as its session start does.
        session_cutoffs(&info, &hints, &writer);
        let parent_cwd = tmp.path();
        assert_eq!(
            super::child_rule_cutoffs("r98-wiring-parent", Some(now), "/wt/child", parent_cwd),
            SessionCutoffs {
                rules: parent.rules,
                project: now,
                project_root: Some(std::path::PathBuf::from("/wt/child"))
            }
        );
        assert_eq!(
            super::child_rule_cutoffs(
                "r98-wiring-parent",
                None,
                &parent_cwd.to_string_lossy(),
                parent_cwd
            ),
            parent
        );
        assert_eq!(
            super::child_rule_cutoffs("r98-wiring-parent", None, "/elsewhere", parent_cwd),
            SessionCutoffs::at(parent.rules)
        );
    }
}
#[cfg(test)]
#[path = "handle_request_hook_agent_tests.rs"]
mod hook_agent_tests;
