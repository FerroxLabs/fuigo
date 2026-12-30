//! New, exit, cloud, and worktree session dispatchers plus trust and startup actions.
use super::fork::{dispatch_startup_fork_session, worktree_persist_options};
use super::load::dispatch_load_session;
use super::modal::remove_agent_and_cleanup;
use crate::acp::model_state::{EffortTokenError, ModelState};
use crate::acp::tracker::AcpUpdateTracker;
use crate::app::actions::{Action, Effect, SwitchModelError};
use crate::app::agent::{AgentCommand, AgentId, AgentSession, AgentState, DeferredModelSwitch};
use crate::app::agent_view::{ActivePane, AgentView, McpInitProgress};
use crate::app::app_view::{ActiveView, AppView, TrustState};
use crate::app::cancel_latency::TurnEnd;
use crate::app::consent::ConsentState;
use crate::app::dispatch::ctx::{
    SwitchCause, get_active_agent, reseed_tip_for_new_session, show_welcome, switch_to_agent,
};
use crate::app::dispatch::modes::inherit_auto_mode;
use crate::app::dispatch::prompt::{consume_chat_kind, dispatch_initial_prompt};
use crate::app::dispatch::queue::{QueueDrain, maybe_drain_queue, note_peek_page_flip};
use crate::app::dispatch::router::dispatch;
use crate::app::dispatch::status::notify_session_ready;
use crate::app::dispatch::task_result::unregister_session_effect;
use crate::app::dispatch::transcript::extensions_modal_tab_fetches;
use crate::scrollback::block::RenderBlock;
use crate::scrollback::blocks::SessionEvent;
use agent_client_protocol as acp;
use fuigo_shell::sampling::types::ReasoningEffort;
use std::time::Instant;
/// A deferred model switch to apply once the session exists, plus any effort error to report.
/// `switch` is still populated when a `-m` model was stashed even if the effort token failed, so an invalid effort never drops the CLI model override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeferredSwitchOutcome {
    pub switch: Option<DeferredModelSwitch>,
    pub effort_error: Option<EffortTokenError>,
}
/// Resolve the stashed `-m` switch and/or `cli_effort_token` against the session catalog via [`ModelState::resolve_effort_for_model`].
/// This is the same gate-first policy as `/effort` and headless.
pub(crate) fn take_deferred_model_switch(
    stashed: Option<DeferredModelSwitch>,
    models: &ModelState,
    cli_effort_token: Option<&str>,
) -> DeferredSwitchOutcome {
    if let Some(DeferredModelSwitch {
        model_id,
        mut effort,
        prev_model_id,
        source,
    }) = stashed
    {
        let effort_error = match cli_effort_token {
            Some(token) if effort.is_none() => {
                match models.resolve_effort_for_model(&model_id, token) {
                    Ok(resolved) => {
                        effort = Some(resolved);
                        None
                    }
                    Err(err) => Some(err),
                }
            }
            _ => None,
        };
        return DeferredSwitchOutcome {
            switch: Some(DeferredModelSwitch {
                model_id,
                effort,
                prev_model_id,
                source,
            }),
            effort_error,
        };
    }
    let Some(token) = cli_effort_token else {
        return DeferredSwitchOutcome {
            switch: None,
            effort_error: None,
        };
    };
    let Some(current) = models.current.clone() else {
        return DeferredSwitchOutcome {
            switch: None,
            effort_error: Some(EffortTokenError::NoActiveModel),
        };
    };
    match models.resolve_effort_for_model(&current, token) {
        Ok(effort) if models.reasoning_effort == Some(effort) => DeferredSwitchOutcome {
            switch: None,
            effort_error: None,
        },
        Ok(effort) => DeferredSwitchOutcome {
            switch: Some(DeferredModelSwitch {
                model_id: current,
                effort: Some(effort),
                prev_model_id: None,
                source: "picker",
            }),
            effort_error: None,
        },
        Err(err) => DeferredSwitchOutcome {
            switch: None,
            effort_error: Some(err),
        },
    }
}
/// Take the stashed deferred switch, resolve any CLI effort token against the session catalog, report effort errors, and return the switch to apply.
/// `prev_model_id` becomes the session's authoritative model when the create/load response replaced the catalog, else the stash-time display.
pub(crate) fn apply_deferred_model_switch(
    agent: &mut AgentView,
    cli_effort_token: Option<&str>,
) -> Option<DeferredModelSwitch> {
    let stashed = agent.session.deferred_model_switch.take();
    // A fork inherits the parent's live model and effort from the session it loads; the launch `-m` / `--effort` are for fresh sessions only.
    let is_fork = agent.session.forked_from.is_some() || agent.pending_fork_banner.is_some();
    let (stashed, cli_effort_token) = if is_fork {
        (None, None)
    } else {
        (stashed, cli_effort_token)
    };
    let outcome = take_deferred_model_switch(stashed, &agent.session.models, cli_effort_token);
    apply_deferred_switch_outcome(agent, outcome).map(|mut switch| {
        if agent.session.models.current.as_ref() != Some(&switch.model_id) {
            switch.prev_model_id = agent.session.models.current.clone();
        }
        switch
    })
}
/// Report effort-token errors and return the model/effort switch (if any).
pub(crate) fn apply_deferred_switch_outcome(
    agent: &mut AgentView,
    outcome: DeferredSwitchOutcome,
) -> Option<DeferredModelSwitch> {
    if let Some(err) = outcome.effort_error {
        let msg = format!("--effort/--reasoning-effort: {}", err.message());
        tracing::warn!("{msg}");
        agent.show_toast(&msg);
        agent.scrollback.push_block(RenderBlock::system(msg));
    }
    outcome.switch
}
/// Top-level `/new` dispatcher.
/// If the working directory is inside a git repository, consults the persisted `new_session_worktree_mode` preference.
/// `Always` skips the popup and creates a worktree, `Never` stays in-cwd, `Ask` opens the worktree question modal (as `/fork` does).
/// Otherwise proceeds directly via [`dispatch_new_session_inner`].
///
/// When no active agent exists (e.g. from the welcome screen), the git-repo check falls back to `app.cwd_has_git_ancestor`.
/// The persisted `Always` / `Never` modes therefore still take effect.
/// The `Ask` path falls through to `dispatch_new_session_inner` in that case because `open_new_session_question` requires an active agent.
pub(in crate::app::dispatch) fn dispatch_new_session(app: &mut AppView) -> Vec<Effect> {
    use crate::app::app_view::WorktreeMode;
    if !app.session_startup_allowed() {
        app.deferred_startup.new_session = true;
        return vec![];
    }
    // An explicit new session from Welcome (Ctrl+N, Enter on an empty prompt after the reveal refused) drops the
    // unused optimistic session; typing goes through `leave_welcome_for_session` and reveals it instead.
    let mut effects = if matches!(app.active_view, ActiveView::Welcome) {
        abandon_unused_home_session(app)
    } else {
        vec![]
    };
    let in_git_repo = get_active_agent(app)
        .map(|a| a.current_branch.is_some())
        .unwrap_or(app.cwd_has_git_ancestor);
    let created = if in_git_repo {
        match app.new_session_worktree_mode {
            WorktreeMode::Always => {
                dispatch_new_worktree_session(app, None, None, None, None, None, None)
            }
            WorktreeMode::Never => dispatch_new_session_inner(app, None),
            WorktreeMode::Ask => {
                if matches!(app.active_view, ActiveView::Agent(_)) {
                    open_new_session_question(app)
                } else {
                    dispatch_new_session_inner(app, None)
                }
            }
        }
    } else {
        dispatch_new_session_inner(app, None)
    };
    effects.extend(created);
    effects
}
/// Welcome + Always + git: leaving home isolates; the in-cwd husk is never revealed.
pub(in crate::app::dispatch) fn welcome_always_isolates(app: &AppView) -> bool {
    matches!(app.active_view, ActiveView::Welcome)
        && app.cwd_has_git_ancestor
        && matches!(
            app.new_session_worktree_mode,
            crate::app::app_view::WorktreeMode::Always
        )
}
/// Create a background session for the home screen without leaving Welcome.
/// No-ops when the gate is closed, access is blocked, a session already exists, the user is not on home, or deferred startup will leave home.
pub(crate) fn maybe_create_home_session(app: &mut AppView) -> Vec<Effect> {
    if !app.session_startup_allowed() || app.is_access_blocked() {
        return vec![];
    }
    if !matches!(app.active_view, ActiveView::Welcome) {
        return vec![];
    }
    if app.home_session_agent.is_some() || !app.agents.is_empty() {
        return vec![];
    }
    if app.deferred_startup.leaves_home() {
        return vec![];
    }
    if app.chat_mode || welcome_always_isolates(app) {
        return vec![];
    }
    let (_id, effects) = dispatch_new_session_inner_with_id(app, None, true);
    effects
}
/// Drop the unused optimistic home session when the user leaves home for a different agent (Ctrl+N, Ctrl+W, resume, fork).
pub(crate) fn abandon_unused_home_session(app: &mut AppView) -> Vec<Effect> {
    let Some(id) = app.home_session_agent.take() else {
        return vec![];
    };
    abandon_agent_as_unused_husk(app, id)
}
/// Drop the revealed Welcome husk when LoadSession opens a different session.
/// An empty `/new` is not this husk. A composer draft keeps it.
pub(crate) fn abandon_unused_empty_for_load(
    app: &mut AppView,
    keep_session_id: &str,
) -> Vec<Effect> {
    let mut effects = abandon_unused_home_session(app);
    let Some(id) = app.optimistic_home_husk else {
        return effects;
    };
    let Some(agent) = app.agents.get(&id) else {
        app.optimistic_home_husk = None;
        return effects;
    };
    if agent
        .session
        .session_id
        .as_ref()
        .is_some_and(|sid| sid.0.as_ref() == keep_session_id)
    {
        return effects;
    }
    if !crate::views::dashboard::row::is_empty_top_level(agent)
        || !agent.prompt.text().trim().is_empty()
        || !agent.prompt.images.is_empty()
    {
        return effects;
    }
    effects.extend(abandon_agent_as_unused_husk(app, id));
    effects
}
fn abandon_agent_as_unused_husk(app: &mut AppView, id: AgentId) -> Vec<Effect> {
    if app.optimistic_home_husk == Some(id) {
        app.optimistic_home_husk = None;
    }
    if app.home_session_agent == Some(id) {
        app.home_session_agent = None;
    }
    // Side tabs and saved answers are session content: keep the session, no longer a husk.
    if app
        .agents
        .get(&id)
        .is_some_and(crate::views::dashboard::row::has_btw_content)
    {
        return vec![];
    }
    let (session_id, cwd) = app
        .agents
        .get(&id)
        .map(|a| {
            (
                a.session.session_id.clone(),
                fuigo_paths::path_key(&a.session.cwd),
            )
        })
        .unwrap_or((None, fuigo_paths::path_key(&app.cwd)));
    remove_agent_and_cleanup(app, id);
    let mut effects = unregister_session_effect(session_id.clone());
    if let Some(session_id) = session_id {
        effects.push(Effect::DeleteSession {
            source: "unused-home".into(),
            session_id: session_id.to_string(),
            cwd,
            after: crate::app::actions::AfterSessionDelete::UnusedHusk,
        });
    }
    effects
}
/// Move a home draft (text) onto `id`'s already-configured composer. Usually a no-op: the first keystroke leaves home
/// before anything is typed, so only a draft restored after a failed create gets carried.
fn take_welcome_composer_onto_agent(app: &mut AppView, id: AgentId) {
    let draft = app.welcome_prompt.text().to_string();
    if draft.trim().is_empty() {
        return;
    }
    app.welcome_prompt.set_text("");
    if let Some(agent) = app.agents.get_mut(&id) {
        agent.prompt.set_text(&draft);
    }
}
/// Leave the home screen for the pre-created session, carrying any home draft.
pub(in crate::app::dispatch) fn reveal_home_session(app: &mut AppView) {
    let Some(id) = app.home_session_agent.take() else {
        return;
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return;
    };
    if agent.acp_synced_generation != agent.session.available_commands_generation {
        agent.prompt.sync_acp_commands(
            &agent.session.available_commands,
            agent.session.available_tools.as_ref(),
            &agent.session.models,
        );
        agent.acp_synced_generation = agent.session.available_commands_generation;
    }
    take_welcome_composer_onto_agent(app, id);
    if matches!(app.active_view, ActiveView::Welcome) {
        switch_to_agent(app, id, SwitchCause::New);
        if app.screen_mode.is_minimal() {
            app.minimal_state.welcome_pending = true;
        }
    }
}
/// A live peer message was delivered to the hidden home session while the welcome screen is up. The session is no longer
/// unused: bring it on screen (so the delivered row and the turn it starts are seen) and stop treating it as a husk (so a later
/// Ctrl+N or load does not delete a conversation that holds a peer message). A no-op for any other session or view.
pub(crate) fn reveal_home_session_for_peer_delivery(app: &mut AppView, id: AgentId) {
    if app.home_session_agent != Some(id) || !matches!(app.active_view, ActiveView::Welcome) {
        return;
    }
    reveal_home_session(app);
    if app.optimistic_home_husk == Some(id) {
        app.optimistic_home_husk = None;
    }
}
/// A phone acted on session `id` (a prompt, an answer, or `new` from it): it is no longer an unused husk,
/// whatever view is open, so no Ctrl+N, resume or load deletes it; on Welcome it comes on screen as for a peer message.
pub(crate) fn keep_session_a_phone_used(app: &mut AppView, id: AgentId) {
    if app.home_session_agent == Some(id) {
        if matches!(app.active_view, ActiveView::Welcome) {
            reveal_home_session(app);
        } else {
            app.home_session_agent = None;
        }
    }
    if app.optimistic_home_husk == Some(id) {
        app.optimistic_home_husk = None;
    }
}
/// Callers must handle the view staying on Welcome (gate closed).
/// `WorktreeMode::Always` never reveals the in-cwd optimistic session.
pub(in crate::app::dispatch) fn leave_welcome_for_session(app: &mut AppView) -> Vec<Effect> {
    if !matches!(app.active_view, ActiveView::Welcome) || !app.session_startup_allowed() {
        return vec![];
    }
    if !welcome_always_isolates(app) {
        reveal_home_session(app);
        if matches!(app.active_view, ActiveView::Agent(_)) {
            return vec![];
        }
    }
    dispatch_new_session(app)
}
/// Open the local worktree question modal for `/new`.
/// Mirrors [`open_fork_question`] but uses [`LocalQuestionKind::NewSession`].
/// The answer routes to [`dispatch_new_session_inner`] or [`dispatch_new_worktree_session`].
pub(in crate::app::dispatch) fn open_new_session_question(app: &mut AppView) -> Vec<Effect> {
    use crate::views::question_view::{LocalQuestionKind, QuestionViewState};
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    if agent.question_view.is_some() {
        app.show_toast("Finish answering the current question first");
        return vec![];
    }
    let mut options = vec![
        QuestionOption {
            label: "Yes".into(),
            description: "New session in a new isolated git worktree".into(),
            preview: None,
            id: None,
        },
        QuestionOption {
            label: "No".into(),
            description: "New session in the current cwd".into(),
            preview: None,
            id: None,
        },
    ];
    options.extend(worktree_persist_options());
    let question = Question {
        question: "Start the new session in an isolated git worktree?".into(),
        id: None,
        options,
        multi_select: Some(false),
    };
    let agent = app.agents.get_mut(&id).expect("agent present (re-borrow)");
    let stashed = agent.prompt.stash();
    let state = QuestionViewState::new(
        format!("new-session-{}", uuid::Uuid::new_v4()),
        vec![question],
        stashed,
    )
    .with_local_kind(LocalQuestionKind::NewSession)
    .with_no_freeform();
    agent.question_view = Some(state);
    agent.prompt.set_text("");
    vec![]
}
/// Open a local QuestionView asking whether to start a new session for a model that requires a different agent harness.
/// Mirrors [`open_new_session_question`] but uses [`LocalQuestionKind::AgentTypeMismatch`].
/// The answer routes to [`dispatch_new_session_inner`] with a deferred model switch.
pub(in crate::app::dispatch) fn open_agent_type_mismatch_question(
    app: &mut AppView,
    model_id: acp::ModelId,
    effort: Option<fuigo_shell::sampling::types::ReasoningEffort>,
    model_name: &str,
) -> Vec<Effect> {
    use crate::views::question_view::{LocalQuestionKind, QuestionViewState};
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    if agent.question_view.is_some() {
        app.show_toast("Finish answering the current question first");
        return vec![];
    }
    let question = Question {
        question: format!("Switching to {model_name} requires starting a new session. Continue?"),
        id: None,
        options: vec![
            QuestionOption {
                label: "Yes".into(),
                description: format!("Start a new session with {model_name}"),
                preview: None,
                id: None,
            },
            QuestionOption {
                label: "No".into(),
                description: "Continue the current session".into(),
                preview: None,
                id: None,
            },
        ],
        multi_select: Some(false),
    };
    let agent = app.agents.get_mut(&id).expect("agent present (re-borrow)");
    let stashed = agent.prompt.stash();
    let state = QuestionViewState::new(
        format!("agent-type-mismatch-{}", uuid::Uuid::new_v4()),
        vec![question],
        stashed,
    )
    .with_local_kind(LocalQuestionKind::AgentTypeMismatch { model_id, effort })
    .with_no_freeform();
    agent.question_view = Some(state);
    agent.prompt.set_text("");
    vec![]
}
/// Factored out of [`dispatch_new_session`] so the worktree-question "No" path can call it directly without re-opening the modal.
pub(in crate::app::dispatch) fn dispatch_new_session_inner(
    app: &mut AppView,
    model_id: Option<acp::ModelId>,
) -> Vec<Effect> {
    let (_id, effects) = dispatch_new_session_inner_with_id(app, model_id, false);
    effects
}
/// Sibling that returns the new `AgentId` alongside the effects.
/// Used by `dispatch_dashboard_dispatch` so it doesn't rely on the (correct-but-brittle) `app.agents.last()` lookup.
/// `hidden` creates the optimistic home session: the agent is registered as `home_session_agent` and the view stays where it is.
pub(in crate::app::dispatch) fn dispatch_new_session_inner_with_id(
    app: &mut AppView,
    model_id: Option<acp::ModelId>,
    hidden: bool,
) -> (AgentId, Vec<Effect>) {
    let (previous_session_id, effective_cwd, inherit_worktree) = match get_active_agent(app) {
        Some(a) => (
            a.session.session_id.clone(),
            a.session.cwd.clone(),
            a.session.is_worktree,
        ),
        None => (None, app.cwd.clone(), false),
    };
    let mut effects = unregister_session_effect(previous_session_id);
    reseed_tip_for_new_session(app);
    let (yolo_mode, auto_mode) = (app.default_yolo, inherit_auto_mode(app));
    let agent_id = register_new_agent(
        app,
        effective_cwd.clone(),
        inherit_worktree,
        yolo_mode,
        auto_mode,
    );
    if hidden {
        app.home_session_agent = Some(agent_id);
        app.optimistic_home_husk = Some(agent_id);
    } else {
        switch_to_agent(app, agent_id, SwitchCause::New);
        if app.screen_mode.is_minimal() {
            app.minimal_state.welcome_pending = true;
        }
    }
    // The hidden home must not steal a leftover `/chat` intent; the reveal path re-reads it.
    let chat_kind = if hidden {
        false
    } else {
        consume_chat_kind(app)
    };
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        agent.chat_kind = chat_kind;
        agent.conversation_entry = chat_kind;
        agent.apply_credit_balance(app.credit_balance.clone(), app.auto_topup.clone());
        agent.starting_mcps = None;
        agent.mcp_init_progress = Some(McpInitProgress {
            total: 0,
            connected: 0,
            started_at: Instant::now(),
        });
        agent.session.prompt_history_loading = true;
    }
    let preferred_session_id = app.deferred_startup.preferred_session_id.take();
    effects.push(Effect::CreateSession {
        agent_id,
        cwd: effective_cwd,
        model_id,
        permission_mode_override: None,
        preferred_session_id,
        chat_kind,
    });
    (agent_id, effects)
}
/// Register a fresh top-level agent for `cwd` with the given permission flags and return its id: the core shared by
/// [`dispatch_new_session_inner_with_id`] and [`create_session_from`]. It switches no view and creates no session.
fn register_new_agent(
    app: &mut AppView,
    cwd: std::path::PathBuf,
    is_worktree: bool,
    yolo_mode: bool,
    auto_mode: bool,
) -> AgentId {
    let agent_id = AgentId(app.next_agent_id);
    app.next_agent_id += 1;
    let mut scrollback = app.new_scrollback();
    let agent = AgentView::new(
        AgentSession {
            id: agent_id,
            acp_tx: app.acp_tx.clone(),
            session_id: None,
            models: app.models.clone(),
            state: AgentState::Idle,
            tracker: AcpUpdateTracker::new(),
            cwd,
            is_worktree,
            forked_from: None,
            pending_prompts: std::collections::VecDeque::new(),
            next_queue_id: 0,
            yolo_mode,
            auto_mode,
            prompt_history: Vec::new(),
            prompt_history_loading: false,
            loading_replay: false,
            restore_degree: None,
            rate_limited: false,
            model_incompatible: false,
            credit_limit_blocked: false,
            free_usage_blocked: false,
            available_commands: app.bootstrap_acp_commands.clone(),
            available_commands_generation: 1,
            available_tools: None,
            model_switch_pending: false,
            hook_block_hold: false,
            blocked_prompt: None,
            user_model_preference: None,
            deferred_model_switch: app.deferred_model_switch_from_cli(),
            bg_tasks: std::collections::BTreeMap::new(),
            bg_tool_call_to_task: std::collections::HashMap::new(),
            scheduled_tasks: std::collections::HashMap::new(),
            in_flight_prompt: None,
            compact_held_prompt: None,
            current_prompt_id: None,
            created_via_new: true,
        },
        scrollback,
    );
    app.agents.insert(agent_id, agent);
    app.apply_relay_refusal(agent_id);
    {
        let agent = app.agents.get_mut(&agent_id).unwrap();
        agent.prompt.set_compact(app.appearance.prompt.compact);
        agent.prompt.adopt_slash_mru(app.slash_mru.clone());
        agent.prompt.adopt_command_tags(app.command_tags.clone());
        agent
            .prompt
            .set_contextual_hints(app.contextual_hints.undo, app.contextual_hints.plan_mode);
        agent.set_session_recap_available(app.session_recap_available);
        agent.set_voice_mode_available(app.voice_mode_enabled);
        agent.apply_app_scoped_gates(
            app.sharing_enabled,
            app.usage_visible,
            !app.has_external_auth_provider,
            app.chat_mode,
            app.screen_mode,
            &app.active_announcements,
            &app.tier_restricted_commands,
        );
        agent.apply_credit_balance(app.credit_balance.clone(), app.auto_topup.clone());
        agent
            .prompt
            .slash_controller
            .registry_mut()
            .set_plugins_visible(!app.appearance.disable_plugins);
        agent.active_pane = ActivePane::Prompt;
    }
    agent_id
}

