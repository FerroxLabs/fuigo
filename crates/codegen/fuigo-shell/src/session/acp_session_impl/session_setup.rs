//! Session initialization concern for `SessionActor`.
//! Covers `initialize`, prefix readiness, skills reload and reminders, session info, and model-metadata refresh.
use super::*;
impl SessionActor {
    /// `true` for session-based ACP auth methods.
    fn is_session_based_auth(&self) -> bool {
        self.auth_method_id
            .load()
            .as_deref()
            .is_some_and(crate::agent::auth_method::is_session_based_method)
    }
    pub(in crate::session) fn to_acp_error(&self, err: SamplingError) -> acp::Error {
        if err.is_auth_error() {
            let method_guard = self.auth_method_id.load();
            let method = method_guard.as_deref();
            let msg = if method.is_some_and(crate::agent::auth_method::is_session_based_method) {
                crate::agent::auth_method::AUTH_ERROR_SESSION_EXPIRED
            } else {
                crate::agent::auth_method::AUTH_ERROR_API_KEY
            };
            fuigo_telemetry::unified_log::error(
                "sampling auth error",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "method": method.map(|id| id.0.as_ref()),
                    "error": format!("{err}"),
                })),
            );
            let mut mapped = crate::acp_error::auth_required(msg);
            if let Some(data) = mapped.data.as_mut() {
                data["upstream"] = serde_json::json!(err.upstream());
            }
            return mapped;
        }
        map_sampling_err_to_acp(err)
    }
    /// Set up `[system, skill_reminder?]`; the prefix is deferred to background.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn initialize(&self, system_prompt: String) {
        let bridge = self.agent.borrow().tool_bridge().clone();
        bridge.on_skill_discovery_clear().await;
        bridge.on_agents_md_compaction().await;
        save_system_prompt(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            &system_prompt,
        );
        let system_message = ConversationItem::system(system_prompt);
        let mut messages = vec![system_message];
        if let Some(effects) = self.inject_baseline_skill_reminder(&mut messages).await
            && effects.send_available_commands
        {
            self.send_available_commands_update().await;
        }
        self.chat_state_handle
            .replace_conversation(messages.clone());
        persist_chat_history_jsonl_sync(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            &messages,
        );
    }
    /// Ensure the conversation carries the correct baseline skill (and workflow) `<system-reminder>`.
    /// An agent that has skills/workflows and uses reminders gets exactly one.
    /// An agent that renders skills inline via `<agent_skills>` with no workflows gets none, as does one with nothing pending.
    ///
    /// Called from `initialize` (fresh start, conversation is just `[system]`).
    /// Also called from the zero-turn harness rebuild (`handle_rebuild_agent_for_definition`).
    /// There the conversation is the inherited zero-turn shape; both callers drain the current bridge's pending baseline.
    ///
    /// Idempotent: strips any existing baseline skill reminder before injecting.
    /// `rewrite_zero_turn_prefix` keeps the inherited reminder unless the target renders inline.
    /// Without the strip, a rebuild from one reminder-using agent to another would list the baseline twice.
    ///
    /// The inline-rendering agent still drains (after enabling XML format).
    /// That populates `announced_names` so later discovery reminders don't re-announce the baseline.
    /// `wrap_skill_reminder` returns `None` for the inline-rendering agent on a `BaselineChange`.
    ///
    /// Returns the drained effects so callers can honor `send_available_commands` on their own schedule.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn inject_baseline_skill_reminder(
        &self,
        conversation: &mut Vec<ConversationItem>,
    ) -> Option<fuigo_tools::types::skill_discovery_tracker::SkillUpdateEffects> {
        let bridge = self.agent.borrow().tool_bridge().clone();
        let is_cursor = self.is_cursor_harness();
        if is_cursor {
            bridge.set_skill_listing_xml_format(true).await;
        }
        conversation.retain(|item| {
            !matches!(
                item,
                ConversationItem::User(u)
                    if u.synthetic_reason
                        == Some(fuigo_sampling_types::SyntheticReason::SystemReminder)
            )
        });
        let effects = bridge.apply_pending_skill_update().await;
        let skill_text = effects.as_ref().and_then(|update| {
            if is_cursor
                && update.kind
                    == fuigo_tools::types::skill_discovery_tracker::SkillUpdateKind::BaselineChange
            {
                None
            } else {
                update.system_reminder.as_deref()
            }
        });
        if let Some(body) = crate::session::workflow::listing::merge_listing_sections(
            skill_text,
            self.workflow_listing_for_prompt().as_deref(),
        ) {
            let tag = self.reminder_wrapper_tag();
            conversation.push(ConversationItem::system_reminder(format!(
                "<{tag}>\n{body}\n</{tag}>"
            )));
        }
        effects
    }
    #[tracing::instrument(skip_all)]
    pub(super) async fn build_prefix_background(&self) -> super::prompt_build::RenderedPrefix {
        let start = std::time::Instant::now();
        if matches!(self.mcp_strategy.get(), McpInitStrategy::Blocking) {
            use fuigo_agent::prompt::user_message::UserMessageTemplate;
            let mcp_wait = match self.agent.borrow().definition().user_message_template {
                UserMessageTemplate::Default => std::time::Duration::from_secs(15),
                _ => std::time::Duration::from_secs(60),
            };
            self.wait_for_mcp_handshakes_bounded(mcp_wait).await;
        }
        let prefix = self.build_user_message_prefix().await;
        tracing::info!(
            session_id = %self.session_info.id.0,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "build_prefix_background: done"
        );
        prefix
    }
    /// Await the background prefix and inject at conversation index 1.
    /// Falls back to synchronous build on timeout (10s) or panic.
    #[tracing::instrument(skip_all)]
    pub(super) async fn ensure_prefix_ready(&self) {
        let Some(mut handle) = self.deferred_prefix.take() else {
            return;
        };
        let start = std::time::Instant::now();
        const WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
        let (prefix, source) = match tokio::time::timeout(WAIT_TIMEOUT, &mut handle).await {
            Ok(Ok(p)) => (p, "background"),
            Ok(Err(join_err)) => {
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    error = %join_err,
                    "ensure_prefix_ready: background task panicked, sync fallback"
                );
                (self.build_user_message_prefix().await, "sync_fallback")
            }
            Err(_elapsed) => {
                handle.abort();
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    timeout_ms = WAIT_TIMEOUT.as_millis() as u64,
                    "ensure_prefix_ready: background task not ready, sync fallback"
                );
                (self.build_user_message_prefix().await, "sync_fallback")
            }
        };
        let mut conversation = self.chat_state_handle.get_conversation().await;
        let insert_at = conversation.len().min(1);
        // Provenance only on a render from a trusted list; a withheld head never carries marks.
        let mut prefix_item = prefix.into_item(self.instructions_built_trusted.get());
        if !self.instructions_built_trusted.get() {
            prefix_item.mark_project_files_withheld();
            self.withheld_pending.set(true);
        }
        conversation.insert(insert_at, prefix_item);
        if !self.startup_hints.preserve_inherited_system
            && !conversation_has_project_instructions(&conversation)
            && let Some(agents_md_reminder) = self.agent.borrow().agents_md_user_reminder()
        {
            let agents_md_at = (insert_at + 1).min(conversation.len());
            conversation.insert(
                agents_md_at,
                ConversationItem::project_instructions(agents_md_reminder),
            );
        }
        if let Some(personas_reminder) = self.agent.borrow().personas_user_reminder() {
            let personas_at = conversation
                .len()
                .min(
                    conversation
                        .iter()
                        .position(|item| {
                            matches!(item, ConversationItem::User(u) if u.synthetic_reason.is_none())
                        })
                        .unwrap_or(conversation.len()),
                );
            conversation.insert(
                personas_at,
                ConversationItem::system_reminder(personas_reminder),
            );
        }
        self.chat_state_handle.replace_conversation(conversation);
        tracing::info!(
            session_id = %self.session_info.id.0,
            source,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "ensure_prefix_ready: done"
        );
    }
    /// Re-discover skills from disk, update the SkillManager baseline, and re-advertise slash commands to the client.
    /// Returns the number of skills discovered.
    #[tracing::instrument(skip_all)]
    pub(super) async fn reload_skills_from_disk(&self) -> usize {
        let cwd = &self.session_info.cwd;
        let skills_config = crate::util::config::load_config().await.skills;
        let plugin_snapshot = self.plugin_registry.borrow().clone();
        let project_trusted =
            crate::agent::folder_trust::project_scope_allowed(&self.session_info.cwd_path());
        let new_skills = fuigo_agent::prompt::skills::list_skills_with_plugins(
            Some(cwd),
            &skills_config,
            plugin_snapshot.as_deref(),
            self.rebuild_spec.compat,
            project_trusted,
        )
        .await;
        let skill_count = new_skills.len();
        tracing::info!(
            session_id = %self.session_info.id.0,
            skill_count,
            "Reloaded skills from disk",
        );
        let bridge = self.agent.borrow().tool_bridge().clone();
        bridge.update_skill_baseline(new_skills).await;
        match bridge.apply_pending_skill_update().await {
            Some(effects) => self.apply_skill_update_effects(effects).await,
            None => self.send_available_commands_update().await,
        }
        skill_count
    }
    /// Skills used for slash resolve, mid-turn interjection expansion, and prompt skill listings.
    /// Same source as ACU: product REST for chat-kind (TTL-cached; never disk), `SkillManager` for Build.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) async fn slash_skills_for_resolve(
        &self,
    ) -> Vec<fuigo_tools::implementations::skills::types::SkillInfo> {
        #[cfg(test)]
        crate::session::slash_authority::record_skill_catalog_call();
        match slash_commands::acu_skill_source(self.is_chat_kind) {
            slash_commands::AcuSkillSource::Product => Vec::new(),
            slash_commands::AcuSkillSource::Disk => {
                let bridge = self.tool_bridge_handle();
                bridge.slash_skills().await
            }
        }
    }
    /// Send `AvailableCommandsUpdate` to the client.
    ///
    /// Chat-kind sessions advertise the product Skills REST catalog (same source as `list_commands(kind=chat)`).
    /// Build sessions read disk skills from the tools layer (`SkillManager`).
    /// Chat never falls back to disk.
    /// Product REST failure (or missing auth) reuses the shared last-successful product catalog (same as `list_commands(kind=chat)`).
    /// If none exists yet, it advertises builtins only (never invents product skill names, never disk).
    /// Empty product success still advertises builtins.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn send_available_commands_update(&self) {
        let bridge = self.agent.borrow().tool_bridge().clone();
        let skills = match slash_commands::acu_skill_source(self.is_chat_kind) {
            slash_commands::AcuSkillSource::Product => {
                return;
            }
            slash_commands::AcuSkillSource::Disk => bridge.slash_skills().await,
        };
        let tool_names: Vec<String> = bridge
            .tool_definitions()
            .await
            .into_iter()
            .map(|td| td.function.name)
            .collect();
        let has_workflow_runs = !self.workflow_tracker().await.lock().list().is_empty();
        let availability = self.build_command_availability(&tool_names, has_workflow_runs);
        self.maybe_reconcile_active_goal_without_plan().await;
        let (_, workflows) = self.named_workflow_snapshot();
        let commands = slash_commands::available_commands(&skills, availability, &workflows);
        let meta = Some(slash_commands::build_tools_meta(
            &tool_names,
            self.memory.is_enabled(),
        ));
        tracing::info!(
            session_id = %self.session_info.id.0,
            command_count = commands.len(),
            tool_count = tool_names.len(),
            is_chat_kind = self.is_chat_kind,
            "Advertising available slash commands",
        );
        self.send_update(
            acp::SessionUpdate::AvailableCommandsUpdate(
                acp::AvailableCommandsUpdate::new(commands).meta(meta),
            ),
            None,
        )
        .await;
    }
    /// Build the wrapped `<system[_-]reminder>` carrier for a skill update, applying the harness-specific gate and tag selection.
    /// Centralized here so new call sites cannot accidentally drift the gating or tag selection.
    ///
    /// Returns `None` when no reminder should be emitted: either the effect carried no body, or the compat harness suppresses this kind of update.
    /// The compat preamble snapshots the full skill baseline in `<agent_skills>`, so a `BaselineChange` reminder fired for it would be redundant.
    /// `Discovery` reminders (skills found mid-session via tool navigation into directories the baseline hadn't seen) are kept for both harnesses.
    /// The preamble cannot list those.
    pub(super) fn wrap_skill_reminder(
        &self,
        effects: &fuigo_tools::types::skill_discovery_tracker::SkillUpdateEffects,
    ) -> Option<ConversationItem> {
        use fuigo_tools::types::skill_discovery_tracker::SkillUpdateKind;
        let is_cursor = self.is_cursor_harness();
        if is_cursor && effects.kind == SkillUpdateKind::BaselineChange {
            return None;
        }
        let text = effects.system_reminder.as_deref()?;
        let tag = self.reminder_wrapper_tag();
        Some(ConversationItem::system_reminder(format!(
            "<{tag}>\n{text}\n</{tag}>"
        )))
    }
    /// Apply skill update side-effects produced by the tools layer.
    ///
    /// The tools layer (`SkillManager`) owns skill state and the views derived from it.
    /// This method applies only the conversation/UI effects that require session capabilities:
    /// - Injecting a `<system-reminder>` user message (skill announcement)
    /// - Refreshing slash command advertisement via the ACP gateway
    ///
    /// Slash command data is read from `bridge.slash_skills()`.
    /// `PromptContext` is not involved.
    /// The system prompt is not mutated.
    ///
    /// Both default and compat agents receive mid-session discovery reminders.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn apply_skill_update_effects(
        &self,
        effects: fuigo_tools::types::skill_discovery_tracker::SkillUpdateEffects,
    ) {
        if effects.send_available_commands {
            self.send_available_commands_update().await;
        }
        let Some(item) = self.wrap_skill_reminder(&effects) else {
            self.persist_announcement_state().await;
            return;
        };
        if self.store_or_queue_user_item(item) {
            self.persist_announcement_state().await;
        }
    }
    /// Stores a user item now, or, while a turn runs, queues it for `flush_pending_skill_reminders`: a store in the middle of a
    /// tool batch would repair the calls still waiting for a result with a made-up "cancelled by the user" result.
    /// Returns true when the item was stored now.
    pub(super) fn store_or_queue_user_item(&self, item: ConversationItem) -> bool {
        let turn_running = self.current_prompt_id.lock().map_or_else(
            |poisoned| poisoned.into_inner().is_some(),
            |guard| guard.is_some(),
        );
        if turn_running {
            self.pending_skill_reminders.lock().push(item);
        } else {
            self.chat_state_handle.push_user_message(item);
        }
        !turn_running
    }
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn flush_pending_skill_reminders(&self) {
        let activation = self.plan_mode.lock().take_pending_activation();
        if let Some(text) = activation {
            self.chat_state_handle
                .push_user_message(ConversationItem::system_reminder(text));
            self.plan_mode.lock().record_reminder_injected();
            self.persist_plan_mode_state();
        }
        let items: Vec<ConversationItem> =
            std::mem::take(&mut *self.pending_skill_reminders.lock());
        if items.is_empty() {
            return;
        }
        for item in items {
            self.chat_state_handle.push_user_message(item);
        }
        self.persist_announcement_state().await;
    }
    /// Idle threshold for proactive model metadata refresh on session resume.
    /// A session idle longer than this fetches fresh model config from cli-chat-proxy before the next API request to catch context_window changes.
    pub(super) const IDLE_REFRESH_THRESHOLD_SECS: i64 = 600;
    pub(super) fn record_api_request_time(&self) {
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.last_api_request_at
            .store(now_ms, std::sync::atomic::Ordering::Relaxed);
    }
    /// Check if the session has been idle and proactively refresh model metadata.
    ///
    /// Called at the start of each turn.
    /// When idle exceeds `IDLE_REFRESH_THRESHOLD_SECS`, fetches `{base}/models` (`/v1/models`, as the main catalog does) from cli-chat-proxy.
    /// Updates the cached context_window / max_completion_tokens if remote settings changed them.
    ///
    /// Skipped for BYOK users (no remote settings, no model list).
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn maybe_refresh_model_metadata_on_resume(&self) {
        if !self.is_session_based_auth() {
            return;
        }
        let last_request_ms = self
            .last_api_request_at
            .load(std::sync::atomic::Ordering::Relaxed);
        if last_request_ms == 0 {
            return;
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let idle_secs = (now_ms - last_request_ms) / 1000;
        if idle_secs < Self::IDLE_REFRESH_THRESHOLD_SECS {
            return;
        }
        let Some(current_config) = self.chat_state_handle.get_sampling_config().await else {
            return;
        };
        let current_model = &current_config.model;
        let base_url = &current_config.base_url;
        // P42: this request carries the session token to the model's own base URL, so it also needs the one
        // session-delivery predicate; `is_cli_chat_proxy_url` alone admits every loopback URL.
        if !crate::util::is_cli_chat_proxy_url(base_url)
            || !crate::auth::session_delivery::session_may_reach(base_url)
        {
            return;
        }
        tracing::info!(
            idle_secs,
            threshold_secs = Self::IDLE_REFRESH_THRESHOLD_SECS,
            "Session resumed after idle — refreshing model metadata from cli-chat-proxy"
        );
        let Some(ref am) = self.auth_manager else {
            tracing::debug!("No auth manager available for model metadata refresh");
            return;
        };
        let _ = am.auth().await;
        let provider: Arc<dyn fuigo_auth::AuthCredentialProvider> = Arc::new(
            // Inference class (P42 gates `base_url` with `session_may_reach` above); no service base.
            crate::auth::credential_provider::ShellAuthCredentialProvider::new(
                am.clone(),
                None,
                None,
                None,
                "idle_models_refresh",
            ),
        );
        let middleware_client =
            crate::http::with_auth_retry(crate::http::shared_client(), provider);
        let url = idle_refresh_url(base_url);
        let parse_models_response =
            |json: serde_json::Value| refreshed_metadata(json, base_url, current_model);
        let request = idle_refresh_models_request(&middleware_client, &url);
        let built = match request.build() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to build idle-refresh models request");
                return;
            }
        };
        let (response, stamp) =
            match fuigo_auth::execute_with_stamp(&middleware_client, built).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to fetch models for idle refresh");
                    return;
                }
            };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            crate::auth::attribution::record_consumer_401(
                am,
                None,
                crate::auth::attribution::ConsumerKind::IdleResumeModelRefresh,
                "",
                stamp.as_ref().map(|s| &s.0),
            );
        }
        let result = if !response.status().is_success() {
            tracing::warn!(
                status = response.status().as_u16(),
                "Failed to fetch models for idle refresh"
            );
            None
        } else {
            response
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(parse_models_response)
        };
        let Some((new_context_window, new_max_completion_tokens)) = result else {
            tracing::debug!("Model metadata refresh: no update or fetch failed");
            return;
        };
        self.apply_refreshed_metadata(
            &current_config,
            new_context_window,
            new_max_completion_tokens,
        );
    }
    /// Applies what the idle refresh fetched. The window goes through the one setter, so a user's window stays (R-48).
    pub(super) fn apply_refreshed_metadata(
        &self,
        current_config: &fuigo_sampling_types::SamplingConfig,
        new_context_window: Option<std::num::NonZeroU64>,
        new_max_completion_tokens: Option<u32>,
    ) {
        let mut config_changed = false;
        let mut updated_config = current_config.clone();
        if let Some(new_context_window) =
            new_context_window.map(|report| self.runtime_window(current_config, report))
            && new_context_window < current_config.context_window
            && !self.is_context_window_fixed(current_config.context_window)
        {
            tracing::info!(
                old_context_window = current_config.context_window.get(),
                new_context_window = new_context_window.get(),
                "Context window lowered on session resume"
            );
            updated_config.context_window = new_context_window;
            config_changed = true;
        }
        if let Some(new_mct) = new_max_completion_tokens
            && current_config.max_completion_tokens != Some(new_mct)
        {
            tracing::info!(
                old_max_completion_tokens = current_config.max_completion_tokens,
                new_max_completion_tokens = new_mct,
                "Max completion tokens updated on session resume"
            );
            updated_config.max_completion_tokens = Some(new_mct);
            config_changed = true;
        }
        if config_changed {
            self.chat_state_handle
                .update_sampling_config(updated_config);
        }
    }
    /// Update cached sampling config if model metadata changed (from response headers).
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn handle_model_metadata_update(
        &self,
        metadata: crate::sampling::ResponseModelMetadata,
    ) {
        if let Some(ref etag) = metadata.models_etag {
            self.models_manager.refresh_if_new_etag(etag.clone()).await;
        }
        let current_config = match self.chat_state_handle.get_sampling_config().await {
            Some(cfg) => cfg,
            None => return,
        };
        let mut config_changed = false;
        let mut new_context_window = current_config.context_window;
        let mut new_max_completion_tokens = current_config.max_completion_tokens;
        // R-54(a): the header is this destination's report for the session's pair, so it goes through the
        // one setter: a lower report is applied, a higher one never is.
        if let Some(new_cw) = metadata
            .context_window
            .and_then(std::num::NonZeroU64::new)
            .map(|report| self.runtime_window(&current_config, report))
            && new_cw < current_config.context_window
            && !self.is_context_window_fixed(current_config.context_window)
        {
            // R-64: a runtime source only lowers; a raise waits for the next resolution.
            tracing::info!(
                old_context_window = current_config.context_window.get(),
                new_context_window = new_cw.get(),
                "Model context_window lowered via response header"
            );
            new_context_window = new_cw;
            config_changed = true;
        }
        if let Some(new_mct) = metadata.max_completion_tokens
            && current_config.max_completion_tokens != Some(new_mct)
        {
            tracing::info!(
                old_max_completion_tokens = current_config.max_completion_tokens,
                new_max_completion_tokens = new_mct,
                "Model max_completion_tokens changed via response header"
            );
            new_max_completion_tokens = Some(new_mct);
            config_changed = true;
        }
        if !config_changed {
            return;
        }
        let updated_config = fuigo_sampling_types::SamplingConfig {
            context_window: new_context_window,
            max_completion_tokens: new_max_completion_tokens,
            ..current_config
        };
        self.chat_state_handle
            .update_sampling_config(updated_config);
    }
    /// R-116, the one place the effective numeric window is computed (every model switch, auto or user, and the
    /// turn-start reapply): the stored selection while the row lists it, else the row's default. The selection itself
    /// is kept. R-127: only after an automatic switch (`auto`) is it capped by what
    /// [`crate::agent::config::window_for_pair`] knows for the pair (R-104/R-116); a user-set window is used as is (R-64).
    pub(super) fn effective_window(
        model: &str,
        base_url: &str,
        default: std::num::NonZeroU64,
        listed: &[std::num::NonZeroU64],
        selection: Option<std::num::NonZeroU64>,
        auto: bool,
    ) -> std::num::NonZeroU64 {
        let wanted = selection
            .filter(|w| *w == default || listed.contains(w))
            .unwrap_or(default);
        if auto {
            crate::agent::config::window_for_pair(model, base_url, Some(wanted)).0
        } else {
            wanted
        }
    }
    /// R-143: a resume that loads `auto = true` caps the current numeric window by `window_for_pair` at once, keeping the
    /// stored selection. A failed restore leaves the spawn window (a debug override included) and the turn reapply skips an override.
    pub(super) async fn cap_window_for_auto_switch(&self) {
        let Some(cfg) = self.chat_state_handle.get_sampling_config().await else {
            return;
        };
        let (capped, _) = crate::agent::config::window_for_pair(
            &cfg.model,
            &cfg.base_url,
            Some(cfg.context_window),
        );
        if capped < cfg.context_window {
            self.chat_state_handle
                .update_sampling_config(fuigo_sampling_types::SamplingConfig {
                    context_window: capped,
                    ..cfg
                });
        }
    }
    /// Uses a kept selection once the catalog lists it, as after a resume without a catalog.
    pub(super) async fn apply_supported_context_window_selection(&self) {
        let Some(selection) = crate::session::handle::load_context_window_selection(
            &self.compaction.context_window_selection,
        ) else {
            return;
        };
        if self.compaction.context_window_override.is_some() {
            return;
        }
        let Some(cfg) = self.chat_state_handle.get_sampling_config().await else {
            return;
        };
        let window = {
            let models = self.models_manager.models();
            let Some(entry) = crate::agent::config::find_model_by_id(&models, &cfg.model)
                .filter(|entry| entry.info.supports_context_window(selection))
            else {
                return;
            };
            Self::effective_window(
                &cfg.model,
                &cfg.base_url,
                entry.info.context_window,
                &entry.info.context_windows,
                Some(selection),
                self.last_switch_auto.get(),
            )
        };
        if cfg.context_window == window {
            return;
        }
        self.chat_state_handle
            .update_sampling_config(fuigo_sampling_types::SamplingConfig {
                context_window: window,
                ..cfg
            });
    }
    /// R-54(a), the one setter at runtime: a destination's report for the session's pair, bounded by every
    /// limit [`crate::agent::config::window_for_pair`] knows and by the window the session's resolved row
    /// holds for that same pair (its own report, or the user's choice).
    pub(in crate::session) fn runtime_window(
        &self,
        cfg: &fuigo_sampling_types::SamplingConfig,
        report: std::num::NonZeroU64,
    ) -> std::num::NonZeroU64 {
        let (window, _) =
            crate::agent::config::window_for_pair(&cfg.model, &cfg.base_url, Some(report));
        let pair = crate::agent::config::pair_endpoint(&cfg.base_url);
        let models = self.models_manager.models();
        let rows = || Self::pair_rows(&models, cfg, &pair);
        // R-48: a window the user set wins outright; no report or header moves it. R-67/R-68: only when the
        // session's own row is a user row (it holds the session's window); a non-user session that shares the pair
        // with a user row still takes a lower report.
        if rows().any(|e| e.info.window_user && e.info.context_window == cfg.context_window) {
            return cfg.context_window;
        }
        rows()
            .map(|e| Self::row_window(e, &cfg.model))
            .fold(window, std::cmp::Ord::min)
    }
    /// The window `row` holds for `model`: a variant's own where it names one (a routed tier sized above its parent),
    /// else the row's. A window the user set on the row holds for every variant.
    fn row_window(row: &crate::agent::config::ModelEntry, model: &str) -> std::num::NonZeroU64 {
        let info = &row.info;
        info.variants
            .iter()
            .filter(|_| info.model != model && !info.window_user)
            .find(|v| v.model_id == model)
            .and_then(|v| v.context_window)
            .unwrap_or(info.context_window)
    }
    /// Rows for the session's pair: the row of its own wire id, and the parents whose `variants` name it (R-64).
    fn pair_rows<'a>(
        models: &'a indexmap::IndexMap<String, crate::agent::config::ModelEntry>,
        cfg: &'a fuigo_sampling_types::SamplingConfig,
        pair: &'a str,
    ) -> impl Iterator<Item = &'a crate::agent::config::ModelEntry> {
        models.values().filter(move |e| {
            (e.info.model == cfg.model || e.info.variants.iter().any(|v| v.model_id == cfg.model))
                && !e.info.window_unknown
                && crate::agent::config::pair_endpoint(&e.info.base_url) == pair
        })
    }
    /// The window the user set for the session's pair, if any.
    pub(in crate::session) fn user_window(
        &self,
        cfg: &fuigo_sampling_types::SamplingConfig,
    ) -> Option<std::num::NonZeroU64> {
        let pair = crate::agent::config::pair_endpoint(&cfg.base_url);
        let models = self.models_manager.models();
        Self::pair_rows(&models, cfg, &pair)
            .filter(|e| e.info.window_user)
            .map(|e| e.info.context_window)
            .min()
    }
    /// True when the debug override or the selection in use set `current`.
    pub(super) fn is_context_window_fixed(&self, current: std::num::NonZeroU64) -> bool {
        self.compaction.context_window_override.is_some()
            || crate::session::handle::load_context_window_selection(
                &self.compaction.context_window_selection,
            ) == Some(current)
    }
    /// Inject the actor's managed Read-deny globs into the current ToolBridge so the Grep tool excludes policy-forbidden paths
    /// (no-op when empty), and the environment policy the search tools start ripgrep under.
    /// Called on session setup and re-called after an agent rebuild (the rebuilt bridge
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn inject_deny_read_globs(&self) {
        // Ripgrep runs under the session's `[shell_environment_policy]`, as the shell tool's commands do.
        if let Some(policy) = crate::util::config::effective_shell_env_policy() {
            self.tool_bridge_handle()
                .update_resource(fuigo_tools::types::resources::SearchEnvPolicy(policy))
                .await;
        }
        if self.deny_read_globs.is_empty() {
            return;
        }
        self.tool_bridge_handle()
            .update_resource(fuigo_tools::types::resources::DenyReadGlobs(
                self.deny_read_globs.clone(),
            ))
            .await;
    }
    /// Shared by `/session-info`, `/context`, and `GetSessionInfo`.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn build_session_info(&self) -> SessionInfoData {
        self.flux_trims().await;
        let config = self.chat_state_handle.get_sampling_config().await;
        let model = config.as_ref().map(|c| c.model.clone());
        let context_window = config.as_ref().map(|c| c.context_window.get()).unwrap_or(0);
        let model_metadata = self.chat_state_handle.get_last_model_metadata().await;
        let total_tokens = self.chat_state_handle.get_estimated_total_tokens().await;
        let counts = self.chat_state_handle.get_conversation_counts().await;
        let turns = counts.user;
        let turn_index = self.chat_state_handle.get_prompt_index().await as u64;
        tracing::info!(turn_index, turns, resolved_model_id = ?model_metadata.resolved_model_id, model_fingerprint = ?model_metadata.model_fingerprint, "build_session_info");
        let model_fingerprint = model_metadata.model_fingerprint;
        let show_model_fingerprint = model
            .as_deref()
            .map(|id| self.models_manager.model_show_model_fingerprint(id))
            .unwrap_or(false);
        let resolved_model_id = model_metadata.resolved_model_id.filter(|resolved| {
            model
                .as_deref()
                .is_some_and(|m| should_show_resolved_model(m, resolved, show_model_fingerprint))
        });
        let signals = self.signals_handle().snapshot().await;
        let compaction_count = signals.as_ref().map(|s| s.compaction_count).unwrap_or(0);
        let turn_count = signals.as_ref().map(|s| s.turn_count).unwrap_or(0);
        let tool_call_count = signals.as_ref().map(|s| s.tool_call_count).unwrap_or(0);
        let system_message = self.chat_state_handle.get_system_message().await;
        let system_prompt_tokens = system_message
            .as_ref()
            .map(fuigo_chat_state::estimate_system_message_tokens)
            .unwrap_or(0);
        let backend_search_active = self.hosted_web_search_active();
        let tool_defs: Vec<_> = self
            .prepare_tool_definitions_inner()
            .await
            .into_iter()
            .filter(|td| !backend_search_active || td.function.name != "web_search")
            .collect();
        let tool_definitions_count = tool_defs.len();
        let tool_definitions_tokens =
            fuigo_chat_state::estimate_tool_definitions_tokens(&tool_defs);
        let message_count = self.chat_state_handle.get_conversation_len().await;
        let message_tokens = self.chat_state_handle.get_estimated_messages_tokens().await;
        let usage_categories = self.usage_categories().await;
        let free_tokens = fuigo_token_estimation::free_tokens(context_window, total_tokens);
        let usage_pct = fuigo_token_estimation::usage_percentage_u8(total_tokens, context_window);
        let api_backend = config.as_ref().map(|c| format!("{:?}", c.api_backend));
        let agent_name = self.agent.borrow().definition().name.clone();
        let conversation_id = None;
        SessionInfoData {
            model,
            model_display_name: None,
            resolved_model_id,
            model_fingerprint,
            show_model_fingerprint,
            api_backend,
            conversation_id,
            agent_name: Some(agent_name),
            turns: turns as u64,
            turn_index,
            context: ContextInfo {
                used: total_tokens,
                total: context_window,
                system_prompt_tokens,
                tool_definitions_count: tool_definitions_count as u64,
                tool_definitions_tokens,
                compaction_count: compaction_count as u64,
                turn_count: turn_count as u64,
                tool_call_count: tool_call_count as u64,
                message_count: message_count as u64,
                message_tokens,
                free_tokens,
                usage_pct,
                auto_compact_threshold_percent: self.compaction.threshold(),
                usage_categories,
            },
        }
    }
    /// Build the `/context` usage rows for the skills listing, the workflow listing, the MCP server listing, and AGENTS.md.
    /// See [`TokenUsageCategory`].
    ///
    /// Under templated sessions, the skills row estimates the mid-session envelope.
    /// The baseline lives in the first-message preamble with the same rows, so the difference is a few dozen tokens of envelope text.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn usage_categories(&self) -> Vec<TokenUsageCategory> {
        let bridge = self.tool_bridge_handle();
        let mut rows = Vec::new();
        if let Some(listing) = bridge.skill_listing_snapshot().await {
            rows.push(TokenUsageCategory::skills_listing(
                &listing.text,
                listing.skill_count,
            ));
            rows.extend(
                listing
                    .costs
                    .into_iter()
                    .map(|(name, tokens)| TokenUsageCategory {
                        label: format!("  /{name}"),
                        tokens,
                        detail: None,
                    }),
            );
        }
        if let Some((listing, count)) = self.workflow_listing_snapshot() {
            rows.push(TokenUsageCategory::workflows_listing(&listing, count));
        }
        if let Some(announcement) = self.mcp_announcement_snapshot().await {
            rows.push(TokenUsageCategory::mcp_servers(
                &announcement.text,
                announcement.server_count,
            ));
        }
        if let Some(row) = self.agents_md_category() {
            rows.push(row);
        }
        rows
    }
    /// AGENTS.md row for `/context` and the session-start snapshot.
    pub(super) fn agents_md_category(&self) -> Option<TokenUsageCategory> {
        let agent = self.agent.borrow();
        let file_count = agent.prompt_context().agents_md_files.len();
        if file_count == 0 {
            return None;
        }
        Some(TokenUsageCategory::agents_md(
            &agent.agents_md_section()?,
            file_count,
        ))
    }
}

