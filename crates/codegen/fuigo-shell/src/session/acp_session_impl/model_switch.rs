use super::*;
use crate::agent::credential_scrub::SwitchControl;
use crate::remote::DEFAULT_CONTEXT_WINDOW;
use fuigo_agent::prompt::context::PromptAudience;
use fuigo_chat_state::conversation_util::replace_or_insert_system_head;
pub(crate) fn switch_outcome_unknown(error: &acp::Error) -> bool {
    error.data.as_ref().and_then(|data| data["code"].as_str())
        == Some("model_switch_outcome_unknown")
}

pub(in crate::session) fn is_model_minted(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::Assistant(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::BackendToolCall(_)
    )
}

impl SessionActor {
    /// The model id to save for the session: the catalog key of the row in use, so a resume or restart picks the same
    /// row when several rows send the same model id (a subscription row and an API-key row).
    fn persisted_model_id(
        &self,
        catalog_key: Option<&str>,
        model: &str,
        base_url: &str,
        backend: &fuigo_sampler::ApiBackend,
    ) -> acp::ModelId {
        let models = self.models_manager.models();
        acp::ModelId::new(catalog_key_for_sampling(
            &models,
            catalog_key,
            model,
            base_url,
            backend,
        ))
    }
    /// The one place a rewritten system prompt is composed after spawn (model switch, harness rebuild).
    /// A client `systemPromptOverride` wins verbatim, as at spawn.
    /// Otherwise the freshly rendered `template` gets back the `<human_rules>` block (`_meta.rules`) of `current_system`.
    pub(super) fn recompose_system_prompt(
        &self,
        template: &str,
        current_system: Option<&str>,
    ) -> String {
        if let Some(override_prompt) = self.system_prompt_override.borrow().as_ref() {
            return override_prompt.clone();
        }
        crate::session::human_rules::recompose_with_rules(template, current_system)
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_set_session_model(
        self: &std::sync::Arc<Self>,
        sampling_config: fuigo_sampler::SamplerConfig,
        use_concise: bool,
        is_family_switch: bool,
        apply_prompt_override: bool,
        skip_prompt_rewrite: bool,
        auto_compact_threshold: crate::session::AutoCompactThreshold,
        context_window: crate::session::ContextWindowSwitch,
        catalog_key: Option<String>,
        control: Option<std::sync::Arc<SwitchControl>>,
    ) -> Result<acp::ModelId, acp::Error> {
        // The new model's instructions are read into the history and written back: no idle commit in between.
        let _idle_hold = if let Some(control) = &control {
            control.wait(self.hold_idle_work()).await?
        } else {
            self.hold_idle_work().await
        };
        let previous = self.chat_state_handle.get_sampling_config().await;
        let old_model = previous.as_ref().map(|config| config.model.as_str());
        let provider_changed = previous
            .as_ref()
            .is_some_and(|cfg| cfg.base_url != sampling_config.base_url);
        if provider_changed && self.screen.as_ref().is_some_and(|screen| screen.busy()) {
            return Err(crate::acp_error::internal_error(
                "Wait for the screen step to finish or stop it before changing providers.",
            ));
        }
        let model_id = acp::ModelId::new(sampling_config.model.clone());
        let crate::session::ContextWindowSwitch {
            selection: context_window_selection,
            supported: supported_context_windows,
            auto,
            origin_auto,
        } = context_window;
        let supported = |window: &std::num::NonZeroU64| supported_context_windows.contains(window);
        let selection = match context_window_selection {
            crate::session::SwitchContextWindow::Preserve => {
                crate::session::handle::load_context_window_selection(
                    &self.compaction.context_window_selection,
                )
            }
            crate::session::SwitchContextWindow::Set(selection) => selection.filter(supported),
        };
        let default_window = std::num::NonZeroU64::new(sampling_config.context_window)
            .unwrap_or_else(|| {
                std::num::NonZeroU64::new(DEFAULT_CONTEXT_WINDOW)
                    .expect("DEFAULT_CONTEXT_WINDOW is non-zero")
            });
        // The same function as the turn-start reapply. the origin is kept for the reapply. a
        // restore loads or keeps it, so a resumed automatic switch stays capped.
        let effective_auto = origin_auto.unwrap_or_else(|| self.last_switch_auto.get());
        let resolved_window = Self::effective_window(
            &sampling_config.model,
            &sampling_config.base_url,
            default_window,
            &supported_context_windows,
            selection,
            effective_auto,
        );
        // The debug override caps only an automatic switch; a user switch keeps it verbatim.
        let new_context_window = match self.compaction.context_window_override {
            Some(window) if effective_auto => window.min(resolved_window),
            Some(window) => window,
            None => resolved_window,
        };
        let target_config = fuigo_sampling_types::SamplingConfig {
            base_url: sampling_config.base_url.clone(),
            model: sampling_config.model.clone(),
            max_completion_tokens: sampling_config.max_completion_tokens,
            temperature: sampling_config.temperature,
            top_p: sampling_config.top_p,
            max_retries: Some(fuigo_sampler::resolve_max_retries(
                sampling_config.max_retries,
            )),
            api_backend: sampling_config.api_backend.clone(),
            extra_headers: sampling_config.extra_headers.clone(),
            query_params: sampling_config.query_params.clone(),
            env_http_headers: sampling_config.env_http_headers.clone(),
            context_window: new_context_window,
            max_request_bytes: sampling_config.max_request_bytes,
            reasoning_effort: sampling_config.reasoning_effort,
            stream_tool_calls: Some(sampling_config.stream_tool_calls),
            mtls_cert_dir: sampling_config.mtls_cert_dir.clone(),
            prompt_cache_ttl: sampling_config.prompt_cache_ttl,
            rate_limit_retry_threshold: sampling_config.rate_limit_retry_threshold,
            reasoning_summary: sampling_config.reasoning_summary,
        };
        let sid = self.session_info.id.0.as_ref();
        let mut parked = false;
        let mut credentials = None;
        if let Some(control) = &control {
            control.check()?;
            let idle = self.state.lock().await.running_task.is_none();
            if is_family_switch && idle && self.history_has_model_minted_items().await {
                let leaving = old_model.map(|model| self.model_family_identity(model));
                let arriving = self.model_family_identity(&sampling_config.model);
                let mut park_claim = Ok(());
                parked = crate::session::quiesce::owe(sid, |owed| {
                    park_claim = control.claim();
                    if park_claim.is_ok() {
                        owed.note_model_switch(true, leaving, &arriving);
                    }
                });
                park_claim?;
                if !parked {
                    let template = (apply_prompt_override && !skip_prompt_rewrite)
                        .then(|| self.model_switch_template(use_concise));
                    credentials = Some(
                        self.run_switch_summary(
                            control,
                            &sampling_config,
                            &target_config,
                            &auto_compact_threshold,
                            catalog_key.as_deref(),
                            template,
                        )
                        .await?,
                    );
                }
            }
            if credentials.is_none() && !parked {
                control.claim()?;
            }
        }
        let summarized = credentials.is_some();

        if provider_changed && self.screen.is_some() {
            self.finish_screen(false).await;
        }
        self.invalidate_model_state();
        if !auto
            && matches!(
                context_window_selection,
                crate::session::SwitchContextWindow::Set(_)
            )
        {
            self.compaction.context_window_selection.store(
                selection.map_or(0, std::num::NonZeroU64::get),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        self.compaction.density.take();
        // The next main turn records the tool list for its own model's cache.
        self.last_sent_tool_specs.replace(None);
        if let Some(origin_auto) = origin_auto {
            self.last_switch_auto.set(origin_auto);
        }
        let prev_threshold = self.compaction.threshold_percent.get();
        let auto_compact_threshold_percent =
            self.set_compaction_threshold(new_context_window.get(), auto_compact_threshold);
        if prev_threshold != auto_compact_threshold_percent {
            tracing::info!(
                session_id = %self.session_info.id.0,
                new_model = %sampling_config.model,
                old_threshold = prev_threshold,
                new_threshold = auto_compact_threshold_percent,
                "auto_compact_threshold_percent updated for model switch"
            );
        }
        self.supports_backend_search
            .set(sampling_config.supports_backend_search);
        self.programmatic_tool_calling
            .set(sampling_config.programmatic_tool_calling);
        self.compactions_remaining
            .set(sampling_config.compactions_remaining);
        self.compaction_at_tokens
            .set(sampling_config.compaction_at_tokens);
        fuigo_telemetry::unified_log::info(
            "backend_search: model switch",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "new_model": &sampling_config.model,
                "api_backend": format!("{:?}", sampling_config.api_backend),
                "supports_backend_search": sampling_config.supports_backend_search,
            })),
        );
        self.refusal_prompt.lock().unwrap().retry_limit_set = sampling_config.max_retries.is_some();
        self.chat_state_handle.update_sampling_config(target_config);
        let credentials = match credentials {
            Some(credentials) => credentials,
            None => self.model_switch_credentials(&sampling_config).await,
        };
        self.chat_state_handle.update_credentials(credentials);
        // Now, not when the switch returns: the compaction below runs on the new model.
        crate::session::quiesce::release_for_own_model(self.session_info.id.0.as_ref());
        self.signals_handle()
            .record_model_usage(&sampling_config.model);
        if summarized {
            self.record_turn_model().await;
        } else if apply_prompt_override && !skip_prompt_rewrite {
            let mut conversation = self.chat_state_handle.get_conversation().await;
            self.rewrite_model_switch_system(
                &mut conversation,
                &self.model_switch_template(use_concise),
            );
            self.chat_state_handle.replace_conversation(conversation);
            self.note_history_not_rewritten("the new model's instructions")
                .await;
        } else if !apply_prompt_override {
            tracing::info!(
                session_id = %self.session_info.id.0,
                model_id = %model_id.0,
                "handle_set_session_model: skipping prompt override (apply_prompt_override=false)"
            );
        } else {
            tracing::info!(
                session_id = %self.session_info.id.0,
                model_id = %model_id.0,
                "handle_set_session_model: skipping prompt rewrite (just rebuilt harness)"
            );
        }
        let agent_name = self.agent.borrow().definition().name.clone();
        let persisted_model = self.persisted_model_id(
            catalog_key.as_deref(),
            &sampling_config.model,
            &sampling_config.base_url,
            &sampling_config.api_backend,
        );
        let (respond_to, saved) = if summarized {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::CurrentModel {
                respond_to,
                model_id: Some(persisted_model),
                agent_name: Some(agent_name),
                reasoning_effort: Some(sampling_config.reasoning_effort),
                context_window: Some(selection),
            });
        if let Some(saved) = saved
            && !matches!(saved.await, Ok(Ok(())))
        {
            self.emit_switch_warning(
                "The model changed for this session, but Fuigo could not save the selected model.",
            )
            .await;
        }
        self.emit_status_snapshot_detached();
        if summarized || parked {
            return Ok(model_id);
        }
        let turn_in_flight = self.state.lock().await.running_task.is_some();
        if turn_in_flight && is_family_switch {
            tracing::warn!("Family-switch compact skipped: turn in flight");
        }
        // A parked (or parking) session makes no model call and its actor must stay free for the unpark: the
        // compaction is owed and runs at the implicit unpark, before the prompt's turn. The debt is tracked
        // against the ORIGIN family, so a switch that returns to it owes nothing.
        let arriving = self.model_family_identity(&sampling_config.model);
        let leaving = old_model.map(|model| self.model_family_identity(model));
        let minted = control.is_none()
            && is_family_switch
            && !turn_in_flight
            && self.history_has_model_minted_items().await;
        let parked = crate::session::quiesce::owe(&self.session_info.id.0, |o| {
            o.note_model_switch(minted, leaving.clone(), &arriving);
        });
        if parked {
            tracing::info!("Family-switch compact: session is parked; owed state updated");
        } else if minted {
            tracing::info!("Family-switch compact: -> {}", sampling_config.model);
            self.run_family_switch_compact().await;
        }
        Ok(model_id)
    }
    pub(in crate::session) async fn emit_switch_warning(&self, message: &str) {
        self.emit_notification_direct(acp::SessionNotification::new(
            self.session_info.id.clone(),
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new(message),
            ))),
        ))
        .await;
    }

    pub(in crate::session) async fn model_switch_credentials(
        &self,
        sampling_config: &fuigo_sampler::SamplerConfig,
    ) -> fuigo_chat_state::Credentials {
        let existing = self.chat_state_handle.get_credentials().await;
        let session_key = self
            .auth_manager
            .as_ref()
            .and_then(|am| am.current_or_expired().map(|a| a.key));
        fuigo_chat_state::Credentials {
            api_key: sampling_config.api_key.clone(),
            auth_type: crate::agent::config::resolve_chat_state_auth_type(
                sampling_config.model.as_str(),
                session_key.as_deref(),
                existing.auth_type,
            ),
            alpha_test_key: existing.alpha_test_key,
            client_version: sampling_config.client_version.clone(),
        }
    }
    fn model_family_identity(&self, model: &str) -> String {
        let models = self.models_manager.models();
        crate::agent::config::find_model_by_id(&models, model)
            .and_then(|e| e.info.model_family.clone())
            .unwrap_or_else(|| model.to_owned())
    }

    fn model_switch_template(&self, use_concise: bool) -> String {
        if use_concise {
            fuigo_agent::prompt::template::COMPACT_SYSTEM_PROMPT.to_owned()
        } else {
            self.agent.borrow().system_prompt().to_owned()
        }
    }

    pub(in crate::session) fn rewrite_model_switch_system(
        &self,
        conversation: &mut [ConversationItem],
        template: &str,
    ) {
        for item in conversation {
            if let ConversationItem::System(sys) = item {
                sys.content = crate::session::human_rules::keep_memory_tail(
                    self.recompose_system_prompt(template, Some(&sys.content)),
                    &sys.content,
                )
                .into();
                break;
            }
        }
    }

    /// Compacts the model-minted history after a family switch; a failure is logged and the switch stands.
    pub(super) async fn run_family_switch_compact(self: &std::sync::Arc<Self>) {
        self.abort_and_clear_prefire().await;
        let Some((mut settings, estimated)) = self.compaction_pressure().await else {
            return;
        };
        settings.legacy_family_switch = true;
        if let Err(e) = self
            .run_auto_compaction(settings.attempt(estimated), true)
            .await
        {
            tracing::error!(error = %crate::sampling::error::acp_error_text(&e), "Family-switch compaction failed; switching anyway");
        }
    }
    /// Set the reasoning effort on the live sampling config, applying the same
    /// support check and per-effort model routing as `apply_supported_effort`.
    pub(super) async fn handle_set_reasoning_effort(
        self: &std::sync::Arc<Self>,
        effort: fuigo_sampling_types::ReasoningEffort,
        stands_in: bool,
        catalog_key: String,
    ) -> Result<acp::ModelId, acp::Error> {
        let Some(mut cfg) = self.chat_state_handle.get_sampling_config().await else {
            return Err(crate::acp_error::internal_error(
                "session has no sampling config",
            ));
        };
        let model_before = cfg.model.clone();
        if !self
            .models_manager
            .model_supports_reasoning_effort(&cfg.model)
        {
            return Err(crate::acp_error::invalid_params(
                "the session's current model does not support reasoning effort",
            ));
        }
        // The row the session was switched to routes the effort: with rows sharing one id, the id alone names the last.
        let lookup = if catalog_key.is_empty() {
            cfg.model.clone()
        } else {
            catalog_key.clone()
        };
        if let Some(routed) = self.models_manager.model_for_effort(&lookup, effort) {
            // P169: the fleet `allowed_models` pin binds the per-effort model id.
            if !self.models_manager.effort_route_allowed(&routed) {
                return Err(crate::acp_error::invalid_params(
                    "This reasoning effort uses a model your organization's policy (requirements.toml allowed_models) does not allow.",
                ));
            }
            // The window follows the tier the effort routes to, unless the user fixed it for this session.
            // Re-sending the effort already in use keeps a window a later report lowered.
            if routed != cfg.model
                && let Some(window) = self
                    .models_manager
                    .window_for_effort(&lookup, effort, false)
                && !self.is_context_window_fixed(cfg.context_window)
            {
                cfg.context_window = window;
                let source = self.compaction.threshold_source.borrow().clone();
                self.set_compaction_threshold(window.get(), source);
            }
            cfg.model = routed;
        }
        cfg.reasoning_effort = Some(effort);
        let model_id = acp::ModelId::new(cfg.model.clone());
        // Only a changed id (an effort variant) is saved: an unchanged model keeps the key saved when it was chosen.
        let model_changed = cfg.model != model_before;
        if model_changed {
            self.invalidate_model_state();
        }
        let persisted_model = self.persisted_model_id(
            Some(&catalog_key),
            &cfg.model,
            &cfg.base_url,
            &cfg.api_backend,
        );
        self.compaction.density.take();
        self.chat_state_handle.update_sampling_config(cfg);
        let agent_name = self.agent.borrow().definition().name.clone();
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::CurrentModel {
                respond_to: None,
                model_id: (!stands_in && model_changed).then_some(persisted_model),
                agent_name: Some(agent_name),
                reasoning_effort: Some(Some(effort)),
                context_window: None,
            });
        self.emit_status_snapshot_detached();
        Ok(model_id)
    }
    /// Handle [`SessionCommand::RebuildAgentForDefinition`].
    ///
    /// Builds a fresh [`fuigo_agent::Agent`] from the cached [`crate::session::agent_rebuild::AgentRebuildSpec`] and the supplied definition.
    /// Replaces `self.agent`, rewrites the system message in the conversation, persists the new prompt artifacts, and updates `active_agent_type`.
    ///
    /// Triggered from `MvpAgent::set_session_model` only when the new model's `agent_type` differs from the session's `active_agent_type`.
    /// The trigger also requires `turn_count == 0` (no user message has been sent yet).
    /// Defense-in-depth: rejects if a turn is in flight.
    pub(super) async fn handle_rebuild_agent_for_definition(
        &self,
        mut definition: fuigo_agent::AgentDefinition,
    ) -> Result<(), acp::Error> {
        // The rebuilt agent's head is read into the history and written back: no idle commit in between.
        let _idle_hold = self.hold_idle_work().await;
        definition.only_reads_files |= self.agent.borrow().definition().only_reads_files;
        {
            let state = self.state.lock().await;
            if state.running_task.is_some() {
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    new_agent_type = %definition.name,
                    "handle_rebuild_agent_for_definition: turn in flight, rejecting rebuild"
                );
                return Err(crate::acp_error::internal_error(
                    "rebuild_agent: turn in flight, refusing to rebuild harness",
                ));
            }
        }
        if self.rebuild_spec.prompt_audience == PromptAudience::Subagent {
            // The new definition was looked up by name: the child keeps the limit it was spawned with.
            definition.capability_mode = fuigo_subagent_resolution::intersect_capability_modes(
                definition.capability_mode,
                self.agent.borrow().definition().capability_mode,
            );
            let mode = definition.capability_mode;
            fuigo_subagent_resolution::apply_child_tool_policy(&mut definition, mode, true);
        }
        definition
            .creation_denied
            .clone_from(&self.agent.borrow().definition().creation_denied);
        definition
            .disallowed_tools
            .extend_from_slice(&definition.creation_denied);
        let new_agent_name = definition.name.clone();
        let previous_mcp_servers = self.agent.borrow().definition().mcp_servers.clone();
        // A rebuilt harness advertises its own tools; side calls preview them until the next main turn records what it sent
        self.last_sent_tool_specs.replace(None);
        tracing::info!(
            session_id = %self.session_info.id.0,
            new_agent_type = %new_agent_name,
            "handle_rebuild_agent_for_definition: rebuilding harness"
        );
        let notice_scope = fuigo_config::key_naming::NoticeScope::new();
        let _notice_scope_closer = notice_scope.close_on_drop();
        let new_agent = notice_scope
            .scoped(self.rebuild_spec.build_agent(definition))
            .await
            .map_err(|e| {
                tracing::error!(
                    session_id = %self.session_info.id.0,
                    new_agent_type = %new_agent_name,
                    error = %e,
                    "handle_rebuild_agent_for_definition: AgentBuilder::build failed"
                );
                crate::acp_error::internal_error(format!(
                    "rebuild_agent: build failed for agent_type={new_agent_name}: {e}"
                ))
            })?;
        for message in notice_scope.notes() {
            self.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice { message });
        }
        let current_system = self
            .chat_state_handle
            .get_conversation_for_model()
            .await
            .into_iter()
            .find_map(|item| match item {
                ConversationItem::System(sys) => Some(sys.content.to_string()),
                _ => None,
            });
        let mut new_system_prompt =
            self.recompose_system_prompt(new_agent.system_prompt(), current_system.as_deref());
        if let Some(current) = current_system.as_deref() {
            new_system_prompt =
                crate::session::human_rules::keep_memory_tail(new_system_prompt, current);
        }
        let mut new_prompt_context = new_agent.prompt_context().clone();
        new_prompt_context.normalize_for_persistence();
        self.abort_and_clear_prefire().await;
        let list_was_withheld = !self.instructions_built_trusted.get();
        let rebuilt_trusted = new_agent.built_project_trusted();
        let new_scheduler = toolset_scheduler_handle(&new_agent).await;
        new_agent
            .tool_bridge()
            .toolset()
            .inherit_file_versions(&self.tool_bridge_handle().toolset())
            .await;
        *self.agent.borrow_mut() = new_agent;
        // The old toolset's drop cancelled its scheduler: park and child spawn must reach the new one.
        self.scheduler_handle_live.set(new_scheduler);
        self.instructions_built_trusted.set(rebuilt_trusted);
        self.withheld_pending.set(!rebuilt_trusted);
        // The agent's own inline hooks belong to the definition: swap them with it, and tell an open hooks view
        self.replace_agent_inline_hooks();
        {
            let hooks = crate::extensions::hooks::current_hook_infos(
                self.hook_registry.borrow().as_deref(),
                &self.session_info.id.0,
                &self.hook_resolved_workspace_root,
            );
            let load_errors = self.hook_load_errors.borrow().clone();
            let project_trusted = Self::session_hook_trust(&self.session_info.cwd_path(), None);
            self.send_fuigo_notification(FuigoSessionUpdate::HooksChanged {
                hooks,
                project_trusted,
                load_errors,
            })
            .await;
        }
        *self.active_agent_type.lock() = Some(new_agent_name.clone());
        self.emit_resolved_tool_overrides();
        self.queue_exit_reminder_on_approved_exit.store(
            self.is_cursor_harness(),
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Err(e) = self.workspace_ops.bind_local_session_governed(
            &self.session_id_string(),
            self.tool_context.cwd.as_path().to_path_buf(),
            self.tool_context.hunk_tracker_handle.clone(),
            self.agent.borrow().tool_bridge().toolset(),
            None,
            self.tool_context.peer_influence.clone(),
            self.permissions.has_launch_policy(),
        ) {
            tracing::warn!(error = %e, "failed to rebind local session toolset after agent rebuild");
        }
        {
            let bridge = self.agent.borrow().tool_bridge().clone();
            let snapshot = self.tool_metadata_snapshot.clone();
            let tool_index = crate::session::tool_index::Bm25ToolSearchIndex::new(snapshot);
            bridge
                .update_resource(fuigo_tools::types::tool_index::ToolIndex(
                    std::sync::Arc::new(tool_index),
                ))
                .await;
            if let Some(client) = self.rebuild_spec.managed_gateway_tool_client.clone() {
                bridge.update_resource(client).await;
            }
            let plan_path = self.plan_mode.lock().plan_file_path().to_path_buf();
            bridge
                .update_resource(fuigo_tools::types::resources::PlanFilePath(plan_path))
                .await;
            // P148 (B19): the rebuilt agent's `ask_user_question` follows the attached client, not the spawn hints.
            self.sync_ask_user_question_attachment().await;
            if let Some(display_cwd) = self.display_cwd.get() {
                bridge
                    .set_display_cwd(std::path::PathBuf::from(display_cwd))
                    .await;
            }
            bridge
                .update_resource(
                    fuigo_tools::implementations::fuigo_build::workflow::WorkflowLaunchHandle(
                        self.workflow_launch_tx.clone(),
                    ),
                )
                .await;
            if !self.goal_runs_on_workflow_engine() {
                bridge
                    .update_resource(
                        fuigo_tools::implementations::fuigo_build::update_goal::GoalUpdateHandle(
                            self.goal_update_tx.clone(),
                        ),
                    )
                    .await;
            }
            if let Some(reservations) = self.tool_context.task_completion_reservations.clone() {
                bridge.update_resource(reservations).await;
            }
            if let Some(gate) = self.tool_context.task_wake_suppressed.clone() {
                bridge.update_resource(gate).await;
            }
            self.inject_deny_read_globs().await;
        }
        // The new seat's own `mcpServers` replace the previous seat's before the handshake wait below.
        self.switch_agent_seat_mcp_servers(&previous_mcp_servers)
            .await;
        {
            let notified = self.mcp_handshakes_done.notified();
            tokio::pin!(notified);
            let needs_wait = {
                let s = self.mcp_state.lock().await;
                !s.configs.is_empty() && !s.is_initialized()
            };
            if needs_wait {
                const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep(TIMEOUT) => {
                        tracing::warn!(
                            session_id = %self.session_info.id.0,
                            "handle_rebuild_agent_for_definition: timed out waiting for MCP handshakes"
                        );
                    }
                }
            }
        }
        self.re_register_mcp_tools_on_rebuilt_bridge().await;
        if let Some(old_handle) = self.deferred_prefix.take() {
            old_handle.abort();
        }
        let new_user_prefix = self.build_user_message_prefix().await;
        {
            let mut conversation = self.chat_state_handle.get_conversation().await;
            let _ = replace_or_insert_system_head(&mut conversation, &new_system_prompt);
            // A head built without project files is rebuilt whole: at zero turns no user text exists, and the insert below
            // adds this agent's full set, or its prefix holds it. A trusted head keeps today's bytes.
            let head_withheld = list_was_withheld
                || conversation
                    .iter()
                    .any(ConversationItem::project_files_withheld);
            if head_withheld && self.startup_hints.inherited_prefix_len.is_none() {
                conversation.retain(|item| !is_project_instructions(item));
            }
            let drop_startup_skill_reminder = false;
            Self::rewrite_zero_turn_prefix(
                &mut conversation,
                new_user_prefix,
                rebuilt_trusted,
                drop_startup_skill_reminder,
            );
            // A pin keeps its items, so a reminder agent's pinned user-level item stops the insert below: the rewritten head
            // keeps the bit and delivery fills that item in place. A prefix agent's rewritten head already holds its rules,
            // unless it was rendered from an empty workspace set: then the rules are still owed.
            let pinned_reminder_agent = self.startup_hints.inherited_prefix_len.is_some()
                && self.agent.borrow().agents_md_user_reminder().is_some();
            if (!rebuilt_trusted
                || (head_withheld
                    && (pinned_reminder_agent
                        || self.withheld_instructions().workspace_rules.is_empty())))
                && let Some(prefix) = conversation.get_mut(1)
            {
                prefix.mark_project_files_withheld();
            }
            if !conversation_has_project_instructions(&conversation)
                && let Some(agents_md_reminder) = self.agent.borrow().agents_md_user_reminder()
            {
                let agents_md_at = conversation.len().min(2);
                conversation.insert(
                    agents_md_at,
                    ConversationItem::project_instructions(agents_md_reminder),
                );
            }
            self.inject_baseline_skill_reminder(&mut conversation).await;
            if rebuilt_trusted {
                self.head_holder_owed.set(false);
            }
            let list_current = rebuilt_trusted
                && !conversation
                    .iter()
                    .any(ConversationItem::project_files_withheld);
            self.instructions_built_trusted.set(list_current);
            self.withheld_pending.set(!list_current);
            self.chat_state_handle.replace_conversation(conversation);
        }
        let snapshot = self.chat_state_handle.get_conversation().await;
        persist_chat_history_jsonl_sync(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            &snapshot,
        );
        save_prompt_context(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            &new_prompt_context,
        );
        save_system_prompt(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            &new_system_prompt,
        );
        self.note_history_not_rewritten("the new agent's instructions")
            .await;
        self.mcp_reminder_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.send_available_commands_update().await;
        tracing::info!(
            session_id = %self.session_info.id.0,
            new_agent_type = %new_agent_name,
            "handle_rebuild_agent_for_definition: harness rebuild complete"
        );
        Ok(())
    }
    /// Apply a client-supplied `systemPromptOverride` on attach without wiping user/assistant history: swap only the leading `System` message.
    /// The swap happens atomically inside the `ChatStateActor` (see `ChatStateCommand::ReplaceSystemHead` for the serialization guarantees).
    /// `system_prompt.txt` (not owned by the persistence actor) is saved directly, even on a head no-op, so a diverged secondary artifact self-heals.
    /// Skipped entirely on a verbatim mirror-fork (`preserve_inherited_system`).
    pub(super) async fn handle_replace_system_prompt(&self, system_prompt: String) {
        if self.startup_hints.preserve_inherited_system {
            tracing::debug!(
                session_id = %self.session_info.id.0,
                "handle_replace_system_prompt: skipped (preserve_inherited_system)"
            );
            return;
        }
        *self.system_prompt_override.borrow_mut() = Some(system_prompt.clone());
        save_system_prompt_override(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            &system_prompt,
        );
        let Some(changed) = self
            .chat_state_handle
            .replace_system_head(&system_prompt)
            .await
        else {
            tracing::error!(
                session_id = %self.session_info.id.0,
                "handle_replace_system_prompt: chat-state actor unavailable; override not applied"
            );
            return;
        };
        save_system_prompt(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            &system_prompt,
        );
        if changed {
            tracing::info!(
                session_id = %self.session_info.id.0,
                prompt_len = system_prompt.len(),
                "handle_replace_system_prompt: client override applied"
            );
            self.note_history_not_rewritten("the client's system prompt override")
                .await;
        } else {
            tracing::debug!(
                session_id = %self.session_info.id.0,
                "handle_replace_system_prompt: head already matches, no-op"
            );
        }
    }
    /// Whether the conversation has anything a family switch must compact away.
    pub(super) async fn history_has_model_minted_items(&self) -> bool {
        self.chat_state_handle
            .get_conversation()
            .await
            .iter()
            .any(is_model_minted)
    }
    /// Abort and join an in-flight prefire pass-1 and drop its NOTE1 cache.
    pub(super) async fn abort_and_clear_prefire(&self) {
        if let Some(handle) = self.compaction.prefire.take_handle() {
            handle.abort();
            let _ = handle.await;
            self.compaction.prefire.finish();
        }
        self.compaction.prefire.clear();
    }

    /// F4 B4: `PreModelSwitch` for one switch. `Ok` lets it proceed; `Err` is the ACP refusal (a deny, an unconfirmed
    /// `ask`, or an `ask` on an automatic switch). A presented confirm token is consumed whatever the hooks answer.
    pub(crate) async fn handle_pre_model_switch(
        &self,
        switch: crate::session::ModelSwitchHookInput,
    ) -> Result<(), acp::Error> {
        use crate::session::ModelSwitchOrigin;
        use fuigo_hooks::dispatcher::ModelSwitchDecision;
        let session_key = self.session_info.id.0.to_string();
        let confirmed = match &switch.origin {
            ModelSwitchOrigin::Client {
                confirm_token: Some(token),
                ..
            } => take_switch_confirm(&session_key, *token, &switch.to_model, Instant::now()),
            ModelSwitchOrigin::Restore { .. } => return Ok(()),
            _ => false,
        };
        let event = fuigo_hooks::event::HookEventName::PreModelSwitch;
        if !self.may_have_hooks_for(event) {
            return Ok(());
        }
        let envelope = self.fire_hook(event, None, self.model_switch_payload(&switch).await);
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return Ok(());
        };
        let ctx = self.hook_run_ctx();
        let gate =
            fuigo_hooks::dispatcher::dispatch_pre_model_switch(&registry, &envelope, &ctx).await;
        self.send_hook_execution(&event.to_string(), None, None, None, &gate.results)
            .await;
        self.emit_hook_executed_telemetry(&event.to_string(), None, &gate.results)
            .await;
        match gate.decision {
            ModelSwitchDecision::Allow => Ok(()),
            ModelSwitchDecision::Deny { hook_name, reason } => {
                Err(crate::acp_error::invalid_request(format!(
                    "PreModelSwitch hook '{hook_name}' blocked the switch to {}: {reason}",
                    switch.to_model
                )))
            }
            ModelSwitchDecision::Ask { .. } if confirmed => Ok(()),
            ModelSwitchDecision::Ask { hook_name, reason } => {
                let reason =
                    reason.unwrap_or_else(|| format!("hook '{hook_name}' asks to confirm"));
                if !matches!(switch.origin, ModelSwitchOrigin::Client { .. }) {
                    return Err(crate::acp_error::invalid_request(format!(
                        "PreModelSwitch hook '{hook_name}' asks to confirm the switch to {}, and an automatic switch cannot ask: {reason}",
                        switch.to_model
                    )));
                }
                let token = uuid::Uuid::new_v4();
                pending_switch_confirms().insert(
                    session_key,
                    PendingSwitchConfirm {
                        token,
                        to_model: switch.to_model,
                        expires: Instant::now() + SWITCH_CONFIRM_TTL,
                    },
                );
                Err(crate::acp_error::model_switch_ask(
                    &reason,
                    &token.to_string(),
                ))
            }
        }
    }

    /// F4 B4: the `PostModelSwitch` observers for an applied switch.
    pub(super) async fn handle_post_model_switch(
        &self,
        switch: crate::session::ModelSwitchHookInput,
    ) {
        let payload = self.model_switch_payload(&switch).await;
        self.dispatch_hook(
            fuigo_hooks::event::HookEventName::PostModelSwitch,
            payload,
            None,
            None,
        )
        .await;
    }

    async fn model_switch_payload(
        &self,
        switch: &crate::session::ModelSwitchHookInput,
    ) -> fuigo_hooks::event::HookPayload {
        fuigo_hooks::event::HookPayload::ModelSwitch {
            from_model: switch.from_model.clone(),
            to_model: switch.to_model.clone(),
            requested_model: switch.requested_model.clone(),
            source: switch.origin.source().to_owned(),
            context_tokens: self.chat_state_handle.get_total_tokens().await,
        }
    }
}