/// The `new` verb of the phone (W-REMOTE 3.4): a new top-level session in the cwd and worktree of `source`, a session
/// already open in this pager (so its folder already passed folder trust), with its current model and permission mode.
/// It never reads the dashboard's staged model or mode, never opens the worktree dialog, and leaves `active_view` and
/// the dashboard focus as they are: the terminal sees a new row. `None` when `source` is not open here.
pub(crate) fn create_session_from(
    app: &mut AppView,
    source: AgentId,
) -> Option<(AgentId, Vec<Effect>)> {
    use crate::app::actions::PermissionModeKind;
    let source = app.agents.get(&source)?;
    let cwd = source.session.cwd.clone();
    let is_worktree = source.session.is_worktree;
    let model_id = source.session.models.current.clone();
    // A policy that blocks always-approve wins over the source's mode, as it does at every launch.
    let yolo_mode = source.session.yolo_mode && app.yolo_policy_block.is_none();
    let auto_mode = !yolo_mode && source.session.auto_mode && app.auto_mode_gate;
    let mode = if yolo_mode {
        PermissionModeKind::AlwaysApprove
    } else if auto_mode {
        PermissionModeKind::Auto
    } else {
        PermissionModeKind::Ask
    };
    let agent_id = register_new_agent(app, cwd.clone(), is_worktree, yolo_mode, auto_mode);
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        agent.session.prompt_history_loading = true;
    }
    Some((
        agent_id,
        vec![Effect::CreateSession {
            agent_id,
            cwd,
            model_id,
            permission_mode_override: Some(mode),
            preferred_session_id: None,
            chat_kind: false,
        }],
    ))
}
/// Exit the current session and return to the welcome screen.
pub(in crate::app::dispatch) fn dispatch_exit_session(app: &mut AppView) -> Vec<Effect> {
    let effects =
        unregister_session_effect(get_active_agent(app).and_then(|a| a.session.session_id.clone()));
    show_welcome(app);
    app.welcome_prompt_focused = true;
    app.session_picker_entries = None;
    app.session_picker_loading = false;
    app.session_picker_state.selected = 0;
    app.session_picker_content_results = None;
    app.session_picker_content_loading = false;
    app.exit_session_pending = None;
    effects
}
/// Aftermath for `/delete` on the active agent: dashboard overlay returns there; standalone agent sessions go home.
fn after_delete_current_session(
    app: &AppView,
    id: AgentId,
) -> crate::app::actions::AfterSessionDelete {
    use crate::app::actions::AfterSessionDelete;
    if app
        .dashboard
        .as_ref()
        .is_some_and(|d| d.attached_agent == Some(id))
    {
        AfterSessionDelete::Dashboard
    } else {
        AfterSessionDelete::Welcome
    }
}
/// Confirm deleting the parent session (not a subagent view).
pub(in crate::app::dispatch) fn open_delete_current_session_question(
    app: &mut AppView,
) -> Vec<Effect> {
    use crate::views::question_view::{LocalQuestionKind, QuestionViewState};
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let delete_description = if after_delete_current_session(app, id)
        == crate::app::actions::AfterSessionDelete::Dashboard
    {
        "Remove history and return to the dashboard"
    } else {
        "Remove history and return home"
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    if agent.session.session_id.is_none() {
        app.show_toast("No active session to delete");
        return vec![];
    }
    if agent.question_view.is_some() {
        app.show_toast("Finish answering the current question first");
        return vec![];
    }
    let question = Question {
        question: "Delete this session permanently?".into(),
        id: None,
        options: vec![
            QuestionOption {
                label: "Delete".into(),
                description: delete_description.into(),
                preview: None,
                id: None,
            },
            QuestionOption {
                label: "Cancel".into(),
                description: "Keep the session".into(),
                preview: None,
                id: None,
            },
        ],
        multi_select: Some(false),
    };
    let stashed = agent.prompt.stash();
    let mut view = QuestionViewState::new(
        format!("delete-session-{}", uuid::Uuid::new_v4()),
        vec![question],
        stashed,
    )
    .with_local_kind(LocalQuestionKind::DeleteCurrentSession)
    .with_no_freeform();
    // The destructive answer is never the default: Enter on the freshly opened prompt keeps the session; `1` deletes.
    view.set_cursor(1);
    agent.question_view = Some(view);
    agent.prompt.set_text("");
    vec![]
}
pub(in crate::app::dispatch) fn dispatch_delete_current_session_answered(
    app: &mut AppView,
    confirmed: bool,
) -> Vec<Effect> {
    if !confirmed {
        return vec![];
    }
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some((session_id, cwd, running_bg_tasks)) = app.agents.get(&id).and_then(|agent| {
        let session_id = agent.session.session_id.clone()?;
        let cwd = fuigo_paths::path_key(&agent.session.cwd);
        let running_bg_tasks: Vec<String> = agent
            .session
            .bg_tasks
            .values()
            .filter(|t| t.status == crate::app::agent::BgTaskStatus::Running)
            .map(|t| t.task_id.clone())
            .collect();
        Some((session_id, cwd, running_bg_tasks))
    }) else {
        app.show_toast("No active session to delete");
        return vec![];
    };
    let after = after_delete_current_session(app, id);
    let mut effects = vec![Effect::CancelTurn {
        session_id: session_id.clone(),
        cancel_subagents: true,
        trigger: None,
        rewind_prompt_id: None,
    }];
    effects.extend(
        running_bg_tasks
            .into_iter()
            .map(|task_id| Effect::KillBgTask {
                session_id: session_id.clone(),
                task_id,
                source: fuigo_shell::extensions::task::TaskKillSource::Teardown,
            }),
    );
    app.show_toast("Deleting session\u{2026}");
    effects.push(Effect::DeleteSession {
        source: "current".into(),
        session_id: session_id.to_string(),
        cwd,
        after,
    });
    effects
}
/// What accepting the trust question does with a [`GrantResolution`](fuigo_workspace::folder_trust::GrantResolution).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::dispatch) enum TrustGateOutcome {
    /// Saved (or auto-trusted): resolve the question.
    Finish,
    /// Nothing was saved (u35 t1: there is no session-only grant; a "yes" that was not saved leaves the folder
    /// untrusted): keep the question up with the reason, so the user can fix it and answer again, or decline. Never
    /// resolve silently, never quit.
    StayPending,
}