/// The idle-resume model list URL: the same `{base}/models` (`/v1/models`) the main catalog reads.
/// The old `/models-v2` path is gone; FluxRouter answers it with 404.
fn idle_refresh_url(base_url: &str) -> String {
    format!("{}/models", base_url.trim_end_matches('/'))
}

/// The current model's context window and output cap in a `/v1/models` body. Parsed by the main
/// catalog's own code ([`crate::remote::model_source::oai::parse_models`]); an entry that does not
/// parse is skipped, not fatal.
fn refreshed_metadata(
    json: serde_json::Value,
    base_url: &str,
    current_model: &str,
) -> Option<(Option<std::num::NonZeroU64>, Option<u32>)> {
    let body: crate::remote::model_source::oai::ModelsResponse =
        serde_json::from_value(json).ok()?;
    crate::remote::model_source::oai::parse_models(body.data, base_url)
        .into_iter()
        .find(|m| m.model == current_model)
        .map(|m| {
            // R-54(a): an unsized row reports nothing (its 200K is only the parser's working size); a sized
            // one goes through the one setter for the session's pair.
            let report = (!m.window_unknown).then_some(m.context_window);
            let (window, known) =
                crate::agent::config::window_for_pair(current_model, base_url, report);
            (known.then_some(window), m.max_completion_tokens)
        })
}