use std::time::{Duration, Instant};

/// How long a minted model switch confirmation stays valid (F4 B4).
const SWITCH_CONFIRM_TTL: Duration = Duration::from_secs(5 * 60);

/// One minted confirmation: in memory only, never persisted, one per session (a new `ask` replaces it).
struct PendingSwitchConfirm {
    token: uuid::Uuid,
    to_model: String,
    expires: Instant,
}

// shortcut: kept in a process map keyed by session id instead of a `SessionActor` field (the actor has many test
// literals); at most one small entry per session that saw an `ask`. Upgrade to a field if the actor gains a builder.
fn pending_switch_confirms()
-> std::sync::MutexGuard<'static, std::collections::HashMap<String, PendingSwitchConfirm>> {
    static PENDING: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, PendingSwitchConfirm>>,
    > = std::sync::LazyLock::new(Default::default);
    PENDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The catalog key of the row a sampling config was built from: the key the switch chose when it names a row that
/// sends `model`. Without one, a key, or a model id only one row sends, maps
/// directly; of several rows that send the id, the last one with the config's endpoint and backend. When nothing
/// settles it (or the id is an effort variant's own), the id is kept: the restore maps it as it always did.
fn catalog_key_for_sampling(
    models: &indexmap::IndexMap<String, crate::agent::config::ModelEntry>,
    catalog_key: Option<&str>,
    model: &str,
    base_url: &str,
    backend: &fuigo_sampler::ApiBackend,
) -> String {
    if let Some(key) = catalog_key
        && models.get(key).is_some_and(|e| e.info.model == model)
    {
        return key.to_owned();
    }
    if models.contains_key(model) {
        return model.to_owned();
    }
    let mut same_id = models.iter().filter(|(_, e)| e.info.model == model);
    let Some(first) = same_id.next() else {
        return model.to_owned();
    };
    let rows: Vec<_> = std::iter::once(first).chain(same_id).collect();
    if let [(key, _)] = rows.as_slice() {
        return (*key).clone();
    }
    let trim = |url: &str| url.trim_end_matches('/').to_owned();
    rows.iter()
        .rev()
        .find(|(_, e)| trim(&e.info.base_url) == trim(base_url) && &e.info.api_backend == backend)
        .map_or_else(|| model.to_owned(), |(key, _)| (*key).clone())
}