/// Map a grant's resolution to what the question does.
pub(in crate::app::dispatch) fn trust_gate_outcome(
    resolution: fuigo_workspace::folder_trust::GrantResolution,
) -> TrustGateOutcome {
    use fuigo_workspace::folder_trust::GrantResolution;
    match resolution {
        GrantResolution::Trusted => TrustGateOutcome::Finish,
        GrantResolution::Unrecorded => TrustGateOutcome::StayPending,
    }
}

/// Handle the user accepting the folder-trust question: persist the grant for the shown trust key (writes
/// `~/.fuigo/trusted_folders.toml`), then resolve trust and replay any deferred session startup (only if auth is also
/// done). A grant that was not saved is reported and the question stays up, never silently treated as saved (P167).
pub(in crate::app::dispatch) fn dispatch_trust_folder(app: &mut AppView) -> Vec<Effect> {
    let TrustState::Pending { workspace, .. } = &app.trust_state else {
        return vec![];
    };
    // Grant exactly the key the question showed; do not re-derive it.
    let outcome = fuigo_workspace::folder_trust::grant_folder_trust_key(workspace);
    match trust_gate_outcome(outcome.resolution()) {
        TrustGateOutcome::Finish => finish_trust(app),
        TrustGateOutcome::StayPending => {
            let msg = match &outcome {
                fuigo_workspace::folder_trust::GrantOutcome::Granted {
                    persist: fuigo_workspace::folder_trust::PersistStatus::NotSaved { error },
                    ..
                } => format!(
                    "Couldn't save folder trust ({error}), so this folder stays untrusted.{} Check that your Fuigo \
                     home ($FUIGO_HOME, default ~/.fuigo) is writable, then press y again (or n to continue untrusted).",
                    super::super::status::sandbox_write_hint(&error.to_string())
                ),
                _ => outcome.to_string(),
            };
            app.show_toast(&msg);
            app.trust_error = Some(msg);
            vec![]
        }
    }
}
/// u35 t1 (design d2 §5.1): the user declined the folder-trust question. The "no" holds in this process and is
/// saved, so the folder is not asked about again; the session continues untrusted. A "no" that could not be saved is
/// said once (it still holds until Fuigo exits).
pub(in crate::app::dispatch) fn dispatch_decline_trust_folder(app: &mut AppView) -> Vec<Effect> {
    let TrustState::Pending { workspace, .. } = &app.trust_state else {
        return vec![];
    };
    if let Err(error) = fuigo_workspace::folder_trust::decline_folder_trust_key(workspace) {
        app.show_toast(&format!(
            "Couldn't save your answer ({error}): this folder stays untrusted until Fuigo exits and will be asked \
             about again next time.{}",
            super::super::status::sandbox_write_hint(&error.to_string())
        ));
    }
    finish_trust(app)
}

