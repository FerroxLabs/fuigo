//! Tool-call execution for `SessionActor`: a `#[path]` child of `acp_session`.
use super::code_mode::{self, code_mode_inner, code_mode_tool_meta};
use super::hooks::RewriteProblem;
use super::mcp_argument_coercion;
use super::*;
use fuigo_agent::prompt::context::PromptAudience;
use fuigo_hooks::result::HookDecision;
use fuigo_tool_types::SubagentCapabilityMode;
use fuigo_tools::registry::types::FinalizedToolset;
use fuigo_tools::types::tool::ToolKind;
use futures::StreamExt;
use tracing::Instrument;
#[path = "wait_interrupt.rs"]
mod wait_interrupt;
use wait_interrupt::{
    InterruptedWaitFilter, apply_interrupted_wait_filter, finished_wait_ids,
    interrupted_wait_tool_result, record_interruptible_wait_outcome, wait_task_ids_from_args,
};
#[derive(Default)]
struct PreToolUseGate {
    hook_ask: Option<HookAsk>,
    rewrite: Option<GateRewrite>,
    additional_context: Vec<fuigo_hooks::dispatcher::AdditionalContext>,
}
struct GateRewrite {
    tool_input: ToolInput,
    raw_arguments: String,
    raw_input: serde_json::Value,
    hook_name: String,
}
struct ValidatedRewrite {
    rewritten: ToolInput,
    updated_json: serde_json::Value,
    hook_name: String,
}
/// Whether a tool name is an MCP `create_pull_request` (qualified `server__create_pull_request` or bare).
/// Marks a call Fuigo did not run, and an error that ended a turn of such calls. In `_meta` of the failed
/// `tool_call_update` and in the `data` of the prompt error; documented in the agent mode guide.
pub(super) const NOT_RUN_KEY: &str = "fuigo/notRun";
/// The provider cut the answer that held the call.
pub(super) const ANSWER_CUT: &str = "answer_cut";

/// The file a cut call names, if its path arrived whole; the arguments themselves may end anywhere.
fn cut_call_path(arguments: &str) -> Option<String> {
    ["file_path", "filePath", "target_file", "path"]
        .into_iter()
        .find_map(|key| {
            let rest = arguments.trim_start().strip_prefix('{')?.trim_start();
            let rest = rest.strip_prefix(&format!("\"{key}\""))?;
            let value = rest.trim_start().strip_prefix(':')?;
            serde_json::Deserializer::from_str(value)
                .into_iter::<String>()
                .next()?
                .ok()
        })
        .or_else(|| {
            let whole: serde_json::Value = serde_json::from_str(arguments).ok()?;
            ["file_path", "filePath", "target_file", "path"]
                .into_iter()
                .find_map(|key| whole.get(key)?.as_str().map(str::to_owned))
        })
}

fn is_mcp_create_pull_request(tool_name: &str) -> bool {
    match crate::session::mcp_servers::parse_mcp_tool_name(tool_name) {
        Some((_, tool)) => tool == "create_pull_request",
        None => tool_name == "create_pull_request",
    }
}
/// An MCP tool that returned an error result routes to `PostToolUseFailure`
/// instead of `PostToolUse`. Built-in logical errors (a non-zero
/// `run_terminal_command` exit, a file-not-found) stay on `PostToolUse`.
fn is_mcp_error_result(output: &ToolsToolOutput) -> bool {
    matches!(output, ToolsToolOutput::MCP(_)) && output.is_error()
}
/// One `tool.execution` span, wrapping a single dispatch attempt.
///
/// Outcome fields are declared `Empty` here because `record` on a field the span never declared is silently dropped.
/// [`record_tool_span_outcome`] fills them in once the result is known.
fn tool_execution_span(
    parent: &tracing::Span,
    session_id: &str,
    prepared: &PreparedToolCall,
    tool_call_id: &str,
    retry: bool,
) -> tracing::Span {
    tracing::info_span!(
        parent: parent,
        "tool.execution",
        session_id = %session_id,
        tool_name = %prepared.tool_name,
        // Same value under both names: `tool_call_id` is the join key, `tool_use_id` is kept for existing queries
        tool_use_id = %tool_call_id,
        tool_call_id = %tool_call_id,
        retry,
        success = tracing::field::Empty,
        outcome = tracing::field::Empty,
        tool_input_size_bytes = prepared.raw_arguments.len() as i64,
        tool_result_size_bytes = tracing::field::Empty,
    )
}
/// Stamp the dispatch outcome on `span` and close it.
/// Takes the span by value: these fields are recorded exactly once.
fn record_tool_span_outcome(
    span: tracing::Span,
    result: &Result<ToolRunResult, fuigo_tool_runtime::ToolError>,
) -> bool {
    let (success, result_size) = match result {
        Ok(tool_result) => (
            !tool_result.output.is_error(),
            tool_result.prompt_text.len() as i64,
        ),
        Err(_) => (false, 0),
    };
    span.record("success", success);
    span.record("outcome", tool_output_span_outcome(result));
    span.record("tool_result_size_bytes", result_size);
    success
}
/// Maps a typed tool result onto the fixed span/log outcome set (`success` / `error` / `unconfirmed`).
/// A delivery the tool could not confirm still dispatched successfully, so it reports `unconfirmed`, never `error`.
pub(super) fn tool_output_span_outcome(
    result: &Result<ToolRunResult, fuigo_tool_runtime::ToolError>,
) -> &'static str {
    use fuigo_tools::implementations::fuigo_build::send_subagent_message::SendSubagentMessageDisposition;
    match result {
        Ok(tool_result) => match &tool_result.output {
            ToolsToolOutput::SendSubagentMessage(output) => match output.disposition() {
                SendSubagentMessageDisposition::Accepted => "success",
                SendSubagentMessageDisposition::Rejected => "error",
                SendSubagentMessageDisposition::Unconfirmed => "unconfirmed",
            },
            output if output.is_error() => "error",
            _ => "success",
        },
        Err(_) => "error",
    }
}
/// Blocking wait tools that should abort when a mid-turn interjection is pending.
fn is_interruptible_wait_tool(tool_name: &str, args: &serde_json::Value) -> bool {
    match tool_name {
        "get_task_output"
        | "get_command_or_subagent_output"
        | "get_task_or_subagent_output"
        | "get_terminal_command_output" => fuigo_tool_types::task_output_waits_from_json(args),
        "wait_tasks" | "wait_commands_or_subagents" | "wait_tasks_or_subagents" => true,
        "Await" | "AwaitShell" => true,
        _ => false,
    }
}
/// A wait tool is about to block while follow-ups sit in the held queue. In steer mode those are sendable now:
/// promote them as interjections so the wait aborts at once instead of the user's follow-up sitting behind a
/// long wait. Queue mode keeps follow-ups held, and an active goal's wait is not sendable (promoting would abort it immediately).
fn should_flush_held_queue_before_wait(
    has_interruptible_wait: bool,
    steer: bool,
    goal_loop_active: bool,
) -> bool {
    has_interruptible_wait && steer && !goal_loop_active
}
async fn wait_for_pending_interjection(buf: &InterjectionBuffer) {
    loop {
        if !buf.is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}
use crate::tools::tool_context::BlockingWaitGuard;
/// One restore of a plan review in flight: while any is held, `maybe_start_running_task` starts no queued turn, so no
/// prompt, wake, goal, peer or scheduled turn runs ahead of the review or of the plan turn its decision starts. Taken by the
/// `RestorePlanApproval` arm before it spawns the restore, released when the restore is done or its task is dropped.
pub(crate) struct PlanRestoreHold(Arc<SessionActor>);
impl PlanRestoreHold {
    pub(crate) fn new(session: Arc<SessionActor>) -> Self {
        session
            .plan_restore_holds
            .set(session.plan_restore_holds.get() + 1);
        Self(session)
    }
}
impl Drop for PlanRestoreHold {
    fn drop(&mut self) {
        let holds = &self.0.plan_restore_holds;
        holds.set(holds.get().saturating_sub(1));
    }
}
/// Clears `awaiting_plan_approval` (and re-persists) when the [`SessionActor::request_plan_approval`] await resolves or is dropped.
/// Resolve means a decision came back; drop means the model turn was cancelled, so a cancelled in-session approval can never strand the bit `true`.
///
/// It is deliberately [`disarm`](Self::disarm)ed on the client-disconnect (quit) path.
/// There the approval is genuinely still pending, so the bit must stay `true` on disk for the next resume to re-park it.
/// `PlanModeState` writes are immediate (no debounce), so writing `false` here would race the quit and lose the gate.
struct AwaitingApprovalGuard<'a>(&'a SessionActor);
impl AwaitingApprovalGuard<'_> {
    /// Keep `awaiting_plan_approval` set (skip the clear-on-drop).
    /// Used when the client disconnected without answering, so resume re-parks the approval.
    fn disarm(self) {
        std::mem::forget(self);
    }
}
impl Drop for AwaitingApprovalGuard<'_> {
    fn drop(&mut self) {
        self.0.plan_mode.lock().set_awaiting_plan_approval(false);
        self.0.persist_plan_mode_state();
    }
}
/// Outcome of reading the on-disk plan file for the exit-plan intercept path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PlanFileRead {
    Present(String),
    Absent,
    Unreadable,
}
pub(super) fn classify_plan_file_read(result: Result<String, std::io::Error>) -> PlanFileRead {
    match result {
        Ok(text) if !text.trim().is_empty() => PlanFileRead::Present(text),
        Ok(_) => PlanFileRead::Absent,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PlanFileRead::Absent,
        Err(_) => PlanFileRead::Unreadable,
    }
}
/// Whether to intercept exit-plan tools for client-side plan approval.
///
/// A mode-switch back to agent with `PlanFileRead::Absent` skips intercept (leaving without approving is allowed).
/// `Present` / `Unreadable` still intercept (an unreadable plan fails closed to an empty approval UI rather than a silent exit).
pub(super) fn should_intercept_exit_plan_approval(
    is_exit_plan_mode: bool,
    is_cursor_switch_to_agent: bool,
    is_cursor_create_plan: bool,
    plan_read: &PlanFileRead,
) -> bool {
    if !is_exit_plan_mode && !is_cursor_switch_to_agent && !is_cursor_create_plan {
        return false;
    }
    if is_cursor_switch_to_agent && matches!(plan_read, PlanFileRead::Absent) {
        return false;
    }
    true
}
/// Whether this tool call exits file-backed plan mode (not inline plan creation).
pub(super) fn is_file_backed_exit_plan_input(tool_input: &ToolInput) -> bool {
    if matches!(tool_input, ToolInput::ExitPlanMode(_)) {
        return true;
    }
    false
}
pub(super) fn is_file_backed_exit_plan_kind(
    kind: Option<fuigo_tools::types::tool::ToolKind>,
) -> bool {
    matches!(kind, Some(fuigo_tools::types::tool::ToolKind::ExitPlan))
}
/// Split ExitPlan-kind calls into the tail so they run after the rest of the batch.
fn split_exit_plan_tail(
    calls: Vec<crate::sampling::types::ToolCallResponse>,
    kind_of: impl Fn(&str) -> Option<fuigo_tools::types::tool::ToolKind>,
) -> (
    Vec<crate::sampling::types::ToolCallResponse>,
    Vec<crate::sampling::types::ToolCallResponse>,
) {
    calls
        .into_iter()
        .partition(|call| !is_file_backed_exit_plan_kind(kind_of(&call.function.name)))
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlanEditGate {
    /// Execute normally (plan mode inactive, not an edit, or allowed target).
    Allow,
    /// Fuigo-toolset edit outside the plan file (plan-file-only rule).
    RejectNonPlanFile,
}
/// Gate edit-class tool calls while plan mode is active.
///
/// Plan mode is read-only **in every permission mode, including always-approve**.
/// The permission manager's YOLO fast path deliberately knows nothing about plan mode, so this gate (not the permission system) enforces it.
/// Two rules, matching the two toolsets' contracts:
///
/// - **Compat-toolset `Write`/`StrReplace`**: any markdown file is editable in plan mode (plan docs are written with these same tools).
///   Everything else is rejected.
/// - **Compat-toolset `Delete`** is **not** on the markdown carve-out: it maps to `AccessKind::Edit` and is plan-file-only (same as fuigo edits).
///   Deleting an arbitrary `.md` in plan mode must not pass.
/// - **Every other edit tool** (`AccessKind::Edit`) is restricted to the plan file itself.
///   The restriction uses [`PlanModeTracker::should_auto_approve_edit`], the same predicate that auto-approves plan-file edits.
///   The gate and the permission bypass can therefore never disagree.
///
/// `apply_patch` maps to a placeholder `AccessKind::Edit("apply_patch")` and therefore never matches the plan file.
/// It is always rejected in plan mode (conservative: per-file targets are only known after patch parsing).
/// Non-edit tools (bash, read, grep, MCP, web) are never gated here; they flow to the normal permission path, where yolo may still auto-approve them.
/// `enter_plan_mode` / `exit_plan_mode` map to `AccessKind::Read` and are likewise never gated.
pub(super) fn plan_mode_edit_gate(
    tracker: &crate::session::plan_mode::PlanModeTracker,
    tool_input: &ToolInput,
    access_kind: &AccessKind,
) -> PlanEditGate {
    if !tracker.is_active() {
        return PlanEditGate::Allow;
    }
    if matches!(tool_input, ToolInput::Task(_)) {
        return PlanEditGate::Allow;
    }
    match access_kind {
        AccessKind::Edit(path) if !tracker.should_auto_approve_edit(Path::new(path)) => {
            PlanEditGate::RejectNonPlanFile
        }
        _ => PlanEditGate::Allow,
    }
}
/// Whether every file a read-only agent's edit writes is in its notes folder `notes.0` (no `..`, and no link between it and
/// `notes.1`). `path` is the edit's access path; a patch is judged by every file its hunks name instead, since the path it
/// is classified under is a placeholder.
fn edits_only_notes(
    input: &ToolInput,
    path: &str,
    cwd: &Path,
    display_cwd: Option<&Path>,
    notes: Option<&(std::path::PathBuf, std::path::PathBuf)>,
) -> bool {
    let targets = match fuigo_workspace::permission::edit_targets_for(input) {
        Some(fuigo_workspace::permission::EditTargets::Paths(paths)) => paths,
        Some(_) => return false,
        None => vec![path.to_owned()],
    };
    notes.is_some_and(|(dir, root)| {
        !targets.is_empty()
            && targets.iter().all(|target| {
                let path =
                    fuigo_tools::types::resources::resolve_model_path(cwd, display_cwd, target);
                path.starts_with(dir)
                    && !path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                    && path
                        .ancestors()
                        .take_while(|p| p != root)
                        .all(|p| !p.is_symlink())
            })
    })
}
/// Typed view of an `exit_plan_mode` approval decision.
/// The wire type (`ExitPlanModeExtResponse`) carries `outcome` as a string.
/// Both the mid-turn intercept and the resume re-park match on this enum instead.
/// Unknown / unrecognized outcomes map to [`Cancelled`](Self::Cancelled) so the session fails CLOSED (stays in plan mode) rather than auto-approving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlanApprovalOutcome {
    Approved,
    Cancelled,
    Abandoned,
}
impl PlanApprovalOutcome {
    fn from_response(
        resp: &fuigo_tools::implementations::fuigo_build::exit_plan_mode::ExitPlanModeExtResponse,
    ) -> Self {
        match resp.outcome.as_str() {
            "approved" => Self::Approved,
            "abandoned" => Self::Abandoned,
            _ => Self::Cancelled,
        }
    }
}
/// Classify an `ext_method` failure.
/// Returns `true` when the reverse-request could not be DELIVERED to any client (no interactive client wired: headless / SDK).
/// Returns `false` when it was delivered but the client went away before answering (quit / disconnect / leader restart).
/// Any other error (including a non-`acp_send` error) defaults to `false` so the approval is kept pending and never auto-approved.
fn ext_method_no_client(err: &acp::Error) -> bool {
    matches!(
        fuigo_acp_lib::acp_channel_failure(err),
        Some(fuigo_acp_lib::AcpChannelFailure::SendFailed)
    )
}
/// Model-facing turn injected after a resumed plan is approved.
const PLAN_APPROVED_IMPLEMENT_MESSAGE: &str =
    "The user approved the plan. Implement the plan in plan.md.";
/// Shared "revise the plan" message for the request-changes outcome, used by both the mid-turn intercept and the resume re-park.
fn revise_plan_message(feedback: &str) -> String {
    let feedback = feedback.trim();
    if feedback.is_empty() {
        "The user wants to revise the plan. \
         Ask the user what changes they would like to make."
            .to_string()
    } else {
        format!("The user wants to revise the plan. The user said:\n{feedback}")
    }
}
/// What the resume re-park does with the user's decision.
/// Extracted from `resume_plan_approval` so the branch logic is unit-testable without driving a real turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ResumeAction {
    /// Approved: leave plan mode and start an implement turn (Agent mode).
    LeaveAndImplement,
    /// Request changes: stay in plan mode and start a revise turn (Plan mode).
    StayAndRevise(String),
    /// Abandoned: leave plan mode and wait for the user (no turn).
    LeaveOnly,
    /// A cancel the user did not choose (a client's turn end or dismissal, an unreadable answer): no turn, and the review
    /// stays owed.
    KeepPending,
}
/// Only a cancel the user chose starts a paid revise: it carries feedback or the `revise` mark. A client's automatic
/// cancel carries neither, an old client's included.
fn resume_action_for(
    outcome: PlanApprovalOutcome,
    feedback: Option<String>,
    revise: bool,
) -> ResumeAction {
    let feedback = feedback.filter(|f| !f.trim().is_empty());
    match outcome {
        PlanApprovalOutcome::Approved => ResumeAction::LeaveAndImplement,
        PlanApprovalOutcome::Cancelled if revise || feedback.is_some() => {
            ResumeAction::StayAndRevise(revise_plan_message(feedback.as_deref().unwrap_or("")))
        }
        PlanApprovalOutcome::Cancelled => ResumeAction::KeepPending,
        PlanApprovalOutcome::Abandoned => ResumeAction::LeaveOnly,
    }
}
/// Test seam: make `handle_bridge_tool_success` report an ACP error for one named call, after it has done its work
/// (it pushes the call's tool result before it can return). Thread-local, one-shot, absent from release builds.
#[cfg(test)]
pub(crate) mod bridge_fault {
    use super::ConversationItem;
    use agent_client_protocol as acp;
    thread_local! {
        static FAIL_CALL_ID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    }
    thread_local! {
        static FAIL_PREPARE_CALL_ID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    }
    /// Make preparing one named call report an ACP error before it has produced any result.
    #[allow(dead_code)] // used by the unix-only shell batch tests
    pub(crate) fn arm_prepare(call_id: &str) {
        FAIL_PREPARE_CALL_ID.with(|c| *c.borrow_mut() = Some(call_id.to_owned()));
    }
    #[allow(dead_code)] // called from `prepare_tool_call` in test builds
    pub(crate) fn apply_prepare(call_id: &str) -> Result<(), acp::Error> {
        let hit = FAIL_PREPARE_CALL_ID.with(|c| {
            let mut c = c.borrow_mut();
            (c.as_deref() == Some(call_id)).then(|| c.take()).is_some()
        });
        if hit {
            Err(acp::Error::internal_error().data("injected ACP error while preparing a call"))
        } else {
            Ok(())
        }
    }
    #[allow(dead_code)] // used by the unix-only shell batch tests
    pub(crate) fn arm(call_id: &str) {
        FAIL_CALL_ID.with(|c| *c.borrow_mut() = Some(call_id.to_owned()));
    }
    pub(crate) fn apply(
        call_id: &str,
        result: Result<Vec<ConversationItem>, acp::Error>,
    ) -> Result<Vec<ConversationItem>, acp::Error> {
        let hit = FAIL_CALL_ID.with(|c| {
            let mut c = c.borrow_mut();
            if c.as_deref() == Some(call_id) {
                c.take();
                true
            } else {
                false
            }
        });
        if hit {
            Err(acp::Error::internal_error().data("injected ACP error after tool result"))
        } else {
            result
        }
    }
}
pub(super) struct BridgeToolSuccess<'a> {
    pub tool_call_id: &'a acp::ToolCallId,
    pub call_id: &'a str,
    pub requested_tool_name: &'a str,
    pub effective_tool_name: &'a str,
    pub drained: DrainedToolSuccess,
    pub concatenated_json_count: usize,
    pub coercion_note: Option<&'a str>,
    pub model_id: &'a str,
    pub tool_parsed_args: &'a serde_json::Value,
    pub model_output_override: Option<String>,
}
// A skill's nested Task has no assistant tool_use in chat. Return its one result to the skill instead.
tokio::task_local! {
    pub(crate) static SKILL_RESULT: std::cell::Cell<Option<Result<String, String>>>;
}

impl SessionActor {
    pub(super) fn record_tool_result(&self, call_id: &str, item: ConversationItem, success: bool) {
        if code_mode::record_result(call_id, &item, success) {
            return;
        }
        if SKILL_RESULT
            .try_with(|slot| {
                let text = item.text_content();
                slot.set(Some(if success { Ok(text) } else { Err(text) }));
            })
            .is_err()
        {
            self.chat_state_handle.push_tool_result(item);
        }
    }

    pub(super) async fn send_tool_call_update(&self, mut update: acp::ToolCallUpdate) {
        update.meta = code_mode_tool_meta(&update.tool_call_id.0, update.meta);
        self.send_update(acp::SessionUpdate::ToolCallUpdate(update), None)
            .await;
    }

    pub(super) async fn dispatch_skill_forks(
        &self,
        skills: Option<slash_commands::PreparedSkills>,
        dispatches: &mut SkillDispatches,
        outcome: &mut Option<ToolLoop>,
    ) -> Option<String> {
        let mut skills = skills?;
        for mut fork in skills.forks.drain(..) {
            use std::collections::btree_map::Entry;
            if outcome.is_some() {
                break;
            }
            let dispatch = match dispatches.entry(fork.offset) {
                Entry::Occupied(slot) => slot.into_mut(),
                Entry::Vacant(slot) => {
                    // Record the id before yielding so cancellation cannot re-launch an in-flight child.
                    let dispatch = slot.insert(SkillDispatch {
                        id: uuid::Uuid::now_v7().to_string(),
                        result: None,
                        outcome: None,
                    });
                    fork.task.task_id = Some(dispatch.id.clone());
                    // No call of a batch is open here, so the nested task's follow-ups are stored right away.
                    let mut followups = Vec::new();
                    let result = self
                        .run_skill_task(fork.task, &mut followups, &mut dispatch.outcome)
                        .await;
                    for item in followups {
                        self.chat_state_handle.push_user_message(item);
                    }
                    dispatch.result = Some(result.unwrap_or_else(|reason| reason));
                    dispatch
                }
            };
            *outcome = dispatch.outcome.clone();
            skills.blocks[fork.block] = dispatch
                .result
                .clone()
                .unwrap_or_else(|| format!("Skill task {} cancelled", dispatch.id));
        }
        Some(skills.render())
    }

