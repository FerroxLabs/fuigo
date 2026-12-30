#![allow(clippy::arc_with_non_send_sync)]
//! Session actor implementation for the MVP ACP agent.
//!
//! Each session runs as an actor with its own chat history and tool context.
//! The agent owns the client connection and routes commands and events via channels:
//! - Agent to Session: `SessionCommand` (prompt, cancel, shutdown)
//! - Session to Client: `session_notification` via a shared gateway handle
//!
use super::commands::{
    ParsedPromptInfo, PromptCompletionKind, PromptTurnOk, PromptTurnResult, SessionCommand,
    TaskWakeAdmission, TaskWakeFallback, ok_end_turn,
};
use super::handle::SessionHandle;
use super::notifications::NotificationSender;
use crate::agent::update_chunk_merge::{BufferingSettings, ReplayBuffer};
use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
use crate::extensions::notification::{
    RetryState, SessionNotification as FuigoSessionNotification, is_reauthable_failure,
};
use crate::sampling::error::map_sampling_err_to_acp;
use crate::sampling::types::{ToolCallResponse, ToolDefinition};
use crate::sampling::{
    ContentPart, ConversationItem, ConversationRequest, ConversationResponse, SamplingError,
    SyntheticReason, ToolSpec, conversation_truncate_for_prompt,
};
use crate::session::ClientFsConfig;
use crate::session::feedback_manager::{FeedbackManager, FeedbackManagerConfig};
use crate::session::fs_watch::{self, git_head_dedup_key};
use crate::session::info::Info as SessionInfo;
use crate::session::mcp_servers::McpInitStrategy;
use crate::session::mcp_servers::McpMetaConfigMap;
use crate::session::mcp_servers::McpState;
use crate::session::mcp_servers::OauthInteractivity;
use crate::session::mcp_servers::build_pending_clients;
use crate::session::mcp_servers::mcp_server_name;
use crate::session::mcp_servers::mcp_target_str;
use crate::session::mcp_servers::mcp_transport_str;
use crate::session::mcp_servers::parse_mcp_tool_name;
use crate::session::persistence::{
    PersistenceContentChunk, PersistenceHandle, PersistenceMsg, get_prompt_file_path,
};
use crate::session::plan_mode::PromptMode;
use crate::session::prompt_parser::parse_prompt_with_skills;
use crate::session::replay_events::{SessionEvent, SessionNotification};
use crate::session::result::ExtMethodResult;
use crate::session::signals::{SessionSignalsHandle, TurnDeltaSnapshot};
use crate::session::slash_commands::{self, BuiltinAction, SlashCommandOutcome};
use crate::session::storage::SessionUpdate;
use crate::session::user_message::construct_user_message_minimal;
use crate::session::user_message::extract_user_query;
use crate::terminal::TerminalRunRequest;
use crate::tools::ToolContext;
use agent_client_protocol as acp;
use agent_client_protocol::ContentBlock;
use fuigo_acp_lib::AcpAgentGatewaySender as GatewaySender;
use fuigo_agent::AgentDefinition;
use fuigo_agent::prompt::agents_md::LEGACY_AGENTS_MD_REMINDER_PREFIX;
use fuigo_agent::prompt::skills::SkillsConfig;
use fuigo_sampler::SamplerConfig as SamplingConfig;
use fuigo_sampling_types::truncate_bytes;
use fuigo_tools::computer::local::LocalTerminalBackend;
use fuigo_tools::implementations::BashToolInput;
use fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig;
use fuigo_tools::types::ToolInput;
use fuigo_tools::types::compat::CompatConfig;
use fuigo_tools::types::output::{
    BashOutput, ReadFileOutput, ToolOutput as ToolsToolOutput, ToolRunResult,
};
use fuigo_workspace::file_system::CodebaseIndexManager;
use fuigo_workspace::permission::{
    AccessKind, ClientType, Decision, HookAsk, PermissionEvent, PermissionHandle, PermissionRequest,
};
use fuigo_workspace::session::file_state::{FileStateHandle, FileStateTracker};
use parking_lot::Mutex;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
#[cfg(test)]
use std::sync::OnceLock;
use tokio::sync::{Mutex as TokioMutex, mpsc, oneshot};
use tokio::time::{Duration, sleep};
const SESSION_LOG: &str = "fuigo_session";
#[path = "compaction.rs"]
mod compaction;
#[path = "compaction_idle.rs"]
mod compaction_idle;
#[path = "compaction_segments.rs"]
mod compaction_segments;
#[path = "acp_session_impl/types.rs"]
mod types;
pub(crate) use types::*;
pub use types::{TodoGateDecision, TodoGateReason};
#[path = "acp_session_impl/goal.rs"]
mod goal;
#[path = "acp_session_impl/named_workflow_args.rs"]
mod named_workflow_args;
#[path = "acp_session_impl/turn.rs"]
mod turn;
#[path = "acp_session_impl/workflow.rs"]
mod workflow_run;
pub(crate) use turn::SUBAGENT_USAGE_DRAIN;
#[path = "acp_session_impl/tool_layer_images.rs"]
mod tool_layer_images;
use tool_layer_images::*;
#[path = "acp_session_impl/auth_retry.rs"]
mod auth_retry;
pub(crate) use auth_retry::{
    AuthRetryDecision, AuthRetrySchedule, human_duration, pace_uncharged_resubmit,
};
#[path = "acp_session_impl/rate_limit_waits.rs"]
mod rate_limit_waits;
pub(crate) use rate_limit_waits::{
    RateLimitWaitBudget, RateLimitWaitConfig, RateLimitWaitDecision,
};
#[path = "acp_session_impl/active_agent_message_presentation.rs"]
mod active_agent_message_presentation;
use active_agent_message_presentation::*;
#[path = "acp_session_impl/code_mode.rs"]
mod code_mode;
#[path = "acp_session_impl/post_tool_use_delivery.rs"]
mod post_tool_use_delivery;
#[path = "acp_session_impl/tool_calls.rs"]
mod tool_calls;
use post_tool_use_delivery::*;
#[path = "acp_session_impl/image_strip.rs"]
mod image_strip;
#[path = "acp_session_impl/interjection.rs"]
mod interjection;
#[path = "acp_session_impl/sampling_events.rs"]
mod sampling_events;
#[path = "acp_session_impl/workflow_write_smoke_check.rs"]
mod workflow_write_smoke_check;
pub(crate) use interjection::*;
#[path = "acp_session_impl/laziness.rs"]
mod laziness;
#[cfg(test)]
pub(crate) use laziness::*;
#[path = "acp_session_impl/queue_mutation.rs"]
mod queue_mutation;
use queue_mutation::{InputOrigin, QueueMutationPolicy};
#[path = "acp_session_impl/held_wakes.rs"]
pub(crate) mod held_wakes;
#[path = "acp_session_impl/prompt_queue.rs"]
mod prompt_queue;
pub(super) use prompt_queue::QueueInputRequest;
#[cfg(test)]
use tool_calls::BridgeToolSuccess;
#[path = "acp_session_impl/hooks_plugins.rs"]
mod hooks_plugins;
#[path = "acp_session_impl/mcp.rs"]
pub(crate) mod mcp;
#[path = "acp_session_impl/mcp_argument_coercion.rs"]
mod mcp_argument_coercion;
#[path = "acp_session_impl/mcp_failed_reminder.rs"]
mod mcp_failed_reminder;
#[path = "acp_session_impl/mcp_share.rs"]
mod mcp_share;
#[path = "acp_session_impl/model_switch.rs"]
mod model_switch;
#[path = "acp_session_impl/parent_message.rs"]
mod parent_message;
#[path = "acp_session_impl/peer_admit.rs"]
mod peer_admit;
#[path = "acp_session_impl/peer_integrity.rs"]
mod peer_integrity;
#[path = "acp_session_impl/slash_exec.rs"]
mod slash_exec;
use super::PromptOrigin;
use super::chat_persistence;
use super::compaction_config;
use super::memory_state;
use super::telemetry;
#[path = "acp_session_impl/prompt_build.rs"]
mod prompt_build;
use prompt_build::*;
#[path = "acp_session_impl/withheld_instructions.rs"]
mod withheld_instructions;
use withheld_instructions::*;
#[path = "acp_session_impl/session_mode.rs"]
mod session_mode;
pub(crate) use session_mode::advertised_mode_id;
use session_mode::*;
#[path = "acp_session_impl/child_tool_projection.rs"]
mod child_tool_projection;
#[path = "acp_session_impl/length_salvage.rs"]
mod length_salvage;
#[path = "acp_session_impl/sampler_turn.rs"]
pub(crate) mod sampler_turn;
#[path = "acp_session_impl/screen.rs"]
pub(crate) mod screen;
use sampler_turn::*;
pub(crate) use sampler_turn::{CallRole, ParkGate, side_model_gate};
#[path = "acp_session_impl/tool_dispatch.rs"]
mod tool_dispatch;
use tool_dispatch::*;
#[path = "acp_session_impl/mcp_snapshot.rs"]
mod mcp_snapshot;
#[path = "acp_session_impl/read_dedupe_hook.rs"]
mod read_dedupe_hook;
use mcp_snapshot::*;
#[path = "acp_session_impl/turn_task.rs"]
mod turn_task;
use turn_task::*;
#[path = "acp_session_impl/background_tasks.rs"]
mod background_tasks;
#[path = "acp_session_impl/cancel.rs"]
mod cancel;
#[path = "acp_session_impl/reminders.rs"]
mod reminders;
#[path = "acp_session_impl/subagent_handoff.rs"]
mod subagent_handoff;
use reminders::*;
pub use reminders::{CollectedTodoGateInput, TodoGateInput, evaluate_todo_gate};
#[path = "acp_session_impl/laziness_classifier.rs"]
mod laziness_classifier;
pub(crate) use laziness_classifier::*;
#[path = "acp_session_impl/notification_drain.rs"]
mod notification_drain;
use notification_drain::*;
#[path = "acp_session_impl/extensions.rs"]
mod extensions;
use extensions::*;
#[path = "acp_session_impl/memory_dream.rs"]
mod memory_dream;
use memory_dream::*;
#[path = "acp_session_impl/goal_support.rs"]
mod goal_support;
pub(crate) use goal_support::*;
#[path = "acp_session_impl/hook_dispatch.rs"]
mod hook_dispatch;
pub(crate) use hook_dispatch::ShellMcpCaller;
use hook_dispatch::*;
#[path = "acp_session_impl/turn_report_slot.rs"]
mod turn_report_slot;
pub(crate) use turn_report_slot::TurnEpoch;
use turn_report_slot::{CommitOutcome, TurnReportClaim};
#[path = "acp_session_impl/turn_end_hooks.rs"]
mod turn_end_hooks;
use turn_end_hooks::TurnEnd;
#[path = "acp_session_impl/stop_gate.rs"]
mod stop_gate;
pub use stop_gate::MAX_STOP_HOOK_CONTINUATIONS_PER_TURN;
#[path = "acp_session_impl/context_snapshot.rs"]
mod context_snapshot;
#[path = "acp_session_impl/park.rs"]
mod park;
#[path = "acp_session_impl/recap.rs"]
mod recap;
#[path = "acp_session_impl/rewind.rs"]
mod rewind;
#[path = "acp_session_impl/run_loop.rs"]
mod run_loop;
#[path = "acp_session_impl/session_setup.rs"]
mod session_setup;
#[path = "acp_session_impl/side_call.rs"]
mod side_call;
#[path = "acp_session_impl/status_line.rs"]
pub(crate) mod status_line;
#[path = "acp_session_impl/title_refresh.rs"]
mod title_refresh;
#[path = "acp_session_impl/turn_end.rs"]
mod turn_end;
#[path = "acp_session_impl/turn_summary.rs"]
mod turn_summary;
#[path = "acp_session_impl/updates.rs"]
mod updates;
use run_loop::*;
#[path = "acp_session_impl/spawn.rs"]
mod spawn;
use super::acp_types::*;
pub use spawn::SessionThread;
pub(crate) use spawn::*;
/// Client-registered hook gates (the `fuigo/hooks/run` reverse request).
mod hooks;
pub(crate) struct InputItem {
    pub(crate) prompt_id: String,
    pub(crate) prompt_blocks: Vec<ContentBlock>,
    pub(crate) prompt_mode: PromptMode,
    pub(crate) trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
    pub(crate) artifact_tracker: Option<crate::upload::manifest::ArtifactTracker>,
    /// Optional client identifier from the prompt request meta (overrides session-level one)
    pub(crate) client_identifier: Option<String>,
    /// See [`SessionCommand::Prompt::screen_mode`]. Telemetry-only.
    pub(crate) screen_mode: Option<String>,
    /// See [`SessionCommand::Prompt::verbatim`].
    pub(crate) verbatim: bool,
    pub(crate) json_schema: Option<serde_json::Value>,
    /// Authoritative typed provenance for this input.
    pub(crate) input_origin: InputOrigin,
    /// Typed deferred completion retained while an admitted task wake is queued.
    /// Consumed by an interactive stop if it removes the wake before the turn starts.
    pub(crate) task_wake_fallback: Option<TaskWakeFallback>,
    pub(crate) tool_overrides_update: Option<fuigo_sampling_types::ToolOverridesUpdate>,
    pub(crate) respond_to: oneshot::Sender<PromptTurnResult>,
    /// Fired after the user message is in chat history and a persistence flush barrier has completed (see `SessionCommand::Prompt::persist_ack`).
    pub(crate) persist_ack: Option<oneshot::Sender<()>>,
    /// Pre-parsed prompt channel. See `SessionCommand::Prompt::parsed_prompt_tx`.
    pub(crate) parsed_prompt_tx: Option<oneshot::Sender<ParsedPromptInfo>>,
    /// Fires when this exact row is promoted to the running turn.
    /// Dropped on removal so a queued-but-never-started initial child prompt cannot ack.
    pub(crate) initial_child_prompt_ready: Option<oneshot::Sender<()>>,
    /// Server-authoritative prompt-queue metadata.
    /// `Some` for user-originated prompts (they appear in the shared queue).
    /// `None` for synthetic / system inputs (auto-wake, nudges, notification drains).
    pub(crate) queue_meta: Option<crate::session::prompt_queue::QueueEntryMeta>,
    pub(crate) queue_mutation_policy: QueueMutationPolicy,
    /// Whether this prompt entered via the send-now path (explicit, derived during a blocking wait, or an interjection fallback).
    /// Send-now inserts land behind earlier still-queued send-now prompts, so stacked sends run FIFO.
    /// Sends stack e.g. during a goal turn, which promotes but never cancels.
    pub(crate) send_now: bool,
    /// See [`SessionCommand::Prompt::traceparent`].
    pub(crate) traceparent: Option<String>,
}
use crate::session::commands::{NotificationPriority, NotificationSource};
/// Built by [`SessionActor::resolve_goal_tool_names()`] to avoid duplicating `tool_for_kind()` calls across goal functions.
struct GoalToolNames {
    goal: String,
    task: String,
    todo: String,
}
/// Shared body of the goal-mode system reminder.
///
/// Used by both `setup_goal` (initial `/goal <objective>`) and `resume_goal` (`/goal resume`).
/// Placeholders are uppercase to avoid collision with the literal `{...}` content in the prompt (e.g. JSON-ish call examples).
pub(super) const GOAL_TASK_DISCIPLINE_TEMPLATE: &str =
    include_str!("templates/goal_task_discipline.md");
pub(super) const GOAL_RULES_TEMPLATE: &str = include_str!("templates/goal_rules.md");
pub(super) const GOAL_RULES_TEMPLATE_LEGACY: &str = include_str!("templates/goal_rules_legacy.md");
/// Plan-aware preamble folded into the goal-rules block when the planner is enabled and a plan exists.
/// Empty on the legacy path.
const GOAL_PLAN_BLOCK_TEMPLATE: &str = include_str!("templates/goal_plan_block.md");
/// Body of the per-turn directive continuation nudge injected when an active goal is still running.
/// Carries the live token count, the inlined next concrete step, and the proactive-testing reminder.
/// Substituted via [`render_goal_continuation_directive`].
/// Placeholders are lowercase because the template carries no literal JSON-ish `{...}` content that would collide.
/// (`goal_rules.md` keeps uppercase placeholders because it embeds verbatim user prose that may contain `{...}`.)
///
/// This template prints only `Tokens: N` (not a used/budget/remaining breakdown).
/// A `/goal … --budget N` cap IS enforced at the turn-end continuation gate (terminal `BudgetLimited`).
pub(super) const GOAL_CONTINUATION_DIRECTIVE_TEMPLATE: &str =
    include_str!("templates/goal_continuation_directive.md");
pub(super) const GOAL_CONTINUATION_DIRECTIVE_TEMPLATE_LEGACY: &str =
    include_str!("templates/goal_continuation_directive_legacy.md");