/// Take the session's pending confirmation; `true` only when the token, the target model and the expiry all match.
fn take_switch_confirm(session_key: &str, token: uuid::Uuid, to_model: &str, now: Instant) -> bool {
    pending_switch_confirms()
        .remove(session_key)
        .is_some_and(|pending| {
            pending.token == token && pending.to_model == to_model && now < pending.expires
        })
}

#[cfg(test)]
#[path = "../acp_session_tests/u39_scheduler_handle_tests.rs"]
mod u39_scheduler_handle_tests;

#[cfg(test)]
#[path = "../acp_session_tests/model_switch_hook_tests.rs"]
mod model_switch_hook_tests;

#[cfg(test)]
mod catalog_key_tests {
    use super::catalog_key_for_sampling;
    use crate::agent::config::ModelEntry;
    use fuigo_sampler::ApiBackend;

    fn row(model: &str, base: &str, backend: ApiBackend) -> ModelEntry {
        let mut e = ModelEntry::fallback(model, &Default::default());
        e.info.base_url = base.to_owned();
        e.info.api_backend = backend;
        e
    }

    fn catalog() -> indexmap::IndexMap<String, ModelEntry> {
        [
            (
                "chatgpt/gpt-6.2-astra",
                row(
                    "gpt-6.2-astra",
                    "https://chatgpt.test/backend",
                    ApiBackend::Responses,
                ),
            ),
            (
                "openai-key/gpt-6.2-astra",
                row(
                    "gpt-6.2-astra",
                    "https://api.openai.test/v1",
                    ApiBackend::Responses,
                ),
            ),
            (
                "openai-key/gpt-4o",
                row(
                    "gpt-4o",
                    "https://api.openai.test/v1",
                    ApiBackend::ChatCompletions,
                ),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
    }

    #[test]
    fn same_id_rows_save_the_key_of_the_row_in_use() {
        let models = catalog();
        let key = |url: &str| {
            catalog_key_for_sampling(&models, None, "gpt-6.2-astra", url, &ApiBackend::Responses)
        };
        assert_eq!(
            key("https://chatgpt.test/backend/"),
            "chatgpt/gpt-6.2-astra"
        );
        assert_eq!(
            key("https://api.openai.test/v1"),
            "openai-key/gpt-6.2-astra"
        );
    }

    #[test]
    fn single_row_key_and_unknown_ids() {
        let models = catalog();
        let b = &ApiBackend::ChatCompletions;
        assert_eq!(
            catalog_key_for_sampling(&models, None, "gpt-4o", "x", b),
            "openai-key/gpt-4o"
        );
        assert_eq!(
            catalog_key_for_sampling(&models, None, "chatgpt/gpt-6.2-astra", "x", b),
            "chatgpt/gpt-6.2-astra"
        );
        assert_eq!(
            catalog_key_for_sampling(&models, None, "nope", "x", b),
            "nope"
        );
        // Ambiguous and unmatched: the id is kept.
        assert_eq!(
            catalog_key_for_sampling(
                &models,
                None,
                "gpt-6.2-astra",
                "https://other",
                &ApiBackend::Responses
            ),
            "gpt-6.2-astra"
        );
    }

    #[test]
    fn rows_sharing_id_and_endpoint_keep_the_row_the_switch_chose() {
        let mut models = catalog();
        models.insert(
            "openai-key-b/gpt-6.2-astra".to_owned(),
            row(
                "gpt-6.2-astra",
                "https://api.openai.test/v1",
                ApiBackend::Responses,
            ),
        );
        // Only the key the switch chose can tell these two rows apart.
        assert_eq!(
            catalog_key_for_sampling(
                &models,
                Some("openai-key/gpt-6.2-astra"),
                "gpt-6.2-astra",
                "https://api.openai.test/v1",
                &ApiBackend::Responses
            ),
            "openai-key/gpt-6.2-astra"
        );
        assert_eq!(
            catalog_key_for_sampling(
                &models,
                Some("openai-key-b/gpt-6.2-astra"),
                "gpt-6.2-astra",
                "https://api.openai.test/v1",
                &ApiBackend::Responses
            ),
            "openai-key-b/gpt-6.2-astra"
        );
        // A key that does not send the id is ignored.
        assert_eq!(
            catalog_key_for_sampling(
                &models,
                Some("openai-key/gpt-4o"),
                "gpt-6.2-astra",
                "https://chatgpt.test/backend",
                &ApiBackend::Responses
            ),
            "chatgpt/gpt-6.2-astra"
        );
    }
}