/// The idle-resume `GET {base}/models` request. P43: the client version is identity-class, so only a
/// FluxRouter-operated destination gets it.
fn idle_refresh_models_request(
    client: &reqwest_middleware::ClientWithMiddleware,
    url: &str,
) -> reqwest_middleware::RequestBuilder {
    client
        .get(url)
        .header("X-XAI-Token-Auth", "xai-grok-cli")
        .headers(
            fuigo_extra_ca::fluxrouter::IdentityDisclosure::for_destination(url)
                .header_map([("x-fuigo-client-version", fuigo_version::VERSION)]),
        )
        .header(
            crate::http::CLIENT_MODE_HEADER,
            crate::http::process_client_mode(),
        )
        .timeout(std::time::Duration::from_secs(5))
}

#[cfg(test)]
mod p43_identity_tests {
    /// P43 hostile: the idle-resume model refresh, sent the way the session sends it
    /// (`execute_with_stamp`), gives a proxy that is not FluxRouter-operated no client version;
    /// the same request to FluxRouter keeps it.
    #[tokio::test(flavor = "current_thread")]
    async fn idle_model_refresh_carries_identity_only_to_fluxrouter() {
        let client = reqwest_middleware::ClientBuilder::new(crate::http::shared_client()).build();
        let (base, seen, handle) = crate::remote::identity_tests::spawn_recording_mock("{}").await;
        let request = super::idle_refresh_models_request(&client, &super::idle_refresh_url(&base))
            .build()
            .unwrap();
        let _ = fuigo_auth::execute_with_stamp(&client, request).await;
        handle.abort();
        crate::remote::identity_tests::assert_no_identity(&seen, "idle_model_refresh");
        let fluxrouter =
            super::idle_refresh_models_request(&client, "https://api.fluxrouter.ai/v1/models")
                .build()
                .unwrap();
        assert_eq!(
            fluxrouter.headers()["x-fuigo-client-version"],
            fuigo_version::VERSION
        );
    }
}