/// Compact can run mid-turn (`run_compact_only` / CompactAndResubmit); those
/// callers must not inherit TurnEnd drain, `rounds_since_verify++`, or budget stop.
enum GoalContinuationPurpose {
    TurnEnd,
    Compaction,
}
/// Built continuation directive plus the optional premature-stop pattern that the caller emits when it actually continues.
/// Produced by [`SessionActor::prepare_goal_continuation`].
struct GoalContinuationPlan {
    directive: String,
    stop_pattern: Option<&'static str>,
    /// Recommendation embedded in `directive`, if any.
    /// Handed to `consume_strategist_note` (compare-and-clear) only once the directive is committed for delivery.
    strategy_rec: Option<String>,
}
/// Maximum age of a queue-edit hold before the promoter discards it.
///
/// Bounds leaked holds after a client crash or dropped `release_edit`.
/// Expiry runs during the next promote attempt (`maybe_start_running_task`), not on a timer.
/// A repeat `hold_edit` inserts a fresh stamp so re-entering edit after a dropped release does not inherit an aged bound.
pub(crate) const EDIT_HOLD_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
fn expire_older_than(holds: &mut HashMap<String, std::time::Instant>, ttl: std::time::Duration) {
    holds.retain(|_, since| since.elapsed() < ttl);
}
#[cfg(test)]
fn backdate_edit_hold(
    holds: &mut HashMap<String, std::time::Instant>,
    id: &str,
    age: std::time::Duration,
) {
    if let Some(since) = holds.get_mut(id) {
        *since = std::time::Instant::now() - age;
    }
}
/// Task scheduling state: the only fields that remain behind `TokioMutex`.
///
/// All chat state has been fully migrated to `ChatStateActor` via `chat_state_handle`.
/// That covers conversation, tokens, timing, prompt_index, prompt_texts, agent_edited_paths, last_compaction_prompt_index, and sampling_config.
/// Credentials (api_key, optional extra access key, client_version) live in the `credentials` sync mutex on `SessionActor`.
/// File fires waiting for their turn. A startup fire's reminders go to the next turn; each foreground fire waits for
/// the scheduled turn its fire queued (the one carrying its task's prompt), whose end ends its run (`FileRunsEnd`).
#[derive(Default)]
pub(crate) struct ScheduledFileReminders {
    pub(crate) reminders: VecDeque<ConversationItem>,
    pub(crate) fires: VecDeque<QueuedFileFire>,
}

/// One foreground file task's queued fire: its prompt (the text its scheduled turn carries) and its changed-files
/// reminders. A second fire of the task before its turn joins this one.
pub(crate) struct QueuedFileFire {
    pub(crate) task_id: String,
    pub(crate) prompt: String,
    pub(crate) reminders: Vec<ConversationItem>,
}

pub(crate) struct State {
    pub(crate) running_task: Option<AgentTask>,
    finalization_gate: FinalizationGate,
    pub(crate) pending_inputs: VecDeque<InputItem>,
    pub(crate) pending_notifications: Vec<PendingNotification>,
    pub(crate) scheduled_file_reminders: ScheduledFileReminders,
    /// Prompt ids under composer edit, stamped (and re-stamped) by `hold_edit`.
    /// Held followers are skipped by combine; a live held front blocks promote.
    pub(crate) edit_holds: HashMap<String, std::time::Instant>,
    /// Queued prompts a client removed before they ran (`QueueChanged::withdrawn_ids`).
    pub(crate) withdrawn_ids: Vec<String>,
    /// When true, notifications are buffered but not drained until genuine user re-engagement.
    /// Set by an interactive stop, cleared by a user prompt.
    pub(crate) notifications_suppressed: bool,
    /// A `UserPromptSubmit` hook blocked the previous prompt.
    /// The promoter must not auto-start the next queued row, so follow-ups never run as if the blocked prompt had succeeded.
    /// Released on user re-engagement (new prompt intake, send-now, or a queue mutation that actually changed the queue).
    /// All transitions go through [`State::arm_hook_block_hold`] / [`State::take_hook_block_hold`]; read via [`State::hook_block_held`].
    pub(crate) hook_block_hold: HookBlockHold,
    /// Active prompt is still rewindable until the first outbound prompt-scoped event is emitted.
    /// Set at promote, cleared at first output or by the rewind pop itself.
    pub(crate) rewindable: bool,
    /// Whether the running front's user message is recorded where the model will see it.
    /// Transitions go through `mark_front_message_committed`.
    pub(crate) front_message_committed: bool,
    /// Layer-3 LazinessDetector: number of `<system-reminder>` nudges injected so far in this (session, model) pair.
    /// Reset to 0 by the actor's main `select!` loop when its `model_switch_rx` watch channel fires.
    /// See the `model_switch_rx.changed()` arm in `run_session`.
    /// The cap is therefore per-(session, model): switching models is a deliberate user action that resets expectations.
    pub(crate) nudges_used_this_session: u32,
}
/// Queue hold after a prompt-gate block; see [`State::hook_block_hold`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum HookBlockHold {
    #[default]
    Ready,
    Held,
}
impl State {
    pub(crate) fn arm_hook_block_hold(&mut self) {
        self.hook_block_hold = HookBlockHold::Held;
    }
    /// Clear the hold; returns whether it was held (callers log the release).
    pub(crate) fn take_hook_block_hold(&mut self) -> bool {
        std::mem::take(&mut self.hook_block_hold) == HookBlockHold::Held
    }
    pub(crate) fn hook_block_held(&self) -> bool {
        self.hook_block_hold == HookBlockHold::Held
    }
    pub(crate) fn clear_pending_notifications(&mut self) {
        self.pending_notifications.clear();
    }
    /// Prompt id of the in-flight turn, if any.
    /// This, not `current_prompt_id` / `is_running_prompt`, is the running-turn identity for queue sweeps.
    /// `running_task` lives under the same lock as `pending_inputs`, while `handle_completion` clears `current_prompt_id` before taking this lock.
    /// So only `running_task` is race-free here.
    pub(crate) fn running_prompt_id(&self) -> Option<&str> {
        self.running_task.as_ref().map(|t| t.prompt_id.as_str())
    }
    /// Sweep `pending_inputs`, removing entries matching `drop_if` EXCEPT the running turn's own slot, and return the removed items.
    /// Callers use the returned items for telemetry counts and reservation releases.
    ///
    /// Returned items still carry live `respond_to` senders that this helper does NOT resolve.
    /// Dropping them unfulfilled is correct only for synthetic items (no client RPC awaits them, the current callers).
    /// A caller whose predicate can match user-originated items must resolve each returned item (see `respond_removed_prompt`).
    /// Otherwise the client's `session/prompt` hangs and fails spuriously.
    ///
    /// The guard is the safety invariant every sweep must inherit.
    /// The in-flight turn stays at the queue front until `handle_completion` or a cancel pops it.
    /// An auto-wake turn's reminder makes the model poll the very task that woke it, so a sweep's predicate can match the running turn's own slot.
    /// Deleting it shifts a queued user prompt to index 0, where `cancel_running_task`'s resolve-front rule destroys it.
    /// The message never runs and is lost from history.
    /// The guard matches by prompt id, not by index 0.
    /// It protects exactly the true running slot even while idle or if the queue is already desynced from the front-is-running invariant.
    pub(crate) fn sweep_pending_inputs(
        &mut self,
        drop_if: impl Fn(&InputItem) -> bool,
    ) -> Vec<InputItem> {
        let running_pid = self.running_task.as_ref().map(|t| t.prompt_id.clone());
        let mut dropped = Vec::new();
        let mut kept = VecDeque::with_capacity(self.pending_inputs.len());
        for item in std::mem::take(&mut self.pending_inputs) {
            if running_pid.as_deref() != Some(item.prompt_id.as_str()) && drop_if(&item) {
                dropped.push(item);
            } else {
                kept.push_back(item);
            }
        }
        self.pending_inputs = kept;
        dropped
    }
}
/// Canonical "session is idle and safe to inject a synthetic turn" predicate.
/// Two post-turn idle consumers share it so they cannot drift.
/// Those are `maybe_drain_notifications` (notification batching) and `maybe_fire_laziness_check` (the Layer 3 classifier).
///
/// Returns `true` exactly when no turn is running and no user prompt is queued.
/// Also requires that neither an interactive stop nor a hook-block queue hold is pending genuine user re-engagement.
/// An injection under the hold would queue a synthetic row that outruns the user's next prompt on release.
/// Idle *reporting* uses `state_is_busy` instead, because after an interrupt the session really is idle.
pub(crate) fn is_session_idle_for_injection(state: &State) -> bool {
    state.running_task.is_none()
        && !state.finalization_gate.is_active()
        && state.pending_inputs.is_empty()
        && !state.notifications_suppressed
        && !state.hook_block_held()
}
/// Predicate behind `SessionCommand::IsBusy`: the session has work in flight when a turn is running **or** inputs are queued.
/// Consulted by the leader's idle-unload decision on client disconnect, and by `emit_session_idle_if_idle`.
/// Kept as a free function so it can be unit-tested directly against a `State` without spawning a full actor and leader.
pub(crate) fn state_is_busy(state: &State) -> bool {
    state.running_task.is_some()
        || state.finalization_gate.is_active()
        || !state.pending_inputs.is_empty()
}
use crate::auth::AuthManager;
#[derive(Clone)]
struct ShellManagedGatewayToolClient {
    proxy_base_url: String,
    auth_manager: Arc<AuthManager>,
}
#[async_trait::async_trait]
impl fuigo_tools::types::resources::ManagedGatewayToolCaller for ShellManagedGatewayToolClient {
    async fn call_tool(
        &self,
        call_id: &str,
        arguments: serde_json::Value,
        caller: &str,
    ) -> Result<
        fuigo_tools::types::resources::ManagedGatewayToolCallResponse,
        fuigo_tool_runtime::ToolError,
    > {
        let auth_key = self
            .auth_manager
            .get_valid_token()
            .await
            .ok()
            .or_else(|| self.auth_manager.current_or_expired().map(|a| a.key))
            .ok_or_else(|| {
                fuigo_tool_runtime::ToolError::unauthorized("no auth token available")
            })?;
        let response = crate::session::managed_mcp::call_gateway_tool(
            &self.proxy_base_url,
            &auth_key,
            call_id,
            arguments,
        )
        .await
        .map_err(|error| managed_gateway_error_to_tool_error(error, caller))?;
        Ok(
            fuigo_tools::types::resources::ManagedGatewayToolCallResponse {
                result: response.result,
                connectors_needing_reauth: response.connectors_needing_reauth,
            },
        )
    }
}
fn managed_gateway_error_to_tool_error(
    error: crate::session::managed_mcp::ManagedMcpFetchError,
    caller: &str,
) -> fuigo_tool_runtime::ToolError {
    match error {
        crate::session::managed_mcp::ManagedMcpFetchError::Status { status, message } => {
            let detail = format!("Managed MCP gateway tool call failed: {message}");
            let mut err = if status == reqwest::StatusCode::UNAUTHORIZED {
                fuigo_tool_runtime::ToolError::unauthorized(detail)
            } else if status == reqwest::StatusCode::FORBIDDEN {
                fuigo_tool_runtime::ToolError::permission_denied(detail)
            } else {
                let tool_id = fuigo_tool_protocol::ToolId::new(caller).unwrap_or_else(|_| {
                    fuigo_tool_protocol::ToolId::new("use_tool").expect("valid")
                });
                fuigo_tool_runtime::ToolError::execution(tool_id, detail)
            };
            match err.details.as_mut() {
                Some(serde_json::Value::Object(map)) => {
                    map.insert(
                        HTTP_STATUS_DETAILS_KEY.to_string(),
                        serde_json::json!(status.as_u16()),
                    );
                }
                _ => {
                    err.details = Some(serde_json::json!({
                        HTTP_STATUS_DETAILS_KEY: status.as_u16(),
                    }));
                }
            }
            err
        }
        crate::session::managed_mcp::ManagedMcpFetchError::Transport(e) => {
            fuigo_tool_runtime::ToolError::network_error(format!(
                "Managed MCP gateway tool call failed: {}",
                e.without_url()
            ))
        }
        crate::session::managed_mcp::ManagedMcpFetchError::NoAuth => {
            fuigo_tool_runtime::ToolError::unauthorized("no auth token available")
        }
        crate::session::managed_mcp::ManagedMcpFetchError::EgressPolicy(reason) => {
            fuigo_tool_runtime::ToolError::permission_denied(format!(
                "Managed MCP gateway blocked by local egress policy: {reason}"
            ))
            .with_details(serde_json::json!({"reason": "egress_policy"}))
        }
    }
}
#[allow(clippy::disallowed_methods)]
#[cfg(test)]
mod managed_gateway_error_tests {
    use super::*;
    #[test]
    fn egress_policy_maps_to_local_permission_denial_without_http_status() {
        let error = managed_gateway_error_to_tool_error(
            crate::session::managed_mcp::ManagedMcpFetchError::EgressPolicy("blocked"),
            "use_tool",
        );
        assert_eq!(
            error.kind,
            fuigo_tool_runtime::ToolErrorKind::PermissionDenied
        );
        let details = error.details.unwrap();
        assert_eq!(
            details.get("reason"),
            Some(&serde_json::json!("egress_policy"))
        );
        assert!(details.get(HTTP_STATUS_DETAILS_KEY).is_none());
    }
    fn status_error(code: u16, message: &str) -> crate::session::managed_mcp::ManagedMcpFetchError {
        crate::session::managed_mcp::ManagedMcpFetchError::Status {
            status: reqwest::StatusCode::from_u16(code).unwrap(),
            message: message.to_string(),
        }
    }
    #[test]
    fn unauthorized_status_maps_to_unauthorized_and_carries_status() {
        let err = managed_gateway_error_to_tool_error(status_error(401, "expired"), "use_tool");
        assert_eq!(err.kind, fuigo_tool_runtime::ToolErrorKind::Unauthorized);
        assert!(err.detail.contains("expired"));
        let details = err.details.as_ref().unwrap();
        assert_eq!(
            details.get(HTTP_STATUS_DETAILS_KEY),
            Some(&serde_json::json!(401))
        );
    }
    #[test]
    fn forbidden_status_maps_to_permission_denied_and_carries_status() {
        let err = managed_gateway_error_to_tool_error(status_error(403, "denied"), "use_tool");
        assert_eq!(
            err.kind,
            fuigo_tool_runtime::ToolErrorKind::PermissionDenied
        );
        let details = err.details.as_ref().unwrap();
        assert_eq!(
            details.get(HTTP_STATUS_DETAILS_KEY),
            Some(&serde_json::json!(403))
        );
    }
    #[test]
    fn general_status_maps_to_execution_with_caller_tool_id() {
        let err = managed_gateway_error_to_tool_error(status_error(500, "boom"), "CallMcpTool");
        assert_eq!(err.kind, fuigo_tool_runtime::ToolErrorKind::Execution);
        let details = err.details.as_ref().unwrap();
        assert_eq!(
            details.get(HTTP_STATUS_DETAILS_KEY),
            Some(&serde_json::json!(500))
        );
        assert_eq!(
            details.get("tool_id"),
            Some(&serde_json::json!("CallMcpTool"))
        );
    }
    #[test]
    fn general_status_falls_back_to_use_tool_for_unknown_caller() {
        let err = managed_gateway_error_to_tool_error(status_error(500, "boom"), "not a tool id");
        assert_eq!(err.kind, fuigo_tool_runtime::ToolErrorKind::Execution);
        let details = err.details.as_ref().unwrap();
        assert_eq!(details.get("tool_id"), Some(&serde_json::json!("use_tool")));
    }
    #[test]
    fn no_auth_maps_to_unauthorized() {
        let err = managed_gateway_error_to_tool_error(
            crate::session::managed_mcp::ManagedMcpFetchError::NoAuth,
            "use_tool",
        );
        assert_eq!(err.kind, fuigo_tool_runtime::ToolErrorKind::Unauthorized);
    }
    #[tokio::test]
    async fn transport_error_maps_to_network_error_without_url() {
        let transport = reqwest::Client::new()
            .post("http://127.0.0.1:1/mcp/tools/call")
            .send()
            .await
            .expect_err("connection to a dead port should fail");
        let err = managed_gateway_error_to_tool_error(
            crate::session::managed_mcp::ManagedMcpFetchError::Transport(transport),
            "use_tool",
        );
        assert_eq!(err.kind, fuigo_tool_runtime::ToolErrorKind::NetworkError);
        assert!(err.detail.contains("Managed MCP gateway tool call failed"));
        assert!(
            !err.detail.contains("http://"),
            "transport detail must not leak the proxy URL: {}",
            err.detail
        );
    }
}
/// Data carried from prepare_tool_call through dispatch_tool to finalize.
#[derive(Debug, Clone)]
pub(crate) struct PreparedToolCall {
    /// The model's tool call ID (for tool_result matching).
    call_id: String,
    /// ACP-internal tool call ID.
    tool_call_id: acp::ToolCallId,
    /// The tool name as requested by the model.
    tool_name: String,
    /// The raw arguments string (for post_tool_use hook payload).
    raw_arguments: String,
    /// Parsed JSON arguments ready for bridge.call().
    parsed_args: serde_json::Value,
    /// Model ID at time of call.
    model_id: String,
    /// Whether concatenated JSON recovery was used, and how many objects were found.
    concatenated_json_count: usize,
    /// Resolved target for meta-dispatch tools (`use_tool`, `CallMcpTool`); `None` for ordinary tools.
    /// See [`ToolInput::dispatch_target_name`].
    dispatch_target_name: Option<String>,
    /// Read-only per `ToolKind`; decides whether the call takes the per-file lock.
    is_read_only: bool,
    /// u35 g9: the permission check approved some part of the call without a grant (the read-only lists or the Auto
    /// mode fast path), so the shell runner judges the environment it runs under
    /// ([`fuigo_tools::sandbox_launch::ApprovedWithoutGrant`]). `false` when a grant, an answer or an override
    /// approved all of it.
    approved_without_grant: bool,
    rewriting_hook: Option<String>,
    /// Reminder describing an MCP argument coercion applied to this call, appended to its result or failure message.
    coercion_note: Option<String>,
    additional_context: Vec<fuigo_hooks::dispatcher::AdditionalContext>,
    /// The files the permission check judged for a `read_file` call (P174): each as spelled in the request, with the
    /// file the reader opens for it; `None` for every other tool. Read-dedupe may only drop entries from a call, and
    /// hashes only these opened files, never a path outside this list.
    judged_read_paths: Option<Vec<(String, std::path::PathBuf)>>,
}
impl PreparedToolCall {
    /// The tool name hooks see: the resolved dispatch target, else the wire name.
    /// The single source for the resolved name across the dispatch-phase hook events (PostToolUse / PostToolUseFailure) and their telemetry labels.
    pub(crate) fn hook_tool_name(&self) -> &str {
        self.dispatch_target_name
            .as_deref()
            .unwrap_or(&self.tool_name)
    }
}
#[cfg(test)]
pub(crate) use crate::session::streaming_capture::STREAMING_CAPTURE_MAX_BYTES;
pub(crate) use crate::session::streaming_capture::StreamingTurnCapture;
/// One memoized model's auth state, keyed by model id; see [`SessionActor::model_auth_memo`] for the invalidation contract.
#[derive(Clone)]
pub(crate) struct ModelAuthMemo {
    pub(crate) model_id: String,
    pub(crate) facts: crate::agent::config::ModelAuthFacts,
    pub(crate) provider: Option<crate::auth::AuthProviderRef>,
}
pub(crate) struct PendingImageStrip {
    pub(crate) urls: Vec<std::sync::Arc<str>>,
    pub(crate) timed_out: bool,
    pub(crate) applying: bool,
    /// The prompt the request ran under, kept with it: a `Completed` that arrives in a later turn still names this one.
    pub(crate) scope: Option<crate::session::prompt_scope::PromptScope>,
}
pub(crate) struct ImageStripRewriteBarrier {
    gate: std::sync::Arc<tokio::sync::RwLock<()>>,
    strips: std::sync::Arc<tokio::sync::Mutex<()>>,
}
pub(crate) struct ImageStripWriteGuard {
    _gate_guard: tokio::sync::OwnedRwLockReadGuard<()>,
    _strip_guard: tokio::sync::OwnedMutexGuard<()>,
}
impl ImageStripRewriteBarrier {
    pub(crate) fn new() -> Self {
        Self {
            gate: std::sync::Arc::new(tokio::sync::RwLock::new(())),
            strips: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        }
    }
    pub(crate) async fn lock_strip(&self) -> ImageStripWriteGuard {
        let strip_guard = std::sync::Arc::clone(&self.strips).lock_owned().await;
        let gate_guard = std::sync::Arc::clone(&self.gate).read_owned().await;
        ImageStripWriteGuard {
            _strip_guard: strip_guard,
            _gate_guard: gate_guard,
        }
    }
    pub(crate) async fn lock_rewind(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        std::sync::Arc::clone(&self.gate).write_owned().await
    }
}
/// What the MCP merges of one session share.
#[derive(Default)]
pub(crate) struct McpMergeState {
    /// Held from the read of a merge's inputs to the swap of the server list, never over a handshake: a reload runs
    /// beside the command loop, and a swap computed from an older list must not land on a newer one.
    pub(crate) turn: tokio::sync::Mutex<()>,
    /// The config notices this session was sent, so a later merge does not repeat one (P148).
    pub(crate) told: std::cell::RefCell<std::collections::HashSet<String>>,
    /// The folder-trust verdict the session's stored plugin set was built on; `None` when unknown. The set is rebuilt
    /// when the verdict differs, and only then.
    pub(crate) plugins_trusted: std::cell::Cell<Option<bool>>,
    /// The verdict the session's hooks were loaded on.
    pub(crate) hooks_trusted: std::cell::Cell<Option<bool>>,
}