/// Tail of answering the folder-trust question (via [`dispatch_trust_folder`] or [`dispatch_decline_trust_folder`]).
/// Resolves `trust_state` to `Done`, focuses the welcome prompt, and replays the deferred session startup once auth is also resolved.
/// Drains only when [`AppView::session_startup_allowed`], the same predicate `AuthComplete` uses, so whichever gate resolves last drains exactly once.
pub(in crate::app::dispatch) fn finish_trust(app: &mut AppView) -> Vec<Effect> {
    app.set_trust_state(TrustState::Done);
    app.trust_error = None;
    app.welcome_prompt_focused = !app.is_access_blocked();
    if app.session_startup_allowed() {
        drain_startup_actions(app)
    } else {
        vec![]
    }
}
/// Resolves `consent_state` before the marker write, so a failed write cannot trap the user.
pub(in crate::app::dispatch) fn dispatch_accept_consent(app: &mut AppView) -> Vec<Effect> {
    let ConsentState::Pending {
        notice, legibility, ..
    } = &app.consent_state
    else {
        return vec![];
    };
    if !legibility.can_accept() {
        return vec![];
    }
    let notice_id = notice.id.clone();
    let version = notice.version;
    app.consent_answered = Some((notice_id.clone(), version));
    let mut effects = Vec::new();
    if let Some(account) = app.account_email.clone() {
        effects.push(Effect::PersistConsentAnswer {
            account: Some(account),
            notice_id: notice_id.clone(),
            version,
            acked: false,
        });
    }
    effects.push(Effect::RecordConsentUpstream { notice_id, version });
    effects.extend(finish_consent(app));
    effects
}
fn finish_consent(app: &mut AppView) -> Vec<Effect> {
    app.set_consent_state(ConsentState::Done);
    app.welcome_prompt_focused = !app.is_access_blocked();
    if app.session_startup_allowed() {
        drain_startup_actions(app)
    } else {
        vec![]
    }
}
/// Clear EVERY deferred `startup_*` action without replaying any.
/// Used on paths that must not run startup at all: ZDR-blocked login, and mid-session re-auth (`auth_return_view`) where a session already exists.
/// A stash (including an incidental mid-session `Ctrl+N` that the chokepoint deferred) can therefore never linger and fire later.
/// Atomic counterpart to `drain_startup_actions`.
pub(in crate::app::dispatch) fn clear_startup_actions(app: &mut AppView) {
    let _ = app.deferred_startup.take();
}
/// Replay the session-startup actions deferred until auth and trust both resolved (`--resume` / `--worktree` / initial-prompt / `fuigo dashboard`).
/// Extracted from the `AuthComplete` handler so the folder-trust answer can run the same code.
/// Whichever gate resolves last drains it (each call site guards on the other gate being `Done`, so it runs exactly once).
pub(in crate::app::dispatch) fn drain_startup_actions(app: &mut AppView) -> Vec<Effect> {
    use crate::app::session_startup::{DeferredSessionStartup, DeferredStartupActions};
    debug_assert!(
        app.session_startup_allowed(),
        "drain_startup_actions must run only with the startup gate open"
    );
    let mut effects = maybe_create_home_session(app);
    let DeferredStartupActions {
        session: deferred,
        preferred_session_id: preferred_id,
        worktree,
        worktree_label,
        worktree_ref,
        new_session,
        prompt,
        open_dashboard,
        pending_chat,
    } = app.deferred_startup.take();
    match deferred {
        Some(DeferredSessionStartup::Fork {
            parent_session_id,
            parent_cwd,
            new_session_id,
        }) => {
            effects.extend(dispatch_startup_fork_session(
                app,
                parent_session_id,
                parent_cwd,
                new_session_id,
            ));
        }
        Some(DeferredSessionStartup::Load {
            session_id,
            session_cwd,
            chat_kind,
        }) => {
            if worktree {
                if chat_kind || pending_chat {
                    app.deferred_startup.pending_chat = true;
                }
                effects.extend(dispatch_new_worktree_session(
                    app,
                    Some(session_id),
                    worktree_label,
                    None,
                    None,
                    worktree_ref,
                    None,
                ));
            } else {
                effects.extend(dispatch_load_session(
                    app,
                    session_id,
                    session_cwd,
                    chat_kind,
                ));
            }
        }
        Some(DeferredSessionStartup::NewWithId { session_id }) => {
            if pending_chat {
                app.deferred_startup.pending_chat = true;
            }
            if worktree {
                effects.extend(dispatch_new_worktree_session(
                    app,
                    None,
                    worktree_label,
                    None,
                    None,
                    worktree_ref,
                    Some(session_id),
                ));
            } else {
                effects.extend(dispatch_new_session_with_id(app, session_id));
            }
        }
        Some(DeferredSessionStartup::ForeignResume { tool, native_id }) => {
            effects.extend(dispatch_new_session_inner(app, None));
            effects.extend(dispatch(
                Action::SendPrompt(
                    crate::app::foreign_sessions::ForeignPickerSource::from_tool(tool)
                        .resume_prompt(&native_id),
                ),
                app,
            ));
        }
        None => {
            if pending_chat {
                app.deferred_startup.pending_chat = true;
            }
            if let Some(sid) = preferred_id {
                if worktree {
                    effects.extend(dispatch_new_worktree_session(
                        app,
                        None,
                        worktree_label,
                        None,
                        None,
                        worktree_ref,
                        Some(sid),
                    ));
                } else {
                    effects.extend(dispatch_new_session_with_id(app, sid));
                }
            } else if worktree {
                effects.extend(dispatch_new_worktree_session(
                    app,
                    None,
                    worktree_label,
                    None,
                    None,
                    worktree_ref,
                    None,
                ));
            } else if new_session {
                effects.extend(dispatch_new_session(app));
            } else {
                app.deferred_startup.pending_chat = false;
            }
        }
    }
    if let Some(prompt) = prompt {
        effects.extend(dispatch_initial_prompt(app, prompt));
    }
    if open_dashboard {
        effects.extend(dispatch(Action::OpenDashboard, app));
    }
    effects
}
/// Create a placeholder agent in a new git worktree, then create a session.
pub(in crate::app::dispatch) fn dispatch_new_worktree_session(
    app: &mut AppView,
    load_session_id: Option<String>,
    label: Option<String>,
    prompt: Option<String>,
    model_id: Option<acp::ModelId>,
    git_ref: Option<String>,
    preferred_session_id: Option<String>,
) -> Vec<Effect> {
    let preferred_session_id =
        preferred_session_id.or_else(|| app.deferred_startup.preferred_session_id.take());
    if !app.session_startup_allowed() {
        debug_assert!(
            prompt.is_none() && model_id.is_none(),
            "worktree prompt/model_id only flow from an active session (gate open)"
        );
        if let Some(sid) = load_session_id {
            app.deferred_startup.session =
                Some(crate::app::session_startup::DeferredSessionStartup::Load {
                    session_id: sid,
                    session_cwd: None,
                    chat_kind: app.deferred_startup.pending_chat,
                });
        }
        app.deferred_startup.worktree = true;
        if label.is_some() {
            app.deferred_startup.worktree_label = label;
        }
        if git_ref.is_some() {
            app.deferred_startup.worktree_ref = git_ref;
        }
        if preferred_session_id.is_some() {
            app.deferred_startup.preferred_session_id = preferred_session_id;
        }
        return vec![];
    }
    if !app.cwd_has_git_ancestor {
        let msg: String = "Not inside a git repository. Navigate to a git repo \
                      or run 'git init' first."
            .into();
        if !app.startup_warnings.iter().any(|w| w.message == msg) {
            app.startup_warnings.push(crate::startup::StartupWarning {
                severity: crate::startup::WarningSeverity::Warning,
                message: msg,
                action: None,
            });
        }
        return vec![];
    }
    if load_session_id.is_none() {
        reseed_tip_for_new_session(app);
    }
    // A worktree session isolates: the in-cwd optimistic home session is never the one being asked for.
    let mut effects = abandon_unused_home_session(app);
    let agent_id = AgentId(app.next_agent_id);
    app.next_agent_id += 1;
    let mut scrollback = app.new_scrollback();
    let mut agent = AgentView::new(
        AgentSession {
            id: agent_id,
            acp_tx: app.acp_tx.clone(),
            session_id: None,
            models: app.models.clone(),
            state: AgentState::Idle,
            tracker: AcpUpdateTracker::new(),
            cwd: app.cwd.clone(),
            is_worktree: false,
            forked_from: None,
            pending_prompts: std::collections::VecDeque::new(),
            next_queue_id: 0,
            yolo_mode: app.default_yolo,
            auto_mode: inherit_auto_mode(app),
            prompt_history: Vec::new(),
            prompt_history_loading: false,
            loading_replay: false,
            restore_degree: None,
            rate_limited: false,
            model_incompatible: false,
            credit_limit_blocked: false,
            free_usage_blocked: false,
            available_commands: app.bootstrap_acp_commands.clone(),
            available_commands_generation: 1,
            available_tools: None,
            model_switch_pending: false,
            hook_block_hold: false,
            blocked_prompt: None,
            user_model_preference: None,
            deferred_model_switch: app.deferred_model_switch_from_cli(),
            bg_tasks: std::collections::BTreeMap::new(),
            bg_tool_call_to_task: std::collections::HashMap::new(),
            scheduled_tasks: std::collections::HashMap::new(),
            in_flight_prompt: None,
            compact_held_prompt: None,
            current_prompt_id: None,
            created_via_new: false,
        },
        scrollback,
    );
    let cmd = if load_session_id.is_some() {
        AgentCommand::RestoreWorktree
    } else {
        AgentCommand::CreateWorktree
    };
    agent.session.start_command(cmd);
    agent.turn_started_at = Some(Instant::now());
    app.agents.insert(agent_id, agent);
    app.apply_relay_refusal(agent_id);
    let chat_kind = if load_session_id.is_none() {
        consume_chat_kind(app)
    } else {
        app.deferred_startup.pending_chat
    };
    {
        let agent = app.agents.get_mut(&agent_id).unwrap();
        agent.prompt.set_compact(app.appearance.prompt.compact);
        agent.prompt.adopt_slash_mru(app.slash_mru.clone());
        agent.prompt.adopt_command_tags(app.command_tags.clone());
        agent
            .prompt
            .set_contextual_hints(app.contextual_hints.undo, app.contextual_hints.plan_mode);
        agent.set_session_recap_available(app.session_recap_available);
        agent.set_voice_mode_available(app.voice_mode_enabled);
        agent.apply_app_scoped_gates(
            app.sharing_enabled,
            app.usage_visible,
            !app.has_external_auth_provider,
            app.chat_mode,
            app.screen_mode,
            &app.active_announcements,
            &app.tier_restricted_commands,
        );
        agent.chat_kind = chat_kind;
        agent.conversation_entry = chat_kind;
        agent.apply_credit_balance(app.credit_balance.clone(), app.auto_topup.clone());
        agent
            .prompt
            .slash_controller
            .registry_mut()
            .set_plugins_visible(!app.appearance.disable_plugins);
    }
    if let Some(prompt) = prompt
        && let Some(agent) = app.agents.get_mut(&agent_id)
    {
        agent.session.enqueue_prompt(prompt);
    }
    switch_to_agent(app, agent_id, SwitchCause::New);
    effects.push(Effect::CreateWorktreeSession {
        agent_id,
        load_session_id,
        label,
        git_ref,
        model_id,
        permission_mode_override: None,
        at_turn: None,
        preferred_session_id,
        chat_kind,
    });
    effects
}
pub(in crate::app::dispatch) fn dispatch_new_session_with_id(
    app: &mut AppView,
    session_id: String,
) -> Vec<Effect> {
    app.deferred_startup.preferred_session_id = Some(session_id.clone());
    if !app.session_startup_allowed() {
        app.deferred_startup.session =
            Some(crate::app::session_startup::DeferredSessionStartup::NewWithId { session_id });
        return vec![];
    }
    let (_agent_id, effects) = dispatch_new_session_inner_with_id(app, None, false);
    effects
}
/// Tear down a placeholder agent that must not proceed under sticky `--chat` (local Build refuse).
/// Never leave a half-loaded slot with a bound session id.
pub(in crate::app::dispatch) fn refuse_chat_mode_build_agent(app: &mut AppView, agent_id: AgentId) {
    app.show_toast(crate::app::session_startup::CHAT_MODE_LOCAL_BUILD_REFUSAL);
    let fallback = app.agents.keys().copied().find(|id| *id != agent_id);
    let salvaged = take_orphan_input(app, agent_id);
    remove_agent_and_cleanup(app, agent_id);
    if let Some(target) = fallback {
        switch_to_agent(app, target, SwitchCause::Picker);
    } else {
        show_welcome(app);
        app.welcome_prompt_focused = true;
        app.session_picker_entries = None;
        app.session_picker_loading = false;
        app.session_picker_state.selected = 0;
        app.session_picker_content_results = None;
        app.session_picker_content_loading = false;
        let msg = crate::app::session_startup::CHAT_MODE_LOCAL_BUILD_REFUSAL.to_string();
        if !app.startup_warnings.iter().any(|w| w.message == msg) {
            app.startup_warnings.push(crate::startup::StartupWarning {
                severity: crate::startup::WarningSeverity::Warning,
                message: msg,
                action: None,
            });
        }
    }
}
pub(in crate::app::dispatch) fn handle_session_created(
    app: &mut AppView,
    agent_id: AgentId,
    session_id: acp::SessionId,
    new_models: Option<acp::SessionModelState>,
    scheduler_background_loops: Option<bool>,
) -> Vec<Effect> {
    let agent_count = app.agents.len();
    let switch_hint =
        crate::views::dashboard::session_switch_hint_command(app.screen_mode.is_minimal());
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        let session_id_clone = session_id.clone();
        if agent.session.created_via_new
            && agent_count > 1
            && let Some(cmd) = switch_hint
        {
            agent.scrollback.push_block(RenderBlock::system(format!(
                "Session {}, use {cmd} to switch between sessions",
                session_id_clone.0,
            )));
        } else if agent_count > 1 {
            agent.scrollback.push_block(RenderBlock::system(format!(
                "Session: {}",
                session_id_clone.0,
            )));
        }
        agent.bind_session_id(session_id);
        // A paste made before the session existed has no copy in its images/ folder: save it now, as a later paste is
        // (the sent prompt's thumbnail is drawn from that copy)
        let unsaved_images: Vec<Effect> = crate::prompt_images::session_images_dir(
            agent.session.session_id.as_ref(),
            &agent.session.cwd,
        )
        .map(|images_dir| {
            agent
                .prompt
                .images
                .iter()
                .filter(|image| image.session_image_path.is_none())
                .map(|image| Effect::PersistPromptImage {
                    agent_id,
                    image: image.clone(),
                    images_dir: images_dir.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
        agent.paste_probe_in_flight += unsaved_images.len();
        agent.scheduler_background_loops = scheduler_background_loops;
        if let Some(m) = new_models {
            app.models = Some(m).into();
            agent.session.models = app.models.clone();
        }
        let deferred = apply_deferred_model_switch(agent, app.cli_effort_token.as_deref());
        // `--permission-mode plan`: the first session starts in plan mode, through the same deferred push Shift+Tab uses
        if std::mem::take(&mut app.launch_plan_mode) && agent.deferred_session_mode.is_none() {
            agent.deferred_session_mode = Some(fuigo_tools::types::SessionMode::Plan);
            agent.plan_mode_pending = Some(true);
        }
        let deferred_mode = agent.deferred_session_mode.take();
        let cwd = agent.session.cwd.clone();
        if deferred.is_some() {
            agent.session.model_switch_pending = true;
        }
        let mut drain = if app.reconnect_pending {
            QueueDrain {
                effects: vec![],
                page_flip_entry: None,
            }
        } else {
            maybe_drain_queue(agent, &mut app.pending_image_notices)
        };
        let mut effects = std::mem::take(&mut drain.effects);
        effects.extend(unsaved_images);
        agent.session.prompt_history_loading = true;
        effects.push(Effect::FetchPromptHistory {
            agent_id,
            cwd: cwd.clone(),
            session_id: session_id_clone.to_string(),
        });
        effects.extend(crate::app::dispatch::peer::startup_effects(
            agent,
            agent_id,
            &session_id_clone.to_string(),
        ));
        effects.push(Effect::FetchSessionAgentName {
            agent_id,
            session_id: session_id_clone.clone(),
        });
        effects.push(Effect::RefreshAvailableCommands {
            agent_id,
            session_id: session_id_clone.clone(),
        });
        effects.push(Effect::CheckHeldMcpServers {
            agent_id,
            cwd: cwd.clone(),
        });
        effects.push(Effect::CheckMarketplaceUpdates {
            agent_id,
            session_id: session_id_clone.clone(),
        });
        if app.plugin_cta_enabled {
            effects.push(Effect::FetchPluginCtaCatalog {
                agent_id,
                session_id: session_id_clone.clone(),
            });
        }
        effects.push(Effect::FetchBilling {
            agent_id,
            silent: true,
            nonce: Default::default(),
        });
        if let Some(switch) = deferred {
            effects.push(Effect::SwitchModel {
                agent_id,
                session_id: session_id_clone.clone(),
                model_id: switch.model_id,
                effort: switch.effort,
                prev_model_id: switch.prev_model_id,
                source: switch.source,
                confirm_token: None,
            });
        }
        if let Some(mode) = deferred_mode {
            effects.push(Effect::SetSessionMode {
                session_id: session_id_clone.clone(),
                mode_id: acp::SessionModeId::new(mode.as_id()),
            });
        }
        if std::mem::take(&mut agent.pending_extensions_fetch)
            && let Some(modal) = agent.extensions_modal.as_mut()
        {
            effects.extend(extensions_modal_tab_fetches(
                modal,
                agent_id,
                session_id_clone.clone(),
            ));
        }
        effects.push(Effect::RegisterActiveSession {
            session_id: session_id_clone,
            cwd: fuigo_paths::path_key(&agent.session.cwd),
        });
        notify_session_ready(&app.notification_service, agent);
        note_peek_page_flip(app, agent_id, drain.page_flip_entry);
        app.apply_relay_refusal(agent_id);
        return effects;
    }
    vec![]
}
pub(in crate::app::dispatch) fn handle_worktree_session_created(
    app: &mut AppView,
    agent_id: AgentId,
    session_id: acp::SessionId,
    worktree_path: std::path::PathBuf,
    session_cwd: std::path::PathBuf,
    new_models: Option<acp::SessionModelState>,
    scheduler_background_loops: Option<bool>,
    copy_notice: Option<String>,
) -> Vec<Effect> {
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        agent.session.finish_command();
        agent.mark_turn_finished(TurnEnd::Aborted);
        let session_id_clone = session_id.clone();
        agent.bind_session_id(session_id);
        agent.scheduler_background_loops = scheduler_background_loops;
        agent.session.cwd = session_cwd.clone();
        agent.session.is_worktree = true;
        agent.current_branch = None;
        agent.main_repo = None;
        agent.is_worktree = true;
        crate::git_info::populate_from_cwd_async(session_cwd.clone());
        if let Some(m) = new_models {
            app.models = Some(m).into();
            agent.session.models = app.models.clone();
        }
        agent.prompt.file_search.retarget(&session_cwd);
        agent.scrollback.push_block(RenderBlock::system(format!(
            "Worktree ready: {}",
            worktree_path.display()
        )));
        if let Some(notice) = copy_notice {
            agent.scrollback.push_block(RenderBlock::system(notice));
        }
        let deferred = apply_deferred_model_switch(agent, app.cli_effort_token.as_deref());
        let deferred_mode = agent.deferred_session_mode.take();
        let cwd = agent.session.cwd.clone();
        if deferred.is_some() {
            agent.session.model_switch_pending = true;
        }
        let mut drain = if app.reconnect_pending {
            QueueDrain {
                effects: vec![],
                page_flip_entry: None,
            }
        } else {
            maybe_drain_queue(agent, &mut app.pending_image_notices)
        };
        let mut effects = std::mem::take(&mut drain.effects);
        agent.session.prompt_history_loading = true;
        effects.push(Effect::FetchPromptHistory {
            agent_id,
            cwd: cwd.clone(),
            session_id: session_id_clone.to_string(),
        });
        effects.extend(crate::app::dispatch::peer::startup_effects(
            agent,
            agent_id,
            &session_id_clone.to_string(),
        ));
        effects.push(Effect::FetchSessionAgentName {
            agent_id,
            session_id: session_id_clone.clone(),
        });
        effects.push(Effect::RefreshAvailableCommands {
            agent_id,
            session_id: session_id_clone.clone(),
        });
        effects.push(Effect::CheckHeldMcpServers {
            agent_id,
            cwd: cwd.clone(),
        });
        effects.push(Effect::CheckMarketplaceUpdates {
            agent_id,
            session_id: session_id_clone.clone(),
        });
        if app.plugin_cta_enabled {
            effects.push(Effect::FetchPluginCtaCatalog {
                agent_id,
                session_id: session_id_clone.clone(),
            });
        }
        effects.push(Effect::FetchBilling {
            agent_id,
            silent: true,
            nonce: Default::default(),
        });
        if let Some(switch) = deferred {
            effects.push(Effect::SwitchModel {
                agent_id,
                session_id: session_id_clone.clone(),
                model_id: switch.model_id,
                effort: switch.effort,
                prev_model_id: switch.prev_model_id,
                source: switch.source,
                confirm_token: None,
            });
        }
        if let Some(mode) = deferred_mode {
            effects.push(Effect::SetSessionMode {
                session_id: session_id_clone.clone(),
                mode_id: acp::SessionModeId::new(mode.as_id()),
            });
        }
        if std::mem::take(&mut agent.pending_extensions_fetch)
            && let Some(modal) = agent.extensions_modal.as_mut()
        {
            effects.extend(extensions_modal_tab_fetches(
                modal,
                agent_id,
                session_id_clone.clone(),
            ));
        }
        effects.push(Effect::RegisterActiveSession {
            session_id: session_id_clone,
            cwd: fuigo_paths::path_key(&agent.session.cwd),
        });
        notify_session_ready(&app.notification_service, agent);
        note_peek_page_flip(app, agent_id, drain.page_flip_entry);
        app.apply_relay_refusal(agent_id);
        return effects;
    }
    vec![]
}
/// Record a session-creation failure as a startup warning; the welcome screen has no toast.
fn push_session_create_failure_warning(app: &mut AppView, msg: &str) {
    if !app.startup_warnings.iter().any(|w| w.message == msg) {
        app.startup_warnings.push(crate::startup::StartupWarning {
            severity: crate::startup::WarningSeverity::Warning,
            message: msg.to_string(),
            action: None,
        });
    }
}
/// After an orphan create fails, New/Fork may already have attached the dashboard overlay to the removed placeholder.
/// Re-point it to the survivor so Left/Esc still exit to the dashboard; clear it when recovery lands on Welcome.
fn restore_dashboard_attach_after_orphan_remove(
    app: &mut AppView,
    removed: AgentId,
    survivor: Option<AgentId>,
) {
    let Some(d) = app.dashboard.as_mut() else {
        return;
    };
    if d.attached_agent != Some(removed) {
        return;
    }
    match survivor {
        Some(target) => d.repoint_attach_if_on(removed, target),
        None => d.close_popup(),
    }
}
/// Pull everything the user typed into a session that never came up: its queued prompts, then its composer draft.
/// The caller removes the agent afterwards, so without this the text would be dropped with it.
fn take_orphan_input(
    app: &mut AppView,
    agent_id: AgentId,
) -> Option<crate::views::prompt_widget::StashedPrompt> {
    let agent = app.agents.get_mut(&agent_id)?;
    let queued: Vec<_> = agent.session.pending_prompts.drain(..).collect();
    let composer = agent.prompt.stash().into_submission();
    super::super::modes::join_submissions(
        queued
            .into_iter()
            .map(|row| (row.text.text, row.images, row.chip_elements))
            .chain(std::iter::once(composer)),
    )
}
/// Put salvaged input back into whichever prompt the user is now looking at.
/// Text already in that prompt is kept after the salvaged text.
fn return_orphan_input(
    app: &mut AppView,
    salvaged: Option<crate::views::prompt_widget::StashedPrompt>,
) {
    let Some(salvaged) = salvaged else {
        return;
    };
    let prompt = match app.active_view {
        ActiveView::Agent(id) if app.agents.contains_key(&id) => {
            &mut app.agents.get_mut(&id).unwrap().prompt
        }
        ActiveView::AgentDashboard if app.dashboard.is_some() => {
            &mut app.dashboard.as_mut().unwrap().dispatch
        }
        _ => &mut app.welcome_prompt,
    };
    let existing = prompt.stash();
    if existing.is_effectively_empty() {
        prompt.restore(salvaged);
        return;
    }
    let parts = [salvaged.into_submission(), existing.into_submission()];
    if let Some(joined) = super::super::modes::join_submissions(parts) {
        prompt.restore(joined);
    }
}
/// Failed plain `CreateSession`: drop orphan placeholders, clear the starting-session spinner, and report the error.
/// The report is a toast when an agent remains; on the welcome screen, which has no toast, it is a startup warning.
pub(in crate::app::dispatch) fn handle_session_failed(
    app: &mut AppView,
    agent_id: AgentId,
    error: String,
) -> Vec<Effect> {
    tracing::error!(agent = ?agent_id, error = %error, "Session creation failed");
    let msg = format!("Session creation failed: {error}");
    if app.home_session_agent == Some(agent_id) {
        app.home_session_agent = None;
    }
    if app.optimistic_home_husk == Some(agent_id) {
        app.optimistic_home_husk = None;
    }
    let is_orphan = app
        .agents
        .get(&agent_id)
        .is_some_and(|a| a.session.session_id.is_none() && a.session.forked_from.is_none());
    // W-TUI-115: a tab opened to implement an approved plan stays, with the plan in its own prompt box.
    let keeps_plan = is_orphan
        && app
            .agents
            .get(&agent_id)
            .is_some_and(|a| a.holds_approved_plan);
    if keeps_plan {
        let plan = take_orphan_input(app, agent_id);
        if let Some(agent) = app.agents.get_mut(&agent_id) {
            agent.load_failed = true;
            if let Some(plan) = plan {
                agent.prompt.restore(plan);
            }
        }
    }
    if is_orphan && !keeps_plan {
        let failed_was_active = matches!(app.active_view, ActiveView::Agent(id) if id == agent_id);
        let fallback = app.agents.keys().copied().find(|id| *id != agent_id);
        let salvaged = take_orphan_input(app, agent_id);
        remove_agent_and_cleanup(app, agent_id);
        if let Some(target) = fallback {
            if failed_was_active {
                switch_to_agent(app, target, SwitchCause::Picker);
            }
            restore_dashboard_attach_after_orphan_remove(app, agent_id, Some(target));
            if matches!(app.active_view, ActiveView::Welcome) {
                push_session_create_failure_warning(app, &msg);
            } else {
                app.show_toast(&msg);
            }
        } else {
            show_welcome(app);
            app.welcome_prompt_focused = true;
            app.session_picker_entries = None;
            app.session_picker_loading = false;
            app.session_picker_state.selected = 0;
            app.session_picker_content_results = None;
            app.session_picker_content_loading = false;
            restore_dashboard_attach_after_orphan_remove(app, agent_id, None);
            push_session_create_failure_warning(app, &msg);
        }
        return_orphan_input(app, salvaged);
    } else if let Some(agent) = app.agents.get_mut(&agent_id) {
        agent.pending_extensions_fetch = false;
        agent.session.prompt_history_loading = false;
        agent.starting_mcps = None;
        agent.mcp_init_progress = None;
        agent.session.finish_command();
        let elapsed = agent.turn_elapsed();
        agent.mark_turn_finished(TurnEnd::Aborted);
        agent.pending_first_prompt = None;
        agent.pending_fork_banner = None;
        agent.show_toast(&msg);
        agent
            .scrollback
            .push_block(RenderBlock::session_event(SessionEvent::TurnFailed {
                error,
                elapsed,
            }));
    }
    vec![]
}
pub(in crate::app::dispatch) fn handle_worktree_session_failed(
    app: &mut AppView,
    agent_id: AgentId,
    error: String,
) -> Vec<Effect> {
    tracing::error!(agent = ?agent_id, error = %error, "Worktree session creation failed");
    let is_orphan = app
        .agents
        .get(&agent_id)
        .is_some_and(|a| a.session.session_id.is_none() && a.session.forked_from.is_none());
    if is_orphan {
        let fallback = app.agents.keys().copied().find(|id| *id != agent_id);
        let salvaged = take_orphan_input(app, agent_id);
        remove_agent_and_cleanup(app, agent_id);
        if let Some(target) = fallback {
            switch_to_agent(app, target, SwitchCause::Picker);
            restore_dashboard_attach_after_orphan_remove(app, agent_id, Some(target));
        } else {
            show_welcome(app);
            app.welcome_prompt_focused = true;
            app.session_picker_entries = None;
            app.session_picker_loading = false;
            app.session_picker_state.selected = 0;
            app.session_picker_content_results = None;
            app.session_picker_content_loading = false;
            restore_dashboard_attach_after_orphan_remove(app, agent_id, None);
        }
        return_orphan_input(app, salvaged);
        let msg = format!("Cannot create worktree: {error}");
        if !app.startup_warnings.iter().any(|w| w.message == msg) {
            app.startup_warnings.push(crate::startup::StartupWarning {
                severity: crate::startup::WarningSeverity::Warning,
                message: msg,
                action: None,
            });
        }
    } else if let Some(agent) = app.agents.get_mut(&agent_id) {
        agent.pending_extensions_fetch = false;
        agent.session.prompt_history_loading = false;
        agent.starting_mcps = None;
        agent.mcp_init_progress = None;
        agent.session.finish_command();
        let elapsed = agent.turn_elapsed();
        agent.mark_turn_finished(TurnEnd::Aborted);
        agent.pending_first_prompt = None;
        agent.pending_fork_banner = None;
        agent
            .scrollback
            .push_block(RenderBlock::session_event(SessionEvent::TurnFailed {
                error,
                elapsed,
            }));
    }
    vec![]
}
/// Completion of a `/context-window` request. The model is unchanged; only the selection and the displayed total move.
pub(in crate::app::dispatch) fn handle_context_window_set(
    app: &mut AppView,
    agent_id: AgentId,
    window: std::num::NonZeroU64,
    result: Result<(), String>,
) -> Vec<Effect> {
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    agent.session.model_switch_pending = false;
    let model_changed_during_switch =
        std::mem::take(&mut agent.session.models.model_changed_during_switch);
    match result {
        Ok(()) => {
            if !model_changed_during_switch {
                agent.session.models.context_window_selection = Some(window.get());
            }
            agent.refresh_context_total();
            if agent.session.models.context_window_selection == Some(window.get()) {
                agent.scrollback.push_block(RenderBlock::system(format!(
                    "Context window set to {}",
                    crate::slash::commands::context_window::format_window(window.get())
                )));
            }
        }
        Err(msg) => {
            agent.scrollback.push_block(RenderBlock::system(format!(
                "Couldn't set context window to {}: {msg}",
                crate::slash::commands::context_window::format_window(window.get())
            )));
        }
    }
    let mut effects = Vec::new();
    let drain = maybe_drain_queue(agent, &mut app.pending_image_notices);
    effects.extend(drain.effects);
    note_peek_page_flip(app, agent_id, drain.page_flip_entry);
    effects
}
pub(in crate::app::dispatch) fn handle_switch_model_complete(
    app: &mut AppView,
    agent_id: AgentId,
    model_id: acp::ModelId,
    effort: Option<ReasoningEffort>,
    result: Result<(), SwitchModelError>,
    prev_model_id: Option<acp::ModelId>,
) -> Vec<Effect> {
    // F4 B4: a hook's `ask` refuses this attempt like any other refusal (same rollback), then asks the user.
    let (result, hook_ask) = match result {
        Err(SwitchModelError::HookAsk {
            reason,
            confirm_token,
            source,
        }) => (
            Err(SwitchModelError::Other(format!(
                "a PreModelSwitch hook asks to confirm: {reason}"
            ))),
            Some((reason, confirm_token, source)),
        ),
        other => (other, None),
    };
    let mut app_model_rollback: Option<acp::ModelId> = None;
    let mut effects = if let Some(agent) = app.agents.get_mut(&agent_id) {
        agent.session.model_switch_pending = false;
        let mut effects = match result {
            Ok(()) => {
                agent.session.user_model_preference = Some(model_id.clone());
                let display_name = agent
                    .session
                    .models
                    .available
                    .get(&model_id)
                    .map(|info| info.name.clone())
                    .unwrap_or_else(|| model_id.0.to_string());
                let prev_model = agent.session.models.current.clone();
                let prev_effort = agent.session.models.reasoning_effort;
                agent.session.models.set_current(model_id.clone(), effort);
                let resolved_effort = agent.session.models.reasoning_effort;
                let unchanged =
                    prev_model.as_ref() == Some(&model_id) && prev_effort == resolved_effort;
                if !unchanged {
                    let msg = if let Some(eff) = resolved_effort {
                        format!("Switched to {display_name} ({eff} effort)")
                    } else {
                        format!("Switched to {display_name}")
                    };
                    agent.scrollback.push_block(RenderBlock::system(msg));
                }
                if app.session_only_model.as_ref() == Some(&model_id) {
                    // Picked on the welcome page for this session only: not saved as the default.
                    app.session_only_model = None;
                    vec![]
                } else if unchanged {
                    vec![]
                } else {
                    vec![Effect::PersistPreferredModel {
                        model_id: model_id.clone(),
                        reasoning_effort: resolved_effort,
                    }]
                }
            }
            Err(SwitchModelError::IncompatibleAgent { .. }) => {
                if let Some(ref prev) = prev_model_id {
                    agent.session.models.set_current(prev.clone(), None);
                }
                agent.active_modal = None;
                let display_name = agent.session.models.display_name_for(&model_id);
                return open_agent_type_mismatch_question(app, model_id, effort, &display_name);
            }
            Err(SwitchModelError::HookAsk { .. }) => unreachable!("mapped to Other above"),
            Err(SwitchModelError::Other(msg)) => {
                agent
                    .scrollback
                    .push_block(RenderBlock::system(format!("Couldn't switch model: {msg}")));
                // The settings modal moved the footer and queued the saved default before the shell answered
                // (`prev_model_id` is set only on that path); a refused switch puts both back on the running model.
                match prev_model_id {
                    Some(prev) => {
                        agent.session.models.set_current(prev.clone(), None);
                        app_model_rollback = Some(prev.clone());
                        if fuigo_shell::agent::chat_modes::process_chat_mode_enabled() {
                            vec![]
                        } else {
                            vec![Effect::PersistSetting {
                                key: "default_model",
                                value: crate::settings::SettingValue::String(prev.0.to_string()),
                                rollback_value: crate::settings::SettingValue::String(
                                    model_id.0.to_string(),
                                ),
                            }]
                        }
                    }
                    None => vec![],
                }
            }
        };
        let drain = maybe_drain_queue(agent, &mut app.pending_image_notices);
        effects.extend(drain.effects);
        note_peek_page_flip(app, agent_id, drain.page_flip_entry);
        effects
    } else {
        vec![]
    };
    // A later `/new` clones `app.models`; keep it on the running model too.
    if let Some(prev) = app_model_rollback
        && app.models.available.contains_key(&prev)
    {
        app.models.set_current(prev, None);
    }
    if let Some((reason, confirm_token, source)) = hook_ask {
        effects.extend(open_model_switch_confirm_question(
            app,
            agent_id,
            model_id,
            effort,
            &reason,
            confirm_token,
            source,
        ));
    }
    effects
}
/// F4 B4: the yes/no dialog for a `PreModelSwitch` hook's `ask`, on the agent that asked for the switch.
fn open_model_switch_confirm_question(
    app: &mut AppView,
    agent_id: AgentId,
    model_id: acp::ModelId,
    effort: Option<ReasoningEffort>,
    reason: &str,
    confirm_token: crate::app::actions::SecretKey,
    source: &'static str,
) -> Vec<Effect> {
    use crate::views::question_view::{LocalQuestionKind, QuestionViewState};
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    if agent.question_view.is_some() {
        app.show_toast("Finish answering the current question first");
        return vec![];
    }
    // The settings modal that started the switch must not keep the keyboard over the dialog.
    agent.active_modal = None;
    let model_name = agent.session.models.display_name_for(&model_id);
    let question = Question {
        question: format!("A hook asks you to confirm switching to {model_name}: {reason}"),
        id: None,
        options: vec![
            QuestionOption {
                label: "Yes".into(),
                description: format!("Switch to {model_name}"),
                preview: None,
                id: None,
            },
            QuestionOption {
                label: "No".into(),
                description: "Keep the current model".into(),
                preview: None,
                id: None,
            },
        ],
        multi_select: Some(false),
    };
    let stashed = agent.prompt.stash();
    let state = QuestionViewState::new(
        format!("model-switch-confirm-{}", uuid::Uuid::new_v4()),
        vec![question],
        stashed,
    )
    .with_local_kind(LocalQuestionKind::ModelSwitchConfirm {
        model_id,
        effort,
        confirm_token,
        source,
    })
    .with_no_freeform();
    agent.question_view = Some(state);
    agent.prompt.set_text("");
    vec![]
}
/// F4 B4: a yes resends the switch once with the hook's confirm token; the hooks run again, so a deny still wins.
pub(in crate::app::dispatch) fn dispatch_model_switch_confirm_answered(
    app: &mut AppView,
    confirmed: bool,
    model_id: acp::ModelId,
    effort: Option<ReasoningEffort>,
    confirm_token: crate::app::actions::SecretKey,
    source: &'static str,
) -> Vec<Effect> {
    let ActiveView::Agent(agent_id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    let (true, Some(session_id)) = (confirmed, agent.session.session_id.clone()) else {
        return vec![];
    };
    if source == "limit" {
        if agent
            .limit_prompt
            .as_ref()
            .and_then(|limit| limit.failover.as_deref())
            != Some(model_id.0.as_ref())
        {
            return vec![];
        }
        return agent
            .choose_limit(true, Some(confirm_token))
            .into_iter()
            .collect();
    }
    agent.session.model_switch_pending = true;
    vec![Effect::SwitchModel {
        agent_id,
        session_id,
        model_id,
        effort,
        prev_model_id: None,
        source,
        confirm_token: Some(confirm_token),
    }]
}
pub(in crate::app::dispatch) fn dispatch_agent_type_mismatch_answered(
    app: &mut AppView,
    start_new: bool,
    model_id: acp::ModelId,
    effort: Option<ReasoningEffort>,
) -> Vec<Effect> {
    if start_new {
        let effects = dispatch_new_session_inner(app, Some(model_id.clone()));
        if let ActiveView::Agent(new_aid) = app.active_view
            && let Some(agent) = app.agents.get_mut(&new_aid)
        {
            agent.session.models.set_current(model_id.clone(), effort);
            if effort.is_some() {
                agent.session.deferred_model_switch = Some(DeferredModelSwitch {
                    model_id,
                    effort,
                    prev_model_id: None,
                    source: "picker",
                });
            }
        }
        effects
    } else {
        vec![]
    }
}