#[cfg(test)]
mod idle_refresh_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The idle refresh reads the same `/v1/models` the main catalog reads, never `/models-v2`.
    #[test]
    fn idle_refresh_url_is_the_main_catalog_models_path() {
        assert_eq!(
            super::idle_refresh_url("https://api.fluxrouter.ai/v1"),
            "https://api.fluxrouter.ai/v1/models"
        );
        assert_eq!(
            super::idle_refresh_url("https://api.fluxrouter.ai/v1/"),
            "https://api.fluxrouter.ai/v1/models"
        );
    }

    /// R-54(a): the idle refresh is a report for the session's pair: an unsized row changes nothing (it
    /// used to apply the parser's 200K working size), and a sized one goes through the one setter.
    #[test]
    fn idle_refresh_window_goes_through_the_one_setter() {
        let window = |row: serde_json::Value, model: &str| {
            let json = serde_json::json!({ "data": [row] });
            super::refreshed_metadata(json, "https://api.fluxrouter.ai/v1", model)
                .unwrap()
                .0
                .map(std::num::NonZeroU64::get)
        };
        assert_eq!(
            window(serde_json::json!({ "id": "zz-no-size" }), "zz-no-size"),
            None
        );
        assert_eq!(
            window(
                serde_json::json!({ "id": "grok-4.7", "max_input_tokens": 1_000_000 }),
                "grok-4.7"
            ),
            Some(500_000)
        );
    }

    /// Mock server: only `/v1/models` answers (the leftover `/models-v2` is a 404, as on FluxRouter).
    /// The refresh request goes to `/v1/models` and its result is applied, even when an earlier
    /// entry in the list does not parse.
    #[tokio::test(flavor = "current_thread")]
    async fn idle_refresh_hits_v1_models_and_applies_the_result() {
        use axum::routing::get;
        let hits = Arc::new(AtomicUsize::new(0));
        let v2_hits = Arc::new(AtomicUsize::new(0));
        let (h, v2) = (hits.clone(), v2_hits.clone());
        let app = axum::Router::new()
            .route(
                "/v1/models",
                get(move || async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({ "data": [
                        { "model": "broken", "context_window": 0 },
                        { "model": "other", "context_window": 1000 },
                        { "model": "test-model", "context_window": 300_000, "max_completion_tokens": 16384 }
                    ]}))
                }),
            )
            .route(
                "/v1/models-v2",
                get(move || async move {
                    v2.fetch_add(1, Ordering::SeqCst);
                    (axum::http::StatusCode::NOT_FOUND, "This endpoint is not available on FluxRouter")
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = reqwest_middleware::ClientBuilder::new(crate::http::shared_client()).build();
        let response = super::idle_refresh_models_request(&client, &super::idle_refresh_url(&base))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        let json = response.json::<serde_json::Value>().await.unwrap();
        let applied = super::refreshed_metadata(json, &base, "test-model");
        server.abort();

        assert_eq!(hits.load(Ordering::SeqCst), 1, "/v1/models hit once");
        assert_eq!(v2_hits.load(Ordering::SeqCst), 0, "/v1/models-v2 never hit");
        assert_eq!(
            applied,
            Some((std::num::NonZeroU64::new(300_000), Some(16384)))
        );
    }
}