pub(crate) struct SessionActor {
    /// Cross-process liveness for this session's turns, held for the actor's lifetime so a load in another
    /// process does not declare this actor's open turn lost (see `session::turn_owner_lock`). The first field, so it
    /// drops first: the lock file is closed before any of the actor's writer clones can free the writer (design F5
    /// §6.1; box B4).
    pub(crate) _turn_owner_lock: Option<crate::session::turn_owner_lock::TurnOwnerLock>,
    pub(crate) repo_status_prefetch: crate::session::repo_status_prefix::RepoStatusPrefetchState,
    pub(crate) session_info: SessionInfo,
    /// Transient turn-retry kill switch, resolved once at spawn; flips apply to new sessions.
    /// Off for subagents in the first release; headless is enforced per turn via `attach_non_interactive`.
    pub(crate) transient_retry_enabled: bool,
    /// Cumulative transient resubmits this prompt.
    /// Prompt-scoped on the actor: auto-recovery, stop-hook continuations, and the goal loop re-enter the turn loop within one prompt.
    /// A loop-local counter would reset the cap (exhaustion itself triggers auto-recovery).
    pub(crate) transient_retries_prompt_total: std::cell::Cell<u32>,
    /// The client's full `systemPromptOverride`, once applied.
    /// A model switch or harness rebuild keeps it instead of re-rendering the agent template over it.
    pub(crate) system_prompt_override: std::cell::RefCell<Option<String>>,
    /// Repeat reads of unchanged files whose earlier result is still in context return a short note.
    pub(crate) read_dedupe: std::cell::RefCell<crate::session::read_dedupe::ReadDedupeCache>,
    /// Start of the current transient-recovery episode (first failed attempt; cleared on a successful sample).
    /// Prompt-scoped with the counter above.
    pub(crate) transient_episode_start: std::cell::Cell<Option<tokio::time::Instant>>,
    /// Shared live handle to the current ACP auth method.
    /// Normal sessions hold a clone of `MvpAgent::auth_method_id`.
    /// So a mid-session `/login` is picked up by the per-turn auth gate without re-spawning.
    /// Subagents instead get a fresh, isolated handle seeded once at spawn (frozen for their lifetime).
    /// `None` until the agent has selected a method.
    pub(crate) auth_method_id: crate::agent::auth_method::SharedAuthMethodId,
    /// Memoized per-model auth state, read through [`SessionActor::model_auth_facts`] and [`SessionActor::model_auth_provider`].
    ///
    /// A fresh `Unknown` (config currently unparseable) falls back to the last definite value for the same model.
    /// That avoids demoting a live session to non-refreshable api-key mode.
    /// Because a config edit can turn the selected model into a per-model BYOK model without changing its id, keying on the id alone is insufficient.
    /// Each model/credential chokepoint must clear this memo (`replace(None)`).
    pub(crate) model_auth_memo: std::cell::RefCell<Option<ModelAuthMemo>>,
    /// 401-attribution callback.
    /// Joined with the bearer the sampler sends on the wire to emit an `auth 401 attribution` event.
    /// The event fires at each of the six `OaiCompatClient` 401 arms in `fuigo-sampler`.
    /// Threaded into every `SamplerConfig` reconstructed by `reconstruct_full_config`.
    /// `None` when the session was spawned without an `AuthManager` (BYOK direct mode, test fixtures).
    pub(crate) attribution_callback: Option<fuigo_sampler::SharedAttributionCallback>,
    /// Owns the token refresher internally (via `configure_refresher()`) and is also used for non-sampler 401 attribution sites.
    /// The sampler-side path goes through `attribution_callback` above.
    /// The idle-resume model refresh in this file calls `crate::auth::attribution::record_auth_401` directly using this handle.
    /// `None` for tests / BYOK that don't need refresh or the attribution emit.
    pub(crate) auth_manager: Option<Arc<AuthManager>>,
    pub(crate) held_wakes: Arc<std::sync::Mutex<held_wakes::HeldWakes>>,
    pub(crate) refusal_prompt: Arc<std::sync::Mutex<fuigo_sampling_types::refusal::PromptSM>>,
    /// Set from the `session/new` / `session/load` `_meta` chat kind and sticky for the session.
    /// Chat-kind ACU/list sources product REST skills, never Build disk skills.
    pub(crate) is_chat_kind: bool,
    pub(crate) state: TokioMutex<State>,
    /// Notification transport: gateway, persistence channel, replay buffer.
    pub(crate) notifications: NotificationSender,
    pub(crate) permissions: PermissionHandle,
    pub(crate) tool_context: ToolContext,
    /// Managed Read-deny glob patterns, resolved once at construction.
    /// (Re-)injected into the ToolBridge so the Grep tool excludes policy-forbidden paths.
    pub(crate) deny_read_globs: Vec<String>,
    /// Consolidated MCP state (configs, clients, init status) protected by a single lock.
    /// The single lock keeps config updates and init-status checks atomic.
    pub(crate) mcp_state: Arc<TokioMutex<McpState>>,
    /// MCP initialization strategy. `Cell`: per-attachment policy.
    /// A resident `session/load` carrying explicit `startupHints` re-applies the attaching client's strategy (`UpdateAttachPolicy`).
    /// So a headless client attaching to an actor spawned by an interactive one still gets Blocking MCP init on its turns (and vice versa).
    pub(crate) mcp_strategy: std::cell::Cell<McpInitStrategy>,
    /// Actor-based chat state handle; manages conversation, tokens, timing, and persistence.
    /// Also stores credentials (api_key, optional extra access key, client_version) opaquely.
    pub(crate) chat_state_handle: fuigo_chat_state::ChatStateHandle,
    /// Current running prompt/turn id, shared with SessionHandle.
    pub(crate) current_prompt_id: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    pub(crate) unattributed_background_usage: std::sync::atomic::AtomicBool,
    /// Whether this turn has already put thought text on the standard rail (streamed
    /// model reasoning). The next retry-status mirror then opens with a blank line so it
    /// starts its own paragraph in a client that concatenates thought chunks, instead of
    /// running into the reasoning sentence before it.
    /// Cleared at each turn start, and again after a mirror (which ends with its own
    /// blank line, so the next one must not add a second).
    pub(crate) turn_thought_text_emitted: std::sync::atomic::AtomicBool,
    /// P188: visible output of the current model response that history has not accepted, so a resend after it tells
    /// clients to discard it (see [`crate::session::unaccepted_output`]).
    pub(crate) unaccepted_output: crate::session::unaccepted_output::UnacceptedOutput,
    /// Open blocking reverse-requests (permission / question / plan-approval), keyed by `tool_call_id`.
    /// Shared with `SessionHandle` so the roster can read it synchronously to report `NeedsInput`.
    /// Mutated by `PendingInteractionGuard` at each reverse-request site. Never persisted.
    pub(crate) pending_interactions: crate::session::pending_interaction::PendingInteractions,
    /// Gates product analytics, not trace uploads.
    /// Resolved at spawn as `is_telemetry_enabled() && !is_zdr()`; ZDR teams always have this false.
    pub(crate) telemetry_enabled: bool,
    pub(crate) supports_backend_search: std::cell::Cell<bool>,
    /// Resolved per-model opt-in for programmatic tool calling; fed from `SamplerConfig` at spawn and model switch.
    pub(crate) programmatic_tool_calling: std::cell::Cell<bool>,
    /// Per-turn override, set at promotion. Not persisted; a reload reverts to the definition seed.
    pub(crate) tool_overrides: std::cell::RefCell<Option<fuigo_sampling_types::ToolOverrides>>,
    /// Configured cutoff a subagent inherits, read off the `SessionHandle` without an actor round-trip.
    pub(crate) resolved_tool_overrides:
        std::sync::Arc<arc_swap::ArcSwapOption<fuigo_sampling_types::ToolOverrides>>,
    pub(crate) compactions_remaining:
        std::cell::Cell<Option<fuigo_sampling_types::CompactionsRemaining>>,
    pub(crate) compaction_at_tokens:
        std::cell::Cell<Option<fuigo_sampling_types::CompactionAtTokens>>,
    /// Server-side doom-loop check policy, resolved once at spawn by `Config::resolve_doom_loop_recovery`; `None` means disabled.
    /// `reconstruct_full_config` threads it into the sampler config, and the sampler itself sends the matching `x-fuigo-doom-loop-check` header.
    pub(crate) doom_loop_recovery: Option<fuigo_sampling_types::DoomLoopRecoveryPolicy>,
    /// Telemetry-only per-turn detector/recovery tally (deduplicated labels, attempts, budget-spent accept, tightest recovery trigger).
    /// Accumulated by the event drainer and taken at turn end for analytics events.
    pub(crate) doom_loop_turn_tally:
        parking_lot::Mutex<crate::session::doom_loop_telemetry::DoomLoopTurnTally>,
    /// File state tracker for rewind functionality
    pub(crate) file_state_tracker: Arc<FileStateTracker>,
    /// Last prompt text before the most recent rewind.
    /// When set, the next `prompt()` compares its text to distinguish regeneration (same text) from edit-and-retry (different text).
    pub(crate) rewind_pending_prompt: std::sync::Mutex<Option<String>>,
    /// Startup hints for the session: they customize the user message prefix and the git status mode.
    /// (Non-interactive mode gets the fast no-untracked git status.)
    pub(crate) startup_hints: StartupHints,
    /// This session's mode changes and their marker writes happen under this lock, so
    /// the writes land in the order the changes were applied (actor loop or `/always-approve` turn). Per session: a
    /// slow session folder never stalls another session.
    pub(crate) permission_mode_order: tokio::sync::Mutex<()>,
    /// Wakes the status-line emitter task, and on drop ends it.
    /// See [`status_line::run_status_emitter`] and the `Drop` beside it.
    pub(crate) status_wake: status_line::StatusWake,
    /// F2-SHARE: this actor, weakly, for background work that may start a shared server privately.
    pub(crate) me: std::sync::Weak<SessionActor>,
    /// Delivery-tool names for the CURRENT attachment, seeded from the spawn `startupHints.deliveryTools`.
    /// Re-applied when a resident `session/load` carries explicit hints (`UpdateAttachPolicy`).
    /// Kept separate from the frozen `startup_hints`.
    /// Structural spawn-time hints (subagent identity, inherited prefix) never change on re-attach; per-attachment policy may.
    pub(crate) delivery_tools: std::cell::RefCell<Vec<String>>,
    /// `nonInteractive` for the CURRENT attachment (same lifecycle as `delivery_tools`).
    /// `startup_hints.non_interactive` keeps governing spawn-time structure (system prompt variant, user-message prefix, git-status mode).
    pub(crate) attach_non_interactive: std::rc::Rc<std::cell::Cell<bool>>,
    /// Commands run in the ACP client's terminal, not in this process's filesystem, so shell snapshots are off.
    pub(crate) commands_on_client: bool,
    /// Verbatim mirror-fork override: when `Some`, every turn sends this exact parent tool schema instead of the locally-built toolset.
    /// That keeps the child's request prefix byte-identical to the parent for radix cache reuse.
    /// `None` for all non-fork (and summarized-fork) sessions.
    pub(crate) forked_tool_override: Option<Vec<ToolSpec>>,
    /// Compaction configuration and runtime state.
    pub(crate) compaction: super::compaction_config::CompactionConfig,
    /// Memory subsystem: storage, flush config, injection state, telemetry.
    pub(crate) memory: super::memory_state::SessionMemory,
    /// Telemetry counters for session summary.
    pub(crate) session_start: std::time::Instant,
    /// Per-chunk idle timeout for inference streaming; a stall aborts the stream.
    pub(crate) inference_idle_timeout: Duration,
    /// Park a turn on a credential-less 401 whose recovery failed transiently instead of failing it
    /// (remote `uncharged_401_park` kill switch; see `resolve_uncharged_401_park`).
    pub(crate) uncharged_401_park_enabled: bool,
    pub(crate) max_retries: u32,
    /// Fixed bounds on a subagent turn's 429 waiting.
    pub(crate) rate_limit_waits: RateLimitWaitConfig,
    /// Maximum tool-use turns before the session stops. `None` means unlimited.
    pub(crate) max_turns: Option<usize>,
    /// Pending mid-turn interjections from the user (Ctrl+Enter).
    /// Pushed by `SessionCommand::Interject` handler, drained at safe points in `process_conversation_turn`.
    /// Internally synchronized.
    pub(crate) pending_interjections: InterjectionBuffer,
    /// Skill-announcement reminders that arrived while a turn was running.
    /// Flushed at the same safe points as `pending_interjections`, plus on cancel/idle.
    /// The flush also delivers the plan tracker's buffered mid-turn activation reminder (see `activate_plan_mode_mid_turn`).
    pub(crate) pending_skill_reminders: Mutex<Vec<ConversationItem>>,
    /// Idle flush timeout: `None` means disabled, `Some(duration)` flushes after that much inactivity.
    pub(crate) idle_flush_timeout: Option<std::time::Duration>,
    /// Periodic dream check interval: `None` means disabled.
    pub(crate) dream_check_timeout: Option<std::time::Duration>,
    /// Conversation length at last idle flush; skip if unchanged (no new messages).
    pub(crate) last_idle_flush_conversation_len: std::sync::atomic::AtomicUsize,
    /// Internal event queue for actor-owned replay buffering and flush barriers.
    pub(crate) event_tx: mpsc::UnboundedSender<SessionEvent>,
    /// Buffering settings captured at session creation.
    /// The concrete ReplayBuffer is owned by `run_session()`.
    pub(crate) buffering_settings: Option<BufferingSettings>,
    /// Client identifier for telemetry, passed from the MvpAgent (extracted from initialize meta)
    pub(crate) client_identifier: Option<String>,
    /// Origin client for User-Agent on sampling requests.
    pub(crate) origin_client: Option<crate::http::OriginClientInfo>,
    /// Feedback manager for signal tracking and feedback request heuristics
    pub(crate) feedback_manager: Arc<FeedbackManager>,
    pub(crate) upload_queue:
        std::sync::Arc<std::sync::OnceLock<fuigo_file_utils::queue::UploadQueue>>,
    /// Cancellation token for the feedback sync loop (None if no feedback client)
    pub(crate) sync_loop_cancel: Option<tokio_util::sync::CancellationToken>,
    /// The fully-built Agent: owns the ToolBridge, system prompt, policies, and the AgentDefinition.
    /// Replaces the old `tool_bridge` and `agent_definition` fields.
    /// Wrapped in `RefCell` for mid-session mutation (skill refresh, prompt regen).
    /// Safe: session actor is single-threaded (LocalSet), no concurrent access.
    pub(crate) agent: std::cell::RefCell<fuigo_agent::Agent>,
    /// Dedup slot for `fuigo/git_head_changed`, shared with the fs-watch `GitHead` consumer (see `git_head_dedup_key`).
    pub(crate) last_reported_branch: Arc<parking_lot::Mutex<Option<String>>>,
    /// Client opted into `fuigo/gitHeadChanged`.
    /// When false (headless/SDK), `maybe_notify_git_branch` no-ops; no git subprocess runs.
    git_head_enabled: bool,
    /// A client that will draw a status row has attached (`fuigo/statusLine`).
    /// While false, the emitter wakes and returns without building anything: no git discovery, no chat-state round trips.
    ///
    /// Live rather than fixed at spawn, because a resident session outlives the client that created it.
    /// A later attach may be the one that draws a row.
    /// Assigned from the attaching client's capability; see [`crate::session::handle::SessionHandle::set_status_line_wanted`].
    pub(crate) status_line_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Shared models manager for etag-triggered refresh from response headers.
    pub(crate) models_manager: crate::agent::models::ModelsManager,
    /// Stable display path for forked sessions (original project path).
    ///
    /// Used by `build_user_message_prefix` (user-message `Workspace Path`) and `PathRewriter` (tool result path sanitization).
    /// Also used by the hunk tracker (client-facing diff paths).
    /// The system prompt's `Workspace Path` is set at build time via `AgentBuilder::with_prompt_working_directory()`.
    ///
    /// Set once at session spawn from the `prompt_display_cwd` parameter (e.g. for forked sessions that should display the original project path).
    /// Uses `OnceLock` for lock-free reads, a set-once guarantee, and `&self` mutability (SessionActor is behind `Arc`).
    pub(crate) display_cwd: std::sync::OnceLock<String>,
    /// Initialized from the `AgentDefinition` at spawn, updated when the session mode changes via `handle_session_mode()`.
    /// Used by the model-switch guard to determine whether a model's `agent_type` is compatible with the current session.
    pub(crate) active_agent_type: parking_lot::Mutex<Option<String>>,
    /// Live gate shared with the notification bridge (see `NotificationBridgeConfig::queue_exit_reminder_on_approved_exit`).
    /// Seeded at spawn from the agent definition's harness.
    /// Refreshed by `handle_rebuild_agent_for_definition` so the bridge always agrees with the live harness gate.
    pub(crate) queue_exit_reminder_on_approved_exit: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// First skill the current prompt activated via its slash-skill path, recorded as `skill.name` on the turn span.
    /// Reset at the start of each prompt (`handle_prompt`), so it never leaks across turns.
    pub(crate) active_skill: parking_lot::Mutex<Option<String>>,
    /// The `/ship` and `/steward` never-merge rule (armed by a typed `/ship` or `/steward`).
    pub(crate) ship_guard: std::sync::Arc<crate::session::ship_guard::ShipGuard>,
    /// P186c: what this session has already told its user about the admin-policy lock-down (once per broken version).
    pub(crate) admin_policy_watch: crate::session::admin_policy_watch::AdminPolicyWatch,
    /// Canonical session mode last set via ACP `session/set_mode`.
    /// Used as the fallback start prompt mode when prompt request metadata does not explicitly provide one.
    pub(crate) current_prompt_mode: Arc<parking_lot::Mutex<PromptMode>>,
    /// Prompt mode captured at the start of the current turn.
    /// Set once in `handle_prompt` and never modified during the turn.
    /// Used for `start_prompt_mode` telemetry.
    pub(crate) turn_start_prompt_mode: parking_lot::Mutex<PromptMode>,
    /// Effective mode of the currently running turn.
    /// Set at turn start from the prompt mode parameter, then updated only by agent-initiated tool calls (`EnterPlanMode` / `ExitPlanMode`).
    /// NOT affected by `session/set_mode` (which only changes the next turn's start mode).
    /// Read at turn end for `end_prompt_mode` telemetry.
    pub(crate) turn_prompt_mode: Arc<parking_lot::Mutex<PromptMode>>,
    /// Session-scoped dynamic plan-mode state (not part of `AgentDefinition`).
    /// All plan mode logic lives in `plan_mode.rs`; the session actor just calls into the tracker at the appropriate points.
    /// `Arc`-shared with the notification bridge so `PlanModeEntered` / `PlanModeExited` tool notifications can transition state directly.
    pub(crate) plan_mode: Arc<parking_lot::Mutex<crate::session::plan_mode::PlanModeTracker>>,
    /// Whether goal mode (`/goal`) is enabled for this session (feature flag).
    pub(crate) goal_enabled: bool,
    pub(crate) background_workflows_enabled: bool,
    goal_harness_enabled: std::sync::atomic::AtomicBool,
    goal_harness_availability_reconciled: std::sync::atomic::AtomicBool,
    /// Session-scoped state for the `/goal` Design-Execute-Verify loop.
    /// Modeled after `plan_mode` above.
    pub(crate) goal_tracker: Arc<parking_lot::Mutex<crate::session::goal_tracker::GoalTracker>>,
    /// `task_id`s of background tasks (and monitors) that originated during the goal turn.
    /// Either spawned by the goal model itself or reparented from a harness verifier/planner subagent on its exit.
    /// Their late auto-wake completions are dropped by [`Self::maybe_drain_notifications`] regardless of the goal's current status.
    /// So a leftover dev/verification server that completes after the run ended (Blocked / paused / cleared) cannot wake the idle parent.
    /// Reset when a new goal starts or the goal is cleared.
    pub(crate) goal_turn_task_ids: parking_lot::Mutex<std::collections::HashSet<String>>,
    /// Consecutive non-completing (cancelled/errored) goal-mode turns while the goal is `Active`.
    /// Reset to 0 on a successful turn or on user `/goal resume`.
    /// Auto-pauses the goal with `GoalPauseReason::BackOff` once the counter reaches [`GOAL_CONTINUATION_BACKOFF_THRESHOLD`].
    /// In-memory only; session restart is itself a reset.
    pub(crate) goal_continuation_streak: std::sync::atomic::AtomicU32,
    pub(crate) goal_blocked_streak: std::sync::atomic::AtomicU32,
    pub(crate) goal_update_rx: std::cell::RefCell<
        Option<
            tokio::sync::mpsc::UnboundedReceiver<
                fuigo_tools::implementations::fuigo_build::update_goal::UpdateGoalEnvelope,
            >,
        >,
    >,
    pub(crate) goal_update_tx: tokio::sync::mpsc::UnboundedSender<
        fuigo_tools::implementations::fuigo_build::update_goal::UpdateGoalEnvelope,
    >,
    pub(crate) workflow_manager:
        Arc<tokio::sync::Mutex<crate::session::workflow::manager::WorkflowManager>>,
    pub(crate) workflow_launch_tx: tokio::sync::mpsc::UnboundedSender<
        fuigo_tools::implementations::fuigo_build::workflow::WorkflowLaunchEnvelope,
    >,
    pub(crate) goal_classifier_enabled: bool,
    /// Master switch for the goal planner subagent.
    pub(crate) goal_planner_enabled: bool,
    /// Master switch for the one-shot goal summarizer (the closing "what was accomplished" summary on a verified achievement).
    /// Cached at actor construction (mirrors `goal_classifier_enabled`); absent remote setting tracks goal mode, `Some(false)` is a kill-switch.
    pub(crate) goal_summary_enabled: bool,
    /// Resolved skeptic count for the verification stage.
    /// Cached at actor construction (mirrors `goal_classifier_enabled`) and threaded into [`Self::run_verification_stage_for_drain`].
    /// Default `GOAL_VERIFIER_SKEPTIC_COUNT`; clamped to `[GOAL_VERIFIER_SKEPTIC_MIN, GOAL_VERIFIER_SKEPTIC_MAX]` by the resolver.
    pub(crate) goal_verifier_skeptic_count: u32,
    /// Resolved per-role `/goal` model selection (planner / strategist single pairs and the ordered skeptic pool).
    /// The kill-switch is already applied.
    /// Cached at actor construction from remote settings; `Default` (all `InheritCurrent`, empty pool) reproduces today's behavior.
    /// Consumed by the per-role spawn wiring.
    pub(crate) goal_role_models: GoalRoleModelConfig,
    /// Kill-switch (`FUIGO_GOAL_USE_CURRENT_MODEL_ONLY` / `[features] goal_use_current_model_only`) resolved at actor build.
    /// When `true`, every `/goal` role inherits the current model.
    /// `goal_role_models` already reflects it (planner/strategist `InheritCurrent`, empty pool).
    /// The skeptic panel also checks this flag directly so a previously-frozen `skeptic_model_assignment` is overridden too.
    /// That gives an instant rollback even for an already-frozen goal.
    pub(crate) goal_use_current_model_only: bool,
    /// Resolved per-goal cap on classifier runs (past the cap the goal auto-pauses via `BackOff`).
    /// Cached at actor construction like `goal_verifier_skeptic_count`.
    /// Default `GOAL_CLASSIFIER_MAX_RUNS_DEFAULT`; floored at `GOAL_CLASSIFIER_MAX_RUNS_MIN` with no upper ceiling by the resolver.
    /// Read by [`Self::resolve_goal_classifier_policy`].
    pub(crate) goal_classifier_max_runs: u32,
    /// Resolved N for the stall-triggered strategist: it fires every N consecutive `NotAchieved` verifications (and again at 2N, 3N, …).
    /// Cached at actor construction.
    /// Default `max(1, goal_classifier_max_runs / 2)`; clamped to `>= 1` by the resolver.
    /// Read by the strategist trigger in `apply_classifier_outcome`.
    pub(crate) goal_strategist_every: u32,
    /// Resolved refuted-goal round count before the continuation directive escalates to a forceful "re-verify now" block.
    /// Cached at actor construction.
    /// Read by [`Self::prepare_goal_continuation`].
    pub(crate) goal_reverify_after: u32,
    /// Set on session load once `maybe_reconcile_active_goal_without_plan` has run.
    /// Subsequent prompt-flow ticks then don't repeat the pause-on-load check.
    pub(crate) goal_plan_reconciled: std::sync::atomic::AtomicBool,
    pub(crate) pending_classifier_completions: parking_lot::Mutex<
        VecDeque<fuigo_tools::implementations::fuigo_build::update_goal::UpdateGoalInput>,
    >,
    /// [`Self::account_not_achieved_without_sampler`].
    pub(crate) goal_classifier_in_flight: std::sync::atomic::AtomicBool,
    /// Agent-level managed MCP gateway catalog cache.
    pub(crate) managed_mcp_handle: crate::session::managed_mcp::ManagedMcpStateHandle,
    /// Client-provided MCP servers as admitted at session creation, replaced by `update_mcp_servers` and a resident
    /// `session/load` ([`crate::session::SessionCommand::SetClientMcpSeed`]). Re-merged during plugin reload.
    pub(crate) initial_client_mcp_servers:
        std::cell::RefCell<crate::session::managed_mcp::ClientMcpSeed>,
    /// Shared MCP tool metadata for the BM25 search index. Updated after MCP init.
    pub(crate) tool_metadata_snapshot:
        Arc<std::sync::Mutex<crate::session::tool_index::ToolMetadataSnapshot>>,
    /// MCP servers (connected and failed) already announced via system-reminder.
    /// See [`crate::session::announcement_state::McpAnnounced`] for how repeats are deduped.
    pub(crate) mcp_announcements: Mutex<crate::session::announcement_state::McpAnnounced>,
    /// Peer admission state (packet 4): policy, operator, held store. Default: not opted in.
    pub(crate) peer_admission: crate::session::peer_admission::PeerAdmissionState,
    /// Controls whether MCP server reminders inject only changes (Delta) or the full server list (Full).
    /// Read from `MCP_REMINDER_MODE` env var.
    pub(crate) mcp_reminder_mode: McpReminderMode,
    /// Set when the MCP server set changes and a reminder needs injection.
    /// Cleared by `maybe_inject_mcp_reminder` after injecting.
    pub(crate) mcp_reminder_dirty: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) mcp_connecting_reminder_injected: std::cell::Cell<bool>,
    /// Wakes waiters when MCP background handshakes finish and `initializing_servers` is cleared.
    /// Used by `wait_for_mcp_templated_prefix_ready` to avoid polling.
    pub(crate) mcp_handshakes_done: Arc<tokio::sync::Notify>,
    /// Background-computed user-message prefix, injected before the first prompt.
    pub(crate) deferred_prefix: TaskSlot<prompt_build::RenderedPrefix>,
    /// The agent's instruction list is current for the verdict and no bit remains in the conversation.
    /// A prefix rendered while this is false carries `project_files_withheld`.
    pub(crate) instructions_built_trusted: std::cell::Cell<bool>,
    /// The turn-start grant check has work to do. See the invariants in `withheld_instructions.rs`.
    /// Always false for a session trusted from the start, so its turn start costs one `Cell::get` and no verdict read.
    pub(crate) withheld_pending: std::cell::Cell<bool>,
    /// A new child built untrusted has no prefix, so its first User item takes the bit (see `withheld_instructions.rs`).
    pub(crate) head_holder_owed: std::cell::Cell<bool>,
    /// The first turn may still wait for a trust reply in flight. Later turns never wait.
    pub(crate) trust_reply_wait_armed: std::cell::Cell<bool>,
    /// `maybe_start_running_task` is inside its await gap. See [`StartReservation`].
    pub(crate) start_reserved: std::rc::Rc<std::cell::Cell<bool>>,
    /// Restores of a plan review in flight (`RestorePlanApproval` until `resume_plan_approval` is done). While any is,
    /// `maybe_start_running_task` starts no queued turn. See `PlanRestoreHold`.
    pub(crate) plan_restore_holds: std::cell::Cell<usize>,
    /// Whether this session owns its permission manager (a child inherits its parent's).
    pub(crate) owns_permission_manager: bool,
    /// Extensions to notify at turn and session lifecycle edges. Built once by `session_extension_registry` at actor construction and frozen after.
    pub(crate) extension_registry: fuigo_agent_lifecycle::LocalExtensionRegistry,
    /// Local date last shown to the model.
    /// Shown via the `<user_info>` prefix (session start, compaction, model switch) or a date-rollover `<system-reminder>`.
    /// Plain resume reuses the cached prefix.
    /// Drives [`SessionActor::maybe_inject_date_rollover_reminder`].
    pub(crate) last_announced_local_date: std::cell::Cell<chrono::NaiveDate>,
    /// True when the render-failure fallback stamped a date into a date-free template's prefix.
    /// [`SessionActor::maybe_inject_date_rollover_reminder`] then still rolls it over.
    pub(crate) prefix_carries_fallback_date: std::cell::Cell<bool>,
    /// Prompt index when search_tool last ran; -1 means never.
    /// Used for turns_since_last_search.
    pub(crate) last_search_prompt_index: std::sync::atomic::AtomicI64,
    /// Timestamp (millis since epoch) of the last successful API request.
    /// Used to detect session resume after idle and proactively refresh model metadata.
    pub(crate) last_api_request_at: std::sync::atomic::AtomicI64,
    pub(crate) hook_watch: std::cell::RefCell<crate::session::fs_watch::HookWatch>,
    /// Hook registry for session lifecycle and tool event hooks.
    /// Loaded at session startup; can be updated mid-session via `/plugins reload`.
    /// `None` when no plugin registry was supplied at spawn time.
    /// Wrapped in `RefCell` for mid-session reload from `&self` methods.
    /// Safe: session actor is single-threaded (LocalSet), no concurrent access.
    pub(crate) hook_registry: std::cell::RefCell<Option<Arc<fuigo_hooks::discovery::HookRegistry>>>,
    /// The same registry, published for the session's handle after every write to `hook_registry` (see `LiveHookRegistry`).
    pub(crate) hook_registry_live: crate::session::LiveHookRegistry,
    /// The turn's single end-of-turn hook report.
    /// Actor-scoped rather than turn-local because the gate runs on the turn task while a cancel runs on the command loop.
    pub(crate) turn_report: turn_report_slot::TurnReportSlot,
    /// The running `SessionStart` hooks' `additionalContext`, parked for the first accepted turn of a top-level session,
    /// with the deadline a turn may wait for it until (see [`SESSION_START_CONTEXT_WAIT`]); after that a turn only takes
    /// it if it is already there. `None` when no SessionStart hook is configured (or once delivered).
    pub(crate) session_start_context: std::cell::RefCell<
        Option<(
            tokio::time::Instant,
            tokio::sync::oneshot::Receiver<Vec<fuigo_hooks::dispatcher::AdditionalContext>>,
        )>,
    >,
    /// Keyed on the same turn epoch as `turn_report`: a turn announces its abort at most once.
    pub(crate) turn_abort: turn_report_slot::AbortAnnouncement,
    /// Set once by [`turn_end_hooks::TurnEndQueue::spawn`]; `None` before the loop starts.
    pub(crate) turn_end_tx:
        std::cell::RefCell<Option<tokio::sync::mpsc::UnboundedSender<turn_end_hooks::QueueItem>>>,
    /// Client hooks from `session/new` `_meta["fuigo/hooks"]`; gated in [`crate::session::acp_session::hooks`].
    /// `RefCell` so `load_session` reconnect can replace the set on the live actor (see `SessionCommand::SetClientHooks`).
    pub(crate) client_hooks: std::cell::RefCell<crate::extensions::hooks::ClientHooks>,
    /// Resolved workspace root for hooks: git worktree root if in a git repo, otherwise session cwd.
    /// Used for hook child process cwd, envelope fields, and FUIGO_WORKSPACE_ROOT env var.
    pub(crate) hook_resolved_workspace_root: String,
    /// The detected VCS kind for this session's workspace.
    pub(crate) vcs_kind: fuigo_workspace::session::git::VcsKind,
    /// Errors from last hook config load (parse failures, etc.).
    pub(crate) hook_load_errors: std::cell::RefCell<Vec<String>>,
    /// Plugin registry snapshot for this session. Updated on `/plugins reload`.
    /// `RefCell` for mid-session reload from `&self` methods.
    pub(crate) plugin_registry:
        std::cell::RefCell<Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>>>,
    /// The same registry, published for the session's handle after every write to `plugin_registry` (see
    /// `LivePluginRegistry`).
    pub(crate) plugin_registry_live: crate::session::LivePluginRegistry,
    /// What the MCP merges of this session share (see [`McpMergeState`]).
    pub(crate) mcp_merge: McpMergeState,
    /// The handle-visible scheduler handle; re-pointed after a zero-turn model switch (see `LiveSchedulerHandle`).
    pub(crate) scheduler_handle_live: crate::session::LiveSchedulerHandle,
    /// Shared handle to the agent-level plugin registry.
    /// Used by `/plugins reload` to trigger a rebuild that new sessions see.
    pub(crate) plugin_registry_handle: Option<fuigo_agent::plugins::SharedPluginRegistryHandle>,
    /// Centralized event tracking: event log, turn-end guard, active tool, doom loop terminate flag.
    pub(crate) events: crate::session::events::EventTracker,
    /// Optional hub-side session event emitter (always constructed without a harness client in the agent; methods no-op with `None` transport).
    pub(crate) observability_bridge: fuigo_computer_hub_sdk::ObservabilityBridge,
    /// Turn number captured at the start of each turn (before prompt index increment).
    /// Used by `ToolCallStarted` bridge emissions so they report the same turn number as `TurnStarted` / `TurnEnded`.
    pub(crate) current_turn_number: std::cell::Cell<u64>,
    /// Recap rate-limit watermark (`main_turns` of last finished recap; `0` means none).
    pub(crate) last_recap_main_turn: std::cell::Cell<usize>,
    /// True while a recap model call is in flight (auto or manual).
    /// Prevents concurrent `spawn_local` recaps from racing watermark restore.
    pub(crate) recap_in_flight: std::cell::Cell<bool>,
    /// Bumped on each real user prompt (queue accept and turn start); an in-flight recap suppresses emit if this changes before commit.
    pub(crate) recap_epoch: std::cell::Cell<u64>,
    /// The in-flight turn-summary side-call, if any.
    /// A newer completion (or a real prompt / rewind / cancel / shutdown) aborts it; its result would describe an older turn.
    /// A completion respawns it; see `restart_turn_summary`.
    /// Cleared when the task finishes so `Some` means "still running".
    pub(crate) turn_summary_task: std::cell::RefCell<Option<tokio::task::JoinHandle<()>>>,
    /// Generation of the currently registered turn-summary task.
    /// Bumped on each spawn so a finishing older task cannot clear a newer slot.
    pub(crate) turn_summary_generation: std::cell::Cell<u64>,
    /// The last main request's model, credential revision and login, retained across parking.
    pub(crate) turn_summary_origin: std::cell::RefCell<Option<(String, u64, Option<String>)>>,
    /// Turn-summary gate, resolved once at spawn (env / config / remote settings, from the `turn_summary` feature).
    pub(crate) turn_summary_enabled: crate::session::post_turn_display::PostTurnGate,
    /// Early-session title-refresh gate, resolved once at spawn (defaults to `turn_summary_enabled`; see `Config::resolve_title_refresh`).
    pub(crate) title_refresh_enabled: crate::session::post_turn_display::PostTurnGate,
    pub(crate) code_mode: code_mode::CodeMode,
    pub(crate) screen: Option<screen::Screen>,
    /// Function tool specs the last main-turn request actually sent, after fork mirroring, child projection, per-step restrictions and presentation.
    /// Cache-aligned side calls replay this list so their tool prefix is byte-identical; see `side_call_tool_specs`.
    /// `None` until this actor sends its first main-turn request, and again after a model or agent switch.
    pub(crate) last_sent_tool_specs:
        std::cell::RefCell<Option<Vec<fuigo_sampling_types::ToolSpec>>>,
    /// Whether the last model switch was automatic. In memory only: set by an automatic switch, cleared by a
    /// user switch; while set, `effective_window` caps the window by `window_for_pair`.
    pub(crate) last_switch_auto: std::cell::Cell<bool>,
    /// The in-flight title-refresh side-call, if any.
    /// Only one runs at a time (a newer completion skips rather than aborts); aborted on rename, rewind, and shutdown.
    /// See `maybe_refresh_title`.
    pub(crate) title_refresh_task: std::cell::RefCell<Option<tokio::task::JoinHandle<()>>>,
    /// Generation of the currently registered title-refresh task.
    /// A finishing task whose generation no longer matches must not persist its result.
    pub(crate) title_refresh_generation: std::cell::Cell<u64>,
    /// Index into `TITLE_REFRESH_TURNS` of the next checkpoint to apply.
    /// Advanced when an attempt completes (success *or* failure, with catch-up past skipped checkpoints), and persisted to the watermark.
    /// Once it reaches the end the title is frozen.
    pub(crate) next_title_refresh_idx: std::cell::Cell<usize>,
    /// True while THIS session has a prompt turn in flight (RAII-guarded in `handle_prompt`).
    /// `tool_context.is_turn_active` is the agent-wide coordinator flag shared by all sessions, so it is unusable for per-session decisions.
    /// `Arc` so it can be re-checked inside the chat-state actor's `RepairHistory` handler.
    pub(crate) session_turn_active: Arc<std::sync::atomic::AtomicBool>,
    /// Per-turn accumulator for the model's streamed generations, populated by `handle_sampling_event` while the sampler is streaming.
    /// Each `SamplingEvent::Completed` discards the in-progress generation (committed to `afterStateHistory`) without wiping the capture.
    /// So a same-turn doomloop retry's earlier uncommitted generations are preserved.
    ///
    /// On user-cancel mid-stream, a sampler terminal failure (e.g. `MaxTokensTruncation`), or a doomloop, the consumer takes the capture.
    /// The take (`SessionCommand::TakeStreamingCapture`) `finalize_for_upload`s the uncommitted generations.
    /// They upload as `{session_id}/turn_N/streaming_partial.json` for trace inspection.
    /// See [`crate::session::streaming_capture`].
    ///
    /// **This is deliberately out-of-band from `chat_state`.**
    /// The partial is never returned by `BuildConversationRequest`, never pushed via `push_assistant_response`, and never sent to the model later.
    /// Trace-only, inspection-only.
    ///
    /// **Known tail race:** a queued prompt's `StreamStarted` can arrive at the actor's `select!` between cancel-time and `TakeStreamingCapture`.
    /// Then the live slot is reset with the new turn's prompt-id before the take.
    /// The take handler then sees a prompt-id mismatch and returns `None`, dropping the cancelled turn's `streaming_partial.json`.
    /// A `tracing::warn!` tripwire in the handler logs every occurrence so we can quantify the loss in production before investing in a stash.
    pub(crate) streaming_turn_capture: parking_lot::Mutex<StreamingTurnCapture>,
    /// Per-turn barrier that orders the streamed message against the turn's tool calls.
    ///
    /// The sampler's events (text/thought chunks) are emitted by a separate drainer task (`handle_sampling_event`).
    /// The turn loop emits the canonical client `ToolCall` notifications itself after `run_turn_via_sampler` returns.
    /// Both call `send_update`, which allocates the process-global, monotonically-increasing `eventId` AT CALL TIME (see `generate_event_id`).
    /// The two run as distinct tasks on the session `LocalSet`.
    /// So the tool call's `send_update` could interleave BETWEEN two still-draining text chunks.
    /// That would allocate an `eventId` mid message and split the assistant text around the tool call on every attached client.
    /// (The eventId order is what clients render in.)
    ///
    /// Each submitted request retains a map entry until its terminal event is processed.
    /// Map presence grants stream ownership; `Some` additionally holds the ordering waiter.
    /// A timeout changes it to `None` without invalidating FIFO events already queued for that request.
    /// Turn and cancellation boundaries revoke abandoned ownership after preserving bounded image-strip work.
    pub(crate) turn_stream_drained: parking_lot::Mutex<
        std::collections::HashMap<
            fuigo_sampler::RequestId,
            Option<tokio::sync::oneshot::Sender<()>>,
        >,
    >,
    /// A server-confirmed image strip awaiting proof that the stripped retry helped.
    /// URLs are buffered by request id on `ImagesStripped`.
    /// They persist to stored history only when that request's `Completed` arrives, and drop on `Failed`.
    /// See `acp_session_impl/image_strip.rs`.
    pub(crate) pending_image_strip:
        parking_lot::Mutex<std::collections::HashMap<fuigo_sampler::RequestId, PendingImageStrip>>,
    /// Serializes durable image-strip writes with conversation rewinds.
    pub(crate) image_strip_rewrite_barrier: ImageStripRewriteBarrier,
    /// Handle to the per-session `fuigo-sampler` actor.
    ///
    /// Live sessions get a real handle from `spawn_session_actor`; tests and other constructor sites use `SamplerHandle::noop()`.
    /// All inference flows through this handle.
    pub(crate) sampler_handle: fuigo_sampler::SamplerHandle,
    /// Turn-sampling gate: `None` is the main session (ungated), `Some` is the process tree's shared sampling semaphore.
    /// See `acquire_subagent_sampling_permit`.
    pub(crate) sampling_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// Cached recipe for constructing this session's [`fuigo_agent::Agent`].
    ///
    /// Populated once at session spawn.
    /// Reused by `handle_rebuild_agent_for_definition` to build a fresh `Agent`.
    /// That happens when the user picks a model with a different `agent_type` before sending any user message.
    /// A fresh `Agent` covers the system prompt, the [`fuigo_tools::bridge::ToolBridge`], and the tool registry.
    /// It also covers tool name aliases, the compaction policy, and the reminder policy.
    ///
    /// See [`crate::session::agent_rebuild`] for the canonical-construction invariant.
    pub(crate) rebuild_spec: Arc<crate::session::agent_rebuild::AgentRebuildSpec>,
    /// Resolved vision model ID for auxiliary image processing.
    /// Populated from `Config.image_description_model` at spawn.
    pub(crate) image_description_model: String,
    /// Cache auxiliary image outputs by content and prompt fingerprint.
    pub(crate) image_describe_cache: Arc<crate::session::image_describe::ImageDescribeCache>,
    /// Per-subagent token state keyed by `subagent_id`; sums into goal totals via [`Self::goal_tokens`].
    pub(crate) subagent_token_records: parking_lot::Mutex<HashMap<String, SubagentTokenRecord>>,
    pub(crate) workspace_ops: fuigo_workspace::WorkspaceOps,
    /// Template for building trace configs on synthetic auto-wake turns.
    /// Captured from the first real user prompt's trace config so synthetic turns can upload artifacts using the same bucket/method.
    pub(crate) trace_config_template: std::cell::RefCell<Option<TraceConfigTemplate>>,
    /// Layer-3 LazinessDetector: monotonic counter bumped whenever a fresh (non-synthetic) user prompt arrives at the actor.
    /// `maybe_fire_laziness_check` snapshots the value at start and polls for changes in its idle-wait loop.
    ///
    /// **vs. `tokio::sync::Notify`** (the original design): generation-counter snapshot-and-compare avoids the stored-permit hazard.
    /// A `notify_one()` emitted before the classifier spawns would make the spawn-later `.notified()` arm fire immediately.
    /// That would abort the classifier on the very first idle period after any real turn.
    /// An `AtomicU64` has no such hazard.
    ///
    /// **vs. `tokio::sync::watch::Sender<u64>`** (the mirror design used for `ModelsManager::model_switch_watch`): there is only one consumer here.
    /// The only reader of `user_input_generation` is the per-actor laziness task's snapshot-and-compare.
    /// No main-loop subscriber needs a wake-on-change for user input (the prompt handler is itself the *producer*, in the same task).
    /// `tokio::sync::watch::Sender` is internally lock-bearing (an `RwLock<T>` per `tokio` source).
    /// Adopting it for this field would re-introduce a per-actor lock for a use case an `AtomicU64` already covers correctly.
    /// Model-switch differs because its main-loop arm DOES need a wakeup to zero the per-session nudge counter.
    /// The watch channel's `.changed()` is the right primitive there.
    pub(crate) user_input_generation: std::sync::atomic::AtomicU64,
    /// Session-scoped `--laziness-debug-log <path>`.
    /// When `Some`, the Layer-3 classifier fires after every turn end (bypassing the idle wait, the per-model enable gate, and the nudge cap).
    /// The full outcome is appended as a JSONL line to this file.
    /// Observation-only: no nudges are ever injected when this is `Some`.
    /// `Arc<Path>` because the path is immutable after session spawn.
    /// Concurrent appends rely on `O_APPEND`'s atomic guarantee for writes under `PIPE_BUF` (JSONL lines fit).
    pub(crate) laziness_debug_log: Option<std::sync::Arc<std::path::Path>>,
    /// Last live-orphan disk scan.
    /// SessionActor is `!Send`, so a `Cell` is enough to throttle mid-turn ticks without a lock.
    pub(crate) last_live_orphan_reconcile: std::cell::Cell<Option<std::time::Instant>>,
}
/// Template for building trace configs on synthetic auto-wake turns.
///
/// Captured from the first real user prompt's `TraceExportConfig`.
/// Synthetic turns can then upload artifacts to the same GCS bucket using the same upload method (direct / proxy).
#[derive(Clone)]
pub(crate) struct TraceConfigTemplate {
    pub(crate) bucket_url: Option<String>,
    pub(crate) upload_method: crate::session::repo_changes::UploadMethod,
}
impl SessionActor {
    fn signals_handle(&self) -> SessionSignalsHandle {
        self.feedback_manager.signals_handle()
    }
    fn emit_event(&self, event: crate::session::events::Event) {
        self.events.emit(event);
    }
    fn emit_turn_ended(
        &self,
        outcome: crate::session::events::TurnOutcomeLabel,
        category: Option<crate::session::events::CancellationCategory>,
        context: Option<serde_json::Value>,
    ) {
        self.events.emit_turn_ended(outcome, category, context);
    }
    /// Current model ID for OTLP span attributes.
    /// Reads from chat_state_handle so it always reflects the latest model override; no stale cached field.
    /// Returns "unknown" if no sampling config is set.
    async fn current_model_id(&self) -> String {
        self.chat_state_handle
            .get_sampling_config()
            .await
            .map(|c| c.model)
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "unknown".to_string())
    }
    fn session_id_string(&self) -> String {
        self.session_info.id.0.to_string()
    }
    /// Send a before-turn hook via the local workspace channel.
    /// Fire-and-forget; failures are logged but do not interrupt the turn.
    async fn send_before_turn_event(
        &self,
        payload: fuigo_tool_protocol::turn_hook::BeforeTurnPayload,
    ) {
        self.workspace_ops
            .on_before_turn(&self.session_id_string(), &payload)
            .await;
    }
    /// Send an after-turn hook via the local workspace channel.
    /// Fire-and-forget; failures are logged but do not interrupt the turn.
    #[tracing::instrument(
        name = "session.after_turn",
        skip_all,
        fields(session_id = %self.session_info.id.0, turn_number = payload.turn_number)
    )]
    async fn send_after_turn_event(
        &self,
        payload: fuigo_tool_protocol::turn_hook::AfterTurnPayload,
    ) {
        self.workspace_ops
            .on_after_turn(&self.session_id_string(), &payload)
            .await;
    }
    /// Compute the live command availability snapshot for this session.
    ///
    /// Convenience wrapper that fetches the toolset and delegates to `build_command_availability`.
    /// Use this on the inbound resolve path.
    /// The outbound advertise path enumerates tools once and shares the slice across both calls (see `send_available_commands_update`).
    async fn command_availability(&self) -> slash_commands::CommandAvailability {
        #[cfg(test)]
        crate::session::slash_authority::record_command_availability_call();
        let tool_names = self.registered_tool_names().await;
        let has_workflow_runs = !self.workflow_tracker().await.lock().list().is_empty();
        let availability = self.build_command_availability(&tool_names, has_workflow_runs);
        if !self.goal_runs_on_workflow_engine() {
            self.maybe_reconcile_active_goal_without_harness().await;
        }
        self.maybe_reconcile_active_goal_without_plan().await;
        availability
    }
    /// Compute command availability without workflow-manager reads or goal reconciliation.
    async fn command_availability_for_skill_projection(
        &self,
    ) -> slash_commands::CommandAvailability {
        #[cfg(test)]
        crate::session::slash_authority::record_command_availability_call();
        let tool_names = self.registered_tool_names().await;
        self.build_local_command_availability(&tool_names)
    }
    /// Build the `CommandAvailability` snapshot from a precomputed slice of tool names plus the live session-scoped capability state.
    ///
    /// Single source of truth for the seven gate fields.
    /// Both `command_availability` (resolve path) and `send_available_commands_update` (advertise path) call this so the two paths can never drift.
    fn build_command_availability(
        &self,
        tool_names: &[String],
        has_workflow_runs: bool,
    ) -> slash_commands::CommandAvailability {
        let mut availability = self.build_local_command_availability(tool_names);
        availability.goal = if self.goal_runs_on_workflow_engine() {
            self.sync_goal_harness()
        } else {
            self.sync_goal_harness_from_tools(tool_names)
        };
        availability.workflow_management = has_workflow_runs;
        availability
    }
    fn build_local_command_availability(
        &self,
        tool_names: &[String],
    ) -> slash_commands::CommandAvailability {
        use fuigo_tools::implementations::memory::{MEMORY_GET_TOOL_NAME, MEMORY_SEARCH_TOOL_NAME};
        let memory_read_registered = tool_names
            .iter()
            .any(|n| n == MEMORY_SEARCH_TOOL_NAME || n == MEMORY_GET_TOOL_NAME);
        let goal = if self.goal_runs_on_workflow_engine() {
            self.goal_enabled
        } else {
            goal_slash_and_harness_available(self.goal_enabled, tool_names)
        };
        slash_commands::CommandAvailability {
            feedback: self.feedback_manager.is_enabled(),
            memory: self.memory.is_enabled() && memory_read_registered,
            memory_configured: self.memory.backend_params.is_some(),
            scheduler: tool_names.iter().any(|n| {
                n == fuigo_tools::implementations::fuigo_build::SCHEDULER_CREATE_TOOL_NAME
            }),
            // Always on: an untrusted folder now loads no hooks at all, and /hooks-trust (the way out) and /hooks-add (the way in)
            // must stay reachable with an empty registry
            hooks: true,
            plugins: self.plugin_registry.borrow().is_some(),
            goal,
            workflows: tool_names.iter().any(|n| {
                n == fuigo_tools::implementations::fuigo_build::workflow::WORKFLOW_TOOL_NAME
            }),
            workflow_management: false,
            peers_influenced: self.tool_context.peer_influence.is_set(),
        }
    }
    /// Names of every tool registered with the session's tool bridge.
    ///
    /// Allocates one `Vec<String>` per call.
    /// Callers that need both gating and the wire payload should call once and pass the slice to `build_command_availability`.
    async fn registered_tool_names(&self) -> Vec<String> {
        let bridge = self.agent.borrow().tool_bridge().clone();
        bridge
            .tool_definitions()
            .await
            .into_iter()
            .map(|td| td.function.name)
            .collect()
    }
    pub(crate) async fn workflow_tracker(
        &self,
    ) -> Arc<parking_lot::Mutex<crate::session::workflow::tracker::WorkflowTracker>> {
        self.workflow_manager.lock().await.tracker()
    }
    pub(crate) fn goal_runs_on_workflow_engine(&self) -> bool {
        self.background_workflows_enabled
    }
    /// Uses `AgentMessageChunk` so the text appears in the conversation scrollback.
    /// Then flushes the replay buffer so the text is delivered before the turn ends.
    async fn send_slash_command_output(&self, text: &str) {
        self.send_slash_command_output_with_meta(text, None).await;
    }
    async fn send_host_turn_slash_command_output(&self, text: &str) {
        let mut chunk_meta = serde_json::Map::new();
        chunk_meta.insert(
            crate::session::storage::HOST_TURN_META_KEY.into(),
            serde_json::json!(true),
        );
        self.send_slash_command_output_with_meta(text, Some(chunk_meta))
            .await;
    }
    async fn send_slash_command_output_with_meta(
        &self,
        text: &str,
        meta: Option<serde_json::Map<String, serde_json::Value>>,
    ) {
        self.send_update(
            acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                    text.to_string(),
                )))
                .meta(meta),
            ),
            None,
        )
        .await;
        if let Err(e) = crate::session::replay_events::flush_replay_actor(&self.event_tx).await {
            tracing::warn!(?e, "flush_replay_actor failed");
        }
    }
    async fn send_feedback_notification(&self, request: crate::session::feedback::FeedbackRequest) {
        self.send_fuigo_notification(FuigoSessionUpdate::FeedbackRequest(request.into()))
            .await;
    }
}
impl SessionActor {
    /// Used by async methods that need to drop the `RefCell::Ref<Agent>` borrow before awaiting.
    /// `Arc::clone` is cheap, and an outstanding `Ref` across `.await` would panic if anything on the suspended path did `self.agent.borrow_mut()`.
    fn tool_bridge_handle(&self) -> Arc<fuigo_tools::bridge::ToolBridge> {
        Arc::clone(self.agent.borrow().tool_bridge())
    }
}
const PROMPT_CONTEXT_FILENAME: &str = "prompt_context.json";
/// Persist the structured prompt context to `{session_dir}/prompt_context.json`.
///
/// This is best-effort: failures are logged but do not block session creation.
/// The saved JSON enables deterministic re-rendering and `fuigo prompt --json` inspection.
/// It also enables post-hoc debugging of what went into a session's system prompt.
/// F5-C4: every session file here is written through the session's writer; with none it is skipped with a warning.
fn session_writer_or_warn<'w>(
    session_info: &SessionInfo,
    writer: Option<&'w fuigo_session_writer::SessionWriter>,
    what: &str,
) -> Option<&'w fuigo_session_writer::SessionWriter> {
    if writer.is_none() {
        tracing::warn!(session_id = %session_info.id.0, what, "no session writer: not writing the session file");
    }
    writer
}
fn save_prompt_context(
    session_info: &SessionInfo,
    writer: Option<&fuigo_session_writer::SessionWriter>,
    prompt_context: &fuigo_agent::PromptContext,
) {
    let Some(writer) = session_writer_or_warn(session_info, writer, PROMPT_CONTEXT_FILENAME) else {
        return;
    };
    match serde_json::to_string_pretty(prompt_context) {
        Ok(json) => {
            if let Err(e) = write_prompt_context_in(writer, json) {
                tracing::warn!(?e, "failed to write prompt_context.json");
            }
        }
        Err(e) => {
            tracing::warn!(?e, "failed to serialize PromptContext");
        }
    }
}
/// Write `prompt_context.json` owner-only like every other session file (P145), as the session's writer.
fn write_prompt_context_in(
    writer: &fuigo_session_writer::SessionWriter,
    json: String,
) -> std::io::Result<()> {
    writer.replace_atomic_sync(PROMPT_CONTEXT_FILENAME, json.as_bytes())
}
const SYSTEM_PROMPT_FILENAME: &str = "system_prompt.txt";
/// Synchronously and atomically rewrite `{session_dir}/chat_history.jsonl`, as the session's writer (an owner-only
/// temporary sibling, synced and renamed over it).
///
/// Callers use this for a *synchronous* on-disk snapshot at spawn / initialize / agent-rebuild.
/// `chat_state_handle.replace_conversation` persists the same content, but only after two async actor hops.
/// So a reload that races the first prompt could otherwise read the bare pre-enrichment template.
/// Whichever atomic `rename` lands last wins and the content is identical, so the two writes can never produce a torn
/// file. Best-effort with a logged failure.
fn persist_chat_history_jsonl_sync(
    session_info: &SessionInfo,
    writer: Option<&fuigo_session_writer::SessionWriter>,
    conversation: &[ConversationItem],
) {
    let Some(writer) = session_writer_or_warn(session_info, writer, "chat_history.jsonl") else {
        return;
    };
    let final_path = writer
        .dir()
        .join(crate::session::storage::CHAT_HISTORY_FILE);
    // A load-time repair that could not be backed up holds back every rewrite until the backup exists (P96).
    if let Err(e) =
        crate::session::storage::jsonl::load_repair::rewrite_gate_as(&final_path, Some(writer))
    {
        tracing::warn!(session_id = %session_info.id.0, ?e,
            "persist_chat_history_jsonl_sync: not rewriting chat_history.jsonl, its pre-repair backup could not be made");
        return;
    }
    // The writer's rewrite of chat_history.jsonl also clears a compaction witness it supersedes (P111).
    let result = crate::session::storage::to_jsonl_bytes(conversation)
        .and_then(|buf| crate::session::storage::write_bytes_atomic_as(writer, &final_path, &buf));
    if let Err(e) = result {
        tracing::warn!(session_id = %session_info.id.0, ?e,
            "persist_chat_history_jsonl_sync: failed to persist chat_history.jsonl");
    }
}
/// Persist the exact rendered system prompt to `{session_dir}/system_prompt.txt`.
/// Should match the first System entry in `chat_history.jsonl` modulo trailing newlines (`canonical_system_prompt_eq`).
/// A trailing-newline-only difference is benign; this artifact is a convenience mirror, and the conversation head stays the source of truth.
fn save_system_prompt(
    session_info: &SessionInfo,
    writer: Option<&fuigo_session_writer::SessionWriter>,
    system_prompt: &str,
) {
    let Some(writer) = session_writer_or_warn(session_info, writer, SYSTEM_PROMPT_FILENAME) else {
        return;
    };
    if let Err(e) = write_system_prompt_in(writer, system_prompt) {
        tracing::warn!(?e, "failed to write system_prompt.txt");
    }
}
/// Write `system_prompt.txt` owner-only (P145, see [`write_prompt_context_in`]), as the session's writer.
fn write_system_prompt_in(
    writer: &fuigo_session_writer::SessionWriter,
    system_prompt: &str,
) -> std::io::Result<()> {
    writer.replace_atomic_sync(SYSTEM_PROMPT_FILENAME, system_prompt.as_bytes())
}
const SYSTEM_PROMPT_OVERRIDE_FILENAME: &str = "system_prompt_override.txt";

