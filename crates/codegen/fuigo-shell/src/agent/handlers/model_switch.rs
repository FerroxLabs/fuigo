//! Applies a model switch to a session, the ungated path.
//! `set_session_model` enforces the `allowed_models` gate before delegating here.
//! Internal callers (`new_session`, `load_session`) call `apply` directly.
use crate::agent::config;
use crate::agent::mvp_agent::reasoning_effort::EffortTarget;
use crate::agent::mvp_agent::{
    HarnessSwitch, MvpAgent, agent_name_after_model_switch, explicit_agent_selection,
    harness_switch_decision, harnesses_are_compatible, resolve_required_agent_type,
};
use crate::session::SessionCommand;
pub(crate) use crate::session::SwitchContextWindow;
use agent_client_protocol::{self as acp};
use fuigo_sampling_types::ReasoningEffort;
use std::num::NonZeroU64;
use tokio::sync::oneshot;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigNotice {
    Send,
    Skip,
}
/// How a model switch resolves the session's reasoning effort.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchEffort {
    /// Keep the session's current effort, revalidated for the new model (a plain user switch).
    Preserve,
    /// Use this effort; `None` falls back to the new model's default (session setup and restore).
    Set(Option<ReasoningEffort>),
}
/// Apply a model switch to a session (no gate; `set_session_model` gates first).
/// `hooks`: which switch hooks fire (F4 B4); `None` fires none (session setup). They fire only when the model changes.
pub(crate) async fn apply(
    agent: &MvpAgent,
    args: acp::SetSessionModelRequest,
    effort: SwitchEffort,
    context_window: SwitchContextWindow,
    config_notice: ConfigNotice,
    hooks: Option<crate::session::ModelSwitchOrigin>,
) -> Result<acp::SetSessionModelResponse, acp::Error> {
    apply_pick(
        agent,
        args,
        effort,
        context_window,
        config_notice,
        hooks,
        None,
    )
    .await
}
/// [`apply`] for a pick that a later pick, a close or its client leaving may end before it lands.
pub(crate) async fn apply_pick(
    agent: &MvpAgent,
    args: acp::SetSessionModelRequest,
    effort: SwitchEffort,
    context_window: SwitchContextWindow,
    config_notice: ConfigNotice,
    hooks: Option<crate::session::ModelSwitchOrigin>,
    pick: Option<&crate::agent::mvp_agent::ModelPick>,
) -> Result<acp::SetSessionModelResponse, acp::Error> {
    tracing::info!("Received set session model request {args:?}");
    fuigo_telemetry::unified_log::info(
        "model changed",
        Some(args.session_id.0.as_ref()),
        Some(serde_json::json!({"model": args.model_id.0.as_ref()})),
    );
    tracing::debug!("session_session_model::mvp_agent: {:?}", &args);
    let acp::SetSessionModelRequest {
        session_id,
        model_id,
        ..
    } = args;
    let handle = agent
        .session_handle_waiting_for_load(&session_id)
        .await
        .ok_or_else(|| crate::acp_error::invalid_params("unknown session id"))?;
    let mut config_guard = Some(agent.config_mutation_lock(&session_id).lock_owned().await);
    let control = pick.and_then(|pick| pick.control.as_ref());
    let catalog_generation = control.map(|_| agent.models_manager.catalog_reload_generation());
    pick.map_or(Ok(()), |pick| pick.still_wanted())?;
    let handle = agent.resident_handle(&session_id).unwrap_or(handle);
    // The restore may have waited for the list or for this lock while the user chose another model.
    if matches!(
        hooks,
        Some(crate::session::ModelSwitchOrigin::Restore { .. })
    ) && agent.left_saved_model(&session_id, &model_id)
    {
        return Err(crate::acp_error::invalid_request(
            "the user chose another model; the saved one is not restored",
        ));
    }
    let auto = matches!(hooks, Some(crate::session::ModelSwitchOrigin::Auto));
    let check_parent = || {
        if auto
            && crate::session::quiesce::ancestors_including_self(&session_id.0)
                .get(1)
                .is_some_and(|parent| {
                    crate::session::acp_session::sampler_turn::terminal_refusal(parent)
                })
        {
            return Err(crate::acp_error::invalid_request(
                "Waiting for a user turn in the parent session.",
            ));
        }
        Ok(())
    };
    check_parent()?;
    let user_pick = matches!(
        hooks,
        Some(crate::session::ModelSwitchOrigin::Client { .. })
    );
    // An automatic switch sets the session's cap origin, a user pick clears it, a restore loads or keeps it.
    let origin_auto = match &hooks {
        Some(crate::session::ModelSwitchOrigin::Auto) => Some(true),
        Some(crate::session::ModelSwitchOrigin::Client { .. }) => Some(false),
        Some(crate::session::ModelSwitchOrigin::Restore { auto }) => *auto,
        None => None,
    };
    // A model the user picked for this session is never replaced automatically; checked under the lock.
    if auto && agent.session_model_pinned(&session_id) {
        return Err(crate::acp_error::invalid_request(
            "the user picked this session's model; an automatic switch does not replace it",
        ));
    }
    let model = agent.resolve_model_id(&model_id)?;
    // A name that only another model's effort sends: the session runs that model at that effort, and says so.
    let asked = model_id.clone();
    let variant = agent.models_manager.effort_variant(&asked.0);
    let (model_id, effort) = match &variant {
        Some((parent, level)) => (parent.clone(), SwitchEffort::Set(Some(*level))),
        None => (model_id, effort),
    };
    let use_concise = model.info().use_concise;
    let session_default = handle
        .session_default_agent_profile
        .as_deref()
        .unwrap_or(&handle.agent_name);
    let required_agent_type =
        resolve_required_agent_type(Some(model.info().agent_type.as_str()), session_default);
    let previous_model_id = handle.model_id.0.clone();
    let is_family_switch = {
        let models = agent.models_manager.models();
        let old_family = config::find_model_by_id(&models, &previous_model_id)
            .and_then(|e| e.info.model_family.as_deref());
        matches!(
            (old_family, model.info().model_family.as_deref()),
            (Some(a), Some(b)) if a != b
        )
    };
    let mut pending_rebuild_definition: Option<fuigo_agent::AgentDefinition> = None;
    let mut rebuild_from_agent_type: Option<String> = None;
    {
        let required = &required_agent_type;
        let turn_count = handle
            .signals_handle
            .snapshot()
            .await
            .map(|s| s.turn_count)
            .unwrap_or(0);
        let (agent_tx, agent_rx) = oneshot::channel();
        let _ = handle.cmd_tx.send(SessionCommand::GetActiveAgent {
            responds_to: agent_tx,
        });
        let active_agent_type = agent_rx.await.ok().flatten();
        let is_mismatch = active_agent_type
            .as_ref()
            .is_some_and(|active| !harnesses_are_compatible(active, required));
        let target_inferred = model.info().agent_type_inferred;
        let active_inferred = {
            let models = agent.models_manager.models();
            config::find_model_by_id(&models, &previous_model_id).is_some_and(|previous| {
                previous.info.agent_type_inferred
                    && active_agent_type.as_deref() == Some(previous.info.agent_type.as_str())
            })
        };
        let explicit_selection = {
            let cfg = agent.cfg.borrow();
            explicit_agent_selection(&cfg.agent, cfg.agent_profile_path.as_deref())
        };
        let decision = if handle.restricted_profile {
            HarnessSwitch::Keep
        } else {
            harness_switch_decision(
                active_agent_type.as_deref(),
                required,
                target_inferred,
                active_inferred,
                turn_count == 0,
                explicit_selection,
            )
        };
        tracing::info!(
            session_id = %session_id.0,
            model_id = %model_id.0,
            ?required_agent_type,
            ?active_agent_type,
            turn_count,
            is_mismatch,
            target_inferred,
            active_inferred,
            ?decision,
            "set_session_model: agent type compatibility check"
        );
        if decision == HarnessSwitch::Reject {
            tracing::warn!(
                session_id = %session_id.0,
                model_id = %model_id.0,
                active_agent = ?active_agent_type,
                required_agent = %required,
                turn_count,
                "set_session_model: agent type mismatch rejected"
            );
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::ModelSwitched {
                session_id: session_id.0.to_string(),
                previous_model_id: previous_model_id.to_string(),
                new_model_id: model_id.0.to_string(),
                success: false,
                error_code: Some(config::MODEL_SWITCH_INCOMPATIBLE_AGENT.to_string()),
                required_agent_type: Some(required.clone()),
                current_agent_type: active_agent_type.clone(),
            });
            let err_payload = config::ModelSwitchIncompatibleAgentError {
                code: config::MODEL_SWITCH_INCOMPATIBLE_AGENT.to_string(),
                active_agent_type: active_agent_type.unwrap_or_else(|| "unknown".to_owned()),
                required_agent_type: required.clone(),
                model_id: model_id.0.to_string(),
                suggestion: "start_new_session".to_string(),
            };
            return Err(err_payload.into_acp_error());
        }
        if decision == HarnessSwitch::Rebuild {
            let cwd = handle.tool_context.cwd.as_path();
            let resolved = fuigo_agent::discovery::by_name_in_cwd_with_plugins(
                required,
                cwd,
                agent.plugin_registry_handle.snapshot().as_deref(),
            );
            match resolved {
                Some(mut def) => {
                    crate::agent::mvp_agent::carry_stock_profile_subagent_choice(
                        &mut def,
                        handle.session_default_agent_profile.as_deref(),
                    );
                    // As when the session was created: the new harness must not bring removed tools back.
                    {
                        let cfg = agent.cfg.borrow();
                        cfg.cli_agent_overrides.apply_to_definition(&mut def);
                        cfg.apply_disabled_tools(&mut def);
                    }
                    tracing::info!(
                        session_id = %session_id.0,
                        model_id = %model_id.0,
                        required_agent_type = %required,
                        agent_def_name = %def.name,
                        "set_session_model: zero-turn harness switch — queued agent rebuild"
                    );
                    pending_rebuild_definition = Some(def);
                    rebuild_from_agent_type = active_agent_type.clone();
                }
                None => {
                    tracing::warn!(
                        session_id = %session_id.0,
                        model_id = %model_id.0,
                        required_agent_type = %required,
                        "set_session_model: zero-turn harness switch — could not resolve agent definition; proceeding with stale harness"
                    );
                }
            }
        }
    }
    let gate_closed = !handle
        .gateway_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let apply_prompt_override = !gate_closed;
    if gate_closed {
        tracing::info!(
            session_id = %session_id.0,
            model_id = %model_id.0,
            "set_session_model: gateway gate closed, prompt override suppressed"
        );
        pending_rebuild_definition = None;
    }
    // Hooks, the same-model check and the confirm token all use the catalog key, never the routing slug
    // (`model_sampling.model`): a request naming either spelling of one model is the same model.
    let (to_model, from_model) = {
        let models = agent.models_manager.models();
        let key = |id: &acp::ModelId| {
            crate::agent::models::resolve_catalog_key(&models, id)
                .map_or_else(|| id.0.to_string(), |key| key.0.to_string())
        };
        (key(&model_id), key(&handle.model_id))
    };
    let hook_switch = |origin| crate::session::ModelSwitchHookInput {
        from_model: from_model.clone(),
        to_model: to_model.clone(),
        requested_model: asked.0.to_string(),
        origin,
    };
    let hooks = hooks.filter(|_| from_model != to_model);
    // Before the harness rebuild, so a refused switch leaves the session untouched. A restore fires Post only.
    if let Some(origin) = hooks
        .clone()
        .filter(|origin| !matches!(origin, crate::session::ModelSwitchOrigin::Restore { .. }))
    {
        let (pre_tx, pre_rx) = oneshot::channel();
        let _ = handle.cmd_tx.send(SessionCommand::PreModelSwitch {
            switch: hook_switch(origin),
            cancellable: pick.is_some_and(|pick| pick.control.is_some()),
            responds_to: pre_tx,
        });
        // The hook may run for its whole timeout and may call back into this session: do not hold the config lock.
        drop(config_guard.take());
        pre_rx
            .await
            .map_err(|_| crate::acp_error::session_unavailable("PreModelSwitch: actor closed"))??;
        config_guard = Some(agent.config_mutation_lock(&session_id).lock_owned().await);
        pick.map_or(Ok(()), |pick| pick.still_wanted())?;
        if agent.resident_handle(&session_id).is_none_or(|now| {
            now.model_id != handle.model_id
                || catalog_generation.is_some_and(|generation| {
                    !now.cmd_tx.same_channel(&handle.cmd_tx)
                        || generation != agent.models_manager.catalog_reload_generation()
                })
        }) {
            return Err(crate::acp_error::invalid_request(
                "the session's model changed while the PreModelSwitch hook ran; retry the switch",
            ));
        }
        check_parent()?;
        // The user may have picked this same model while the hook ran.
        if auto && agent.session_model_pinned(&session_id) {
            return Err(crate::acp_error::invalid_request(
                "the user picked this session's model; an automatic switch does not replace it",
            ));
        }
        // The hook ran off the actor loop for up to its timeout: a prompt may have landed, and a harness rebuild
        // is only allowed before the first turn.
        if pending_rebuild_definition.is_some()
            && handle
                .signals_handle
                .snapshot()
                .await
                .is_some_and(|s| s.turn_count != 0)
        {
            return Err(config::ModelSwitchIncompatibleAgentError {
                code: config::MODEL_SWITCH_INCOMPATIBLE_AGENT.to_string(),
                active_agent_type: rebuild_from_agent_type.unwrap_or_else(|| "unknown".to_owned()),
                required_agent_type: required_agent_type.clone(),
                model_id: model_id.0.to_string(),
                suggestion: "start_new_session".to_string(),
            }
            .into_acp_error());
        }
    }
    let _config_guard = config_guard;
    // Read after the lock is re-taken: an effort change made while the Pre hook ran must be kept.
    let effective_effort = match effort {
        SwitchEffort::Set(explicit) => explicit,
        SwitchEffort::Preserve => handle
            .chat_state_handle
            .get_sampling_config()
            .await
            .and_then(|cfg| cfg.reasoning_effort),
    };
    let mut model_sampling =
        agent.prepare_sampling_config_for_model(&model, handle.origin_client.clone());
    agent.models_manager.apply_supported_effort(
        &mut model_sampling,
        effective_effort,
        &session_id,
        EffortTarget::ModelSwitch,
    );
    let applied_effort = model_sampling.reasoning_effort;
    if variant.is_some() && model_sampling.model != *asked.0 {
        return Err(crate::acp_error::invalid_params("unknown model id"));
    }
    pick.map_or(Ok(()), |pick| pick.still_wanted())?;
    // The window is computed once, by the actor's `effective_window`, for automatic and user switches alike
    // (never above `window_for_pair`). the actor caps the debug `context_window_override` on `auto`.
    let rebuilt_tools = if let Some(def) = pending_rebuild_definition {
        if let Some(control) = control {
            control
                .dispatched
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let (rebuild_tx, rebuild_rx) = oneshot::channel();
        let _ = handle
            .cmd_tx
            .send(SessionCommand::RebuildAgentForDefinition {
                definition: def,
                control: control.cloned(),
                responds_to: rebuild_tx,
            });
        let rebuild_result = rebuild_rx
            .await
            .map_err(|_| crate::acp_error::session_unavailable("rebuild_agent: actor closed"))?;
        match rebuild_result {
            Ok(tools) => Some(tools),
            Err(e) => {
                tracing::error!(
                    session_id = %session_id.0,
                    model_id = %model_id.0,
                    error = ?e,
                    "set_session_model: zero-turn harness rebuild failed; aborting model switch"
                );
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::ModelSwitched {
                    session_id: session_id.0.to_string(),
                    previous_model_id: previous_model_id.to_string(),
                    new_model_id: model_id.0.to_string(),
                    success: false,
                    error_code: Some(config::MODEL_SWITCH_REBUILD_FAILED.to_string()),
                    required_agent_type: Some(required_agent_type.clone()),
                    current_agent_type: None,
                });
                return Err(e);
            }
        }
    } else {
        None
    };
    let did_rebuild = rebuilt_tools.is_some();
    let model_unchanged = previous_model_id == model_id.0;
    let supported_context_windows: Vec<NonZeroU64> = std::iter::once(model.info().context_window)
        .chain(model.info().context_windows.iter().copied())
        .collect();
    let new_threshold = crate::util::config::resolve_auto_compact_threshold(
        &agent.cfg.borrow(),
        &to_model,
        Some(model.info()),
    );
    let summary_primary = model_sampling.clone();
    if !did_rebuild || control.is_none() {
        pick.map_or(Ok(()), |pick| pick.still_wanted())?;
    }
    if let Some(control) = control {
        control
            .dispatched
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let (tx, rx) = oneshot::channel();
    let _ = handle.cmd_tx.send(SessionCommand::SetSessionModel {
        sampling_config: model_sampling,
        use_concise,
        is_family_switch,
        apply_prompt_override,
        skip_prompt_rewrite: did_rebuild || model_unchanged,
        auto_compact_threshold: new_threshold,
        context_window_selection: context_window,
        supported_context_windows,
        auto,
        origin_auto,
        catalog_key: variant.is_none().then(|| to_model.clone()),
        control: control.filter(|_| !did_rebuild).cloned(),
        responds_to: tx,
    });
    let updated_model = rx
        .await
        .map_err(|_| crate::acp_error::session_unavailable("failed to set session model"))??;
    agent.model_selected(&session_id, &asked);
    agent.with_resident_mut(&session_id, |handle| {
        handle.model_id = model_id.clone();
        handle.reasoning_effort = applied_effort;
        if let Some(tools) = rebuilt_tools {
            handle.agent_tools = tools.into();
        }
        handle.agent_name =
            agent_name_after_model_switch(did_rebuild, &required_agent_type, &handle.agent_name);
    });
    if let Some(origin) = hooks {
        let _ = handle.cmd_tx.send(SessionCommand::PostModelSwitch {
            switch: hook_switch(origin),
        });
    }
    // P121 (K6): the title client follows the model the session now runs on.
    agent.models_manager.note_session_model_switch();
    agent.send_summary_helper(&handle, &summary_primary);
    notify_model_changed(
        agent,
        &session_id,
        model_id.0.as_ref(),
        applied_effort.map(|eff| eff.to_string()),
        agent
            .effective_window_selection(&session_id)
            .await
            .map(NonZeroU64::get),
    );
    if config_notice == ConfigNotice::Send {
        notify_config_options(agent, &session_id).await;
    }
    fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::ModelSwitched {
        session_id: session_id.0.to_string(),
        previous_model_id: previous_model_id.to_string(),
        new_model_id: model_id.0.to_string(),
        success: true,
        error_code: None,
        required_agent_type: Some(required_agent_type.clone()),
        current_agent_type: None,
    });
    if auto || user_pick {
        agent.persist_switch_auto(&session_id, auto).await;
    }
    // A later pick replaced this one while the session changed its model. The session runs it until that one lands,
    // as told above, but it is not the user's choice any more.
    if control.is_none() {
        pick.map_or(Ok(()), |pick| pick.still_wanted())?;
    }
    if user_pick {
        agent.pin_session_model(&session_id).await;
    }
    // An automatic switch moves this session only; the process default (new sessions, the picker) and the
    // key derived from it stay the user's.
    if !auto && agent.cfg.borrow().mode != config::AgentMode::Leader {
        agent.models_manager.set_current_model_id(model_id.clone());
        agent
            .models_manager
            .set_current_reasoning_effort(applied_effort);
    }
    // An automatic switch leaves the process key alone.
    if !auto {
        agent.sync_process_static_api_key(Some(model_id.0.as_ref()));
    }
    Ok(acp::SetSessionModelResponse::new().meta(
        serde_json::json!({
            "model": updated_model,
        })
        .as_object()
        .cloned(),
    ))
}
/// Apply a reasoning-effort change to a session's current model, without a model
/// switch (see [`SessionCommand::SetReasoningEffort`]).
///
/// `value_id` is the selector the client picked; it is resolved under the config lock so the
/// level is validated against the model the effort will actually run on, and the command goes
/// to that model's live actor even if a switch or reload landed while this request was blocked.
pub(crate) async fn apply_reasoning_effort(
    agent: &MvpAgent,
    session_id: acp::SessionId,
    value_id: &str,
    config_notice: ConfigNotice,
) -> Result<acp::SetSessionModelResponse, acp::Error> {
    let handle = agent
        .session_handle_waiting_for_load(&session_id)
        .await
        .ok_or_else(|| crate::acp_error::invalid_params("unknown session id"))?;
    let _config_guard = agent.config_mutation_lock(&session_id).lock_owned().await;
    let handle = agent.resident_handle(&session_id).unwrap_or(handle);
    let model_id = handle.model_id.clone();
    let effort = agent
        .resolve_reasoning_effort_value(&session_id, &model_id, value_id)
        .ok_or_else(|| crate::acp_error::invalid_params("unknown reasoning_effort value"))?;
    let (tx, rx) = oneshot::channel();
    let _ = handle.cmd_tx.send(SessionCommand::SetReasoningEffort {
        effort,
        stands_in: agent.stands_in(&session_id),
        catalog_key: model_id.0.to_string(),
        responds_to: tx,
    });
    rx.await
        .map_err(|_| crate::acp_error::session_unavailable("failed to set reasoning effort"))??;
    agent.with_resident_mut(&session_id, |handle| {
        handle.reasoning_effort = Some(effort);
    });
    agent.set_pending_effort(&session_id, effort);
    notify_model_changed(
        agent,
        &session_id,
        model_id.0.as_ref(),
        Some(effort.to_string()),
        agent
            .effective_window_selection(&session_id)
            .await
            .map(NonZeroU64::get),
    );
    if config_notice == ConfigNotice::Send {
        notify_config_options(agent, &session_id).await;
    }
    if agent.cfg.borrow().mode != config::AgentMode::Leader {
        agent
            .models_manager
            .set_current_reasoning_effort(Some(effort));
    }
    Ok(acp::SetSessionModelResponse::new().meta(
        serde_json::json!({ "model" : model_id.0.as_ref() })
            .as_object()
            .cloned(),
    ))
}
fn notify_model_changed(
    agent: &MvpAgent,
    session_id: &acp::SessionId,
    model_id: &str,
    reasoning_effort: Option<String>,
    context_window_selection: Option<u64>,
) {
    let notification = crate::extensions::notification::SessionNotification {
        session_id: session_id.clone(),
        update: crate::extensions::notification::SessionUpdate::model_changed(
            model_id,
            reasoning_effort,
            context_window_selection,
        )
        .with_route(
            agent
                .models_manager
                .models()
                .get(model_id)
                .map(|entry| entry.route().label),
        ),
        meta: None,
    };
    if let Ok(params) = serde_json::value::to_raw_value(&notification) {
        agent
            .gateway
            .forward_fire_and_forget(acp::ExtNotification::new(
                "fuigo/session_notification",
                params.into(),
            ));
    }
}
async fn notify_config_options(agent: &MvpAgent, session_id: &acp::SessionId) {
    let options = agent.acp_config_options_for_session(session_id).await;
    agent
        .gateway
        .forward_fire_and_forget(acp::SessionNotification::new(
            session_id.clone(),
            acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(options)),
        ));
}