    /// The nested task's follow-ups go to `followups`: inside a tool batch they are the batch's deferred follow-ups,
    /// stored after every result of the batch, since a user item pushed while a call is open repairs it as cancelled.
    pub(super) async fn run_skill_task(
        &self,
        task: fuigo_tool_types::TaskToolInput,
        followups: &mut Vec<ConversationItem>,
        outcome: &mut Option<ToolLoop>,
    ) -> Result<String, String> {
        if outcome.is_some() {
            return Err("Skill task cancelled by an earlier call".into());
        }
        use fuigo_tools::types::tool::ToolKind;
        let toolset = self.tool_bridge_handle().toolset();
        let name = toolset
            .tool_name_for_kind(ToolKind::Task)
            .ok_or("Task tool unavailable")?;
        let id = task
            .task_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let mut args = serde_json::to_value(&task).map_err(|error| error.to_string())?;
        if let Some(names) = toolset.template_param_names().get(&ToolKind::Task) {
            args = fuigo_tools::util::remap_json_keys(args, names);
        }
        let call = crate::sampling::types::ToolCallResponse {
            id: id.clone(),
            kind: "function".into(),
            function: crate::sampling::types::ToolCallFunction::from_json(name, &args),
        };
        // OpenCode's outer skill call is already admitted as part of the model's batch.
        let execution = task.task_id.as_ref().and_then(|_| {
            let prompt = self
                .current_prompt_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::session::execution_state::Execution::for_prompt(
                &self.session_id_string(),
                prompt.as_deref()?,
            )
        });
        if let Some(execution) = &execution {
            execution
                .tools(vec![id.clone()])
                .await
                .map_err(|_| "Skill task execution not admitted")?;
        }
        let result = SKILL_RESULT
            .scope(Default::default(), async {
                let batch =
                    Box::pin(self.execute_tool_calls_batch(vec![call], followups, outcome, None))
                        .await;
                // A failed prepare answers through the cell ("did not run: <error>"); take it before the error moves on
                let cell = SKILL_RESULT.with(std::cell::Cell::take);
                if let Err(error) = batch {
                    return Err(match cell {
                        Some(Ok(text) | Err(text)) => text,
                        None => error.message.to_string(),
                    });
                }
                cell.ok_or("Skill task returned no result")?
            })
            .await;
        if let Some(execution) = execution
            && !matches!(outcome, Some(ToolLoop::Cancelled))
        {
            execution
                .tools_settled(vec![id])
                .await
                .map_err(|_| "Skill task settlement failed")?;
        }
        result
    }