/// Persist the client `systemPromptOverride` to `{session_dir}/system_prompt_override.txt`.
/// The `System` item alone cannot say whether its text was a client override or a rendered template, so a cold reload
/// that is not handed the override again would otherwise forget it and let the next model switch replace it.
fn save_system_prompt_override(
    session_info: &SessionInfo,
    writer: Option<&fuigo_session_writer::SessionWriter>,
    system_prompt: &str,
) {
    let Some(writer) =
        session_writer_or_warn(session_info, writer, SYSTEM_PROMPT_OVERRIDE_FILENAME)
    else {
        return;
    };
    if let Err(e) =
        writer.replace_atomic_sync(SYSTEM_PROMPT_OVERRIDE_FILENAME, system_prompt.as_bytes())
    {
        tracing::warn!(?e, "failed to write system_prompt_override.txt");
    }
}

/// The `systemPromptOverride` this session was created or attached with, as persisted; `None` when it never had one.
pub(crate) fn initial_system_prompt_override(session_info: &SessionInfo) -> Option<String> {
    let dir = crate::session::persistence::session_dir(session_info);
    std::fs::read_to_string(dir.join(SYSTEM_PROMPT_OVERRIDE_FILENAME))
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Load the canonical system prompt from `{session_dir}/system_prompt.txt`.
///
/// Returns `None` for sessions created before this artifact existed.
/// Callers should fall back to extracting from `chat_history.jsonl` if absent.
#[expect(dead_code, reason = "API for future viewers/debug tools")]
pub(crate) fn load_system_prompt(session_info: &SessionInfo) -> Option<String> {
    let dir = crate::session::persistence::session_dir(session_info);
    load_system_prompt_from_dir(&dir)
}
fn load_system_prompt_from_dir(session_dir: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(session_dir.join(SYSTEM_PROMPT_FILENAME)).ok()
}
/// Load the canonical prompt context from `{session_dir}/prompt_context.json`.
///
/// Returns `None` for sessions without a persisted context.
#[expect(dead_code, reason = "API for future viewers/debug tools")]
pub(crate) fn load_prompt_context(
    session_info: &SessionInfo,
) -> Option<fuigo_agent::PromptContext> {
    let dir = crate::session::persistence::session_dir(session_info);
    load_prompt_context_from_dir(&dir)
}
fn load_prompt_context_from_dir(
    session_dir: &std::path::Path,
) -> Option<fuigo_agent::PromptContext> {
    let json = std::fs::read_to_string(session_dir.join(PROMPT_CONTEXT_FILENAME)).ok()?;
    serde_json::from_str(&json)
        .map_err(|e| tracing::warn!(?e, "failed to deserialize prompt_context.json"))
        .ok()
}
#[cfg(test)]
#[path = "acp_session_tests/client_hooks_tests.rs"]
mod client_hooks_tests;
#[cfg(test)]
#[path = "acp_session_tests/compaction_agent_borrow_tests.rs"]
mod compaction_agent_borrow_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/managed_hooks_tests.rs"]
mod managed_hooks_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/replace_system_prompt_tests.rs"]
mod replace_system_prompt_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/support.rs"]
pub(crate) mod support;
#[cfg(test)]
#[path = "acp_session_tests/usage_categories_tests.rs"]
mod usage_categories_tests;
#[cfg(test)]
mod managed_gateway_descriptor_tests {
    use super::*;
    use fuigo_tools::types::output::{MCPOutput, ToolOutput};
    use fuigo_tools::types::tool::{ToolKind, ToolNamespace};
    #[derive(Debug, Default)]
    struct FixtureMcpTool;
    impl fuigo_tools::types::tool_metadata::ToolMetadata for FixtureMcpTool {
        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> ToolNamespace {
            ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "fixture"
        }
    }
    impl fuigo_tool_runtime::Tool for FixtureMcpTool {
        type Args = serde_json::Value;
        type Output = ToolOutput;
        fn id(&self) -> fuigo_tool_protocol::ToolId {
            fuigo_tool_protocol::ToolId::new("server__tool").expect("valid")
        }
        fn description(
            &self,
            _ctx: &::fuigo_tool_runtime::ListToolsContext,
        ) -> fuigo_tool_types::ToolDescription {
            fuigo_tool_types::ToolDescription::new("server__tool", "fixture")
        }
        async fn run(
            &self,
            _ctx: fuigo_tool_runtime::ToolCallContext,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, fuigo_tool_runtime::ToolError> {
            Ok(ToolOutput::MCP(MCPOutput::okay_output(
                "server__tool".to_string(),
                "server".to_string(),
                "ok".to_string(),
            )))
        }
    }
    #[tokio::test]
    async fn refresh_snapshot_indexes_only_admitted_gateway_tools() {
        let bridge = Arc::new(crate::tools::bridge::ToolBridge::for_test());
        bridge
            .register_mcp_tools(
                "server__tool".to_string(),
                FixtureMcpTool,
                Some(serde_json::json!({"type": "object"})),
            )
            .await
            .expect("local fixture registration succeeds");
        let mcp_state = Arc::new(TokioMutex::new(McpState::new(vec![])));
        let managed = crate::session::managed_mcp::ManagedMcpStateHandle::default();
        {
            let mut state = managed.lock().await;
            state.enable_gateway_tools();
            let epoch = state.start_gateway_tool_fetch().unwrap();
            assert!(state.complete_gateway_tool_fetch(
                epoch,
                crate::session::managed_mcp::GatewayToolCatalog {
                    tools: vec![
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "server".to_string(),
                            connector_name: "Gateway Collision".to_string(),
                            tool_id: "tool".to_string(),
                            tool_name: "Collision".to_string(),
                            call_id: "gateway.collision".to_string(),
                            description: "Gateway collision".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "gateway".to_string(),
                            connector_name: "Gateway".to_string(),
                            tool_id: "search".to_string(),
                            tool_name: "Search".to_string(),
                            call_id: "gateway.search".to_string(),
                            description: "Gateway search".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                    ],
                    total_tools: 2,
                    connectors_needing_reauth: vec![],
                }
            ));
        }
        let snapshot = Arc::new(std::sync::Mutex::new(
            crate::session::tool_index::ToolMetadataSnapshot::default(),
        ));
        refresh_mcp_snapshot_for_test(bridge, mcp_state, managed, snapshot.clone()).await;
        let snapshot = snapshot.lock().unwrap();
        let names: std::collections::HashSet<&str> = snapshot
            .tools
            .iter()
            .map(|tool| tool.qualified_name.as_str())
            .collect();
        assert!(names.contains("gateway__search"));
        let server_tool = snapshot
            .tools
            .iter()
            .find(|tool| tool.qualified_name == "server__tool")
            .expect("local MCP tool remains indexed");
        assert_eq!(server_tool.server_name, "server");
        assert_eq!(server_tool.description, "fixture");
    }
    #[tokio::test]
    async fn refresh_snapshot_excludes_disabled_gateway_tools_and_connectors() {
        let bridge = Arc::new(crate::tools::bridge::ToolBridge::for_test());
        let mcp_state = Arc::new(TokioMutex::new(McpState::new(vec![])));
        let managed = crate::session::managed_mcp::ManagedMcpStateHandle::default();
        {
            let mut state = managed.lock().await;
            state.enable_gateway_tools();
            let epoch = state.start_gateway_tool_fetch().unwrap();
            assert!(state.complete_gateway_tool_fetch(
                epoch,
                crate::session::managed_mcp::GatewayToolCatalog {
                    tools: vec![
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "linear".to_string(),
                            connector_name: "Linear".to_string(),
                            tool_id: "list_issues".to_string(),
                            tool_name: "List".to_string(),
                            call_id: "linear.list_issues".to_string(),
                            description: "List issues".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "linear".to_string(),
                            connector_name: "Linear".to_string(),
                            tool_id: "create_issue".to_string(),
                            tool_name: "Create".to_string(),
                            call_id: "linear.create_issue".to_string(),
                            description: "Create issue".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "slack".to_string(),
                            connector_name: "Slack".to_string(),
                            tool_id: "search".to_string(),
                            tool_name: "Search".to_string(),
                            call_id: "slack.search".to_string(),
                            description: "Search Slack".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                    ],
                    total_tools: 3,
                    connectors_needing_reauth: vec![],
                }
            ));
        }
        let snapshot = Arc::new(std::sync::Mutex::new(
            crate::session::tool_index::ToolMetadataSnapshot::default(),
        ));
        let disabled: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::from([
                (
                    "linear".to_string(),
                    std::collections::HashSet::from(["linear__create_issue".to_string()]),
                ),
                (
                    crate::util::config::MANAGED_GATEWAY_DISABLED_CONNECTORS_KEY.to_string(),
                    std::collections::HashSet::from(["slack".to_string()]),
                ),
            ]);
        refresh_mcp_snapshot_for_test_with_disabled(
            bridge,
            mcp_state,
            managed,
            snapshot.clone(),
            &disabled,
        )
        .await;
        let snapshot = snapshot.lock().unwrap();
        let names: std::collections::HashSet<&str> = snapshot
            .tools
            .iter()
            .map(|tool| tool.qualified_name.as_str())
            .collect();
        assert!(names.contains("linear__list_issues"));
        assert!(!names.contains("linear__create_issue"));
        assert!(!names.contains("slack__search"));
    }
}
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/bang_controls_tests.rs"]
mod bang_controls_tests;
/// Edit diffs name the path the tool writes.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create files and symlinks in test-owned temp dirs"
)]
#[cfg(all(test, unix))]
#[path = "acp_session_tests/edit_diff_path_tests.rs"]
mod edit_diff_path_tests;
/// ToolBridge must route file operations through the injected FileSystem, not direct disk I/O.
/// When `.with_fs()` is dropped from the builder, tools fall back to LocalFs and ACP client-side enforcement stops working.
#[cfg(test)]
#[path = "acp_session_tests/fs_injection_regression_tests.rs"]
mod fs_injection_regression_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/interjection_actor_tests.rs"]
mod interjection_actor_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/mcp_argument_coercion_tests.rs"]
mod mcp_argument_coercion_tests;
#[cfg(test)]
#[path = "acp_session_tests/mcp_progress_order_tests.rs"]
mod mcp_progress_order_tests;
#[cfg(test)]
#[path = "acp_session_tests/observability_bridge_mapping_tests.rs"]
mod observability_bridge_mapping_tests;
#[cfg(test)]
#[path = "acp_session_tests/p133_config_notice_tests.rs"]
mod p133_config_notice_tests;
#[cfg(test)]
#[path = "acp_session_tests/permission_auto_mode_tests.rs"]
mod permission_auto_mode_tests;
#[cfg(test)]
#[path = "acp_session_tests/permission_prompt_notification_tests.rs"]
mod permission_prompt_notification_tests;
/// Tests that a resume re-parks the parked `exit_plan_mode` approval.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/plan_approval_resume_tests.rs"]
mod plan_approval_resume_tests;
/// Mixed-batch plan.md write and exit_plan_mode snapshot.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/plan_exit_batch_barrier_tests.rs"]
mod plan_exit_batch_barrier_tests;
/// Plan-mode edit gate: read-only except the plan file, even under allow-all.
#[cfg(test)]
#[path = "acp_session_tests/plan_mode_edit_gate_tests.rs"]
mod plan_mode_edit_gate_tests;
/// Mid-turn plan-mode toggle: immediate activation and buffered reminder.
#[cfg(test)]
#[path = "acp_session_tests/plan_mode_midturn_tests.rs"]
mod plan_mode_midturn_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/pre_tool_use_decision_tests.rs"]
mod pre_tool_use_decision_tests;
/// Tests for [`conversation_has_project_instructions`], the idempotence helper that gates the spawn-time AGENTS.md / CLAUDE.md injector.
#[cfg(test)]
#[path = "acp_session_tests/project_instructions_idempotence_tests.rs"]
mod project_instructions_idempotence_tests;
#[cfg(test)]
#[path = "acp_session_tests/prompt_gate_tests.rs"]
mod prompt_gate_tests;
#[cfg(test)]
#[path = "acp_session_tests/prompt_mode_transition_tests.rs"]
mod prompt_mode_transition_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/prompt_queue_actor_tests.rs"]
mod prompt_queue_actor_tests;
/// Regression coverage for the per-turn `record_token_usage` path.
#[cfg(test)]
#[path = "acp_session_tests/record_response_token_usage_tests.rs"]
mod record_response_token_usage_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/replay_buffer_send_update_tests.rs"]
mod replay_buffer_send_update_tests;
#[cfg(test)]
#[path = "acp_session_tests/reverse_request_session_id_tests.rs"]
mod reverse_request_session_id_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/rewind_cross_compaction_tests.rs"]
mod rewind_cross_compaction_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/rewind_synthetic_turn_tests.rs"]
mod rewind_synthetic_turn_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures write a test FUIGO_HOME, a fixture directory and the process cwd in their own process"
)]
#[cfg(all(test, target_os = "linux"))]
#[path = "acp_session_tests/share_session_tests.rs"]
mod share_session_tests;
/// `/ship` and `/steward` never-merge rule at the tool gate.
#[cfg(test)]
#[path = "acp_session_tests/ship_guard_gate_tests.rs"]
mod ship_guard_gate_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/slash_authority_turn_tests.rs"]
mod slash_authority_turn_tests;
/// Pins the `SubagentFinished` usage-fold attribution gate.
#[cfg(test)]
#[path = "acp_session_tests/subagent_usage_fold_tests.rs"]
mod subagent_usage_fold_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/turn_completion_emit_tests.rs"]
mod turn_completion_emit_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/u35_session_mode_tests.rs"]
mod u35_session_mode_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/u36_mode_lookup_tests.rs"]
mod u36_mode_lookup_tests;
#[cfg(test)]
mod tool_meta_stamp_tests {
    //! Pin the `fuigo/tool` stamps on the harness emission paths.
    //! Those are the early ToolCall registered by `prepare_tool_call` and the permission-request ToolCallUpdate.
    //! (A dropped `stamp_tool_meta` call would regress silently.)
    use super::replay_buffer_send_update_tests::make_replay_send_update_fixture;
    use super::support::test_agent_with_tools;
    use super::*;
    use fuigo_tools::registry::types::ToolConfig;
    use fuigo_tools::tool_taxonomy::TOOL_META_KEY;
    use fuigo_workspace::permission::PermissionCommand;
    use tokio::sync::mpsc;
    fn read_file_call() -> crate::sampling::types::ToolCallResponse {
        crate::sampling::types::ToolCallResponse {
            id: "call-stamp-1".to_string(),
            kind: "function".to_string(),
            function: crate::sampling::types::ToolCallFunction {
                name: "read_file".to_string(),
                arguments: r#"{"target_file":"/tmp/stamp.txt"}"#.to_string(),
            },
        }
    }
    /// The `fuigo/tool` object from an event's `_meta`, if present.
    fn tool_meta(meta: Option<&acp::Meta>) -> Option<&serde_json::Value> {
        meta.and_then(|m| m.get(TOOL_META_KEY))
    }
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_tool_call_stamps_early_tool_call_and_refinement() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut fixture = make_replay_send_update_fixture().await;
                fixture.actor.agent = std::cell::RefCell::new(
                    test_agent_with_tools(vec![ToolConfig::from_id(
                        "FuigoBuild:read_file".to_string(),
                    )])
                    .await,
                );
                let prepared = fixture
                    .actor
                    .prepare_tool_call(read_file_call(), &mut Vec::new())
                    .await
                    .expect("prepare_tool_call should not error");
                assert!(prepared.is_ok(), "read_file should prepare cleanly");
                let mut early = None;
                let mut refined = None;
                while let Ok(event) = fixture.event_rx.try_recv() {
                    let SessionEvent::Notification(SessionNotification::Acp(n)) = event else {
                        continue;
                    };
                    match &n.update {
                        acp::SessionUpdate::ToolCall(tc) => early = Some(tc.meta.clone()),
                        acp::SessionUpdate::ToolCallUpdate(tu) => {
                            refined = Some(tu.meta.clone());
                        }
                        _ => {}
                    }
                }
                let early = early.expect("early ToolCall emitted");
                let t = tool_meta(early.as_ref()).expect("early ToolCall carries fuigo/tool");
                assert_eq!(t["name"], "read_file");
                assert_eq!(t["kind"], "read");
                assert_eq!(t["namespace"], "fuigo_build");
                assert!(t.get("input").is_none(), "identity-only before parse");
                let refined = refined.expect("refinement ToolCallUpdate emitted");
                let t = tool_meta(refined.as_ref()).expect("refinement carries fuigo/tool");
                assert_eq!(t["input"]["path"], "/tmp/stamp.txt");
            })
            .await;
    }
    #[tokio::test(flavor = "current_thread")]
    async fn permission_request_update_carries_tool_meta() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut fixture = make_replay_send_update_fixture().await;
                fixture.actor.agent = std::cell::RefCell::new(
                    test_agent_with_tools(vec![ToolConfig::from_id(
                        "FuigoBuild:read_file".to_string(),
                    )])
                    .await,
                );
                let (perm_tx, mut perm_rx) = mpsc::unbounded_channel();
                fixture.actor.permissions = PermissionHandle::Actor {
                    cmd_tx: perm_tx,
                    yolo_state: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    auto_state: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    side_query_wired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    yolo_pin: None,
                    deny_read_globs: Arc::new(vec![]),
                    in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    user_prompt_notify: Arc::new(parking_lot::Mutex::new(None)),
                    mode_view: Default::default(),
                };
                let captured: Arc<tokio::sync::Mutex<Option<acp::ToolCallUpdate>>> =
                    Arc::new(tokio::sync::Mutex::new(None));
                let captured_in_task = captured.clone();
                tokio::task::spawn_local(async move {
                    while let Some(cmd) = perm_rx.recv().await {
                        if let PermissionCommand::Request {
                            request:
                                PermissionRequest {
                                    tool_call_update, ..
                                },
                            respond_to,
                            ..
                        } = cmd
                        {
                            *captured_in_task.lock().await = Some(tool_call_update);
                            let _ = respond_to.send(
                                fuigo_workspace::permission::PermissionResolution {
                                    decision: Decision::Allow,
                                    event: None,
                                },
                            );
                        }
                    }
                });
                let prepared = fixture
                    .actor
                    .prepare_tool_call(read_file_call(), &mut Vec::new())
                    .await
                    .expect("prepare_tool_call should not error");
                assert!(prepared.is_ok(), "allowed read_file should prepare cleanly");
                let update = captured
                    .lock()
                    .await
                    .take()
                    .expect("permission request must have been issued");
                let t = tool_meta(update.meta.as_ref())
                    .expect("permission-request ToolCallUpdate carries fuigo/tool");
                assert_eq!(t["name"], "read_file");
                assert_eq!(t["kind"], "read");
                assert_eq!(t["input"]["path"], "/tmp/stamp.txt");
            })
            .await;
    }
    /// P184: the ACP session asks permission for an `apply_patch` call with every file the patch writes, parsed from
    /// the input that runs, so the manager can judge each one.
    #[tokio::test(flavor = "current_thread")]
    async fn apply_patch_permission_request_carries_every_target() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut fixture = make_replay_send_update_fixture().await;
                fixture.actor.agent = std::cell::RefCell::new(
                    test_agent_with_tools(vec![ToolConfig::from_id(
                        "Codex:apply_patch".to_string(),
                    )])
                    .await,
                );
                let (perm_tx, mut perm_rx) = mpsc::unbounded_channel();
                fixture.actor.permissions = PermissionHandle::Actor {
                    cmd_tx: perm_tx,
                    yolo_state: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    auto_state: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    side_query_wired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    yolo_pin: None,
                    deny_read_globs: Arc::new(vec![]),
                    in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    user_prompt_notify: Arc::new(parking_lot::Mutex::new(None)),
                    mode_view: Default::default(),
                };
                let captured = Arc::new(tokio::sync::Mutex::new(None));
                let captured_in_task = captured.clone();
                tokio::task::spawn_local(async move {
                    while let Some(cmd) = perm_rx.recv().await {
                        if let PermissionCommand::Request {
                            request,
                            respond_to,
                            ..
                        } = cmd
                        {
                            *captured_in_task.lock().await =
                                Some((request.access.clone(), request.edit_targets.clone()));
                            let _ = respond_to.send(
                                fuigo_workspace::permission::PermissionResolution {
                                    decision: Decision::Reject("test".to_owned()),
                                    event: None,
                                },
                            );
                        }
                    }
                });
                let patch = "*** Begin Patch\n*** Add File: .git/hooks/pre-commit\n+x\n*** Update File: src/a.rs\n*** Move to: secrets/a.rs\n@@\n-a\n+b\n*** End Patch";
                let call = crate::sampling::types::ToolCallResponse {
                    id: "call-patch-1".to_string(),
                    kind: "function".to_string(),
                    function: crate::sampling::types::ToolCallFunction {
                        name: "apply_patch".to_string(),
                        arguments: serde_json::json!({ "patch": patch }).to_string(),
                    },
                };
                let _ = fixture
                    .actor
                    .prepare_tool_call(call, &mut Vec::new())
                    .await
                    .expect("prepare_tool_call should not error");
                let (access, targets) = captured
                    .lock()
                    .await
                    .take()
                    .expect("permission request must have been issued");
                assert!(
                    matches!(&access, fuigo_workspace::permission::AccessKind::Edit(p) if p == "apply_patch"),
                    "{access:?}"
                );
                assert_eq!(
                    targets,
                    Some(fuigo_workspace::permission::EditTargets::Paths(vec![
                        ".git/hooks/pre-commit".to_owned(),
                        "src/a.rs".to_owned(),
                        "secrets/a.rs".to_owned(),
                    ]))
                );
            })
            .await;
    }
    /// P174: the ACP session asks permission for a codex `read_file` call with a `files` list carrying every file the
    /// call reads, from the input that runs, so the manager can judge each one.
    #[tokio::test(flavor = "current_thread")]
    async fn read_file_permission_request_carries_every_path() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut fixture = make_replay_send_update_fixture().await;
                fixture.actor.agent = std::cell::RefCell::new(
                    test_agent_with_tools(vec![ToolConfig::from_id("Codex:read_file".to_string())])
                        .await,
                );
                let (perm_tx, mut perm_rx) = mpsc::unbounded_channel();
                fixture.actor.permissions = PermissionHandle::Actor {
                    cmd_tx: perm_tx,
                    yolo_state: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    auto_state: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    side_query_wired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    yolo_pin: None,
                    deny_read_globs: Arc::new(vec![]),
                    in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    user_prompt_notify: Arc::new(parking_lot::Mutex::new(None)),
                    mode_view: Default::default(),
                };
                let captured = Arc::new(tokio::sync::Mutex::new(None));
                let captured_in_task = captured.clone();
                tokio::task::spawn_local(async move {
                    while let Some(cmd) = perm_rx.recv().await {
                        if let PermissionCommand::Request {
                            request,
                            respond_to,
                            ..
                        } = cmd
                        {
                            *captured_in_task.lock().await =
                                Some((request.access.clone(), request.read_targets.clone()));
                            let _ = respond_to.send(
                                fuigo_workspace::permission::PermissionResolution {
                                    decision: Decision::Reject("test".to_owned()),
                                    event: None,
                                },
                            );
                        }
                    }
                });
                let call = crate::sampling::types::ToolCallResponse {
                    id: "call-read-1".to_string(),
                    kind: "function".to_string(),
                    function: crate::sampling::types::ToolCallFunction {
                        name: "read_file".to_string(),
                        arguments: serde_json::json!({
                            "files": [{ "path": "/w/ok.txt" }, { "path": "/w/secrets/key" }]
                        })
                        .to_string(),
                    },
                };
                let _ = fixture
                    .actor
                    .prepare_tool_call(call, &mut Vec::new())
                    .await
                    .expect("prepare_tool_call should not error");
                let (access, targets) = captured
                    .lock()
                    .await
                    .take()
                    .expect("permission request must have been issued");
                assert!(
                    matches!(&access, fuigo_workspace::permission::AccessKind::Read(_)),
                    "{access:?}"
                );
                assert_eq!(
                    targets,
                    Some(fuigo_workspace::permission::ReadTargets {
                        paths: vec!["/w/ok.txt".to_owned(), "/w/secrets/key".to_owned()],
                        resolution: fuigo_workspace::permission::ReadResolution::Literal,
                    })
                );
            })
            .await;
    }
}
/// Drop guard that records aggregate turn metrics on the current tracing span
struct TurnMetrics {
    turn_tool_count: u64,
    turn_model_calls: u64,
    span: tracing::Span,
}
impl TurnMetrics {
    fn new() -> Self {
        Self {
            turn_tool_count: 0,
            turn_model_calls: 0,
            span: tracing::Span::current(),
        }
    }
    fn record_model_response(&mut self, num_tool_calls: usize) {
        self.turn_model_calls += 1;
        self.turn_tool_count += num_tool_calls as u64;
    }
}
impl Drop for TurnMetrics {
    fn drop(&mut self) {
        self.span.record("turn_tool_count", self.turn_tool_count);
        self.span.record("turn_model_calls", self.turn_model_calls);
    }
}
/// Token rotation on the sampler/inference path is owned by the proactive refresh loop and the per-turn `refresh_token_if_expired`.
/// `handle_sampling_failure` passes auth errors to the caller and never invokes the refresher itself.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/auth_error_no_retry_tests.rs"]
mod auth_error_no_retry_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/auth_retry_budget_tests.rs"]
mod auth_retry_budget_tests;
/// Regression coverage for the auto-wake suppression sweep and shutdown drain.
/// These exercise the helpers added to fix the trailing `<system-reminder>` chat history bug.
#[cfg(test)]
#[path = "acp_session_tests/auto_wake_suppression_tests.rs"]
mod auto_wake_suppression_tests;
#[cfg(test)]
#[path = "acp_session_tests/between_turn_completion_tests.rs"]
mod between_turn_completion_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/budget_denial_tests.rs"]
mod budget_denial_tests;
#[cfg(test)]
#[path = "acp_session_tests/build_tool_parse_error_message_tests.rs"]
mod build_tool_parse_error_message_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/cancel_running_task_tests.rs"]
mod cancel_running_task_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/chat_history_integrity_tests.rs"]
mod chat_history_integrity_tests;
#[cfg(test)]
#[path = "acp_session_tests/context_window_switch_tests.rs"]
mod context_window_switch_tests;

#[cfg(test)]
#[path = "acp_session_tests/turn/disk_full_tests.rs"]
mod disk_full_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/dream_insights_tests.rs"]
mod dream_insights_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/empty_response_retry_status_tests.rs"]
mod empty_response_retry_status_tests;
#[cfg(test)]
#[path = "acp_session_tests/feedback_turn_lookup_tests.rs"]
mod feedback_turn_lookup_tests;
#[cfg(test)]
#[path = "acp_session_tests/goal/goal_budget_count_tests.rs"]
mod goal_budget_count_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/goal_latch_tests.rs"]
mod goal_latch_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/history_backup_owed_tests.rs"]
mod history_backup_owed_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/idle_resume_tests.rs"]
mod idle_resume_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/image_strip_tests.rs"]
mod image_strip_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/inline_auto_compact_flow_tests.rs"]
mod inline_auto_compact_flow_tests;
#[cfg(test)]
#[path = "acp_session_tests/invalid_prompt_snapshot_tests.rs"]
mod invalid_prompt_snapshot_tests;
#[cfg(test)]
#[path = "acp_session_tests/laziness/laziness_debug_tests.rs"]
mod laziness_debug_tests;
#[cfg(test)]
#[path = "acp_session_tests/laziness/laziness_detector_tests.rs"]
mod laziness_detector_tests;
#[cfg(test)]
#[path = "acp_session_tests/laziness/laziness_integration_tests.rs"]
mod laziness_integration_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/length_salvage_tests.rs"]
mod length_salvage_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/limit_denial_tests.rs"]
mod limit_denial_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/load_user_prompts_tests.rs"]
mod load_user_prompts_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/max_turns_bound_tests.rs"]
mod max_turns_bound_tests;
#[cfg(test)]
#[path = "acp_session_tests/mcp_connecting_reminder_tests.rs"]
mod mcp_connecting_reminder_tests;
#[cfg(test)]
#[path = "acp_session_tests/mcp_failed_reminder_tests.rs"]
mod mcp_failed_reminder_tests;
#[cfg(test)]
#[path = "acp_session_tests/media_gen_auth_retry_tests.rs"]
mod media_gen_auth_retry_tests;
#[cfg(test)]
#[path = "acp_session_tests/media_gen_batch_limit_tests.rs"]
mod media_gen_batch_limit_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/memory_config_tests.rs"]
mod memory_config_tests;
#[cfg(test)]
#[path = "acp_session_tests/model_key_persist_tests.rs"]
mod model_key_persist_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/turn/output_schema_ref_tests.rs"]
mod output_schema_ref_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/p42_memory_embed_spawn_tests.rs"]
mod p42_memory_embed_spawn_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/p42_session_delivery_wire_tests.rs"]
mod p42_session_delivery_wire_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/parallel_dispatch_tests.rs"]
mod parallel_dispatch_tests;
#[cfg(test)]
#[path = "acp_session_tests/park_tests.rs"]
mod park_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create files in test-owned temp dirs; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/turn/peer_turn_tools_tests.rs"]
mod peer_turn_tools_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/prompt_context_persistence_tests.rs"]
mod prompt_context_persistence_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/prompt_scope_tests.rs"]
mod prompt_scope_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/rate_limit_backoff_tests.rs"]
mod rate_limit_backoff_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/resume_status_reminder_tests.rs"]
mod resume_status_reminder_tests;
#[cfg(test)]
#[path = "acp_session_tests/session_thread_tests.rs"]
mod session_thread_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/shell_batch_isolation_tests.rs"]
mod shell_batch_isolation_tests;
#[cfg(test)]
#[path = "acp_session_tests/startup_tasks_tests.rs"]
mod startup_tasks_tests;
#[cfg(test)]
#[path = "acp_session_tests/status_line_payload_tests.rs"]
mod status_line_payload_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/stream_retry_discard_tests.rs"]
mod stream_retry_discard_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/stream_retry_r3_pin_tests.rs"]
mod stream_retry_r3_pin_tests;
#[cfg(test)]
#[path = "acp_session_tests/tool_layer_images_bridge_tests.rs"]
mod tool_layer_images_bridge_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/transient_retry_loop_tests.rs"]
mod transient_retry_loop_tests;
/// Turn-level retry on transient sampler failures.
#[cfg(test)]
#[path = "acp_session_tests/transient_retry_tests.rs"]
mod transient_retry_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn/turn_end_guard_tests.rs"]
mod turn_end_guard_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/turn_end_reporting_tests.rs"]
mod turn_end_reporting_tests;
#[cfg(test)]
#[path = "acp_session_tests/turn_start_snapshot_tests.rs"]
mod turn_start_snapshot_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "acp_session_tests/wait_for_mcp_prefix_tests.rs"]
mod wait_for_mcp_prefix_tests;
#[cfg(test)]
#[path = "acp_session_tests/web_search_e2e_tests.rs"]
mod web_search_e2e_tests;
#[cfg(test)]
mod managed_gateway_tool_tests {
    use super::*;
    use fuigo_tools::types::output::{MCPOutput, ToolOutput};
    use fuigo_tools::types::tool::{ToolKind, ToolNamespace};
    use fuigo_tools::types::tool_metadata::ToolMetadata;
    #[derive(Debug)]
    struct FixtureMcpTool;
    impl ToolMetadata for FixtureMcpTool {
        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> ToolNamespace {
            ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "fixture"
        }
    }
    impl fuigo_tool_runtime::Tool for FixtureMcpTool {
        type Args = serde_json::Value;
        type Output = ToolOutput;
        fn id(&self) -> fuigo_tool_protocol::ToolId {
            fuigo_tool_protocol::ToolId::new("server__tool").expect("valid")
        }
        fn description(
            &self,
            _ctx: &::fuigo_tool_runtime::ListToolsContext,
        ) -> fuigo_tool_types::ToolDescription {
            fuigo_tool_types::ToolDescription::new("server__tool", "fixture")
        }
        async fn run(
            &self,
            _ctx: fuigo_tool_runtime::ToolCallContext,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, fuigo_tool_runtime::ToolError> {
            Ok(ToolOutput::MCP(MCPOutput::okay_output(
                "server__tool".to_string(),
                "server".to_string(),
                "ok".to_string(),
            )))
        }
    }
    #[tokio::test]
    async fn refresh_snapshot_seeds_only_admitted_gateway_catalog_entries() {
        let bridge = Arc::new(crate::tools::bridge::ToolBridge::for_test());
        bridge
            .register_mcp_tools(
                "server__tool".to_string(),
                FixtureMcpTool,
                Some(serde_json::json!({"type": "object"})),
            )
            .await
            .expect("local fixture registration succeeds");
        let mcp_state = Arc::new(TokioMutex::new(McpState::new(vec![])));
        let managed = crate::session::managed_mcp::ManagedMcpStateHandle::default();
        {
            let mut state = managed.lock().await;
            state.enable_gateway_tools();
            let epoch = state.start_gateway_tool_fetch().unwrap();
            assert!(state.complete_gateway_tool_fetch(
                epoch,
                crate::session::managed_mcp::GatewayToolCatalog {
                    tools: vec![
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "server".to_string(),
                            connector_name: "Gateway Collision".to_string(),
                            tool_id: "tool".to_string(),
                            tool_name: "Collision".to_string(),
                            call_id: "gateway.collision".to_string(),
                            description: "Gateway collision".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "gateway".to_string(),
                            connector_name: "Gateway".to_string(),
                            tool_id: "search".to_string(),
                            tool_name: "Search".to_string(),
                            call_id: "gateway.search".to_string(),
                            description: "Gateway search".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                    ],
                    total_tools: 2,
                    connectors_needing_reauth: vec![],
                }
            ));
        }
        let snapshot = Arc::new(std::sync::Mutex::new(
            crate::session::tool_index::ToolMetadataSnapshot::default(),
        ));
        refresh_mcp_snapshot_for_test(bridge.clone(), mcp_state, managed, snapshot.clone()).await;
        let catalog = bridge
            .read_resource::<fuigo_tools::types::resources::ManagedGatewayToolCatalog>()
            .await
            .expect("catalog resource should be seeded");
        assert!(catalog.get("gateway__search").is_some());
        assert!(
            catalog.get("server__tool").is_none(),
            "gateway catalog resource must match admitted snapshot and skip local collisions"
        );
    }
    #[tokio::test]
    async fn refresh_snapshot_excludes_disabled_gateway_tools_and_connectors() {
        let bridge = Arc::new(crate::tools::bridge::ToolBridge::for_test());
        let mcp_state = Arc::new(TokioMutex::new(McpState::new(vec![])));
        let managed = crate::session::managed_mcp::ManagedMcpStateHandle::default();
        {
            let mut state = managed.lock().await;
            state.enable_gateway_tools();
            let epoch = state.start_gateway_tool_fetch().unwrap();
            assert!(state.complete_gateway_tool_fetch(
                epoch,
                crate::session::managed_mcp::GatewayToolCatalog {
                    tools: vec![
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "linear".to_string(),
                            connector_name: "Linear".to_string(),
                            tool_id: "list_issues".to_string(),
                            tool_name: "List".to_string(),
                            call_id: "linear.list_issues".to_string(),
                            description: "List issues".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "linear".to_string(),
                            connector_name: "Linear".to_string(),
                            tool_id: "create_issue".to_string(),
                            tool_name: "Create".to_string(),
                            call_id: "linear.create_issue".to_string(),
                            description: "Create issue".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                        crate::session::managed_mcp::GatewayTool {
                            connector_id: "slack".to_string(),
                            connector_name: "Slack".to_string(),
                            tool_id: "search".to_string(),
                            tool_name: "Search".to_string(),
                            call_id: "slack.search".to_string(),
                            description: "Search Slack".to_string(),
                            json_schema: serde_json::json!({"type": "object"}),
                        },
                    ],
                    total_tools: 3,
                    connectors_needing_reauth: vec![],
                }
            ));
        }
        let snapshot = Arc::new(std::sync::Mutex::new(
            crate::session::tool_index::ToolMetadataSnapshot::default(),
        ));
        let disabled: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::from([
                (
                    "linear".to_string(),
                    std::collections::HashSet::from(["linear__create_issue".to_string()]),
                ),
                (
                    crate::util::config::MANAGED_GATEWAY_DISABLED_CONNECTORS_KEY.to_string(),
                    std::collections::HashSet::from(["slack".to_string()]),
                ),
            ]);
        refresh_mcp_snapshot_for_test_with_disabled(
            bridge.clone(),
            mcp_state,
            managed,
            snapshot.clone(),
            &disabled,
        )
        .await;
        let catalog = bridge
            .read_resource::<fuigo_tools::types::resources::ManagedGatewayToolCatalog>()
            .await
            .expect("catalog resource should be seeded");
        assert!(catalog.get("linear__list_issues").is_some());
        assert!(catalog.get("linear__create_issue").is_none());
        assert!(catalog.get("slack__search").is_none());
        let snapshot = snapshot.lock().unwrap();
        let names: std::collections::HashSet<&str> = snapshot
            .tools
            .iter()
            .map(|tool| tool.qualified_name.as_str())
            .collect();
        assert!(names.contains("linear__list_issues"));
        assert!(!names.contains("linear__create_issue"));
        assert!(!names.contains("slack__search"));
    }
}
#[cfg(test)]
#[path = "acp_session_tests/background_subagent_approval_tests.rs"]
mod background_subagent_approval_tests;
#[cfg(test)]
#[path = "acp_session_tests/goal/goal_compaction_reseed_tests.rs"]
mod goal_compaction_reseed_tests;
#[cfg(test)]
#[path = "acp_session_tests/goal/goal_idle_pause_tests.rs"]
mod goal_idle_pause_tests;
#[cfg(test)]
#[path = "acp_session_tests/goal/goal_planner_e2e_tests.rs"]
mod goal_planner_e2e_tests;
#[cfg(test)]
#[path = "acp_session_tests/interjection_tests.rs"]
mod interjection_tests;
#[cfg(test)]
#[path = "acp_session_tests/recap_display_only_tests.rs"]
mod recap_display_only_tests;
#[cfg(test)]
#[path = "acp_session_tests/reminder_policy_tests.rs"]
mod reminder_policy_tests;
#[cfg(test)]
#[path = "acp_session_tests/subagent_handoff_tests.rs"]
mod subagent_handoff_tests;

/// How long the first turn may wait, from the moment the start hooks are dispatched, for `SessionStart` context. The
/// SessionStart default timeout: a hook within it reaches turn 1, a slower one (its own `timeout` can be minutes) never
/// holds a prompt longer, and its context is delivered on the first turn after it finishes.
pub(crate) const SESSION_START_CONTEXT_WAIT: std::time::Duration =
    std::time::Duration::from_secs(5);