    /// Merge the canonical `fuigo/tool` identity envelope into a tool-call event's `_meta`, resolving the tool from the live toolset by wire name.
    pub(super) fn stamp_tool_meta(
        &self,
        existing: Option<acp::Meta>,
        wire_name: &str,
        parsed: Option<&ToolInput>,
    ) -> Option<acp::Meta> {
        let toolset = self.agent.borrow().tool_bridge().toolset();
        fuigo_tools::normalization::merge_tool_meta(
            &toolset,
            existing.map(serde_json::Value::Object),
            wire_name,
            parsed,
        )
        .and_then(|v| v.as_object().cloned())
    }
    #[tracing::instrument(
        name = "tools.execute",
        skip_all,
        fields(
            tool_count = tool_calls.len(),
            model_id,
            session_id = %self.session_info.id.0
        )
    )]
    pub(super) async fn execute_tool_calls(
        &self,
        tool_calls: Vec<crate::sampling::types::ToolCallResponse>,
    ) -> Result<ToolLoop, acp::Error> {
        if let Some(screen) = self.local_screen() {
            screen.begin_step().await;
        }
        let broken_before = {
            let mut tally = self.doom_loop_turn_tally.lock();
            tally.parsed_tool_call = false;
            tally.broken_tool_calls
        };
        let result = self.execute_tool_calls_inner(tool_calls).await;
        // At most one per model reply, so the model reads the error before the turn can end.
        {
            let mut tally = self.doom_loop_turn_tally.lock();
            tally.broken_tool_calls = if tally.parsed_tool_call {
                0
            } else {
                tally.broken_tool_calls.min(broken_before + 1)
            };
        }
        // S6.6: also on the early-return (`?`) paths of the inner function. A second pass after the in-line one is cheap
        // (a tripped state returns at once).
        self.recheck_peer_integrity().await;
        // S7: denials recorded during the batch are stored now that its results are in the history.
        self.persist_peer_state().await;
        self.tell_sandbox_notices();
        result
    }

    async fn dispatch_post_tool_batch(
        &self,
        calls: Vec<crate::sampling::types::ToolCallResponse>,
        mut prepared: std::collections::HashMap<String, serde_json::Value>,
        notes: &mut Vec<ConversationItem>,
    ) -> Option<ToolLoop> {
        use fuigo_hooks::event::{HookEventName::PostToolBatch, HookPayload, PostToolBatchCall};
        // Read the delivered results, including hook replacements, errors and cancelled siblings.
        let history = self.chat_state_handle.get_conversation_for_model().await;
        let tool_calls = calls
            .into_iter()
            .map(|call| {
                let response = history.iter().rev().find_map(|item| match item {
                    ConversationItem::ToolResult(r) if r.tool_call_id == call.id => {
                        Some(r.content.as_ref())
                    }
                    _ => None,
                });
                let tool_input = prepared.remove(&call.id).unwrap_or_else(|| {
                    serde_json::from_str(&call.function.arguments).unwrap_or_default()
                });
                PostToolBatchCall {
                    tool_use_id: call.id,
                    tool_name: call.function.name,
                    tool_input,
                    tool_response: serde_json::json!(response),
                }
            })
            .collect();
        let envelope = self.fire_hook(
            PostToolBatch,
            None,
            HookPayload::PostToolBatch { tool_calls },
        );
        let registry = self.hook_registry.borrow().clone()?;
        let gate = fuigo_hooks::dispatcher::dispatch_post_tool_batch(
            &registry,
            &envelope,
            &self.hook_run_ctx(),
        )
        .await;
        let event = PostToolBatch.to_string();
        self.send_hook_execution(&event, None, None, None, &gate.results)
            .await;
        self.emit_hook_executed_telemetry(&event, None, &gate.results)
            .await;
        for context in gate.additional_context {
            notes.push(self.wrap_hook_note(
                PostToolBatch,
                HookNoteKind::Context,
                &context.hook_name,
                &context.text,
            ));
        }
        if let fuigo_hooks::result::PromptDecision::Block { hook_name, reason } = gate.decision {
            notes.push(self.wrap_hook_note(
                PostToolBatch,
                HookNoteKind::Feedback,
                &hook_name,
                &reason,
            ));
            return Some(ToolLoop::HookStop {
                hook_name,
                reason: Some(reason),
            });
        }
        None
    }

    async fn execute_tool_calls_inner(
        &self,
        tool_calls: Vec<crate::sampling::types::ToolCallResponse>,
    ) -> Result<ToolLoop, acp::Error> {
        if let Some(cfg) = self.chat_state_handle.get_sampling_config().await {
            tracing::Span::current().record("model_id", cfg.model.as_str());
        }
        let mut final_result: Option<ToolLoop> = None;
        let mut deferred_followups: Vec<ConversationItem> = Vec::new();
        let batch = (!tool_calls.is_empty()
            && self.has_enabled_hooks_for(fuigo_hooks::event::HookEventName::PostToolBatch))
        .then(|| tool_calls.clone());
        let mut prepared = batch.as_ref().map(|_| std::collections::HashMap::new());
        let tool_calls = self.reject_excess_media_gen_calls(tool_calls).await?;
        // A batch that fails still answers every call it was given and still hands over its follow-ups; the error is
        // returned after that, so no tool_use is left without a tool_result.
        let mut batch_error: Option<acp::Error> = None;
        if !tool_calls.is_empty() {
            if tool_calls.len() > 1 {
                let kind_of = |name: &str| self.agent.borrow().tool_bridge().tool_kind(name);
                let (body, tail) = split_exit_plan_tail(tool_calls, kind_of);
                if !body.is_empty()
                    && let Err(error) = self
                        .execute_tool_calls_batch(
                            body,
                            &mut deferred_followups,
                            &mut final_result,
                            prepared.as_mut(),
                        )
                        .await
                {
                    batch_error = Some(error);
                }
                if !tail.is_empty() {
                    if batch_error.is_some() {
                        for call in tail {
                            self.record_tool_result(
                                &call.id,
                                ConversationItem::tool_result(call.id.clone(), format!(
                                    "Tool execution cancelled because an earlier tool call in this batch failed, for tool `{}`",
                                    call.function.name
                                )),
                                false,
                            );
                        }
                    } else if let Err(error) = self
                        .execute_tool_calls_batch(
                            tail,
                            &mut deferred_followups,
                            &mut final_result,
                            prepared.as_mut(),
                        )
                        .await
                    {
                        batch_error = Some(error);
                    }
                }
            } else if let Err(error) = self
                .execute_tool_calls_batch(
                    tool_calls,
                    &mut deferred_followups,
                    &mut final_result,
                    prepared.as_mut(),
                )
                .await
            {
                batch_error = Some(error);
            }
        }
        if final_result.is_none()
            && let Some(calls) = batch
            && let Some(prepared) = prepared
            && let Some(stop) = self
                .dispatch_post_tool_batch(calls, prepared, &mut deferred_followups)
                .await
        {
            final_result = Some(stop);
        }
        {
            let _span = if !deferred_followups.is_empty() {
                Some(
                    tracing::info_span!(
                        "tools.deferred_followups",
                        count = deferred_followups.len()
                    )
                    .entered(),
                )
            } else {
                None
            };
            for chat in deferred_followups {
                self.chat_state_handle.push_user_message(chat);
            }
        }
        if let Some(error) = batch_error {
            return Err(error);
        }
        self.recheck_peer_integrity().await;
        self.persist_peer_state().await;
        if final_result.is_none()
            && let Err(outcome) = self.drain_interjections_at_safe_point().await
        {
            final_result = Some(outcome);
        }
        self.flush_pending_skill_reminders().await;
        if let Some(final_result) = final_result {
            return Ok(final_result);
        }
        Ok(ToolLoop::Continue)
    }
    /// Per-name media-gen counts that exceed this session's cap.
    pub(super) fn media_gen_over_cap(
        &self,
        calls: &[fuigo_sampling_types::ToolCall],
    ) -> Vec<fuigo_tools::media_gen_limits::MediaGenOverCap> {
        let kind_of = |name: &str| self.agent.borrow().tool_bridge().tool_kind(name);
        fuigo_tools::media_gen_limits::over_cap_by_name(
            calls.iter().map(|c| (c.name.as_str(), kind_of(&c.name))),
            &self.rebuild_spec.media_gen_batch_limits,
        )
    }
    /// Shows a call to the client as failed and answers it with `reason`; the call never runs.
    pub(super) async fn answer_without_running(
        &self,
        call_id: &str,
        tool_name: &str,
        arguments: &str,
        reason: String,
        answer_cut: bool,
    ) -> Result<(), acp::Error> {
        let tool_call_id = acp::ToolCallId::new(std::sync::Arc::from(call_id));
        let meta = self.stamp_tool_meta(None, tool_name, None);
        self.send_update(
            acp::SessionUpdate::ToolCall(
                acp::ToolCall::new(tool_call_id.clone(), tool_name)
                    .kind(acp::ToolKind::Other)
                    .status(acp::ToolCallStatus::Pending)
                    .raw_input(serde_json::from_str::<serde_json::Value>(arguments).ok())
                    .meta(meta),
            ),
            None,
        )
        .await;
        if !answer_cut {
            return self
                .handle_tool_not_executed(call_id, &tool_call_id, reason)
                .await;
        }
        let path = cut_call_path(arguments).map(|p| self.tool_context.cwd.as_path().join(p));
        let mut update = acp::ToolCallUpdate::new(
            tool_call_id,
            acp::ToolCallUpdateFields::new()
                .status(Some(acp::ToolCallStatus::Failed))
                .locations(path.map(|p| vec![acp::ToolCallLocation::new(p)]))
                .content(Some(vec![acp::ToolCallContent::from(
                    acp::ContentBlock::Text(acp::TextContent::new(reason.clone())),
                )])),
        );
        update.meta = Some(acp::Meta::from_iter([(
            NOT_RUN_KEY.to_owned(),
            ANSWER_CUT.into(),
        )]));
        self.send_tool_call_update(update).await;
        let result = ConversationItem::tool_result(call_id.to_owned(), reason);
        self.record_tool_result(call_id, result, false);
        Ok(())
    }
    /// Every rejected tool_use id still gets a tool_result so the provider batch stays paired.
    /// Registers Pending `ToolCall` then Failed `ToolCallUpdate` (via `handle_tool_not_executed`) so clients do not orphan the update.
    async fn reject_excess_media_gen_calls(
        &self,
        tool_calls: Vec<crate::sampling::types::ToolCallResponse>,
    ) -> Result<Vec<crate::sampling::types::ToolCallResponse>, acp::Error> {
        let kind_of = |name: &str| self.agent.borrow().tool_bridge().tool_kind(name);
        let (allowed, rejected) = fuigo_tools::media_gen_limits::partition_media_gen_batch(
            tool_calls,
            |c| c.function.name.as_str(),
            |c| kind_of(&c.function.name),
            &self.rebuild_spec.media_gen_batch_limits,
        );
        if rejected.is_empty() {
            return Ok(allowed);
        }
        let rejected_count = rejected.len();
        let mut rejected_by_name: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (call, reason) in rejected {
            let tool_name = call.function.name.clone();
            *rejected_by_name.entry(tool_name.clone()).or_default() += 1;
            self.answer_without_running(
                &call.id,
                &tool_name,
                &call.function.arguments,
                reason,
                false,
            )
            .await?;
        }
        let limits = &self.rebuild_spec.media_gen_batch_limits;
        for (name, rejected_n) in &rejected_by_name {
            let max = self
                .agent
                .borrow()
                .tool_bridge()
                .tool_kind(name)
                .and_then(|k| fuigo_tools::media_gen_limits::max_calls_per_batch(k, limits))
                .unwrap_or(0);
            let admitted = allowed.iter().filter(|c| c.function.name == *name).count();
            fuigo_telemetry::unified_log::info(
                "shell.media_gen.batch_rejected",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "tool_name": name,
                    "total": admitted + rejected_n,
                    "rejected": rejected_n,
                    "max": max,
                    "disposition": "first_k_tail",
                })),
            );
        }
        tracing::warn!(
            session_id = %self.session_info.id.0,
            rejected = rejected_count,
            allowed = allowed.len(),
            "media_gen batch limit rejected tool calls"
        );
        Ok(allowed)
    }
    /// Memory tool calls made after the per-step recall limit: each gets a failed `ToolCall` update and an error
    /// tool result (so the provider batch stays paired) and never executes. Every other call is returned to run.
    pub(super) async fn reject_memory_calls_after_limit(
        &self,
        tool_calls: Vec<crate::sampling::types::ToolCallResponse>,
    ) -> Result<Vec<crate::sampling::types::ToolCallResponse>, acp::Error> {
        const REASON: &str = "Memory recall limit reached for this step: the call was not executed. \
                              Continue with the evidence already collected and treat missing facts as UNKNOWN.";
        let kind_of = |name: &str| self.agent.borrow().tool_bridge().tool_kind(name);
        let (rejected, allowed): (Vec<_>, Vec<_>) = tool_calls.into_iter().partition(|call| {
            matches!(
                kind_of(&call.function.name),
                Some(
                    fuigo_tools::types::tool::ToolKind::MemorySearch
                        | fuigo_tools::types::tool::ToolKind::MemoryGet
                )
            )
        });
        for call in &rejected {
            self.answer_without_running(
                &call.id,
                &call.function.name,
                &call.function.arguments,
                REASON.to_string(),
                false,
            )
            .await?;
        }
        if !rejected.is_empty() {
            tracing::warn!(
                session_id = %self.session_info.id.0,
                rejected = rejected.len(),
                allowed = allowed.len(),
                "memory tool calls past the recall limit were answered with an error result"
            );
        }
        Ok(allowed)
    }
    /// Runs prepare, then dispatch, then post-flight.
    /// Caller owns the outer tail flush.
    pub(super) async fn execute_tool_calls_batch(
        &self,
        mut tool_calls: Vec<crate::sampling::types::ToolCallResponse>,
        deferred_followups: &mut Vec<ConversationItem>,
        final_result: &mut Option<ToolLoop>,
        mut batch_inputs: Option<&mut std::collections::HashMap<String, serde_json::Value>>,
    ) -> Result<(), acp::Error> {
        // A Code Mode batch runs while its step is prepared, so the calls before it are dispatched first:
        // execution and history then follow call order.
        let screen_cut = self.local_screen().and_then(|screen| {
            tool_calls
                .windows(2)
                .position(|pair| pair.iter().any(|c| screen.has(&c.function.name)))
                .map(|i| i + 1)
        });
        if let Some(cut) = self
            .code_mode_cut(&tool_calls)
            .into_iter()
            .chain(screen_cut)
            .min()
        {
            let rest = tool_calls.split_off(cut);
            if let Err(error) = Box::pin(self.execute_tool_calls_batch(
                tool_calls,
                deferred_followups,
                final_result,
                batch_inputs.as_deref_mut(),
            ))
            .await
            {
                for call in rest {
                    self.record_tool_result(
                        &call.id,
                        ConversationItem::tool_result(call.id.clone(), format!(
                            "Tool execution cancelled because an earlier tool call in this batch failed, for tool `{}`",
                            call.function.name
                        )),
                        false,
                    );
                }
                return Err(error);
            }
            return Box::pin(self.execute_tool_calls_batch(
                rest,
                deferred_followups,
                final_result,
                batch_inputs,
            ))
            .await;
        }
        // Every earlier window's end pass is done before any tool of this batch runs.
        self.join_shell_windows().await;
        if self.permissions.is_auto_mode() {
            let conversation = self.chat_state_handle.get_conversation_for_model().await;
            super::refresh_classifier_transcript(&self.permissions, &conversation);
        }
        let mcp_surface_requested = tool_calls.iter().any(|c| {
            (c.function.name == "search_tool"
                && !crate::session::tool_presentation::native_search_arguments(
                    &c.function.arguments,
                ))
                || c.function.name == "use_tool"
                || c.function
                    .name
                    .contains(crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER)
        });
        let mut approved: Vec<PreparedToolCall> = Vec::new();
        let mut calls = tool_calls.into_iter();
        while let Some(call) = calls.next() {
            if final_result.is_some() {
                let message = match &*final_result {
                    Some(ToolLoop::PermissionReject { .. }) => {
                        format!(
                            "Tool execution cancelled due to earlier permission rejection for tool `{}`",
                            call.function.name
                        )
                    }
                    Some(ToolLoop::Cancelled) => {
                        format!(
                            "Tool execution cancelled due to earlier user cancellation for tool `{}`",
                            call.function.name
                        )
                    }
                    Some(ToolLoop::FollowupMessage(_)) => {
                        format!(
                            "Tool execution cancelled due to earlier user followup message for tool `{}`",
                            call.function.name
                        )
                    }
                    Some(ToolLoop::HookStop { hook_name, .. }) => {
                        format!(
                            "Tool execution cancelled because hook `{hook_name}` stopped the turn, for tool `{}`",
                            call.function.name
                        )
                    }
                    _ => {
                        format!("Tool execution cancelled for tool `{}`", call.function.name)
                    }
                };
                self.record_tool_result(
                    &call.id,
                    ConversationItem::tool_result(call.id.clone(), message),
                    false,
                );
                continue;
            }
            // In a turn started by a remote message delivered without asking, only the approved tools run.
            let gate = self.peer_admission.gate();
            if gate.turn_tools_sealed()
                && !self
                    .agent
                    .borrow()
                    .tool_bridge()
                    .toolset()
                    .tool_definitions()
                    .iter()
                    .find(|def| def.function.name == call.function.name)
                    .is_some_and(|def| gate.turn_tool_approved(def))
            {
                self.record_tool_result(
                    &call.id,
                    ConversationItem::tool_result(
                        call.id.clone(),
                        format!(
                            "Tool `{}` is not available in this turn.",
                            call.function.name
                        ),
                    ),
                    false,
                );
                continue;
            }
            self.emit_event(crate::session::events::Event::ToolStarted {
                tool_name: call.function.name.clone(),
            });
            self.observability_bridge
                .emit(
                    fuigo_tool_protocol::session_event::SessionEvent::ToolCallStarted {
                        tool_call_id: call.id.clone(),
                        tool_name: call.function.name.clone(),
                        turn_number: self.current_turn_number.get(),
                    },
                )
                .await;
            let call_name = call.function.name.clone();
            let call_id = call.id.clone();
            let prepare_result = match self.prepare_tool_call(call, deferred_followups).await {
                Ok(result) => result,
                Err(error) => {
                    // Every call that did not run gets its own result naming the error, before the follow-ups are stored.
                    let answered: std::collections::HashSet<String> = self
                        .chat_state_handle
                        .get_conversation_for_model()
                        .await
                        .into_iter()
                        .filter_map(|item| match item {
                            ConversationItem::ToolResult(result) => Some(result.tool_call_id),
                            _ => None,
                        })
                        .collect();
                    let mut registered: std::collections::HashSet<String> =
                        approved.iter().map(|p| p.call_id.clone()).collect();
                    registered.insert(call_id.clone());
                    let unrun = approved
                        .iter()
                        .map(|p| (p.call_id.clone(), p.tool_name.clone()))
                        .chain(std::iter::once((call_id, call_name)))
                        .chain(calls.map(|c| (c.id, c.function.name)));
                    let error_text = crate::sampling::error::acp_error_text(&error);
                    for (id, name) in unrun.filter(|(id, _)| !answered.contains(id)) {
                        let tool_call_id = acp::ToolCallId::new(Arc::from(id.clone()));
                        if !registered.contains(&id) {
                            // A Failed update for an id the client never saw would be orphaned.
                            self.send_update(
                                acp::SessionUpdate::ToolCall(
                                    acp::ToolCall::new(tool_call_id.clone(), name.clone())
                                        .kind(acp::ToolKind::Other)
                                        .status(acp::ToolCallStatus::Pending),
                                ),
                                None,
                            )
                            .await;
                        }
                        let reason = format!(
                            "Tool `{name}` did not run: preparing a tool call failed: {error_text}"
                        );
                        self.handle_tool_not_executed(&id, &tool_call_id, reason)
                            .await?;
                    }
                    self.events.tool_finished();
                    return Err(error);
                }
            };
            match prepare_result {
                Ok(prepared) => {
                    self.doom_loop_turn_tally.lock().parsed_tool_call = true;
                    if let Some(screen) = self.local_screen().filter(|s| s.has(&prepared.tool_name))
                    {
                        let start = std::time::Instant::now();
                        let result = screen.call(self, &prepared).await;
                        if let Some(message) = screen.followup.take() {
                            *final_result = Some(ToolLoop::FollowupMessage(message));
                        }
                        let (outcome, error) = self
                            .run_prepared_call(
                                prepared,
                                0,
                                Ok(result),
                                start.elapsed().as_millis() as u64,
                                None,
                                deferred_followups,
                            )
                            .await;
                        if let Some(error) = error {
                            return Err(error);
                        }
                        if !matches!(outcome, ToolLoop::Continue) {
                            *final_result = Some(outcome);
                        }
                    } else {
                        approved.push(prepared);
                    }
                }
                Err(tool_loop) => {
                    self.events.tool_finished();
                    if matches!(
                        tool_loop,
                        ToolLoop::NonExistingTool | ToolLoop::ToolParsingError
                    ) {
                        self.doom_loop_turn_tally.lock().broken_tool_calls += 1;
                    }
                    if let Some((server, tool)) =
                        crate::session::mcp_servers::parse_mcp_tool_name(&call_name)
                    {
                        let error_reason = match &tool_loop {
                            ToolLoop::PermissionReject { reason, .. } => reason.clone(),
                            ToolLoop::Cancelled => "cancelled".to_string(),
                            ToolLoop::FollowupMessage(_) => "followup".to_string(),
                            ToolLoop::HookDenied { hook_name, .. } => {
                                format!("hook_denied:{hook_name}")
                            }
                            other => format!("{other:?}"),
                        };
                        self.emit_event(fuigo_session_events::Event::McpToolCallCompleted {
                            server_name: server.to_string(),
                            tool_name: tool.to_string(),
                            call_id: format!(
                                "{}{}{}",
                                server,
                                crate::session::mcp_servers::MCP_TOOL_NAME_DELIMITER,
                                tool
                            ),
                            duration_ms: 0,
                            success: false,
                            is_timeout: false,
                            error: Some(error_reason),
                            reconnect_attempted: false,
                            auth_retry_attempted: false,
                        });
                    }
                    if matches!(
                        tool_loop,
                        ToolLoop::PermissionReject { .. }
                            | ToolLoop::Cancelled
                            | ToolLoop::FollowupMessage(_)
                            | ToolLoop::HookStop { .. }
                    ) && final_result.is_none()
                    {
                        *final_result = Some(tool_loop);
                    }
                }
            }
        }
        if approved.iter().any(|p| {
            p.tool_name == "search_tool"
                && p.parsed_args.get("scope").and_then(|v| v.as_str()) != Some("native")
        }) {
            self.retry_auth_required_servers().await;
            Box::pin(self.discover_idle_mcp()).await;
        }
        if mcp_surface_requested {
            self.retry_unreachable_servers().await;
        }
        // A batch that runs a command gets its own window, opened after its permission prompts and before any of its
        // calls, and closed when the batch returns; a nested batch stays inside the open one.
        let shell_window = self
            .open_shell_window(approved.iter().any(|p| {
                self.is_shell_class_call(p.dispatch_target_name.as_deref().unwrap_or(&p.tool_name))
                    || self.command_hook_matches(
                        fuigo_hooks::event::HookEventName::PostToolUse,
                        p.hook_tool_name(),
                    )
            }))
            .await;
        let dispatch_cwd = self.tool_context.cwd.to_path_buf();
        let lock_args: Vec<_> = {
            let toolset = self.agent.borrow().tool_bridge().toolset();
            approved
                .iter()
                .map(|prepared| {
                    (
                        toolset.remap_params(&prepared.tool_name, prepared.parsed_args.clone()),
                        toolset.lock_path_canonical_param(&prepared.tool_name),
                    )
                })
                .collect()
        };
        let inside_script = code_mode::inside_code_mode();
        let (dedupe_plans, dedupe_batch_mutates) =
            self.plan_read_dedupe_batch(&approved, inside_script).await;
        let lock_cwd = dispatch_cwd.clone();
        let lock_paths = tokio::task::spawn_blocking(move || {
            lock_args
                .iter()
                .map(|(args, declared)| lock_path_for_call(args, *declared, &lock_cwd))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "file-lock path resolution failed");
            vec![None; approved.len()]
        });
        let write_paths: std::collections::HashSet<_> = approved
            .iter()
            .zip(&lock_paths)
            .filter(|(prepared, _)| !prepared.is_read_only)
            .filter_map(|(_, path)| path.clone())
            .collect();
        let file_locks = {
            let mut map: std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>> =
                std::collections::HashMap::new();
            for path in lock_paths.iter().flatten() {
                if write_paths.contains(path) {
                    map.entry(path.clone())
                        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
                }
            }
            map
        };
        let shared_recovery = Arc::new(tokio::sync::OnceCell::<bool>::const_new());
        let workspace_ops = self.workspace_ops.clone();
        let workflow_smoke_check_cwd = self.tool_context.cwd.to_path_buf();
        let workflow_smoke_check_display_cwd = self.display_cwd.get().map(std::path::PathBuf::from);
        let workflow_smoke_check_session_dir =
            crate::session::persistence::session_dir(&self.session_info);
        let workflow_smoke_check_enabled = self.background_workflows_enabled;
        let (
            workflow_template_param_names,
            workflow_tool_name,
            workflow_script_path_param,
            workflow_validate_only_param,
        ) = {
            let toolset = self.agent.borrow().tool_bridge().toolset();
            let param_names = toolset.template_param_names();
            (
                param_names.clone(),
                toolset
                    .tool_name_for_kind(fuigo_tools::types::tool::ToolKind::Workflow)
                    .unwrap_or_else(|| "workflow".to_owned()),
                workflow_write_smoke_check::workflow_param_name("script_path", &param_names),
                workflow_write_smoke_check::workflow_param_name("validate_only", &param_names),
            )
        };
        let workflow_smoke_check_indices = workflow_write_smoke_check::last_smoke_check_indices(
            approved.iter().enumerate().map(|(idx, prepared)| {
                let kind = self
                    .agent
                    .borrow()
                    .tool_bridge()
                    .tool_kind(&prepared.tool_name);
                let path_param_names = kind
                    .map(|kind| {
                        workflow_write_smoke_check::path_param_names_for_kind(
                            kind,
                            &workflow_template_param_names,
                        )
                    })
                    .unwrap_or_default();
                let path = workflow_write_smoke_check::authored_workflow_arg_path(
                    kind,
                    &prepared.parsed_args,
                    &path_param_names,
                )
                .map(|input| {
                    lock_paths
                        .get(idx)
                        .and_then(|path| path.clone())
                        .unwrap_or_else(|| input.to_owned())
                });
                (idx, path)
            }),
        );
        let workflow_smoke_check_permits = Arc::new(tokio::sync::Semaphore::new(
            workflow_write_smoke_check::MAX_CONCURRENT_CHECKS,
        ));
        if should_flush_held_queue_before_wait(
            approved.iter().any(|prepared| {
                is_interruptible_wait_tool(&prepared.tool_name, &prepared.parsed_args)
            }),
            crate::util::config::follow_up_steer_enabled().await,
            self.goal_loop_active(),
        ) {
            self.promote_queued_as_interjections().await;
        }
        let pending_interjections = self.pending_interjections.clone();
        let session_id: Arc<str> = Arc::from(&*self.session_info.id.0);
        let dispatch_futures: Vec<_> = approved
            .iter()
            .enumerate()
            .map(|(idx, prepared)| {
                let am = self.auth_manager.clone();
                let shared_recovery = Arc::clone(&shared_recovery);
                let workspace_ops = workspace_ops.clone();
                let session_id = session_id.clone();
                let workflow_smoke_check_cwd = workflow_smoke_check_cwd.clone();
                let workflow_smoke_check_display_cwd = workflow_smoke_check_display_cwd.clone();
                let workflow_smoke_check_session_dir = workflow_smoke_check_session_dir.clone();
                let workflow_smoke_check_permits = Arc::clone(&workflow_smoke_check_permits);
                let workflow_smoke_check_this_call = workflow_smoke_check_indices.contains(&idx);
                let workflow_tool_name = workflow_tool_name.clone();
                let workflow_script_path_param = workflow_script_path_param.clone();
                let workflow_validate_only_param = workflow_validate_only_param.clone();
                let pending_interjections = pending_interjections.clone();
                let blocking_wait_depth = self.tool_context.blocking_wait_depth.clone();
                let interruptible =
                    is_interruptible_wait_tool(&prepared.tool_name, &prepared.parsed_args);
                let dedupe_plan = Arc::clone(&dedupe_plans[idx]);
                let prepared = {
                    let mut dispatch_prepared = prepared.clone();
                    if let Some(plan) = dedupe_plan.as_ref()
                        && !plan.serves_everything()
                    {
                        plan.rewrite_args(&mut dispatch_prepared.parsed_args);
                    }
                    if interruptible
                        && let InterruptedWaitFilter::Rewritten { kept, requested } =
                            apply_interrupted_wait_filter(
                                &blocking_wait_depth,
                                &mut dispatch_prepared.parsed_args,
                            )
                    {
                        tracing::info!(
                            tool = %dispatch_prepared.tool_name,
                            kept = kept.len(),
                            requested,
                            "strip post-interrupt side-work from wait_all"
                        );
                    }
                    if let Some(inputs) = batch_inputs.as_deref_mut() {
                        inputs.insert(
                            dispatch_prepared.call_id.clone(),
                            dispatch_prepared.parsed_args.clone(),
                        );
                    }
                    Arc::new(dispatch_prepared)
                };
                let authored_tool_kind = self
                    .agent
                    .borrow()
                    .tool_bridge()
                    .tool_kind(&prepared.tool_name);
                let authored_path_param_names = authored_tool_kind
                    .map(|kind| {
                        workflow_write_smoke_check::path_param_names_for_kind(
                            kind,
                            &self
                                .agent
                                .borrow()
                                .tool_bridge()
                                .toolset()
                                .template_param_names(),
                        )
                    })
                    .unwrap_or_default();
                let lock = lock_paths[idx]
                    .as_ref()
                    .and_then(|path| file_locks.get(path).cloned());
                let tools_execute_span = tracing::Span::current();
                async move {
                    if inside_script {
                        code_mode::running(
                            &prepared.call_id,
                            authored_tool_kind == Some(ToolKind::Execute),
                        );
                    }
                    let exec_start = std::time::Instant::now();
                    let tool_span = tool_execution_span(
                        &tools_execute_span,
                        session_id.as_ref(),
                        &prepared,
                        &prepared.call_id,
                        false,
                    );
                    let tool_span_for_record = tool_span.clone();
                    let run_tool = || {
                        let prepared = Arc::clone(&prepared);
                        let workspace_ops = workspace_ops.clone();
                        let session_id = session_id.clone();
                        let lock = lock.clone();
                        let dedupe_plan = Arc::clone(&dedupe_plan);
                        let workflow_smoke_check_cwd = workflow_smoke_check_cwd.clone();
                        let workflow_smoke_check_display_cwd =
                            workflow_smoke_check_display_cwd.clone();
                        let workflow_smoke_check_session_dir =
                            workflow_smoke_check_session_dir.clone();
                        let workflow_smoke_check_permits =
                            Arc::clone(&workflow_smoke_check_permits);
                        let authored_path_param_names = authored_path_param_names.clone();
                        let workflow_tool_name = workflow_tool_name.clone();
                        let workflow_script_path_param = workflow_script_path_param.clone();
                        let workflow_validate_only_param = workflow_validate_only_param.clone();
                        async move {
                            let result = {
                                let _guard = if let Some(ref l) = lock {
                                    Some(l.lock().await)
                                } else {
                                    None
                                };
                                match dedupe_plan.as_ref() {
                                    Some(plan) if plan.serves_everything() => {
                                        Ok(plan.synthesized_result())
                                    }
                                    Some(plan) => {
                                        dispatch_tool(&workspace_ops, &prepared, &session_id)
                                            .await
                                            .map(|mut result| {
                                                plan.append_notes(&mut result);
                                                result
                                            })
                                    }
                                    None => {
                                        dispatch_tool(&workspace_ops, &prepared, &session_id).await
                                    }
                                }
                            };
                            let mut result = result;
                            let snapshot =
                                if workflow_smoke_check_enabled && workflow_smoke_check_this_call {
                                    workflow_write_smoke_check::snapshot_authored_workflow(
                                        authored_tool_kind,
                                        &prepared.parsed_args,
                                        &authored_path_param_names,
                                        &workflow_smoke_check_cwd,
                                        workflow_smoke_check_display_cwd.as_deref(),
                                        &workflow_smoke_check_session_dir,
                                        workflow_write_smoke_check::CHECK_TIMEOUT,
                                    )
                                    .await
                                } else {
                                    None
                                };
                            let failure = match snapshot {
                                Some(Ok(snapshot)) => {
                                    workflow_write_smoke_check::check_snapshot(
                                        snapshot,
                                        &workflow_smoke_check_permits,
                                        workflow_write_smoke_check::CHECK_TIMEOUT,
                                    )
                                    .await
                                }
                                Some(Err(failure)) => Some(failure),
                                None => None,
                            };
                            if let (Ok(tool_result), Some(failure)) = (&mut result, failure) {
                                workflow_write_smoke_check::append_validation_warning(
                                    &mut tool_result.prompt_text,
                                    &failure,
                                    &workflow_tool_name,
                                    &workflow_script_path_param,
                                    &workflow_validate_only_param,
                                );
                            }
                            result
                        }
                    };
                    let wait_guard = interruptible
                        .then(|| BlockingWaitGuard::enter(blocking_wait_depth.clone()));
                    let (result, wait_aborted) = if interruptible {
                        async {
                            tokio::select! {
                                biased;
                                result = call_with_auth_retry(
                                    am.as_ref(),
                                    Some(&shared_recovery),
                                    &prepared.tool_name,
                                    run_tool,
                                ) => (result, false),
                                _ = wait_for_pending_interjection(&pending_interjections) => {
                                    tracing::info!(
                                        tool = %prepared.tool_name,
                                        "abort wait tool: interjection pending"
                                    );
                                    (
                                        Ok(interrupted_wait_tool_result(&prepared.parsed_args)),
                                        true,
                                    )
                                }
                            }
                        }
                        .instrument(tool_span)
                        .await
                    } else {
                        (
                            call_with_auth_retry(
                                am.as_ref(),
                                Some(&shared_recovery),
                                &prepared.tool_name,
                                run_tool,
                            )
                            .instrument(tool_span)
                            .await,
                            false,
                        )
                    };
                    if let Some(guard) = wait_guard.as_ref() {
                        let waited = wait_task_ids_from_args(&prepared.parsed_args);
                        let finished = if wait_aborted {
                            Vec::new()
                        } else {
                            result.as_ref().map(finished_wait_ids).unwrap_or_default()
                        };
                        record_interruptible_wait_outcome(
                            &blocking_wait_depth,
                            guard.generation(),
                            waited,
                            wait_aborted,
                            &finished,
                        );
                    }
                    if inside_script {
                        code_mode::settled(
                            &prepared.call_id,
                            result.as_ref().is_ok_and(|r| !r.output.is_error()),
                        );
                    }
                    let duration_ms = exec_start.elapsed().as_millis() as u64;
                    let outcome = tool_output_span_outcome(&result);
                    let success = record_tool_span_outcome(tool_span_for_record, &result);
                    fuigo_telemetry::unified_log::info(
                        "shell.tool.exec_done",
                        Some(session_id.as_ref()),
                        Some(serde_json::json!({
                            "tool_name": prepared.tool_name.as_str(),
                            "tool_call_id": prepared.call_id.as_str(),
                            "elapsed_ms": duration_ms,
                            "success": success,
                            "outcome": outcome,
                        })),
                    );
                    (idx, result, duration_ms)
                }
            })
            .collect();
        tokio::task::yield_now().await;
        // Resolve OpenCode skills in model order so a later fork cannot race the first Task's decision.
        let bridge = self.tool_bridge_handle();
        let other_calls = futures::stream::FuturesUnordered::new();
        let mut skills = Vec::new();
        for (call, fut) in approved.iter().zip(dispatch_futures) {
            if bridge.tool_kind(&call.tool_name) == Some(fuigo_tools::types::tool::ToolKind::Skill)
            {
                skills.push(fut);
            } else {
                other_calls.push(fut);
            }
        }
        let (skill_tx, mut skill_rx) = tokio::sync::mpsc::unbounded_channel();
        if !skills.is_empty() {
            use fuigo_tools::implementations::opencode::skill::SkillTaskDispatch;
            bridge.update_resource::<SkillTaskDispatch>(skill_tx).await;
        }
        let dispatch_stream =
            futures::stream::select(other_calls, futures::stream::iter(skills).buffered(1));
        let mut approved_slots: Vec<Option<PreparedToolCall>> =
            approved.into_iter().map(Some).collect();
        let (dispatch_tx, mut dispatch_rx) = tokio::sync::mpsc::unbounded_channel::<(
            usize,
            Result<ToolRunResult, fuigo_tool_runtime::ToolError>,
            u64,
        )>();
        // Prompt scope (1.0.48): the tool futures are polled on this task, so it carries the turn's scope; every
        // request a tool sends (fs, terminal, permission, MCP) is then stamped with the turn that called it.
        let (mut inline, _drainer_guard) = if inside_script {
            // Dropping the batch's host future also drops every foreground dispatch before the terminal kill.
            (Some(dispatch_stream), None)
        } else {
            let mut dispatch_stream = dispatch_stream;
            let drainer = tokio::spawn(crate::session::prompt_scope::PromptScope::inherit(
                async move {
                    while let Some(item) = dispatch_stream.next().await {
                        if dispatch_tx.send(item).is_err() {
                            break;
                        }
                    }
                }
                .in_current_span(),
            ));
            (None, Some(crate::util::AbortOnDrop(drainer)))
        };
        // An ACP error while delivering one call's result must not abandon the calls still running: leaving this loop early
        // drops `_drainer_guard`, which drops every sibling future with its command and its tool result. The first error is
        // kept, every sibling is drained to its own result, and the error is returned once the batch is complete.
        let mut batch_error: Option<acp::Error> = None;
        loop {
            let (idx, result, duration_ms) = if let Some(stream) = inline.as_mut() {
                let Some(item) = fuigo_tools::batch::FOREGROUND_ONLY
                    .scope((), stream.next())
                    .await
                else {
                    break;
                };
                item
            } else {
                tokio::select! {
                    item = dispatch_rx.recv() => match item {
                        Some(item) => item,
                        None => break,
                    },
                    Some((task, reply)) = skill_rx.recv() => {
                        let _ = reply.send(self.run_skill_task(task, deferred_followups, final_result).await);
                        continue;
                    }
                }
            };
            let prepared = approved_slots[idx]
                .take()
                .expect("dispatch index should match an approved slot exactly once");
            let (tool_loop, delivery_error) = self
                .run_prepared_call(
                    prepared,
                    idx,
                    result,
                    duration_ms,
                    (!dedupe_batch_mutates && !inside_script)
                        .then(|| dedupe_plans[idx].as_ref().as_ref()),
                    deferred_followups,
                )
                .await;
            if let Some(error) = delivery_error {
                batch_error.get_or_insert(error);
            }
            match &tool_loop {
                ToolLoop::PermissionReject { .. }
                | ToolLoop::Cancelled
                | ToolLoop::FollowupMessage(_)
                | ToolLoop::HookStop { .. } => {
                    if final_result.is_none() {
                        *final_result = Some(tool_loop);
                    }
                }
                _ => {}
            }
        }
        self.finish_read_dedupe_batch(dedupe_batch_mutates);
        if let Some(window) = shell_window {
            self.close_shell_window(window).await;
        }
        match batch_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    async fn run_prepared_call(
        &self,
        prepared: PreparedToolCall,
        idx: usize,
        result: Result<ToolRunResult, fuigo_tool_runtime::ToolError>,
        duration_ms: u64,
        dedupe: Option<Option<&super::read_dedupe_hook::DedupePlan>>,
        deferred_followups: &mut Vec<ConversationItem>,
    ) -> (ToolLoop, Option<acp::Error>) {
        let mut delivery_error = None;
        self.signals_handle().record_tool_call(&prepared.tool_name);
        let tool_call_id = if prepared.call_id.is_empty() {
            tracing::warn!(
                tool = %prepared.tool_name,
                batch_idx = idx,
                "tool call id empty; synthesizing join key"
            );
            format!("missing-call-id-{idx}")
        } else {
            prepared.call_id.clone()
        };
        self.events.tool_started(
            prepared.tool_name.clone(),
            tool_call_id.clone(),
            duration_ms,
        );
        let mut post_tool_use_delivery: Option<PostToolUseDelivery> = None;
        let mut post_tool_use_failure_contexts: Vec<fuigo_hooks::dispatcher::AdditionalContext> =
            Vec::new();
        let tool_result_size_bytes: Option<u64> = match &result {
            Ok(tool_result) => Some(tool_result.prompt_text.len() as u64),
            Err(_) => None,
        };
        let tool_failed = match &result {
            Ok(tool_result) => {
                crate::session::telemetry::record_completed_tool_output(
                    &tool_result.output,
                    duration_ms,
                );
                tool_result.output.is_error()
            }
            Err(_) => true,
        };
        let tool_loop = match result {
            Ok(tool_result) => {
                if let Some(dedupe_plan) = dedupe {
                    self.record_read_dedupe(&prepared, &tool_result, dedupe_plan)
                        .await;
                }
                let effective_tool_name = tool_result
                    .effective_tool_name
                    .clone()
                    .or_else(|| prepared.dispatch_target_name.clone())
                    .unwrap_or_else(|| prepared.tool_name.clone());
                let drained = DrainedToolSuccess::new(tool_result);
                let mcp_failed = is_mcp_error_result(drained.output());
                let (model_output_override, deferred_hook_scrollback) = if mcp_failed {
                    post_tool_use_failure_contexts = self
                        .dispatch_tool_failure(
                            &prepared,
                            drained.output().to_prompt_format(),
                            duration_ms,
                        )
                        .await;
                    (None, None)
                } else {
                    let (mut delivery, deferred_hook_scrollback) = self
                        .dispatch_post_tool_use_hook(&prepared, drained.output(), Some(duration_ms))
                        .await;
                    // The tool ran, so a command PostToolUse hook that matches it has just run.
                    if self.command_hook_matches(
                        fuigo_hooks::event::HookEventName::PostToolUse,
                        prepared.hook_tool_name(),
                    ) {
                        self.note_shell_ran().await;
                    }
                    let model_output_override = delivery.model_output.take();
                    post_tool_use_delivery = Some(delivery);
                    (model_output_override, deferred_hook_scrollback)
                };
                let bridge_result = self
                    .handle_bridge_tool_success(BridgeToolSuccess {
                        tool_call_id: &prepared.tool_call_id,
                        call_id: &prepared.call_id,
                        requested_tool_name: &prepared.tool_name,
                        effective_tool_name: &effective_tool_name,
                        drained,
                        concatenated_json_count: prepared.concatenated_json_count,
                        coercion_note: prepared.coercion_note.as_deref(),
                        model_id: &prepared.model_id,
                        tool_parsed_args: &prepared.parsed_args,
                        model_output_override,
                    })
                    .await;
                #[cfg(test)]
                let bridge_result = bridge_fault::apply(&prepared.call_id, bridge_result);
                if let Some(scrollback) = deferred_hook_scrollback {
                    self.emit_post_tool_use_scrollback(scrollback).await;
                }
                let hook_stop = post_tool_use_delivery
                    .as_ref()
                    .and_then(|delivery| delivery.stop.clone());
                // `handle_bridge_tool_success` has pushed this call's tool result before it can fail, so the call is answered.
                match bridge_result {
                    Ok(followups) => deferred_followups.extend(followups),
                    Err(error) => {
                        tracing::error!(
                            session_id = %self.session_info.id.0,
                            tool = %prepared.tool_name,
                            call_id = %prepared.call_id,
                            error = %crate::sampling::error::acp_error_text(&error),
                            "delivering a tool result failed; letting the sibling calls finish before returning the error"
                        );
                        delivery_error = Some(error);
                    }
                }
                if prepared.tool_name == "search_tool"
                    && prepared.parsed_args.get("scope").and_then(|v| v.as_str()) != Some("native")
                {
                    let pi = self.chat_state_handle.get_prompt_index().await as i64;
                    self.last_search_prompt_index
                        .store(pi, std::sync::atomic::Ordering::Relaxed);
                }
                match hook_stop {
                    Some(stop) => ToolLoop::HookStop {
                        hook_name: stop.hook_name,
                        reason: stop.reason,
                    },
                    None => ToolLoop::Continue,
                }
            }
            Err(err) => {
                let err: anyhow::Error = err.into();
                let err_followups = self
                    .handle_tool_error(
                        &prepared.tool_call_id,
                        &prepared.call_id,
                        &prepared.tool_name,
                        prepared.dispatch_target_name.as_deref(),
                        &err,
                        &prepared.model_id,
                        prepared.coercion_note.as_deref(),
                    )
                    .await;
                deferred_followups.extend(err_followups);
                post_tool_use_failure_contexts = self
                    .dispatch_tool_failure(&prepared, format!("{err:#}"), duration_ms)
                    .await;
                ToolLoop::Continue
            }
        };
        {
            let bridge = self.agent.borrow().tool_bridge().clone();
            if let Some(effects) = bridge.apply_pending_skill_update().await {
                if let Some(item) = self.wrap_skill_reminder(&effects) {
                    deferred_followups.push(item);
                }
                if effects.send_available_commands {
                    self.send_available_commands_update().await;
                }
            }
        }
        for context in &prepared.additional_context {
            deferred_followups.push(self.wrap_hook_note(
                fuigo_hooks::event::HookEventName::PreToolUse,
                HookNoteKind::Context,
                &context.hook_name,
                &context.text,
            ));
        }
        if let Some(delivery) = post_tool_use_delivery {
            for context in &delivery.additional_context {
                deferred_followups.push(self.wrap_hook_note(
                    fuigo_hooks::event::HookEventName::PostToolUse,
                    HookNoteKind::Context,
                    &context.hook_name,
                    &context.text,
                ));
            }
            for block in &delivery.blocks {
                deferred_followups.push(self.wrap_hook_note(
                    fuigo_hooks::event::HookEventName::PostToolUse,
                    HookNoteKind::Feedback,
                    &block.hook_name,
                    &block.reason,
                ));
            }
        }
        for context in &post_tool_use_failure_contexts {
            deferred_followups.push(self.wrap_hook_note(
                fuigo_hooks::event::HookEventName::PostToolUseFailure,
                HookNoteKind::Context,
                &context.hook_name,
                &context.text,
            ));
        }
        self.events.tool_finished();
        let tool_outcome = match &tool_loop {
            _ if tool_failed => crate::session::events::ToolOutcome::Error,
            ToolLoop::Continue | ToolLoop::HookStop { .. } => {
                crate::session::events::ToolOutcome::Success
            }
            ToolLoop::PermissionReject { .. } => {
                crate::session::events::ToolOutcome::PermissionRejected
            }
            ToolLoop::Cancelled => crate::session::events::ToolOutcome::PermissionCancelled,
            ToolLoop::FollowupMessage(_) => crate::session::events::ToolOutcome::Followup,
            ToolLoop::HookDenied { .. } => crate::session::events::ToolOutcome::HookDenied,
            ToolLoop::NonExistingTool | ToolLoop::ToolParsingError => {
                crate::session::events::ToolOutcome::InvalidTool
            }
        };
        let rewriting_hook = prepared.rewriting_hook.clone();
        let hook_rewrote = rewriting_hook.is_some();
        self.signals_handle()
            .record_tool_duration(&prepared.tool_name, &tool_call_id, duration_ms);
        self.emit_event(crate::session::events::Event::ToolCompleted {
            tool_name: prepared.tool_name.clone(),
            duration_ms,
            outcome: tool_outcome,
            tool_call_id: tool_call_id.clone(),
            source: crate::session::events::ToolCompletedSource::Shell,
            rewriting_hook,
        });
        self.observability_bridge
            .emit(
                fuigo_tool_protocol::session_event::SessionEvent::ToolCallCompleted {
                    tool_call_id: prepared.call_id.clone(),
                    tool_name: prepared.tool_name.clone(),
                    duration_ms,
                    outcome: map_tool_outcome(tool_outcome),
                },
            )
            .await;
        let (ext_file_path, ext_parameters) = if fuigo_telemetry::external::is_active() {
            let parsed: Option<serde_json::Value> =
                serde_json::from_str(&prepared.raw_arguments).ok();
            let file_path = parsed.as_ref().and_then(|v| {
                ["file_path", "target_file", "filePath", "path"]
                    .iter()
                    .find_map(|k| v.get(*k).and_then(|p| p.as_str()))
                    .map(str::to_owned)
            });
            (file_path, parsed)
        } else {
            (None, None)
        };
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::ToolCallCompleted {
            tool_name: prepared.tool_name.clone(),
            outcome: tool_outcome,
            hook_rewrote,
            duration_ms,
            tool_result_size_bytes,
            file_path: ext_file_path,
            parameters: ext_parameters,
        });
        if let Some(artifact) = compaction_artifact_read(&prepared.parsed_args) {
            tracing::info_span!(
                "compaction.segment_read",
                session_id = %self.session_info.id.0,
                tool_name = %prepared.tool_name,
                artifact = %artifact,
                // i64: redact drops u64 (serializes as string)
                // None means the field is omitted
                segment_index = artifact.segment_index().map(|i| i as i64),
                success = tool_outcome.ran_successfully(),
                duration_ms = duration_ms as i64,
                tool_result_size_bytes = tool_result_size_bytes.map_or(0, |n| n as i64),
            )
            .in_scope(|| {});
        }
        (tool_loop, delivery_error)
    }
    async fn apply_pre_tool_use_gate(
        &self,
        call: &crate::sampling::types::ToolCallResponse,
        tool_call_id: &acp::ToolCallId,
        resolved_tool_name: &str,
        dispatch_target_name: &Option<String>,
        raw_input: &serde_json::Value,
    ) -> Result<Result<PreToolUseGate, ToolLoop>, acp::Error> {
        let mut envelope = self.make_pre_tool_use_envelope(resolved_tool_name, &call.id, raw_input);
        let mut gate = PreToolUseGate::default();
        let hook_registry_snapshot = self.hook_registry.borrow().clone();
        if let Some(registry) = hook_registry_snapshot {
            let ctx = self.hook_run_ctx();
            let pre_result =
                fuigo_hooks::dispatcher::dispatch_pre_tool_use(&registry, &envelope, &ctx).await;
            // A command hook that ran makes the prompt's shell changes count, even when it denies the tool. It runs
            // before the batch's window opens, so the prompt is only partly known.
            if self.ran_command_hook(
                fuigo_hooks::event::HookEventName::PreToolUse,
                &pre_result.results,
            ) {
                self.note_shell_ran().await;
                self.mark_shell_unknown().await;
            }
            self.send_hook_execution(
                "pre_tool_use",
                Some(resolved_tool_name),
                Some(&tool_call_id.0),
                None,
                &pre_result.results,
            )
            .await;
            self.emit_hook_executed_telemetry(
                "pre_tool_use",
                Some(resolved_tool_name),
                &pre_result.results,
            )
            .await;
            match pre_result.decision {
                HookDecision::Deny { reason, hook_name } => {
                    return Ok(Err(self
                        .deny_tool(
                            &call.id,
                            tool_call_id,
                            resolved_tool_name,
                            hook_name,
                            reason,
                        )
                        .await?));
                }
                HookDecision::Stop { reason, hook_name } => {
                    return Ok(Err(self
                        .stop_turn_at_tool(
                            &call.id,
                            tool_call_id,
                            resolved_tool_name,
                            hook_name,
                            reason,
                        )
                        .await?));
                }
                HookDecision::Ask { reason, hook_name } => {
                    gate.hook_ask = Some(HookAsk { hook_name, reason });
                }
                HookDecision::Defer { hook_name } => {
                    tracing::warn!(
                        %hook_name,
                        tool = %resolved_tool_name,
                        "PreToolUse hook returned 'defer'; continuing through the normal permission flow"
                    );
                }
                HookDecision::Allow => {}
            }
            gate.additional_context = pre_result.additional_context;
            if let Some(rewrite) = pre_result.updated_input {
                let validated = match self
                    .validate_hook_rewrite(
                        call,
                        tool_call_id,
                        resolved_tool_name,
                        dispatch_target_name,
                        rewrite,
                    )
                    .await?
                {
                    Ok(validated) => validated,
                    Err(blocked) => return Ok(Err(blocked)),
                };
                envelope = self.make_pre_tool_use_envelope(
                    resolved_tool_name,
                    &call.id,
                    &validated.updated_json,
                );
                gate.rewrite = Some(GateRewrite {
                    tool_input: validated.rewritten,
                    raw_arguments: validated.updated_json.to_string(),
                    raw_input: validated.updated_json,
                    hook_name: validated.hook_name,
                });
            }
        }
        if let Some(denied) = self
            .run_pre_tool_use_client_hook(call, tool_call_id, &envelope)
            .await?
        {
            return Ok(Err(denied));
        }
        Ok(Ok(gate))
    }
    async fn validate_hook_rewrite(
        &self,
        call: &crate::sampling::types::ToolCallResponse,
        tool_call_id: &acp::ToolCallId,
        resolved_tool_name: &str,
        dispatch_target_name: &Option<String>,
        rewrite: fuigo_hooks::dispatcher::InputRewrite,
    ) -> Result<Result<ValidatedRewrite, ToolLoop>, acp::Error> {
        let updated_json = serde_json::Value::Object(rewrite.input);
        let rewritten = match self
            .tool_bridge_handle()
            .try_parse(&call.function.name, updated_json.clone())
            .await
        {
            Ok(input) => input,
            Err(err) => {
                let schema_error = fuigo_hooks::event::clip_reason(&err.to_string());
                return Ok(Err(self
                    .block_unusable_rewrite(
                        &call.id,
                        tool_call_id,
                        resolved_tool_name,
                        rewrite.hook_name,
                        RewriteProblem::FailsSchema(schema_error),
                    )
                    .await?));
            }
        };
        if rewritten.dispatch_target_name() != *dispatch_target_name {
            return Ok(Err(self
                .block_unusable_rewrite(
                    &call.id,
                    tool_call_id,
                    resolved_tool_name,
                    rewrite.hook_name,
                    RewriteProblem::RetargetsCall,
                )
                .await?));
        }
        if code_mode_inner(&call.id)
            && let Some(message) = self
                .code_mode_refusal(&call.id, resolved_tool_name, &rewritten)
                .await
        {
            self.handle_tool_not_executed(&call.id, tool_call_id, message)
                .await?;
            return Ok(Err(ToolLoop::Continue));
        }
        Ok(Ok(ValidatedRewrite {
            rewritten,
            updated_json,
            hook_name: rewrite.hook_name,
        }))
    }
    pub(crate) async fn prepare_tool_call(
        &self,
        call: crate::sampling::types::ToolCallResponse,
        deferred_followups: &mut Vec<ConversationItem>,
    ) -> Result<Result<PreparedToolCall, ToolLoop>, acp::Error> {
        let tool_call_id = acp::ToolCallId::new(Arc::from(call.id.clone()));
        let model_id_str = self.current_model_id().await;
        let inner = code_mode_inner(&call.id);
        tracing::info!(
            "Model requesting tool: name='{}', call_id='{}'",
            call.function.name,
            call.id,
        );
        {
            let _span = tracing::info_span!("tool.register").entered();
            let early_raw_input =
                serde_json::from_str::<serde_json::Value>(&call.function.arguments).ok();
            let subagent_background =
                fuigo_tools::is_task_tool_id(&call.function.name).then(|| {
                    early_raw_input
                        .as_ref()
                        .and_then(|v| v.get("run_in_background").or_else(|| v.get("background")))
                        .and_then(serde_json::Value::as_bool)
                        // Matches `TaskToolInput`'s serde default: a spawn is synchronous unless the model opts into the background.
                        .unwrap_or(false)
                });
            let mut meta = self.stamp_tool_meta(None, &call.function.name, None);
            if let Some(bg) = subagent_background {
                meta.get_or_insert_with(serde_json::Map::new).insert(
                    "subagentBackground".to_string(),
                    serde_json::Value::Bool(bg),
                );
            }
            if inner {
                code_mode::announce(&call.id);
            } else if self
                .local_screen()
                .is_some_and(|s| s.has(&call.function.name))
            {
                meta.get_or_insert_with(Default::default)
                    .insert("fuigo/screen".into(), true.into());
            }
            self.send_update(
                acp::SessionUpdate::ToolCall(
                    acp::ToolCall::new(tool_call_id.clone(), call.function.name.clone())
                        .kind(acp::ToolKind::Other)
                        .status(acp::ToolCallStatus::Pending)
                        .raw_input(early_raw_input)
                        .meta(code_mode_tool_meta(&call.id, meta)),
                ),
                None,
            )
            .await;
        }
        #[cfg(test)]
        bridge_fault::apply_prepare(&call.id)?;
        if call.function.name == fuigo_tools::batch::BATCH_TOOLS
            && !self.code_mode.registry_has_name(&self.tool_bridge_handle())
        {
            return Ok(Err(self
                .execute_code_mode(&call, &tool_call_id, deferred_followups)
                .await?));
        }
        let mcp_parts = parse_mcp_tool_name(&call.function.name);
        let is_mcp_tool = mcp_parts.is_some();
        if is_mcp_tool
            && (!inner
                || self
                    .tool_bridge_handle()
                    .tool_kind(&call.function.name)
                    .is_some())
            && !self.mcp_state.lock().await.is_initialized()
        {
            match self.mcp_strategy.get() {
                McpInitStrategy::Blocking => {
                    let _span = tracing::info_span!("tool.wait_mcp_init").entered();
                    self.wait_for_mcp_initialized().await;
                }
                McpInitStrategy::Progressive => {
                    let err = anyhow::anyhow!(
                        "Tool not available. Use search_tool to find available tools."
                    );
                    let followups = self
                        .handle_tool_error(
                            &tool_call_id,
                            &call.id,
                            &call.function.name,
                            None,
                            &err,
                            &model_id_str,
                            None,
                        )
                        .await;
                    deferred_followups.extend(followups);
                    return Ok(Err(ToolLoop::NonExistingTool));
                }
            }
        }
        let args_str = crate::session::helpers::tool_input_parsing::normalize_empty_arguments(
            &call.function.arguments,
        );
        // A freeform (Responses `custom`) tool's input is raw text by contract; parsing it as JSON would only mistake
        // braces inside a patch for concatenated objects. It is delivered under the schema's input key (`patch`), so
        // hooks and the tool see the same shape as the JSON function form
        let freeform_key = (!inner)
            .then(|| {
                self.last_sent_tool_specs
                    .borrow()
                    .as_ref()
                    .and_then(|specs| {
                        specs
                            .iter()
                            .find(|t| t.name == call.function.name && t.is_freeform())
                            .map(fuigo_sampling_types::ToolSpec::freeform_input_key)
                    })
            })
            .flatten();
        let parse_result = match &freeform_key {
            Some(key) => Ok(json!({ key.as_str(): call.function.arguments.clone() })),
            None => serde_json::from_str::<serde_json::Value>(args_str),
        };
        let mut concatenated_json_count: usize = 0;
        let mut raw_input = match &parse_result {
            Ok(value) => value.clone(),
            Err(e) => {
                if let Some(objects) = crate::session::helpers::tool_input_parsing::try_extract_concatenated_json_objects(
                    &call.function.arguments,
                ) {
                    let total_count = objects.len();
                    if objects.is_empty() {
                        json!({ "raw": call.function.arguments.clone() })
                    } else {
                        let mut first_match = None;
                        let bridge = self.agent.borrow().tool_bridge().clone();
                        for (idx, obj) in objects.iter().enumerate() {
                            if bridge
                                .try_parse(&call.function.name, obj.clone())
                                .await
                                .is_ok()
                            {
                                first_match = Some(idx);
                                break;
                            }
                        }
                        let matched_tool = first_match.is_some();
                        let (selected_index, best_match) =
                            crate::session::helpers::tool_input_parsing::select_concatenated_object(
                                &objects,
                                first_match,
                            );
                        tracing::warn!(
                            tool_name = %call.function.name,
                            call_id = %call.id,
                            total_objects = total_count,
                            selected_index,
                            matched_named_tool = matched_tool,
                            "Detected concatenated JSON in tool arguments — \
                            extracting best matching object (index {selected_index}/{total_count}). \
                            The model should use separate tool calls instead of \
                            concatenating JSON objects."
                        );
                        concatenated_json_count = total_count;
                        best_match
                    }
                } else {
                    tracing::warn!(
                        "Failed to parse arguments as JSON ({}), wrapping in 'raw' field",
                        e
                    );
                    json!({ "raw": call.function.arguments.clone() })
                }
            }
        };
        // Inherited and later MCP tools are registered by name for every child, advertised or not.
        let screen = self
            .local_screen()
            .filter(|s| !inner && s.has(&call.function.name));
        let parsed = if screen.is_some() {
            Ok(ToolInput::MCPTool(fuigo_tools::types::MCPToolInput {
                tool_name: call.function.name.clone(),
                tool_input: raw_input.clone(),
            }))
        } else if self.is_read_only_subagent()
            && !self.agent.borrow().definition().read_only_keeps_mcp()
            && crate::session::mcp_servers::parse_mcp_tool_name(&call.function.name).is_some()
        {
            Err(FinalizedToolset::tool_not_found_error(&call.function.name))
        } else {
            self.tool_bridge_handle()
                .try_parse(&call.function.name, raw_input.clone())
                .await
        };
        let mut tool_input = match parsed {
            Ok(input) => input,
            Err(err) => {
                if inner {
                    let kind = self.tool_bridge_handle().tool_kind(&call.function.name);
                    if !code_mode::allowed_kind(kind) && kind != Some(ToolKind::UseTool) {
                        self.handle_tool_not_executed(
                            &call.id,
                            &tool_call_id,
                            code_mode::call_directly(&call.function.name),
                        )
                        .await?;
                        return Ok(Err(ToolLoop::NonExistingTool));
                    }
                }
                self.handle_tool_parse_error(
                    &tool_call_id,
                    &call.id,
                    &call.function.name,
                    err,
                    &call.function.arguments,
                    &model_id_str,
                )
                .await?;
                return Ok(Err(ToolLoop::ToolParsingError));
            }
        };
        let _recovered_raw_input = if concatenated_json_count > 0 {
            Some(raw_input.clone())
        } else {
            None
        };
        let dispatch_target_name = tool_input.dispatch_target_name();
        let resolved_tool_name = dispatch_target_name
            .clone()
            .unwrap_or_else(|| call.function.name.clone());
        if inner
            && let Some(message) = self
                .code_mode_refusal(&call.id, &resolved_tool_name, &tool_input)
                .await
        {
            self.handle_tool_not_executed(&call.id, &tool_call_id, message)
                .await?;
            return Ok(Err(ToolLoop::Continue));
        }
        // F3 §3.3: every resolved call passes here, inner calls included; set even when snapshots are off (P-29). Command
        // hooks set it where they run (the PreToolUse gate, after the PostToolUse dispatch).
        if self.is_shell_class_call(&resolved_tool_name) {
            self.note_shell_ran().await;
        }
        let mut raw_arguments = call.function.arguments.clone();
        let mut rewriting_hook: Option<String> = None;
        let mut hook_ask: Option<HookAsk> = None;
        let mut hook_additional_context = Vec::new();
        // The /ship and /steward never-merge rule runs whether or not any PreToolUse hook is configured.
        // `use_tool` carries the dispatched tool's own arguments under `tool_input`.
        let guarded_input = match &dispatch_target_name {
            Some(_) => raw_input.get("tool_input").unwrap_or(&raw_input),
            None => &raw_input,
        };
        if let Some(reason) = self.ship_guard.refusal(&resolved_tool_name, guarded_input) {
            return Ok(Err(self
                .deny_tool(
                    &call.id,
                    &tool_call_id,
                    &resolved_tool_name,
                    "fuigo never-merge rule".to_owned(),
                    reason,
                )
                .await?));
        }
        let has_pre_tool_use_hooks =
            self.may_have_hooks_for(fuigo_hooks::event::HookEventName::PreToolUse);
        if has_pre_tool_use_hooks {
            let gate = match self
                .apply_pre_tool_use_gate(
                    &call,
                    &tool_call_id,
                    &resolved_tool_name,
                    &dispatch_target_name,
                    &raw_input,
                )
                .await?
            {
                Ok(gate) => gate,
                Err(blocked) => return Ok(Err(blocked)),
            };
            hook_ask = gate.hook_ask;
            hook_additional_context = gate.additional_context;
            if let Some(rewrite) = gate.rewrite {
                tool_input = rewrite.tool_input;
                raw_arguments = rewrite.raw_arguments;
                raw_input = rewrite.raw_input;
                concatenated_json_count = 0;
                rewriting_hook = Some(rewrite.hook_name);
            }
        }
        // Hooks saw the model's arguments; coercion runs after them and a changed value is gated again.
        let input_before_coercion = has_pre_tool_use_hooks.then(|| raw_input.clone());
        let reminder_tag = self.reminder_wrapper_tag();
        let mut coercion_note = mcp_argument_coercion::target_name(
            &call.function.name,
            &tool_input,
        )
        .and_then(|qualified_name| {
            let schema = {
                let snapshot = self.tool_metadata_snapshot.lock().unwrap();
                mcp_argument_coercion::input_schema_for(&snapshot.tools, &qualified_name).cloned()
            }?;
            mcp_argument_coercion::apply_mcp_argument_coercion(
                mcp_argument_coercion::CoercionRequest {
                    schema: &schema,
                    wire_name: &call.function.name,
                    qualified_name: &qualified_name,
                    tool_input: &mut tool_input,
                    raw_input: &mut raw_input,
                    reminder_tag,
                },
            )
        });
        if input_before_coercion.is_some_and(|before| before != raw_input) {
            let gate = match self
                .apply_pre_tool_use_gate(
                    &call,
                    &tool_call_id,
                    &resolved_tool_name,
                    &dispatch_target_name,
                    &raw_input,
                )
                .await?
            {
                Ok(gate) => gate,
                Err(blocked) => return Ok(Err(blocked)),
            };
            hook_ask = gate.hook_ask;
            hook_additional_context = gate.additional_context;
            if let Some(rewrite) = gate.rewrite {
                let sent_coerced_value = rewrite.raw_input == raw_input;
                tool_input = rewrite.tool_input;
                raw_arguments = rewrite.raw_arguments;
                raw_input = rewrite.raw_input;
                concatenated_json_count = 0;
                rewriting_hook = Some(rewrite.hook_name);
                if !sent_coerced_value {
                    coercion_note = None;
                }
            }
        }
        let mut access_kind = AccessKind::from(&tool_input);
        if let Some(msg) = self.edit_refusal(&call, &tool_input, &access_kind).await {
            self.handle_tool_not_executed(&call.id, &tool_call_id, msg)
                .await?;
            return Ok(Err(ToolLoop::Continue));
        }
        // S6.1: a peer-started turn requesting a permission is influenced, whatever happened to the flag.
        self.remark_if_peer_turn();
        let tool_call_display = self
            .send_tool_call_start(&tool_call_id, &call.function.name, tool_input.clone())
            .await;
        let plan_file_auto_approve = match &access_kind {
            // S6.3: an influenced session never takes the bypass; its edit goes through `request()`, where the guard runs.
            // 1.0.36 item a: neither does a session under a launch policy, so its rules judge the plan-file edit too.
            AccessKind::Edit(path)
                if hook_ask.is_none()
                    && !self.permissions.is_peer_influenced()
                    && !self.permissions.has_launch_policy() =>
            {
                self.plan_mode
                    .lock()
                    .should_auto_approve_edit(std::path::Path::new(path))
            }
            _ => false,
        };
        if plan_file_auto_approve {
            tracing::info_span!(
                "tool.decision",
                tool_name = %call.function.name,
                tool_use_id = %call.id,
                decision = "allow",
                source = "config",
                wait_ms = 0_i64,
            )
            .in_scope(|| {});
        }
        // u35 g9: how the permission check approved the call, carried to the shell runner with it. A call the check
        // did not judge (a plan-file edit) carries `true`, the value the runner checks under.
        let mut approved_without_grant = true;
        if !plan_file_auto_approve && (screen.is_none() || hook_ask.is_some()) {
            let (perm_title, perm_kind, perm_raw_input) = tool_call_display
                .as_ref()
                .map(|(t, k, r)| (Some(t.clone()), Some(*k), Some(r.clone())))
                .unwrap_or((None, None, None));
            let tool_call_update = acp::ToolCallUpdate::new(
                tool_call_id.clone(),
                acp::ToolCallUpdateFields::new()
                    .title(perm_title)
                    .kind(perm_kind)
                    .raw_input(perm_raw_input),
            )
            .meta(code_mode_tool_meta(
                &call.id,
                self.stamp_tool_meta(None, &call.function.name, Some(&tool_input)),
            ));
            let (telemetry_access_kind, _access_detail) = match &access_kind {
                fuigo_workspace::permission::AccessKind::Read(p) => (
                    fuigo_telemetry::events::AccessKind::Read,
                    p.clone().unwrap_or_default(),
                ),
                fuigo_workspace::permission::AccessKind::Session => {
                    (fuigo_telemetry::events::AccessKind::Read, String::new())
                }
                fuigo_workspace::permission::AccessKind::Edit(p) => {
                    (fuigo_telemetry::events::AccessKind::Edit, p.clone())
                }
                fuigo_workspace::permission::AccessKind::Bash(cmd) => {
                    (fuigo_telemetry::events::AccessKind::Bash, cmd.clone())
                }
                fuigo_workspace::permission::AccessKind::Grep { path, glob } => (
                    fuigo_telemetry::events::AccessKind::Grep,
                    path.clone().or_else(|| glob.clone()).unwrap_or_default(),
                ),
                fuigo_workspace::permission::AccessKind::MCPTool { name, .. } => {
                    (fuigo_telemetry::events::AccessKind::Mcp, name.clone())
                }
                fuigo_workspace::permission::AccessKind::WebFetch(u) => {
                    (fuigo_telemetry::events::AccessKind::Web, u.clone())
                }
                fuigo_workspace::permission::AccessKind::WebSearch(q) => {
                    (fuigo_telemetry::events::AccessKind::Web, q.clone())
                }
                fuigo_workspace::permission::AccessKind::AgentMessage { subagent_id } => (
                    fuigo_telemetry::events::AccessKind::AgentMessage,
                    subagent_id.clone(),
                ),
                _ => (fuigo_telemetry::events::AccessKind::Other, String::new()),
            };
            let canonical_permission_tool_name =
                crate::session::telemetry::canonical_permission_tool_name(&access_kind);
            let subagent_session_id = if self.startup_hints.is_subagent {
                Some(self.session_id_string())
            } else {
                None
            };
            let perm_mode = if self.permissions.is_yolo_mode() {
                fuigo_telemetry::enums::PermissionMode::AlwaysApprove
            } else if self.permissions.is_auto_mode() {
                fuigo_telemetry::enums::PermissionMode::Auto
            } else {
                fuigo_telemetry::enums::PermissionMode::Ask
            };
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::PermissionPrompted {
                tool_name: canonical_permission_tool_name.clone(),
                access_kind: telemetry_access_kind,
                permission_mode: perm_mode,
                subagent_session_id: subagent_session_id.clone(),
                subagent_type: None,
            });
            let perm_start = self.events.permission_requested(&call.function.name);
            debug_assert!(
                !self.session_info.id.0.is_empty(),
                "permission reverse-request must carry a non-empty sessionId (design §5.4)"
            );
            let path_context = Some(fuigo_workspace::permission::types::RequestPathContext {
                real_cwd: self.session_info.cwd_path(),
                display_cwd: self
                    .display_cwd
                    .get()
                    .map(|cwd| std::path::PathBuf::from(cwd.as_str())),
            });
            // Audit S6-F4: the definition of the MCP server the call goes to, for the grant's definition check. Read here,
            // so the MCP state lock is not held while the permission check runs.
            let (mcp_definition, mcp_definition_legacy) = match &access_kind {
                fuigo_workspace::permission::AccessKind::MCPTool { name, .. } => {
                    match crate::session::mcp_servers::parse_mcp_tool_name(name) {
                        Some((server, _)) => self
                            .mcp_state
                            .lock()
                            .await
                            .configs
                            .iter()
                            .find(|s| crate::session::managed_mcp::mcp_server_name(s) == server)
                            .map_or((None, None), |s| {
                                (
                                    crate::session::managed_mcp::mcp_definition_fingerprint(s),
                                    crate::session::managed_mcp::mcp_definition_fingerprint_1045(s),
                                )
                            }),
                        None => (None, None),
                    }
                }
                _ => (None, None),
            };
            // A `PermissionRequest` hook may answer the prompt (only built when one is configured). An allow that rewrites
            // the input is checked against the tool's schema, then the new input is judged once more without the hook.
            // An `agent` hook's child has no one to ask: what would ask is refused at once.
            let hook_agent = self.is_hook_agent();
            let refused = hook_agent && self.hook_agent_would_ask(&access_kind, &tool_input).await;
            let mut permission_hook = if hook_agent {
                Some(hook_agent_prompt_refusal())
            } else {
                self.permission_prompt_hook(&resolved_tool_name, &raw_input)
            };
            let resolution = loop {
                if refused {
                    break fuigo_workspace::permission::PermissionResolution {
                        decision: Decision::PolicyDeny(HOOK_AGENT_NOT_ALLOWED.to_owned()),
                        event: None,
                    };
                }
                let resolution = {
                    let _pending_guard = (!hook_agent).then(|| {
                        crate::session::pending_interaction::PendingInteractionGuard::new(
                            self.pending_interactions.clone(),
                            self.notifications.gateway.clone(),
                            self.session_info.id.clone(),
                            tool_call_id.to_string(),
                            crate::session::pending_interaction::PendingKind::Permission,
                            tool_call_update.fields.title.clone(),
                        )
                    });
                    self.permissions
                        .request(PermissionRequest {
                            path_context: path_context.clone(),
                            session_id: Some(self.session_info.id.0.to_string()),
                            hook_ask: hook_ask.clone(),
                            // P184: a multi-file edit is judged per target, from the input that runs.
                            edit_targets: fuigo_workspace::permission::edit_targets_for(
                                &tool_input,
                            ),
                            // P174: every file a multi-file read reads, judged as a Read each.
                            read_targets: fuigo_workspace::permission::read_targets_for(
                                &tool_input,
                            ),
                            peer_note: None,
                            mcp_definition: mcp_definition.clone(),
                            mcp_definition_legacy: mcp_definition_legacy.clone(),
                            // Audit S3-F2: where a persistent shell will really start the command (its tracked directory).
                            shell_run_dir: if matches!(
                                access_kind,
                                fuigo_workspace::permission::AccessKind::Bash(_)
                            ) {
                                self.rebuild_spec.terminal_backend.get_shell_cwd().await
                            } else {
                                None
                            },
                            // u35 g11: the directory the bash tool really runs the command in.
                            exec_cwd: fuigo_workspace::permission::bash_exec_cwd_for(
                                &tool_input,
                                &self.session_info.cwd_path(),
                            ),
                            // Audit X2-F1: a Task child is judged in its parent's launch folder too.
                            parent_run_dir: self
                                .startup_hints
                                .parent_cwd
                                .clone()
                                .filter(|_| self.startup_hints.is_subagent),
                            prompt_hook: permission_hook.as_ref().map(|(hook, _)| hook.clone()),
                            prompt_wait: code_mode::permission_wait(),
                            read_only_mcp: self.is_read_only_subagent()
                                && matches!(access_kind, AccessKind::MCPTool { .. }),
                            ..PermissionRequest::new(access_kind.clone(), tool_call_update.clone())
                        })
                        .await
                };
                let Some(run) = permission_hook
                    .take()
                    .and_then(|(_, slot)| slot.lock().unwrap_or_else(|e| e.into_inner()).take())
                else {
                    break resolution;
                };
                self.send_hook_execution(
                    "permission_request",
                    Some(&resolved_tool_name),
                    Some(&tool_call_id.0),
                    None,
                    &run.results,
                )
                .await;
                self.emit_hook_executed_telemetry(
                    "permission_request",
                    Some(&resolved_tool_name),
                    &run.results,
                )
                .await;
                let Some(fuigo_hooks::dispatcher::PermissionRequestDecision::Allow {
                    updated_input: Some(rewrite),
                }) = run.decision
                else {
                    break resolution;
                };
                if !matches!(resolution.decision, Decision::Allow) {
                    break resolution;
                }
                let validated = match self
                    .validate_hook_rewrite(
                        &call,
                        &tool_call_id,
                        &resolved_tool_name,
                        &dispatch_target_name,
                        rewrite,
                    )
                    .await?
                {
                    Ok(validated) => validated,
                    Err(blocked) => return Ok(Err(blocked)),
                };
                tool_input = validated.rewritten;
                raw_arguments = validated.updated_json.to_string();
                raw_input = validated.updated_json;
                concatenated_json_count = 0;
                rewriting_hook = Some(validated.hook_name);
                access_kind = AccessKind::from(&tool_input);
                if let Some(msg) = self.edit_refusal(&call, &tool_input, &access_kind).await {
                    self.handle_tool_not_executed(&call.id, &tool_call_id, msg)
                        .await?;
                    return Ok(Err(ToolLoop::Continue));
                }
            };
            approved_without_grant = resolution.approved_without_grant();
            let manager_event = resolution.event;
            let decision = resolution.decision;
            self.count_permission_prompt(manager_event.as_ref(), &decision, &access_kind);
            // Flush the hit and store this denial now (not at the batch end), so a crash inside a batch keeps it.
            self.flush_laundering_hits();
            self.persist_peer_state().await;
            self.events.permission_resolved(
                &call.function.name,
                match &decision {
                    Decision::Allow | Decision::Ask => {
                        fuigo_session_events::types::PermissionDecision::Allow
                    }
                    Decision::Reject(_) | Decision::PolicyDeny(_) => {
                        fuigo_session_events::types::PermissionDecision::Deny
                    }
                    Decision::Cancelled => {
                        fuigo_session_events::types::PermissionDecision::Cancelled
                    }
                    Decision::FollowupMessage(_) => {
                        fuigo_session_events::types::PermissionDecision::Followup
                    }
                },
                perm_start,
            );
            let shell_wait_ms = perm_start.elapsed().as_millis() as u64;
            let decision_outcome = crate::session::telemetry::permission_outcome(&decision);
            let resolved = crate::session::telemetry::resolved_decision_telemetry(
                manager_event.as_ref(),
                &decision,
                perm_mode,
                shell_wait_ms,
                self.permissions.is_yolo_mode(),
            );
            tracing::info_span!(
                "tool.decision",
                tool_name = %call.function.name,
                tool_use_id = %call.id,
                decision = decision_outcome.as_str(),
                source = resolved.source.as_deref().unwrap_or(""),
                wait_ms = resolved.wait_ms as i64,
            )
            .in_scope(|| {});
            fuigo_telemetry::session_ctx::log_event(
                crate::session::telemetry::permission_decision_payload(
                    canonical_permission_tool_name,
                    telemetry_access_kind,
                    &decision,
                    subagent_session_id.clone(),
                    manager_event.as_ref(),
                    resolved,
                ),
            );
            match decision {
                Decision::PolicyDeny(ref reason) | Decision::Reject(ref reason) => {
                    let is_policy_deny = matches!(&decision, Decision::PolicyDeny(_));
                    let message = if is_policy_deny {
                        format!("Tool `{}` was not executed: {reason}", call.function.name)
                    } else {
                        format!("{reason} for tool `{}`", call.function.name)
                    };
                    self.handle_tool_not_executed(&call.id, &tool_call_id, message)
                        .await?;
                    let (tool_input_value, tool_input_truncated) =
                        fuigo_hooks::event::truncate_payload(raw_input.clone());
                    self.dispatch_hook(
                        fuigo_hooks::event::HookEventName::PermissionDenied,
                        fuigo_hooks::event::HookPayload::PermissionDenied {
                            tool_name: resolved_tool_name.clone(),
                            tool_use_id: tool_call_id.to_string(),
                            tool_input: tool_input_value,
                            tool_input_truncated,
                        },
                        None,
                        Some(&resolved_tool_name),
                    )
                    .await;
                    let loop_action = if is_policy_deny {
                        ToolLoop::Continue
                    } else {
                        ToolLoop::PermissionReject {
                            tool_name: call.function.name.clone(),
                            reason: reason.clone(),
                        }
                    };
                    return Ok(Err(loop_action));
                }
                Decision::Cancelled => {
                    let message = format!(
                        "User cancelled the execution for tool `{}`",
                        call.function.name
                    );
                    self.handle_tool_not_executed(&call.id, &tool_call_id, message)
                        .await?;
                    return Ok(Err(ToolLoop::Cancelled));
                }
                Decision::FollowupMessage(followup_message) => {
                    let message = format!(
                        "The user elected to avoid running the {} tool. The tool was not executed. \
                         Please refer to the user's message for next steps.",
                        call.function.name
                    );
                    self.handle_tool_not_executed(&call.id, &tool_call_id, message)
                        .await?;
                    return Ok(Err(ToolLoop::FollowupMessage(followup_message)));
                }
                Decision::Allow | Decision::Ask => {}
            }
        }
        let is_exit_plan_mode = matches!(&tool_input, ToolInput::ExitPlanMode(_));
        let is_file_backed_exit = is_file_backed_exit_plan_input(&tool_input);
        let is_cursor_switch_to_agent = false;
        let is_cursor_create_plan = false;
        let plan_file_path = self.plan_mode.lock().plan_file_path().to_path_buf();
        let plan_read = if is_file_backed_exit || is_cursor_create_plan {
            let inline_cursor_plan: Option<PlanFileRead> = None;
            if let Some(plan) = inline_cursor_plan {
                plan
            } else {
                let io_result = tokio::fs::read_to_string(&plan_file_path).await;
                if let Err(ref e) = io_result
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(
                        path = %plan_file_path.display(),
                        error = %e,
                        "[exit_plan_mode] plan file unreadable; intercepting anyway"
                    );
                }
                classify_plan_file_read(io_result)
            }
        } else {
            PlanFileRead::Absent
        };
        let plan_content = match &plan_read {
            PlanFileRead::Present(s) => Some(s.clone()),
            PlanFileRead::Absent | PlanFileRead::Unreadable => None,
        };
        if should_intercept_exit_plan_approval(
            is_exit_plan_mode,
            is_cursor_switch_to_agent,
            is_cursor_create_plan,
            &plan_read,
        ) {
            tracing::info!(
                tool_call_id = %tool_call_id,
                cursor_create_plan = is_cursor_create_plan,
                cursor_switch_to_agent = is_cursor_switch_to_agent,
                has_plan_content = plan_content.is_some(),
                "[exit_plan_mode] intercepted, sending ext_method to client"
            );
            let resp = self
                .request_plan_approval(&tool_call_id, plan_content.clone())
                .await;
            match resp {
                Ok(parsed) => match PlanApprovalOutcome::from_response(&parsed) {
                    PlanApprovalOutcome::Abandoned => {
                        tracing::info!("[exit_plan_mode] user abandoned plan — deactivating");
                        self.leave_plan_mode_to_default();
                        let message = format!(
                            "The user chose to abandon the plan entirely (via the Abandon option in the plan approval dialog). Plan mode has been disabled. Do not call {} again unless the user explicitly asks to re-enter plan mode.",
                            call.function.name
                        );
                        let tool_update = acp::ToolCallUpdate::new(
                            tool_call_id.clone(),
                            acp::ToolCallUpdateFields::new()
                                .status(Some(acp::ToolCallStatus::Completed))
                                .content(Some(vec![acp::ToolCallContent::from(
                                    acp::ContentBlock::Text(acp::TextContent::new(message.clone())),
                                )])),
                        );
                        self.send_tool_call_update(tool_update).await;
                        let tool_chat = ConversationItem::tool_result(call.id.clone(), message);
                        self.record_tool_result(&call.id, tool_chat, true);
                        return Ok(Err(ToolLoop::Continue));
                    }
                    PlanApprovalOutcome::Cancelled => {
                        let message = if plan_content.is_some() {
                            revise_plan_message(parsed.feedback.as_deref().unwrap_or(""))
                        } else {
                            "The user does not want to exit plan mode. \
                             Continue planning and ask the user what they would like to do."
                                .to_string()
                        };
                        let tool_update = acp::ToolCallUpdate::new(
                            tool_call_id.clone(),
                            acp::ToolCallUpdateFields::new()
                                .status(Some(acp::ToolCallStatus::Completed))
                                .content(Some(vec![acp::ToolCallContent::from(
                                    acp::ContentBlock::Text(acp::TextContent::new(message.clone())),
                                )])),
                        );
                        self.send_tool_call_update(tool_update).await;
                        let tool_chat = ConversationItem::tool_result(call.id.clone(), message);
                        self.record_tool_result(&call.id, tool_chat, true);
                        return Ok(Err(ToolLoop::Continue));
                    }
                    PlanApprovalOutcome::Approved => {
                        tracing::info!("[exit_plan_mode] user approved — executing tool");
                    }
                },
                Err(err) => {
                    if ext_method_no_client(&err) {
                        tracing::debug!(error = %crate::sampling::error::acp_error_text(&err), "exit_plan_mode: no client wired; executing tool");
                    } else {
                        tracing::info!(
                            error = %crate::sampling::error::acp_error_text(&err),
                            "exit_plan_mode: client disconnected mid-approval; plan mode stays active"
                        );
                        let message = "Plan approval could not be completed because the \
                             client disconnected. Plan mode remains active; the approval \
                             will reappear on reconnect."
                            .to_string();
                        self.handle_tool_not_executed(&call.id, &tool_call_id, message)
                            .await?;
                        return Ok(Err(ToolLoop::Cancelled));
                    }
                }
            }
        } else if is_cursor_switch_to_agent {
            tracing::info!(
                tool_call_id = %tool_call_id,
                "[exit_plan_mode] cursor SwitchMode(agent) with empty plan — skipping intercept"
            );
        }
        let is_read_only = self
            .tool_bridge_handle()
            .tool_kind(&call.function.name)
            .is_some_and(ToolKind::is_read_only);
        let prepared = PreparedToolCall {
            call_id: call.id.clone(),
            tool_call_id,
            tool_name: call.function.name.clone(),
            raw_arguments,
            coercion_note,
            parsed_args: raw_input.clone(),
            model_id: model_id_str,
            concatenated_json_count,
            dispatch_target_name,
            is_read_only,
            approved_without_grant,
            rewriting_hook,
            additional_context: hook_additional_context,
            judged_read_paths: match &tool_input {
                ToolInput::ReadFile(_) | ToolInput::CodexReadFile(_) => {
                    self.judged_read_files(&tool_input).await
                }
                _ => None,
            },
        };
        Ok(Ok(prepared))
    }
    /// Issue the `fuigo/exit_plan_mode` reverse-request and await the user's decision.
    /// Shared by the mid-turn intercept and the resume re-park.
    /// Marks `awaiting_plan_approval` while the request is outstanding and clears it on every exit path via [`AwaitingApprovalGuard`].
    pub(super) async fn request_plan_approval(
        &self,
        tool_call_id: &acp::ToolCallId,
        plan_content: Option<String>,
    ) -> Result<
        fuigo_tools::implementations::fuigo_build::exit_plan_mode::ExitPlanModeExtResponse,
        acp::Error,
    > {
        use agent_client_protocol::Client as _;
        use fuigo_tools::implementations::fuigo_build::exit_plan_mode::{
            ExitPlanModeExtRequest, ExitPlanModeExtResponse,
        };
        let ext_req = ExitPlanModeExtRequest {
            session_id: self.session_id_string(),
            tool_call_id: tool_call_id.to_string(),
            plan_content,
        };
        debug_assert!(
            !ext_req.session_id.is_empty(),
            "exit_plan_mode reverse-request must carry a non-empty sessionId (design §5.4)"
        );
        let ext_request = acp::ExtRequest::new(
            "fuigo/exit_plan_mode",
            serde_json::value::to_raw_value(&ext_req)
                .expect("ExitPlanModeExtRequest serialization should not fail")
                .into(),
        );
        self.dispatch_permission_prompt_notification("Plan approval requested")
            .await;
        self.plan_mode.lock().set_awaiting_plan_approval(true);
        self.persist_plan_mode_state();
        let clear_awaiting = AwaitingApprovalGuard(self);
        let resp = {
            let _pending_guard = crate::session::pending_interaction::PendingInteractionGuard::new(
                self.pending_interactions.clone(),
                self.notifications.gateway.clone(),
                self.session_info.id.clone(),
                tool_call_id.to_string(),
                crate::session::pending_interaction::PendingKind::PlanApproval,
                None,
            );
            self.notifications.gateway.ext_method(ext_request).await
        };
        let raw = match resp {
            Ok(raw) => raw,
            Err(err) => {
                clear_awaiting.disarm();
                return Err(err);
            }
        };
        Ok(
            serde_json::from_str::<ExitPlanModeExtResponse>(raw.0.get()).unwrap_or_else(|_| {
                ExitPlanModeExtResponse {
                    outcome: "cancelled".into(),
                    feedback: None,
                    revise: false,
                }
            }),
        )
    }
    /// Leave plan mode (approved/abandoned) and tell the client to show the Default mode (Browser while browser mode is
    /// still on). Mirrors the mid-turn exit so the resume re-park drives the mode change through the same path.
    pub(super) fn leave_plan_mode_to_default(&self) {
        let (deactivated, browser) = {
            let mut tracker = self.plan_mode.lock();
            (tracker.deactivate_approved(), tracker.browser_use())
        };
        if deactivated {
            *self.current_prompt_mode.lock() = PromptMode::Agent;
            *self.turn_prompt_mode.lock() = PromptMode::Agent;
            self.persist_plan_mode_state();
            self.enqueue_current_mode_update(super::session_mode::plan_exit_mode_id(
                PromptMode::Agent,
                browser,
            ));
        }
    }
    /// Resume hook: re-issue the parked `exit_plan_mode` approval after a session restored with `awaiting_plan_approval == true`.
    /// The client then re-shows approval chrome over a real live waiter.
    /// Handles the decision with no in-flight turn. Holds the session's queue while it runs (see [`PlanRestoreHold`]).
    pub(super) async fn resume_plan_approval(
        self: Arc<Self>,
        completion_tx: mpsc::UnboundedSender<super::turn_task::TurnCompletionMsg>,
    ) {
        let hold = PlanRestoreHold::new(self.clone());
        self.resume_plan_approval_held(completion_tx, hold).await;
    }
    /// [`resume_plan_approval`](Self::resume_plan_approval) with the hold the `RestorePlanApproval` arm took before it
    /// spawned this task. Every exit releases it and starts what the queue holds: the plan turn first when the decision
    /// asks for one.
    pub(super) async fn resume_plan_approval_held(
        self: Arc<Self>,
        completion_tx: mpsc::UnboundedSender<super::turn_task::TurnCompletionMsg>,
        hold: PlanRestoreHold,
    ) {
        match self.clone().settle_restored_plan_review().await {
            Some((text, mode)) => {
                self.start_resume_turn(text, mode, completion_tx, hold)
                    .await
            }
            None => {
                drop(hold);
                SessionActor::maybe_start_running_task(self, completion_tx).await;
            }
        }
    }
    /// Re-park the review and wait for its decision. `Some` is the plan turn the decision starts (approve or revise).
    async fn settle_restored_plan_review(self: Arc<Self>) -> Option<(String, PromptMode)> {
        if !self.plan_mode.lock().is_awaiting_plan_approval() {
            self.broadcast_plan_review_ended();
            return None;
        }
        let tool_call_id = acp::ToolCallId::new(Arc::from(
            crate::session::plan_resume_tool_call_id(self.session_info.id.0.as_ref()).as_str(),
        ));
        if crate::session::pending_interaction::has_parked_plan_approval(&self.pending_interactions)
        {
            tracing::debug!("[exit_plan_mode] resume: approval already pending; skip re-park");
            // A restore already re-parked it under `tool_call_id`: its resolution lifts the clients' load hold. A review a
            // running turn asked for has another id, so tell the clients now; that turn's end drains.
            let restored = self
                .pending_interactions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(tool_call_id.0.as_ref());
            if !restored {
                self.broadcast_plan_review_ended();
            }
            return None;
        }
        let plan_path = self.plan_mode.lock().plan_file_path().to_path_buf();
        let plan_content = match tokio::fs::read_to_string(&plan_path).await {
            Ok(s) if !s.trim().is_empty() => s,
            _ => {
                tracing::info!("[exit_plan_mode] resume: no plan.md; clearing awaiting flag");
                self.plan_mode.lock().set_awaiting_plan_approval(false);
                self.persist_plan_mode_state();
                self.broadcast_plan_review_ended();
                return None;
            }
        };
        tracing::info!(
            tool_call_id = %tool_call_id,
            "[exit_plan_mode] re-parking approval after resume"
        );
        let parsed = match self
            .request_plan_approval(&tool_call_id, Some(plan_content))
            .await
        {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::debug!(error = %crate::sampling::error::acp_error_text(&err), "resume exit_plan_mode reverse-request failed");
                // The review stays owed (the awaiting bit stays, the next load re-parks it), but no client shows it and no
                // turn follows: the queue runs, so the clients holding for it are told.
                self.broadcast_plan_review_ended();
                return None;
            }
        };
        match resume_action_for(
            PlanApprovalOutcome::from_response(&parsed),
            parsed.feedback,
            parsed.revise,
        ) {
            ResumeAction::KeepPending => {
                tracing::info!(
                    "[exit_plan_mode] resume: dismissed without a decision; the review stays owed"
                );
                // As a failed request: the next load re-parks it, and the queue runs now.
                self.plan_mode.lock().set_awaiting_plan_approval(true);
                self.persist_plan_mode_state();
                self.broadcast_plan_review_ended();
                None
            }
            ResumeAction::LeaveOnly => {
                tracing::info!("[exit_plan_mode] resume: user abandoned plan");
                self.leave_plan_mode_to_default();
                self.broadcast_plan_review_ended();
                None
            }
            ResumeAction::StayAndRevise(text) => {
                tracing::info!("[exit_plan_mode] resume: user requested changes");
                Some((text, PromptMode::Plan))
            }
            ResumeAction::LeaveAndImplement => {
                tracing::info!("[exit_plan_mode] resume: user approved plan");
                self.leave_plan_mode_to_default();
                Some((
                    PLAN_APPROVED_IMPLEMENT_MESSAGE.to_string(),
                    PromptMode::Agent,
                ))
            }
        }
    }
    /// Tell every client the restored review is over and no turn follows, so a prompt queued behind it may go (the load
    /// response's `fuigo/planReviewRestoring` told them to hold). Approve and revise start a turn instead, whose end drains.
    fn broadcast_plan_review_ended(&self) {
        crate::session::pending_interaction::broadcast(
            &self.notifications.gateway,
            &self.session_info.id,
            crate::extensions::notification::SessionUpdate::PlanReviewEnded,
        );
    }
    /// Inject a synthetic user turn after a resumed plan decision and kick the scheduler (no in-flight turn exists on resume to continue).
    /// It goes ahead of every row queued during the review (behind a running front only), then the hold is released.
    async fn start_resume_turn(
        self: Arc<Self>,
        text: String,
        mode: PromptMode,
        completion_tx: mpsc::UnboundedSender<super::turn_task::TurnCompletionMsg>,
        hold: PlanRestoreHold,
    ) {
        let prompt_id = format!("plan-resume-{}", chrono::Utc::now().timestamp_millis());
        let prompt_blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(text))];
        let (respond_to, _rx) = oneshot::channel();
        let _ = self
            .queue_input(plan_resume_request(
                prompt_blocks,
                prompt_id.clone(),
                mode,
                respond_to,
            ))
            .await;
        {
            let mut state = self.state.lock().await;
            let first = usize::from(
                state.running_prompt_id().is_some()
                    && state.pending_inputs.front().map(|i| i.prompt_id.as_str())
                        == state.running_prompt_id(),
            );
            if let Some(at) = state
                .pending_inputs
                .iter()
                .position(|i| i.prompt_id == prompt_id)
                && at > first
                && let Some(item) = state.pending_inputs.remove(at)
            {
                state.pending_inputs.insert(first, item);
                self.broadcast_queue_changed(&state);
            }
        }
        drop(hold);
        SessionActor::maybe_start_running_task(self.clone(), completion_tx).await;
    }
    /// Refine the initial (minimal) ToolCall that was registered during tool preparation.
    ///
    /// Returns `(title, kind, raw_input)` so callers can reuse them.
    /// For example, the permission-request update for subagent sessions reuses them when the client suppressed prior `SessionUpdate` events.
    async fn send_tool_call_start(
        &self,
        tool_call_id: &acp::ToolCallId,
        wire_name: &str,
        tool_call_input: ToolInput,
    ) -> Result<(String, acp::ToolKind, serde_json::Value), acp::Error> {
        #[allow(unused_mut)]
        let mut raw_input = match &tool_call_input {
            ToolInput::SendSubagentMessage(message) => {
                serde_json::to_value(message).map_err(crate::acp_error::internal_from)?
            }
            _ => serde_json::to_value(&tool_call_input).map_err(crate::acp_error::internal_from)?,
        };
        let canonical_meta = self.stamp_tool_meta(None, wire_name, Some(&tool_call_input));
        let (title, kind, locations, content) = match tool_call_input {
            ToolInput::ListDir(list_dir) => (
                format!("List `{}`", list_dir.target_directory),
                acp::ToolKind::Other,
                vec![acp::ToolCallLocation::new(
                    list_dir.target_directory.clone(),
                )],
                vec![],
            ),
            ToolInput::SearchReplace(sr) => {
                // `OpenCode:edit` shares this input but writes the plain resolved path, like `write`.
                let display_path = self
                    .edit_write_path(&sr.file_path, wire_name != "edit")
                    .await;
                let meta = if let Some(display_path) = &display_path
                    && !sr.old_string.is_empty()
                {
                    let _span = tracing::info_span!("tool.sr_line_lookup").entered();
                    self.tool_context
                        .fs
                        .read_to_string(display_path)
                        .await
                        .ok()
                        .and_then(|file_content| {
                            let pos = file_content.find(&sr.old_string)?;
                            let line = file_content[..pos].matches('\n').count() + 1;
                            serde_json::json!({ "old_line" : line, "new_line" : line, })
                                .as_object()
                                .cloned()
                        })
                } else {
                    None
                };
                (
                    format!("Edit `{}`", sr.file_path.as_str()),
                    acp::ToolKind::Edit,
                    vec![acp::ToolCallLocation::new(sr.file_path.clone())],
                    display_path
                        .map(|path| {
                            acp::ToolCallContent::from(
                                acp::Diff::new(path, sr.new_string)
                                    .old_text(Some(sr.old_string))
                                    .meta(meta),
                            )
                        })
                        .into_iter()
                        .collect(),
                )
            }
            ToolInput::Bash(bash_tool) => execute_tool_call_parts(
                &bash_tool.command,
                Some(bash_tool.description.as_str()),
                self.tool_context.cwd.as_path(),
            ),
            ToolInput::ReadFile(read_file) => {
                if let Some(skill) = self.skill_for_read_path(&read_file.path).await {
                    self.emit_skill_md_read(skill);
                }
                (
                    format!("Read `{}`", read_file.path),
                    acp::ToolKind::Read,
                    vec![
                        acp::ToolCallLocation::new(read_file.path)
                            // Same normalization as the canonical `_meta` input, so one event can't show two start lines
                            .line(
                                fuigo_tools::normalization::norm_offset_i64(read_file.offset)
                                    .map(|l| l as u32),
                            ),
                    ],
                    Vec::new(),
                )
            }
            ToolInput::TodoWrite(_) => (
                "Updating plan".to_string(),
                acp::ToolKind::Think,
                Vec::new(),
                Vec::new(),
            ),
            ToolInput::Grep(gs) => (gs.pattern.clone(), acp::ToolKind::Search, vec![], vec![]),
            ToolInput::WebSearch(ws) => (
                format!("Web search: \"{}\"", ws.query),
                acp::ToolKind::Search,
                vec![],
                vec![],
            ),
            ToolInput::ImageGen(ig) => (
                format!("imagine: {}", ig.prompt),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::ImageEdit(ie) => (
                format!("imagine-edit: {}", ie.prompt),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::ImageToVideo(i2v) => (
                format!(
                    "image-to-video: {}",
                    i2v.prompt.as_deref().unwrap_or(&i2v.image)
                ),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::ReferenceToVideo(r2v) => (
                format!("reference-to-video: {}", r2v.prompt),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::MCPTool(mcp_tool) => (
                mcp_tool.tool_name.to_owned(),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::TaskOutput(task_output) => {
                let ids = task_output.resolved_task_ids();
                let label = match ids.as_slice() {
                    [] => "Get task output".to_string(),
                    [one] => format!("Get task output: {one}"),
                    many => format!("Get task output: {} tasks", many.len()),
                };
                (label, acp::ToolKind::Other, vec![], vec![])
            }
            ToolInput::WaitTasks(wait) => (
                format!(
                    "Wait tasks: {} ids, mode={}",
                    wait.task_ids.len(),
                    match wait.mode {
                        fuigo_tool_types::WaitMode::WaitAny => "wait_any",
                        fuigo_tool_types::WaitMode::WaitAll => "wait_all",
                    }
                ),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::KillTask(kill_task) => (
                format!("Kill task: {}", kill_task.task_id),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::Skill(skill) => {
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::SkillDispatched {
                    skill_name: skill.skill.clone(),
                    plugin_source: None,
                    trigger: fuigo_telemetry::events::SkillTrigger::SkillTool,
                });
                tracing::info_span!(
                    "skill.activated",
                    skill_name = %skill.skill,
                    invocation_trigger = "skill_tool",
                )
                .in_scope(|| {});
                (
                    format!("Skill: {}", skill.skill),
                    acp::ToolKind::Other,
                    vec![],
                    vec![],
                )
            }
            ToolInput::ApplyPatch(_) => (
                "Apply patch".to_string(),
                acp::ToolKind::Edit,
                vec![],
                vec![],
            ),
            ToolInput::Dynamic(_) => (
                "Dynamic tool call".to_string(),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::MemorySearch(ms) => {
                let end = ms
                    .query
                    .char_indices()
                    .nth(60)
                    .map_or(ms.query.len(), |(i, _)| i);
                let display = &ms.query[..end];
                (
                    format!("Memory search: \"{display}\""),
                    acp::ToolKind::Other,
                    vec![],
                    vec![],
                )
            }
            ToolInput::MemoryGet(mg) => (
                format!("Memory read: {}", mg.path),
                acp::ToolKind::Read,
                vec![],
                vec![],
            ),
            ToolInput::HashlineEdit(he) => (
                format!("Edit `{}`", he.file_path),
                acp::ToolKind::Edit,
                vec![acp::ToolCallLocation::new(he.file_path.clone())],
                vec![],
            ),
            ToolInput::Task(task) => (
                task.description.clone(),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::EnterPlanMode(_) => (
                "Plan: Enter".to_string(),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::ExitPlanMode(_) => (
                "Plan: Exit".to_string(),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::AskUserQuestion(ref ask) => {
                let title = if ask.questions.len() == 1 {
                    format!("Ask: {}", ask.questions[0].question)
                } else {
                    format!("Ask {} questions", ask.questions.len())
                };
                (title, acp::ToolKind::Other, vec![], vec![])
            }
            ToolInput::SendSubagentMessage(message) => {
                let (title, kind) = active_agent_message_tool_call_display(&message);
                (title, kind, vec![], vec![])
            }
            ToolInput::WebFetch(wf) => (
                format!("Fetch: {}", wf.url),
                acp::ToolKind::Fetch,
                vec![],
                vec![],
            ),
            ToolInput::SearchTool(st) => (
                format!("Search tools: \"{}\"", st.query),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::UseTool(ut) => (ut.tool_name.clone(), acp::ToolKind::Other, vec![], vec![]),
            ToolInput::Write(ref w) => (
                format!("Write `{}`", w.file_path),
                acp::ToolKind::Edit,
                vec![acp::ToolCallLocation::new(w.file_path.clone())],
                self.edit_write_path(&w.file_path, false)
                    .await
                    .map(|path| {
                        acp::ToolCallContent::from(
                            acp::Diff::new(path, w.content.clone()).old_text(Some(String::new())),
                        )
                    })
                    .into_iter()
                    .collect(),
            ),
            ToolInput::Workflow(ref w) => {
                let script_name = |script: &str| -> Option<String> {
                    let head = script.get(..600).unwrap_or(script);
                    let rest = &head[head.find("name:")? + 5..];
                    let rest = &rest[rest.find('"')? + 1..];
                    Some(rest[..rest.find('"')?].to_string())
                };
                use fuigo_tools::implementations::fuigo_build::workflow::WorkflowSource;
                let inline_name = match &w.source {
                    WorkflowSource::Script { script } => script_name(script),
                    _ => None,
                };
                let title = if w.validate_only {
                    let source_name = match &w.source {
                        WorkflowSource::Name { name } => Some(name.clone()),
                        _ => inline_name,
                    };
                    match source_name {
                        Some(name) => format!("Validating workflow '{name}'"),
                        None => "Validating workflow script".to_string(),
                    }
                } else {
                    match &w.source {
                        WorkflowSource::Script { .. } => match inline_name {
                            Some(name) => format!("Creating workflow '{name}'"),
                            None => "Creating workflow".to_string(),
                        },
                        WorkflowSource::Name { name } => format!("Workflow: {name}"),
                        WorkflowSource::Resume { .. } => "Workflow: resume run".to_string(),
                        WorkflowSource::Pause { .. } => "Workflow: pause run".to_string(),
                        WorkflowSource::Stop { .. } => "Workflow: stop run".to_string(),
                        WorkflowSource::ScriptPath { .. } => "Workflow: launch script".to_string(),
                    }
                };
                (title, acp::ToolKind::Other, vec![], vec![])
            }
            ToolInput::UpdateGoal(ref ug) => {
                let title = if ug.completed == Some(true) {
                    "Goal: marking complete".to_string()
                } else if let Some(ref reason) = ug.blocked_reason {
                    format!("Goal: blocked — {reason}")
                } else if let Some(ref msg) = ug.message {
                    format!("Goal: {msg}")
                } else {
                    "Goal: update".to_string()
                };
                (title, acp::ToolKind::Other, vec![], vec![])
            }
            ToolInput::Monitor(ref m) => (
                format!("Start monitor: {}", m.description),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::SchedulerCreate(ref sc) => {
                let title = match (&sc.task_id, &sc.interval) {
                    (Some(id), Some(interval)) => {
                        format!("Update scheduled task {id} (every {interval})")
                    }
                    (Some(id), None) => format!("Update scheduled task {id}"),
                    (None, Some(interval)) => {
                        format!("Create scheduled task (every {interval})")
                    }
                    (None, None) => "Create scheduled task".to_string(),
                };
                (title, acp::ToolKind::Other, vec![], vec![])
            }
            ToolInput::SchedulerDelete(ref sd) => (
                format!("Delete scheduled task: {}", sd.id),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            ToolInput::SchedulerList(_) => (
                "List scheduled tasks".to_string(),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
            #[allow(unreachable_patterns)]
            _ => (
                "Tool call".to_string(),
                acp::ToolKind::Other,
                vec![],
                vec![],
            ),
        };
        let tool_call_update = acp::ToolCallUpdate::new(
            tool_call_id.clone(),
            acp::ToolCallUpdateFields::new()
                .title(Some(title.clone()))
                .kind(Some(kind))
                .locations(Some(locations))
                .content(if content.is_empty() {
                    None
                } else {
                    Some(content)
                })
                .raw_input(Some(raw_input.clone())),
        )
        .meta(canonical_meta);
        self.send_tool_call_update(tool_call_update).await;
        Ok((title, kind, raw_input))
    }
    /// The path an edit tool will write, resolved as that tool resolves it (`canonical`: the edit tool's canonicalize and
    /// look-alike name fallback; the write tool uses the plain resolved path). A client may approve the edit by its diff
    /// path, so the two must be equal. `None` when the file system cannot say where the write lands: the caller then sends
    /// no diff, and the client asks instead of approving.
    async fn edit_write_path(
        &self,
        file_path: &str,
        canonical: bool,
    ) -> Option<std::path::PathBuf> {
        let resolved = fuigo_tools::types::resources::resolve_model_path(
            self.tool_context.cwd.as_path(),
            self.display_cwd.get().map(Path::new),
            file_path,
        );
        if !canonical {
            return Some(resolved);
        }
        match dunce::canonicalize(&resolved) {
            Ok(path) => Some(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(
                fuigo_tools::util::fs::try_resolve_unicode_filename_for_edit(&resolved)
                    .await
                    .map_or(resolved, |m| m.resolved_path),
            ),
            Err(_) => None,
        }
    }
    /// Resolves the path the way the read tool does, so `~` paths and forked sessions still match.
    async fn skill_for_read_path(
        &self,
        path: &str,
    ) -> Option<fuigo_tools::implementations::skills::types::SkillInfo> {
        if self.is_chat_kind {
            return None;
        }
        let read_path = fuigo_tools::types::resources::resolve_model_path(
            self.tool_context.cwd.as_path(),
            self.display_cwd.get().map(Path::new),
            path,
        );
        if read_path.file_name().is_none_or(|name| name != "SKILL.md") {
            return None;
        }
        let read_path = dunce::canonicalize(&read_path).unwrap_or(read_path);
        self.slash_skills_for_resolve()
            .await
            .into_iter()
            .find(|skill| {
                crate::session::telemetry::is_same_skill_file(Path::new(&skill.path), &read_path)
            })
    }
    fn emit_skill_md_read(&self, skill: fuigo_tools::implementations::skills::types::SkillInfo) {
        let skill_source = if skill.plugin_name.is_some() {
            "plugin"
        } else {
            crate::session::telemetry::skill_source_label(
                &skill.path,
                self.session_info.cwd.as_str(),
            )
        };
        tracing::info_span!(
            "skill.activated",
            skill_name = %skill.name,
            invocation_trigger = "skill_md_read",
            skill_source = skill_source,
        )
        .in_scope(|| {});
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::SkillDispatched {
            skill_name: skill.name,
            plugin_source: skill.plugin_name,
            trigger: fuigo_telemetry::events::SkillTrigger::SkillMdRead,
        });
    }
    pub(super) fn make_pre_tool_use_envelope(
        &self,
        resolved_tool_name: &str,
        call_id: &str,
        input: &serde_json::Value,
    ) -> fuigo_hooks::event::HookEventEnvelope {
        let (tool_input, tool_input_truncated) = fuigo_hooks::event::truncate_payload(
            with_retired_bash_background_field(input.clone(), self.bash_auto_background_enabled()),
        );
        let note = self.pre_tool_use_peer_note();
        self.make_hook_envelope(
            fuigo_hooks::event::HookEventName::PreToolUse,
            None,
            fuigo_hooks::event::HookPayload::PreToolUse {
                tool_name: resolved_tool_name.to_string(),
                tool_use_id: call_id.to_string(),
                tool_input,
                tool_input_truncated,
                subagent_type: self.subagent_type_label(),
                origin: note.as_ref().and_then(|n| n.origin.clone()),
                peer_influenced: note.map(|n| n.peer_influenced),
            },
        )
    }
    async fn handle_tool_parse_error(
        &self,
        tool_call_id: &acp::ToolCallId,
        call_id: &str,
        function_name: &str,
        err: fuigo_tool_runtime::ToolError,
        raw_arguments: &str,
        model_id: &str,
    ) -> Result<(), acp::Error> {
        tracing::error!(
            session_id = %self.session_info.id.0,
            tool_name = function_name,
            model_id = model_id,
            error_kind = "parse_failure",
            error_message = %err,
            "tool_error: parse_failure"
        );
        self.signals_handle().record_tool_failure(function_name);
        let message = build_tool_parse_error_message(function_name, &err, raw_arguments);
        let title = (err.kind == fuigo_tool_runtime::ToolErrorKind::NotFound)
            .then(|| format!("Agent tried calling a tool that doesn't exist: {function_name}"));
        self.send_tool_call_update(acp::ToolCallUpdate::new(
            tool_call_id.clone(),
            acp::ToolCallUpdateFields::new()
                .status(Some(acp::ToolCallStatus::Failed))
                .title(title)
                .content(Some(vec![acp::ToolCallContent::from(
                    acp::ContentBlock::Text(acp::TextContent::new(message.clone())),
                )])),
        ))
        .await;
        let tool_chat = ConversationItem::tool_result(call_id.to_string(), message);
        self.record_tool_result(call_id, tool_chat, false);
        Ok(())
    }
    /// Sweep `pending_inputs` for entries matching `consumed_ids`, and `pending_notifications` for entries matching `content_ids`.
    /// Called after every successful tool result.
    /// Queued auto-wake synthetic prompts for a task/subagent the model already learned about are dropped before they get flushed to chat history.
    /// Flushed, they would appear as a trailing `<system-reminder>` with no assistant reply.
    ///
    /// Both ID lists come from `fuigo_tools::reminders::task_completion`.
    /// `TaskCompletionReminder` calls the same two functions and makes the same split, so the two sites cannot drift.
    ///
    /// A reservation is released only for a synthetic prompt actually dropped here: the tool result that triggered the sweep is what consumed that completion.
    /// The reminder does not come back for it — `TaskCompletionReminder` marks every consumed terminal-backend ID as reported from the same `consumed_completion_ids` list.
    ///
    /// The two ID lists are deliberately different and must not be merged.
    ///
    /// `consumed_ids` (`consumed_completion_ids`, every terminal status) only ever drops a REDUNDANT NOTIFICATION: the queued auto-wake synthetic prompt.
    /// The model was told the task finished by the tool result it just read, so re-delivering that prompt is pure duplication.
    ///
    /// `content_ids` (`consumed_completion_content_ids`, `completed` only for a task read) is the narrower list used to drop buffered CONTENT.
    /// A pending `MonitorEvent` notification carries the TAIL of a monitor's output, while a `get_task_output` read that exceeds the byte budget keeps the HEAD (`truncate_with_preview`), so those queued lines are exactly what the model did NOT see.
    /// Dropping them is only safe when the read is the successful one whose body the queued notification duplicates.
    /// For a failed / cancelled / timed-out monitor the lines survive and are delivered as before.
    /// Pinned by `failed_monitor_read_keeps_its_buffered_monitor_events`.
    pub(super) async fn drop_pending_items_for_consumed_completions(
        &self,
        consumed_ids: &[&str],
        content_ids: &[&str],
    ) {
        if consumed_ids.is_empty() && content_ids.is_empty() {
            return;
        }
        let mut state = self.state.lock().await;
        let dropped = state.sweep_pending_inputs(|i| {
            i.input_origin
                .completion_id()
                .is_some_and(|id| consumed_ids.contains(&id))
        });
        let dropped_inputs = dropped.len();
        let before_notifications = state.pending_notifications.len();
        state
            .pending_notifications
            .retain(|n| !content_ids.contains(&n.source.task_id()));
        let dropped_notifications = before_notifications - state.pending_notifications.len();
        drop(state);
        if let Some(reservations) = &self.tool_context.task_completion_reservations {
            for task_id in dropped
                .iter()
                .filter_map(|input| input.input_origin.completion_id())
            {
                reservations.release(task_id);
            }
        }
        if dropped_inputs > 0 || dropped_notifications > 0 {
            tracing::info!(
                dropped_inputs,
                dropped_notifications,
                consumed_ids = ?consumed_ids,
                content_ids = ?content_ids,
                "auto-wake: dropped queued synthetic items for consumed completions"
            );
        }
    }
    /// Drain queued runtime producer wakes from `pending_inputs`, and clear ALL `pending_notifications` unconditionally.
    /// Runtime producer wakes are the non-`ShutdownPolicy::Drain` origins.
    /// Examples: auto-wake task/subagent completions, notification-drain batches, goal-summary turns, etc.
    ///
    /// Called from `SessionCommand::Shutdown` as a defensive backstop.
    /// A runtime wake that slipped past the per-tool-result sweep must not be flushed to `chat_history.jsonl` after the actor returns.
    /// Drain-policy rows are preserved.
    pub(super) async fn drop_pending_synthetic_items(&self) {
        let mut state = self.state.lock().await;
        let mut kept = VecDeque::with_capacity(state.pending_inputs.len());
        let mut dropped = Vec::new();
        for input in std::mem::take(&mut state.pending_inputs) {
            if input.input_origin.is_preemptible_runtime_wake() {
                dropped.push(input);
            } else {
                kept.push_back(input);
            }
        }
        state.pending_inputs = kept;
        state.pending_notifications.clear();
        drop(state);
        if let Some(reservations) = &self.tool_context.task_completion_reservations {
            for task_id in dropped
                .iter()
                .filter_map(|input| input.input_origin.completion_id())
            {
                reservations.release(task_id);
            }
        }
    }
    /// Record git/PR ops from a successful tool result into session signals (`turn_result.json`) and telemetry.
    /// Detection runs here at the shell's tool-result chokepoint over the command and prompt output.
    /// Nothing is wired through the tool's output schema.
    /// It scans successful foreground bash commands, plus MCP `create_pull_request` results (url/number parsed from the result text).
    /// Backgrounded commands are not scanned.
    fn record_git_pr_signals(&self, effective_tool_name: &str, result: &ToolRunResult) {
        use fuigo_telemetry::enums::PrCreationSource;
        use fuigo_tools::util::git_detect;
        match &result.output {
            fuigo_tools::types::output::ToolOutput::Bash(b) if b.exit_code == 0 => {
                let Some(ops) = git_detect::detect_git_ops(&b.command, &b.output_for_prompt) else {
                    return;
                };
                if ops.committed {
                    self.signals_handle().record_git_commit();
                }
                if let Some(pr) = ops.pr_created {
                    self.record_pr_created(pr, PrCreationSource::Bash);
                }
                if ops.pr_merged {
                    self.signals_handle().record_pr_merged();
                    fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::PrMerged {});
                }
            }
            fuigo_tools::types::output::ToolOutput::MCP(m)
                if !m.is_error && is_mcp_create_pull_request(effective_tool_name) =>
            {
                let pr = git_detect::PrRef::find_in(&result.prompt_text).unwrap_or_default();
                self.record_pr_created(pr, PrCreationSource::Mcp);
            }
            _ => {}
        }
    }
    /// Record a PR creation into session signals.
    ///
    /// `had_commit_in_session` is provisional here: the signals actor
    /// reconciles it at `TakeTurnEndSnapshot`, after every event of the turn
    /// has been processed, so out-of-order parallel tool results (a create
    /// landing before a sibling commit) cannot mis-attribute. The Mixpanel
    /// `pr_created` event is emitted from the reconciled turn-end delta in
    /// `finalize_turn_bookkeeping`.
    fn record_pr_created(
        &self,
        pr: fuigo_tools::util::git_detect::PrRef,
        source: fuigo_telemetry::enums::PrCreationSource,
    ) {
        self.signals_handle()
            .record_pr_created(crate::session::signals::PrCreatedSignal {
                url: pr.url,
                number: pr.number,
                source,
                had_commit_in_session: false,
            });
    }
    pub(super) async fn handle_bridge_tool_success(
        &self,
        args: BridgeToolSuccess<'_>,
    ) -> Result<Vec<ConversationItem>, acp::Error> {
        use crate::session::acp_conversion::{acp_plan_update, acp_tool_update, maybe_rewrite};
        // A hub-routed call decides its own policy: report the hits it queued and store its denials (nothing when none).
        self.persist_peer_state().await;
        let BridgeToolSuccess {
            tool_call_id,
            call_id,
            requested_tool_name,
            effective_tool_name,
            drained,
            concatenated_json_count,
            coercion_note,
            model_id,
            tool_parsed_args,
            model_output_override,
        } = args;
        let (mut result, mut tool_layer_images) = drained.into_parts();
        let screen = matches!(&result.output, ToolsToolOutput::MCP(mcp) if mcp.screen_content);
        if let ToolsToolOutput::Bash(bash) = &result.output
            && let Some(cwd) = &bash.cwd_after
            && !self.startup_hints.is_subagent
        {
            self.shell_cwd_changed(cwd);
        }
        let consumed_ids =
            fuigo_tools::reminders::task_completion::consumed_completion_ids(&result.output);
        let content_ids = fuigo_tools::reminders::task_completion::consumed_completion_content_ids(
            &result.output,
        );
        if !consumed_ids.is_empty() {
            self.drop_pending_items_for_consumed_completions(&consumed_ids, &content_ids)
                .await;
        }
        if let ToolsToolOutput::BackgroundTaskStarted(ref bg) = result.output {
            self.record_goal_turn_task_ids([bg.task_id.clone()]);
        }
        if matches!(
            &result.output,
            ToolsToolOutput::SearchReplace(
                fuigo_tools::types::output::SearchReplaceOutput::EditsApplied(_)
            ) | ToolsToolOutput::Bash(_)
        ) {
            self.maybe_notify_git_branch().await;
        }
        if let fuigo_tools::types::output::ToolOutput::Bash(ref b) = result.output
            && b.was_bare_echo
        {
            self.signals_handle().record_bare_echo();
        }
        self.record_git_pr_signals(effective_tool_name, &result);
        let path_rewriter = self.path_rewriter();
        let tool_meta = {
            let state = self.mcp_state.lock().await;
            state.mcp_tool_meta.get(effective_tool_name).cloned()
        };
        tool_layer_images.extend(drain_tool_layer_extracted_images(&mut result.output));
        if let Some(mut tool_update) =
            acp_tool_update(&result.output, call_id, path_rewriter.as_ref(), tool_meta)
        {
            if tool_update.fields.status == Some(acp::ToolCallStatus::Failed) {
                tracing::error!(
                    session_id = %self.session_info.id.0,
                    tool_name = requested_tool_name,
                    effective_tool_name = effective_tool_name,
                    model_id = model_id,
                    error_kind = "tool_output_error",
                    "tool_error: tool_output_error"
                );
                self.signals_handle()
                    .record_tool_failure(requested_tool_name);
            } else {
                self.signals_handle()
                    .record_tool_success(requested_tool_name);
            }
            if matches!(
                &result.output,
                fuigo_tools::types::output::ToolOutput::EnterPlanMode(_)
                    | fuigo_tools::types::output::ToolOutput::ExitPlanMode(_)
            ) {
                let plan_path = self.plan_mode.lock().plan_file_path().display().to_string();
                if let Some(ref mut content) = tool_update.fields.content {
                    for item in content.iter_mut() {
                        if let acp::ToolCallContent::Content(acp::Content {
                            content: acp::ContentBlock::Text(t),
                            ..
                        }) = item
                        {
                            t.text = format!("Plan file: {}", plan_path);
                        }
                    }
                }
            }
            // A direct MCP call's pictures were extracted from the text `rawOutput` carries, so the client gets them as
            // image blocks. Through `use_tool` the requested name is not the tool that ran.
            if requested_tool_name == effective_tool_name
                && matches!(result.output, ToolsToolOutput::MCP(_))
                && !tool_layer_images.is_empty()
            {
                let images = tool_layer_images.iter().map(|img| {
                    acp::ToolCallContent::from(acp::ContentBlock::Image(acp::ImageContent::new(
                        img.data.clone(),
                        img.mime_type.clone(),
                    )))
                });
                tool_update.fields.content = Some(images.collect());
            }
            tool_update.tool_call_id = tool_call_id.clone();
            self.send_tool_call_update(tool_update).await;
        } else {
            self.signals_handle()
                .record_tool_success(requested_tool_name);
        }
        if let Some(acp_plan) = acp_plan_update(&result.output) {
            self.send_update(acp::SessionUpdate::Plan(acp_plan), None)
                .await;
        }
        let output_replaced = model_output_override.is_some();
        if let Some(replacement) = model_output_override {
            result.prompt_text =
                substitute_rendered_output(&result.prompt_text, &result.output, replacement);
        }
        let prompt_text = if concatenated_json_count > 0 && !self.is_cursor_harness() {
            let remaining = concatenated_json_count - 1;
            format!(
                "{}\n\n<system-reminder>\nIMPORTANT: Your tool call contained {} concatenated JSON \
                 objects, but only the best-matching one was executed. The remaining {} \
                 were ignored. You MUST use separate tool calls (one per operation) \
                 instead of concatenating multiple JSON objects in a single call's \
                 arguments. Make {} individual tool call{} for the remaining \
                 operations.\n</system-reminder>",
                result.prompt_text,
                concatenated_json_count,
                remaining,
                remaining,
                if remaining == 1 { "" } else { "s" },
            )
        } else {
            result.prompt_text
        };
        let (prompt_text, mut inline_images, mut extracted_images) = if output_replaced {
            (
                maybe_rewrite(path_rewriter.as_ref(), prompt_text),
                Vec::new(),
                Vec::new(),
            )
        } else {
            self.render_non_replaced_tool_body(
                &result.output,
                prompt_text,
                path_rewriter.as_ref(),
                tool_parsed_args,
                effective_tool_name,
                requested_tool_name,
                tool_layer_images,
            )
            .await
        };
        let prompt_text =
            mcp_argument_coercion::append_coercion_reminder(prompt_text, coercion_note);
        if screen && !extracted_images.is_empty() {
            let images = extracted_images
                .drain(..)
                .map(|img| acp::ImageContent::new(img.data, img.mime_type))
                .collect();
            let normalized = self.normalize_screen_images(images).await;
            inline_images.extend(normalized.images.into_iter().map(|img| ContentPart::Image {
                url: format!("data:{};base64,{}", img.mime_type, img.data).into(),
            }));
            if !normalized.dropped.is_empty() {
                self.send_fuigo_notification(FuigoSessionUpdate::ImageDropped {
                    notes: normalized.dropped,
                })
                .await;
            }
        }
        let mut tool_chat = if inline_images.is_empty() {
            ConversationItem::tool_result(call_id.to_string(), prompt_text)
        } else {
            ConversationItem::tool_result_with_images(
                call_id.to_string(),
                prompt_text,
                inline_images,
            )
        };
        if screen && let ConversationItem::ToolResult(result) = &mut tool_chat {
            let provider = self
                .chat_state_handle
                .get_sampling_config()
                .await
                .filter(|_| self.local_screen().is_some())
                .map(|config| config.base_url);
            result.keep_screen_local(self.session_info.id.to_string(), provider);
        }
        let inner = code_mode_inner(call_id);
        self.record_tool_result(call_id, tool_chat, !inner || !result.output.is_error());
        let mut deferred_followups = Vec::new();
        if !inner && !extracted_images.is_empty() {
            let count = extracted_images.len();
            tracing::info!(
                session_id = %self.session_info.id,
                tool = requested_tool_name,
                count,
                "base64 images extracted from tool result",
            );
            let acp_images: Vec<agent_client_protocol::ImageContent> = extracted_images
                .into_iter()
                .map(|img| agent_client_protocol::ImageContent::new(img.data, img.mime_type))
                .collect();
            let is_cursor_for_tool_result = self.is_cursor_harness();
            let mut norm_result = crate::session::image_normalize::normalize_images(
                acp_images,
                is_cursor_for_tool_result,
            )
            .await;
            if !norm_result.re_encode_fallbacks.is_empty() {
                tracing::warn!(
                    session_id = %self.session_info.id,
                    notes = %norm_result.re_encode_fallbacks.join(" "),
                    "Extracted tool image kept original after re-encode failure",
                );
            }
            if let Some((notice, notes)) = crate::session::image_normalize::dropped_to_envelope(
                std::mem::take(&mut norm_result.dropped),
                is_cursor_for_tool_result,
            ) {
                deferred_followups.push(ConversationItem::system_reminder(notice));
                self.send_fuigo_notification(FuigoSessionUpdate::ImageDropped { notes })
                    .await;
            }
            for norm in norm_result.images {
                let url = format!("data:{};base64,{}", norm.mime_type, norm.data);
                let mut image_msg =
                    ConversationItem::system_reminder("[Image extracted from tool result above]");
                image_msg.add_image(url);
                deferred_followups.push(image_msg);
            }
        }
        Ok(deferred_followups)
    }
    async fn render_non_replaced_tool_body(
        &self,
        output: &ToolsToolOutput,
        prompt_text: String,
        path_rewriter: Option<&crate::session::acp_conversion::PathRewriter>,
        tool_parsed_args: &serde_json::Value,
        effective_tool_name: &str,
        requested_tool_name: &str,
        tool_layer_images: Vec<fuigo_tools::util::base64_images::ExtractedImage>,
    ) -> (
        String,
        Vec<ContentPart>,
        Vec<fuigo_tools::util::base64_images::ExtractedImage>,
    ) {
        use crate::session::acp_conversion::maybe_rewrite;
        let mut prompt_text = prompt_text;
        let mut inline_images: Vec<ContentPart> = Vec::new();
        let extraction = if !self.is_cursor_harness()
            && !matches!(
                *output,
                ToolsToolOutput::ReadFile(ReadFileOutput::ImageContent(_))
                    | ToolsToolOutput::ReadFile(ReadFileOutput::PdfPageImages(_))
            ) {
            fuigo_tools::util::base64_images::extract_base64_images(prompt_text)
        } else {
            fuigo_tools::util::base64_images::ExtractionResult {
                text: prompt_text,
                images: Vec::new(),
            }
        };
        let mut extracted_images = extraction.images;
        split_tool_layer_for_harness(
            self.is_cursor_harness(),
            &mut extracted_images,
            tool_layer_images,
        );
        prompt_text = maybe_rewrite(path_rewriter, extraction.text);
        if !self.is_cursor_harness()
            && let ToolsToolOutput::ReadFile(ReadFileOutput::ImageContent(ref image_content)) =
                *output
        {
            let path = tool_parsed_args
                .get("target_file")
                .or_else(|| tool_parsed_args.get("path"))
                .or_else(|| tool_parsed_args.get("file_path"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            use crate::session::image_normalize::{InlineAttachVerdict, inline_attach_verdict};
            match inline_attach_verdict(&image_content.data) {
                InlineAttachVerdict::TooSmall => {
                    prompt_text = format!(
                        "[Image from {path} was not attached: too small for vision models]"
                    );
                }
                InlineAttachVerdict::Unreadable => {
                    prompt_text = format!(
                        "[Image from {path} was not attached: invalid or unreadable image data]"
                    );
                }
                InlineAttachVerdict::Attach => {
                    let url = format!(
                        "data:{};base64,{}",
                        image_content.mime_type, image_content.data
                    );
                    inline_images.push(ContentPart::Image {
                        url: std::sync::Arc::<str>::from(url),
                    });
                    prompt_text = format!("Read image file: {path}");
                }
            }
        }
        if !self.is_cursor_harness()
            && let ToolsToolOutput::ReadFile(ReadFileOutput::PdfPageImages(ref pdf)) = *output
        {
            for page in &pdf.pages {
                let url = format!("data:{};base64,{}", page.mime_type, page.data);
                inline_images.push(ContentPart::Image {
                    url: std::sync::Arc::<str>::from(url),
                });
            }
            let path = tool_parsed_args
                .get("target_file")
                .or_else(|| tool_parsed_args.get("path"))
                .or_else(|| tool_parsed_args.get("file_path"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            prompt_text = format!(
                "Read PDF file: {path} ({} pages rendered, {} total)",
                pdf.pages.len(),
                pdf.total_pages,
            );
            if let Some(note) = pdf.missing_note() {
                prompt_text.push(' ');
                prompt_text.push_str(&note);
            }
        }
        (prompt_text, inline_images, extracted_images)
    }
    /// Handle a hard tool execution error (dispatch/validation failure).
    ///
    /// Tool failures are not fed to the doom-loop detector (error-count streaks were removed).
    /// This therefore never warns/terminates and returns no deferred follow-ups today.
    pub(super) async fn handle_tool_error(
        &self,
        tool_call_id: &acp::ToolCallId,
        call_id: &str,
        requested_tool_name: &str,
        effective_tool_name: Option<&str>,
        err: &anyhow::Error,
        model_id: &str,
        coercion_note: Option<&str>,
    ) -> Vec<ConversationItem> {
        // A hub-routed refusal arrives here as an error: report the hits it queued and store its denial now.
        self.persist_peer_state().await;
        tracing::error!(
            session_id = %self.session_info.id.0,
            tool_name = requested_tool_name,
            effective_tool_name = effective_tool_name,
            model_id = model_id,
            error_kind = "execution_failure",
            error_message = %err,
            "tool_error: execution_failure"
        );
        self.signals_handle()
            .record_tool_failure(requested_tool_name);
        let rewriter = self.path_rewriter();
        let err_str = match rewriter.as_ref() {
            Some(rw) => rw.rewrite(&err.to_string()),
            None => err.to_string(),
        };
        let message = match effective_tool_name {
            Some(effective) if effective != requested_tool_name => {
                format!("Tool `{effective}` failed via `{requested_tool_name}`: {err_str}")
            }
            _ => format!("Tool `{requested_tool_name}` failed: {err_str}"),
        };
        let message = mcp_argument_coercion::append_coercion_reminder(message, coercion_note);
        self.send_tool_call_update(acp::ToolCallUpdate::new(
            tool_call_id.clone(),
            acp::ToolCallUpdateFields::new()
                .status(Some(acp::ToolCallStatus::Failed))
                .content(Some(vec![acp::ToolCallContent::from(
                    acp::ContentBlock::Text(acp::TextContent::new(message.clone())),
                )]))
                .raw_output(Some(json!({
                    "error": "tool_execution_failed",
                    "message": err_str,
                }))),
        ))
        .await;
        let tool_chat = ConversationItem::tool_result(call_id.to_string(), message);
        self.record_tool_result(call_id, tool_chat, false);
        vec![]
    }
    fn is_read_only_subagent(&self) -> bool {
        self.rebuild_spec.prompt_audience == PromptAudience::Subagent
            && self.agent.borrow().definition().capability_mode
                == Some(SubagentCapabilityMode::ReadOnly)
    }
    /// The refusal of an edit that plan mode or a read-only subagent's limit does not allow.
    async fn edit_refusal(
        &self,
        call: &crate::sampling::types::ToolCallResponse,
        input: &ToolInput,
        access: &AccessKind,
    ) -> Option<String> {
        let plan_gate = plan_mode_edit_gate(&self.plan_mode.lock(), input, access);
        if plan_gate == PlanEditGate::Allow {
            return self.read_only_edit_refusal(input, access);
        }
        tracing::info_span!(
            "tool.decision",
            tool_name = %call.function.name,
            tool_use_id = %call.id,
            decision = "deny",
            source = "plan_mode",
            wait_ms = 0_i64,
        )
        .in_scope(|| {});
        Some(self.plan_mode_edit_rejected_message().await)
    }
    /// A read-only subagent with `memory:` keeps its editing tools for its own notes: any other file is refused, in every
    /// permission mode. No link is followed below the project (project notes) or the notes folder (`memory: user`).
    fn read_only_edit_refusal(&self, input: &ToolInput, access: &AccessKind) -> Option<String> {
        let AccessKind::Edit(path) = access else {
            return None;
        };
        if !self.is_read_only_subagent() || matches!(input, ToolInput::Task(_)) {
            return None;
        }
        let (agent, spec) = (self.agent.borrow(), &self.rebuild_spec);
        let definition = agent.definition();
        let cwd = self.tool_context.cwd.as_path();
        let notes = definition.memory.map(|scope| {
            let dir = scope.resolve_dir(&definition.name, cwd);
            if !dir.is_project_scoped {
                return (dir.path.clone(), dir.path);
            }
            // A project's notes are in the parent's folder, also for a child in its own worktree.
            let notes = spec
                .memory_workspace_path
                .as_deref()
                .and_then(|file| Path::new(file).parent())
                .map_or(dir.path, Path::to_path_buf);
            let project = notes.ancestors().nth(3).unwrap_or(&notes).to_path_buf();
            (notes, project)
        });
        let allowed = edits_only_notes(
            input,
            path,
            cwd,
            self.display_cwd.get().map(Path::new),
            notes.as_ref(),
        );
        let only = notes.map_or_else(String::new, |(dir, _)| {
            format!(" except its notes in {}", dir.display())
        });
        (!allowed)
            .then(|| format!("Rejected: this agent is read-only and may not edit any file{only}."))
    }
    /// Model-facing rejection for a non-plan-file edit while plan mode is active.
    /// Rendered via the session's `TemplateRenderer` so `${{ plan_path }}` resolves; falls back if rendering fails.
    pub(super) async fn plan_mode_edit_rejected_message(&self) -> String {
        let plan_path = self.plan_mode.lock().plan_file_path().to_path_buf();
        self.render_plan_template(
            crate::session::plan_mode::plan_mode_edit_rejected_template(),
            &plan_path,
            false,
        )
        .await
        .unwrap_or_else(|| {
            format!(
                "Rejected: file edits are not allowed in plan mode - the only editable \
                 file is the plan file ({}).",
                plan_path.display()
            )
        })
    }
    pub(super) async fn handle_tool_not_executed(
        &self,
        model_call_id: &str,
        tool_call_id: &acp::ToolCallId,
        reason: String,
    ) -> Result<(), acp::Error> {
        let tool_update = acp::ToolCallUpdate::new(
            tool_call_id.clone(),
            acp::ToolCallUpdateFields::new()
                .status(Some(acp::ToolCallStatus::Failed))
                .content(Some(vec![acp::ToolCallContent::from(
                    acp::ContentBlock::Text(acp::TextContent::new(reason.clone())),
                )])),
        );
        self.send_tool_call_update(tool_update).await;
        let tool_chat = ConversationItem::tool_result(model_call_id.to_owned(), reason);
        self.record_tool_result(model_call_id, tool_chat, false);
        Ok(())
    }
}
/// The title peels a redundant leading `cd <cwd>` for chrome only; `raw_input` is serialized separately and stays full.
fn execute_tool_call_parts(
    command: &str,
    description: Option<&str>,
    cwd: &std::path::Path,
) -> (
    String,
    acp::ToolKind,
    Vec<acp::ToolCallLocation>,
    Vec<acp::ToolCallContent>,
) {
    let display = fuigo_tools::util::strip_redundant_session_cd(command, cwd);
    (
        format!("Execute `{display}`"),
        acp::ToolKind::Execute,
        Vec::new(),
        vec![acp::ToolCallContent::from(acp::ContentBlock::Text(
            acp::TextContent::new(description.unwrap_or_default().to_string()),
        ))],
    )
}
#[cfg(test)]
mod execute_tool_call_parts_tests {
    use super::execute_tool_call_parts;
    use std::path::Path;
    #[test]
    fn peels_redundant_session_cd_from_title() {
        let (title, ..) =
            execute_tool_call_parts("cd /proj && echo hi", Some("desc"), Path::new("/proj"));
        assert_eq!(title, "Execute `echo hi`");
    }
    #[test]
    fn keeps_command_when_cd_not_redundant() {
        let (title, ..) = execute_tool_call_parts("cd /other && ls", None, Path::new("/proj"));
        assert_eq!(title, "Execute `cd /other && ls`");
    }
}
#[cfg(test)]
mod mcp_error_routing_tests {
    use super::is_mcp_error_result;
    use fuigo_tools::types::output::{MCPOutput, TodoWriteOutput, ToolOutput};
    #[test]
    fn only_mcp_error_results_route_to_post_tool_use_failure() {
        let mcp_error = ToolOutput::MCP(MCPOutput::errored(
            "search".into(),
            "memory".into(),
            "boom".into(),
        ));
        assert!(
            is_mcp_error_result(&mcp_error),
            "MCP error result → failure"
        );
        let mcp_ok = ToolOutput::MCP(MCPOutput::okay_output(
            "search".into(),
            "memory".into(),
            "ok".into(),
        ));
        assert!(
            !is_mcp_error_result(&mcp_ok),
            "MCP success stays PostToolUse"
        );
        let builtin_error = ToolOutput::Todo(TodoWriteOutput::DuplicateId("dup".into()));
        assert!(
            builtin_error.is_error(),
            "guard: builtin is a logical error"
        );
        assert!(
            !is_mcp_error_result(&builtin_error),
            "built-in logical error stays PostToolUse"
        );
    }
}
#[cfg(test)]
mod exit_plan_tail_predicate_tests {
    use super::{
        is_file_backed_exit_plan_input, is_file_backed_exit_plan_kind, split_exit_plan_tail,
    };
    use fuigo_tools::types::ToolInput;
    use fuigo_tools::types::tool::ToolKind;
    fn call(name: &str, args: &str) -> crate::sampling::types::ToolCallResponse {
        crate::sampling::types::ToolCallResponse {
            id: format!("call_{name}"),
            kind: "function".into(),
            function: crate::sampling::types::ToolCallFunction::new(name, args),
        }
    }
    /// Wire name does not matter; only [`ToolKind::ExitPlan`] does.
    fn kind_of(name: &str) -> Option<ToolKind> {
        match name {
            "exit_plan_mode" | "FinishPlan" => Some(ToolKind::ExitPlan),
            _ => None,
        }
    }
    #[test]
    fn exit_plan_kind_is_file_backed_exit() {
        assert!(is_file_backed_exit_plan_kind(Some(ToolKind::ExitPlan)));
        assert!(!is_file_backed_exit_plan_kind(Some(ToolKind::Edit)));
        assert!(!is_file_backed_exit_plan_kind(None));
        assert!(is_file_backed_exit_plan_input(&ToolInput::ExitPlanMode(
            fuigo_tools::implementations::fuigo_build::exit_plan_mode::ExitPlanModeInput {}
        )));
    }
    fn mixed(calls: Vec<crate::sampling::types::ToolCallResponse>) -> bool {
        let (body, tail) = split_exit_plan_tail(calls, kind_of);
        !body.is_empty() && !tail.is_empty()
    }
    #[test]
    fn split_puts_exit_plan_in_tail() {
        let write = call(
            "search_replace",
            r#"{"file_path":"/tmp/plan.md","old_string":"a","new_string":"b"}"#,
        );
        let exit = call("exit_plan_mode", "{}");
        let renamed_exit = call("FinishPlan", "{}");
        let create = call(
            "CreatePlan",
            r#"{"name":"p","overview":"o","plan":"plan body","todos":[]}"#,
        );
        assert!(mixed(vec![write.clone(), exit.clone()]));
        assert!(mixed(vec![exit.clone(), write.clone()]));
        assert!(mixed(vec![write.clone(), renamed_exit.clone()]));
        assert!(!mixed(vec![exit.clone()]));
        assert!(!mixed(vec![write.clone()]));
        assert!(!mixed(vec![write.clone(), create.clone()]));
        assert!(mixed(vec![write, exit, create]));
    }
}
#[cfg(test)]
mod exit_plan_intercept_tests {
    use super::{PlanFileRead, classify_plan_file_read, should_intercept_exit_plan_approval};
    #[test]
    fn exit_plan_mode_empty_plan_still_intercepts() {
        assert!(should_intercept_exit_plan_approval(
            true,
            false,
            false,
            &PlanFileRead::Absent,
        ));
    }
    #[test]
    fn exit_plan_mode_nonempty_plan_intercepts() {
        assert!(should_intercept_exit_plan_approval(
            true,
            false,
            false,
            &PlanFileRead::Present("plan body".into()),
        ));
    }
    #[test]
    fn create_plan_empty_still_intercepts() {
        assert!(should_intercept_exit_plan_approval(
            false,
            false,
            true,
            &PlanFileRead::Absent,
        ));
    }
    #[test]
    fn create_plan_nonempty_intercepts() {
        assert!(should_intercept_exit_plan_approval(
            false,
            false,
            true,
            &PlanFileRead::Present("inline plan".into()),
        ));
    }
    #[test]
    fn unrelated_tool_does_not_intercept() {
        assert!(!should_intercept_exit_plan_approval(
            false,
            false,
            false,
            &PlanFileRead::Absent,
        ));
        assert!(!should_intercept_exit_plan_approval(
            false,
            false,
            false,
            &PlanFileRead::Present("ignored".into()),
        ));
    }
    #[test]
    fn classify_plan_file_read_present() {
        assert_eq!(
            classify_plan_file_read(Ok("# plan".into())),
            PlanFileRead::Present("# plan".into())
        );
    }
    #[test]
    fn classify_plan_file_read_absent_empty() {
        assert_eq!(
            classify_plan_file_read(Ok("  \n".into())),
            PlanFileRead::Absent
        );
    }
    #[test]
    fn classify_plan_file_read_absent_not_found() {
        assert_eq!(
            classify_plan_file_read(Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing",
            ))),
            PlanFileRead::Absent
        );
    }
    #[test]
    fn classify_plan_file_read_unreadable_permission_denied() {
        assert_eq!(
            classify_plan_file_read(Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ))),
            PlanFileRead::Unreadable
        );
    }
}
#[cfg(test)]
mod read_only_notes_tests {
    use super::edits_only_notes;
    use fuigo_tools::implementations::codex::apply_patch::ApplyPatchInput;
    use fuigo_tools::types::ToolInput;
    use fuigo_workspace::permission::AccessKind;
    /// A read-only agent whose working folder is its own notes folder: a patch is judged by every file it writes, not
    /// by the placeholder path an `apply_patch` call is classified under.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the notes folder fixture lives in a temporary project, outside any session folder"
    )]
    fn a_patch_from_inside_the_notes_folder_is_judged_by_every_file_it_writes() {
        let project = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(project.path()).unwrap();
        let notes = project.join(".fuigo/agent-memory/scout");
        std::fs::create_dir_all(&notes).unwrap();
        let notes_and_root = (notes.clone(), project.clone());
        let patch = |body: &str| {
            ToolInput::ApplyPatch(ApplyPatchInput {
                patch: format!("*** Begin Patch\n{body}*** End Patch"),
            })
        };
        let allowed = |input: &ToolInput| {
            let AccessKind::Edit(path) = AccessKind::from(input) else {
                panic!("an edit")
            };
            edits_only_notes(input, &path, &notes, None, Some(&notes_and_root))
        };
        let own = "*** Update File: MEMORY.md\n@@\n-a\n+b\n";
        let outside = format!(
            "*** Add File: {}\n+x\n",
            project.join("src/lib.rs").display()
        );
        assert!(allowed(&patch(own)), "the agent's own notes");
        assert!(
            !allowed(&patch(&format!("{own}{outside}"))),
            "a second file outside the notes"
        );
        assert!(!allowed(&patch(&outside)), "a file outside the notes");
        assert!(
            !allowed(&patch("not a patch")),
            "a patch that does not parse"
        );
    }
}
#[cfg(test)]
mod plan_mode_edit_gate_tests {
    use super::{PlanEditGate, plan_mode_edit_gate};
    use crate::session::plan_mode::PlanModeTracker;
    use fuigo_tools::types::ToolInput;
    use fuigo_workspace::permission::AccessKind;
    /// Tracker with plan mode Active and plan file at `/tmp/gate-session/plan.md`.
    fn active_tracker() -> PlanModeTracker {
        let mut t = PlanModeTracker::new(std::path::PathBuf::from("/tmp/gate-session"));
        assert!(t.enter_pending());
        assert!(t.activate());
        t
    }
    fn gate(tracker: &PlanModeTracker, input: &ToolInput) -> PlanEditGate {
        plan_mode_edit_gate(tracker, input, &AccessKind::from(input))
    }
    fn search_replace(path: &str) -> ToolInput {
        use fuigo_tools::implementations::fuigo_build::search_replace::SearchReplaceInput;
        ToolInput::SearchReplace(SearchReplaceInput {
            file_path: path.into(),
            old_string: "a".into(),
            new_string: "b".into(),
            replace_all: false,
        })
    }
    fn write(path: &str) -> ToolInput {
        use fuigo_tools::implementations::opencode::write::WriteInput;
        ToolInput::Write(WriteInput {
            file_path: path.into(),
            content: "x".into(),
        })
    }
    /// Fuigo edit tools are plan-file-only while plan mode is active: the enforcement that makes plan mode read-only even under always-approve.
    #[test]
    fn fuigo_edits_outside_plan_file_rejected() {
        let t = active_tracker();
        assert_eq!(
            gate(&t, &search_replace("/tmp/src/main.rs")),
            PlanEditGate::RejectNonPlanFile
        );
        assert_eq!(
            gate(&t, &write("/tmp/README.md")),
            PlanEditGate::RejectNonPlanFile,
            "fuigo tools get no markdown exception — plan file only"
        );
    }
    /// The carve-out and the permission bypass share `should_auto_approve_edit`, so the plan file itself stays editable.
    #[test]
    fn plan_file_edit_allowed() {
        let t = active_tracker();
        assert_eq!(
            gate(&t, &search_replace("/tmp/gate-session/plan.md")),
            PlanEditGate::Allow
        );
        assert_eq!(
            gate(&t, &write("/tmp/gate-session/plan.md")),
            PlanEditGate::Allow
        );
    }
    /// `apply_patch` carries a placeholder access path, never the plan file: always rejected in plan mode (conservative).
    #[test]
    fn apply_patch_rejected_in_plan_mode() {
        use fuigo_tools::implementations::codex::apply_patch::ApplyPatchInput;
        let t = active_tracker();
        assert_eq!(
            gate(
                &t,
                &ToolInput::ApplyPatch(ApplyPatchInput {
                    patch: String::new()
                })
            ),
            PlanEditGate::RejectNonPlanFile
        );
    }
    #[test]
    fn task_not_gated_in_plan_mode() {
        use fuigo_tool_types::TaskToolInput;
        let t = active_tracker();
        assert_eq!(
            gate(
                &t,
                &ToolInput::Task(TaskToolInput {
                    prompt: "p".into(),
                    description: "d".into(),
                    subagent_type: "general-purpose".into(),
                    subagent_type_specified: false,
                    run_in_background: Some(false),
                    capability_mode: None,
                    isolation: None,
                    resume_from: None,
                    cwd: None,
                    model: None,
                    task_id: None,
                })
            ),
            PlanEditGate::Allow
        );
    }
    /// Non-edit tools are never gated; they flow to the normal permission path (where yolo may auto-approve them).
    /// Plan mode blocks edits, not bash/reads.
    #[test]
    fn non_edit_tools_not_gated() {
        use fuigo_tools::implementations::BashToolInput;
        let t = active_tracker();
        assert_eq!(
            gate(
                &t,
                &ToolInput::Bash(BashToolInput {
                    command: "echo hi > /tmp/f".into(),
                    timeout: None,
                    description: "write via bash".into(),
                    is_background: false,
                    block_until_ms: None,
                    workdir: None,
                })
            ),
            PlanEditGate::Allow,
            "bash is deliberately not gated — plan mode blocks edits only"
        );
    }
    /// Inactive (or merely Pending) plan mode gates nothing.
    #[test]
    fn inactive_or_pending_plan_mode_allows_everything() {
        let inactive = PlanModeTracker::new(std::path::PathBuf::from("/tmp/gate-session"));
        assert_eq!(
            gate(&inactive, &search_replace("/tmp/src/main.rs")),
            PlanEditGate::Allow
        );
        let mut pending = PlanModeTracker::new(std::path::PathBuf::from("/tmp/gate-session"));
        assert!(pending.enter_pending());
        assert_eq!(
            gate(&pending, &search_replace("/tmp/src/main.rs")),
            PlanEditGate::Allow,
            "Pending means the model has no plan-mode instructions yet — don't gate"
        );
    }
}
#[cfg(test)]
mod plan_approval_helper_tests {
    use super::{
        PlanApprovalOutcome, ResumeAction, ext_method_no_client, resume_action_for,
        revise_plan_message,
    };
    use fuigo_tools::implementations::fuigo_build::exit_plan_mode::ExitPlanModeExtResponse;
    fn resp(outcome: &str) -> ExitPlanModeExtResponse {
        ExitPlanModeExtResponse {
            outcome: outcome.into(),
            feedback: None,
            revise: false,
        }
    }
    #[test]
    fn outcome_from_response_maps_known_and_fails_closed() {
        assert_eq!(
            PlanApprovalOutcome::from_response(&resp("approved")),
            PlanApprovalOutcome::Approved
        );
        assert_eq!(
            PlanApprovalOutcome::from_response(&resp("abandoned")),
            PlanApprovalOutcome::Abandoned
        );
        assert_eq!(
            PlanApprovalOutcome::from_response(&resp("cancelled")),
            PlanApprovalOutcome::Cancelled
        );
        assert_eq!(
            PlanApprovalOutcome::from_response(&resp("approve")),
            PlanApprovalOutcome::Cancelled
        );
        assert_eq!(
            PlanApprovalOutcome::from_response(&resp("")),
            PlanApprovalOutcome::Cancelled
        );
    }
    #[test]
    fn ext_method_no_client_defaults_false_for_untagged_error() {
        assert!(!ext_method_no_client(&fuigo_acp_lib::acp_internal_error(
            "unrelated internal error"
        )));
    }
    #[test]
    fn revise_plan_message_includes_feedback_when_present() {
        let with = revise_plan_message("use async");
        assert!(with.contains("The user said:"));
        assert!(with.contains("use async"));
    }
    #[test]
    fn resume_action_maps_each_outcome() {
        assert_eq!(
            resume_action_for(PlanApprovalOutcome::Approved, None, false),
            ResumeAction::LeaveAndImplement
        );
        assert_eq!(
            resume_action_for(
                PlanApprovalOutcome::Abandoned,
                Some("ignored".into()),
                false
            ),
            ResumeAction::LeaveOnly
        );
        match resume_action_for(
            PlanApprovalOutcome::Cancelled,
            Some("tweak it".into()),
            false,
        ) {
            ResumeAction::StayAndRevise(text) => assert!(text.contains("tweak it")),
            other => panic!("expected StayAndRevise, got {other:?}"),
        }
        // An empty revise the user chose still revises; a cancel with neither feedback nor the mark is automatic.
        assert!(matches!(
            resume_action_for(PlanApprovalOutcome::Cancelled, None, true),
            ResumeAction::StayAndRevise(_)
        ));
        for feedback in [None, Some("  ".to_string())] {
            assert_eq!(
                resume_action_for(PlanApprovalOutcome::Cancelled, feedback, false),
                ResumeAction::KeepPending
            );
        }
    }
}
#[cfg(test)]
mod wait_interrupt_tests {
    use super::{
        BlockingWaitGuard, is_interruptible_wait_tool, should_flush_held_queue_before_wait,
        wait_for_pending_interjection,
    };
    #[test]
    fn wait_start_flush_skips_queue_mode_and_active_goals() {
        assert!(should_flush_held_queue_before_wait(true, true, false));
        assert!(
            !should_flush_held_queue_before_wait(true, false, false),
            "queue mode must keep follow-ups held across a wait"
        );
        assert!(
            !should_flush_held_queue_before_wait(true, true, true),
            "an active goal wait is not sendable; promoting would abort it immediately"
        );
        assert!(!should_flush_held_queue_before_wait(false, true, false));
    }
    /// The interruptible-wait select arms: a pending interjection aborts an in-flight wait.
    /// `biased` prefers an already-completed wait result over the abort.
    /// (Unit-level: tests cannot drive the full dispatch loop.)
    #[tokio::test(start_paused = true)]
    async fn pending_interjection_aborts_in_flight_wait() {
        use super::{InterjectionBuffer, PendingInterjection};
        let buf = InterjectionBuffer::default();
        let out = tokio::select! {
            biased;
            r = async { "wait-result" } => r,
            _ = wait_for_pending_interjection(&buf) => "aborted",
        };
        assert_eq!(out, "wait-result");
        buf.push(PendingInterjection {
            text: "user message".into(),
            attachments: Vec::new(),
            ..Default::default()
        });
        let out = tokio::select! {
            biased;
            r = async {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                "wait-result"
            } => r,
            _ = wait_for_pending_interjection(&buf) => "aborted",
        };
        assert_eq!(out, "aborted");
        let out = tokio::select! {
            biased;
            r = async { "wait-result" } => r,
            _ = wait_for_pending_interjection(&buf) => "aborted",
        };
        assert_eq!(out, "wait-result");
    }
    /// The classifier follows [`fuigo_tool_types::task_output_waits`]: an output read
    /// waits (and is therefore interruptible) unless `timeout_ms` is an explicit `0`,
    /// which is the non-blocking snapshot. Omitting `timeout_ms` blocks by default.
    #[test]
    fn interruptible_wait_tool_unless_timeout_is_explicit_zero() {
        assert!(is_interruptible_wait_tool(
            "get_command_or_subagent_output",
            &serde_json::json!({"task_ids": ["t"], "timeout_ms": 120_000})
        ));
        assert!(!is_interruptible_wait_tool(
            "get_task_output",
            &serde_json::json!({"task_ids": ["t"], "timeout_ms": 0})
        ));
        assert!(is_interruptible_wait_tool(
            "get_task_output",
            &serde_json::json!({"task_ids": ["t"]})
        ));
        assert!(is_interruptible_wait_tool(
            "wait_commands_or_subagents",
            &serde_json::json!({"task_ids": ["t"]})
        ));
        assert!(!is_interruptible_wait_tool(
            "read_file",
            &serde_json::json!({"target_file": "/tmp/x"})
        ));
    }
    /// `BlockingWaitGuard` counts nested waits; drop always decrements.
    #[test]
    fn blocking_wait_guard_counts_and_restores_on_drop() {
        use std::sync::Arc;
        let depth = Arc::new(crate::tools::tool_context::BlockingWaitState::new());
        {
            let _g1 = BlockingWaitGuard::enter(depth.clone());
            assert_eq!(depth.depth(), 1);
            {
                let _g2 = BlockingWaitGuard::enter(depth.clone());
                assert_eq!(depth.depth(), 2);
            }
            assert_eq!(depth.depth(), 1);
        }
        assert_eq!(depth.depth(), 0, "drop must restore");
    }
    /// An aborted wait future must not leak the depth count.
    #[tokio::test(start_paused = true)]
    async fn blocking_wait_guard_decrements_when_future_aborted() {
        use std::sync::Arc;
        let depth = Arc::new(crate::tools::tool_context::BlockingWaitState::new());
        let inner = depth.clone();
        let task = tokio::spawn(async move {
            let _g = BlockingWaitGuard::enter(inner);
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        });
        tokio::task::yield_now().await;
        assert_eq!(depth.depth(), 1);
        task.abort();
        let _ = task.await;
        assert_eq!(depth.depth(), 0, "abort must not leak");
    }
    #[test]
    fn blocking_wait_guard_reset_is_generation_scoped() {
        use std::sync::Arc;
        let depth = Arc::new(crate::tools::tool_context::BlockingWaitState::new());
        let old = BlockingWaitGuard::enter(depth.clone());
        assert_eq!(depth.depth(), 1);
        depth.reset();
        let new = BlockingWaitGuard::enter(depth.clone());
        assert_eq!(depth.depth(), 1);
        drop(old);
        assert_eq!(
            depth.depth(),
            1,
            "old-generation drop must not consume the new wait"
        );
        drop(new);
        assert_eq!(depth.depth(), 0);
    }
}

/// The queue request for the synthetic turn after a resumed plan decision. The origin is set here, never read back from the id.
fn plan_resume_request(
    prompt_blocks: Vec<acp::ContentBlock>,
    prompt_id: String,
    mode: PromptMode,
    respond_to: oneshot::Sender<PromptTurnResult>,
) -> QueueInputRequest {
    QueueInputRequest::from_input_origin(
        prompt_blocks,
        prompt_id,
        InputOrigin::new(PromptOrigin::PlanResume),
        mode,
        respond_to,
    )
}

#[cfg(test)]
mod plan_resume_origin_tests {
    use super::*;

    #[test]
    fn plan_resume_request_has_the_plan_resume_origin_whatever_the_id_says() {
        let (respond_to, _rx) = oneshot::channel();
        let request = plan_resume_request(
            Vec::new(),
            "opaque-id".into(),
            PromptMode::Agent,
            respond_to,
        );
        assert_eq!(
            request.input_origin.as_prompt_origin(),
            &PromptOrigin::PlanResume
        );
    }
}
