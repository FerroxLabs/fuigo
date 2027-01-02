//! Memory concern for `SessionActor`: memory flush, the dream pipeline, memory tool registration, and note rewriting.

use super::*;
use crate::session::memory::MemoryStorage;
use fuigo_telemetry::session_end::{self, Phase};
const DREAM_MODEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// Stale-lock floor: the whole dream (model call plus post-call reindex) must finish inside this, so it must exceed the model timeout; doubling it leaves reindex headroom.
const DREAM_LOCK_STALE_FLOOR_SECS: u64 = DREAM_MODEL_TIMEOUT.as_secs() * 2;

/// Whether a dream attempt reached the model call. `Ran` carries the result it reported (the same text as its
/// `MemoryDreamCompleted`, or why the model call failed); `Skipped` returned before the model call, so a
/// user-initiated caller surfaces the reason and `/dream` is never silent.
enum DreamAttempt {
    Ran(String),
    Skipped(&'static str),
}

/// What `/dream` shows when there is no session log to consolidate yet (P150).
pub(super) const DREAM_NO_SESSION_LOGS: &str = "skipped: no session logs to consolidate yet (memory saves a log when a session ends or on /flush)";

#[derive(Debug)]
pub(super) struct MemoryFlushSnapshot {
    counts: fuigo_chat_state::ConversationCounts,
    chat_history: Vec<ConversationItem>,
}

/// Build first-turn injection backend params without mutating the shared session params.
///
/// Clones the session-wide params so tool-search and compaction-recovery backends keep their original `search_source` and search thresholds.
/// The returned effective min score keeps the historical first-turn default of `0.0` unless the injection config explicitly overrides it.
pub(super) fn build_initial_injection_backend_params(
    params: &crate::session::memory::MemoryBackendParams,
    initial_injection_config: &crate::config::MemoryInitialInjectionConfig,
) -> (crate::session::memory::MemoryBackendParams, f64) {
    let mut injection_params = params.clone();
    injection_params.search_source = crate::session::memory::MemorySearchSource::Injection;
    let effective_min_score = initial_injection_config
        .min_score
        .map(|min_score| {
            injection_params.search_config.min_score = min_score;
            min_score as f64
        })
        .unwrap_or(0.0);
    (injection_params, effective_min_score)
}

impl SessionActor {
    pub(super) fn pager_dream(&self) -> bool {
        self.notifications
            .client_caps
            .pager_dream
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn effective_dream(&self) -> crate::config::MemoryDreamConfig {
        let config = self.memory.dream_config;
        if self.pager_dream() && (config.pager_auto_default || config.pager_insights_default) {
            crate::session::memory::after_notice(config, &fuigo_config::fuigo_home())
        } else {
            config
        }
    }

    /// Re-register `memory_search` and `memory_get` tools on the tool bridge.
    ///
    /// Used when re-enabling memory mid-session (`/memory on`).
    /// The dynamic `register_mcp_tools` path puts the tools in the `LocalRegistry` for dispatch.
    /// The memory backend itself is already in `Resources`, inserted by the caller before this method.
    pub(super) async fn register_memory_tools(
        &self,
        bridge: &fuigo_tools::bridge::ToolBridge,
    ) -> Result<(), String> {
        use fuigo_tools::implementations::memory::{MEMORY_GET_TOOL_NAME, MEMORY_SEARCH_TOOL_NAME};

        if self
            .agent
            .borrow()
            .definition()
            .permits_memory(MEMORY_SEARCH_TOOL_NAME)
        {
            bridge
                .register_mcp_tools(
                    MEMORY_SEARCH_TOOL_NAME.to_owned(),
                    fuigo_tools::implementations::memory::search_tool::MemorySearchImpl,
                    None,
                )
                .await
                .map_err(|e| format!("failed to register memory_search: {e}"))?;
        }
        if self
            .agent
            .borrow()
            .definition()
            .permits_memory(MEMORY_GET_TOOL_NAME)
        {
            bridge
                .register_mcp_tools(
                    MEMORY_GET_TOOL_NAME.to_owned(),
                    fuigo_tools::implementations::memory::get_tool::MemoryGetImpl,
                    None,
                )
                .await
                .map_err(|e| format!("failed to register memory_get: {e}"))?;
        }
        Ok(())
    }

    pub(super) fn emit_memory_session_summary(
        &self,
        telem: &super::memory_state::MemoryTelemetry,
        total_chunks_at_end: usize,
        session_end_result: &str,
    ) {
        fuigo_telemetry::session_ctx::log_event(
            fuigo_telemetry::memory_telemetry::MemorySessionSummary {
                session_id: self.session_info.id.to_string(),
                memory_enabled: self.memory.is_enabled(),
                session_duration_secs: self.session_start.elapsed().as_secs(),
                flush_count: telem.flush_count,
                flush_success_count: telem.flush_success_count,
                flush_error_count: telem.flush_error_count,
                tool_search_count: telem.tool_search_count,
                injection_count: telem.injection_count,
                recovery_search_count: telem.compaction_recovery_count,
                total_chunks_at_end,
                chunks_added_this_session: telem.chunks_added as usize,
                session_end_result: session_end_result.to_owned(),
                dream_count: telem.dream_count,
                dream_success_count: telem.dream_success_count,
                dream_error_count: telem.dream_error_count,
            },
        );
    }

    /// Session-end memory save and summary telemetry, shared by the Shutdown and channel-closed arms.
    ///
    /// `log_suffix` is appended to the `MEMORY_SESSION_END:` log line so each arm keeps a distinct reason string in logs.
    pub(super) async fn run_session_end_memory_pipeline(
        &self,
        log_suffix: &str,
        timer: &fuigo_telemetry::session_end::SharedSessionEndTimer,
    ) {
        let span = session_end::span(Phase::Memory);
        if self.startup_hints.is_subagent {
            tracing::debug!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_SUBAGENT_SKIP: skipping on_session_end for subagent session"
            );
            return;
        }
        let mut session_end_result = "disabled";
        let mut total_chunks_at_end = 0usize;
        if let Some(storage) = self.memory.storage() {
            let _save = session_end::timed_child(timer, Phase::MemorySave, span.span());
            if self.memory.save_on_end
                && self.effective_dream().insights
                && let Ok(generation) = storage.generation()
            {
                self.save_session_signals(&storage, generation).await;
            }
            let conversation = self.chat_state_handle.get_conversation_for_model().await;
            let result = crate::session::memory::hooks::on_session_end(
                &storage,
                &conversation,
                &self.session_info.id.0,
                self.memory.save_on_end,
            );
            match &result {
                crate::session::memory::hooks::SessionEndResult::Written(path_str) => {
                    session_end_result = "written";
                    self.reindex_and_embed(std::path::Path::new(path_str), "session")
                        .await;
                    self.send_fuigo_notification(FuigoSessionUpdate::MemorySessionSaved {
                        path: path_str.clone(),
                    })
                    .await;
                }
                crate::session::memory::hooks::SessionEndResult::Skipped => {
                    session_end_result = "skipped";
                }
                crate::session::memory::hooks::SessionEndResult::Failed(_) => {
                    session_end_result = "failed";
                }
            }
            total_chunks_at_end = storage.total_chunk_count();
            let telem = self.memory.telemetry_snapshot();
            let msg = format!("MEMORY_SESSION_END: {log_suffix}");
            tracing::info!(
                target: fuigo_telemetry::memory_log::TARGET,
                result = ?result,
                tool_searches = telem.tool_search_count,
                injection_searches = telem.injection_count,
                recovery_searches = telem.compaction_recovery_count,
                "{msg}"
            );
        }
        let telem = self.memory.telemetry_snapshot();
        self.emit_memory_session_summary(&telem, total_chunks_at_end, session_end_result);
    }

    /// Count a permission prompt for the dream, by the rule its "always allow" option stands for. Only a prompt the user
    /// really answered counts: not an automatic approval, a hook's answer, a cancel or a failed prompt.
    pub(super) fn count_permission_prompt(
        &self,
        event: Option<&fuigo_workspace::permission::PermissionEvent>,
        decision: &Decision,
        access: &AccessKind,
    ) {
        let allowed = match decision {
            Decision::Allow => true,
            Decision::Reject(_) => false,
            _ => return,
        };
        if self.memory.is_enabled()
            && event.is_some_and(|e| {
                e.user_prompted && e.prompt_outcome.as_deref().is_some_and(|o| o != "error")
            })
            && self.effective_dream().insights
            && let Some(rule) = fuigo_workspace::permission::always_allow_rule(access)
        {
            self.signals_handle()
                .record_permission_prompt(rule, allowed);
        }
    }

    /// Write this session's friction signals beside its memory logs, for the next dream to read. They stay on this
    /// machine. Best effort: a failure is logged.
    async fn save_session_signals(&self, storage: &MemoryStorage, generation: (u64, u64)) {
        let handle = self.signals_handle();
        let Some(totals) = handle.snapshot().await else {
            return;
        };
        let signals = crate::session::memory::dream_insights::Signals {
            prompts: handle.take_permission_prompts().await,
            cancels: totals.cancellation_count.into(),
            tool_errors: totals.tool_failure_count.into(),
        };
        if let Err(error) = storage.with_generation(generation, || {
            crate::session::memory::dream_insights::write_signals(
                storage,
                &self.session_info.id.0,
                &signals,
            )
        }) {
            tracing::warn!(
                target: fuigo_telemetry::memory_log::TARGET,
                %error,
                "MEMORY_SIGNALS: could not be saved"
            );
        }
    }

    /// Reindex a single file and embed any new chunks.
    /// Used after flush and session-end writes to keep the index and embeddings current immediately.
    pub(super) async fn reindex_and_embed(&self, path: &std::path::Path, source: &str) {
        self.memory.reindex_and_embed(path, source).await;
    }

    /// Common setup for dream methods: storage, lock, sessions dir, and truncated session id.
    fn dream_context(
        &self,
    ) -> Option<(
        crate::session::memory::MemoryStorage,
        crate::session::memory::dream_lock::DreamLock,
        std::path::PathBuf,
        String,
    )> {
        let storage = self.memory.storage()?;
        let workspace_dir = storage.workspace_dir();
        let lock = crate::session::memory::dream_lock::DreamLock::new(workspace_dir);
        let sessions_dir = storage.sessions_dir();
        let sid = &self.session_info.id.0;
        let sid8 = MemoryStorage::session_suffix(sid);
        Some((storage, lock, sessions_dir, sid8))
    }

    /// Run dream consolidation if gates pass.
    pub(super) async fn maybe_run_dream(&self) {
        if self.startup_hints.is_subagent {
            tracing::debug!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_SUBAGENT_SKIP: skipping dream for subagent session"
            );
            return;
        }

        use crate::session::memory::dream::*;

        let Some((storage, lock, sessions_dir, sid8)) = self.dream_context() else {
            return;
        };

        // Cheap pre-check to filter out the common closed-gate case before taking the lock; the
        // authoritative gate is re-checked under the lock inside run_dream_inner.
        let gate = check_dream_gates(&self.effective_dream(), &lock, &sessions_dir, Some(&sid8));
        let sessions = match gate {
            DreamGate::Open { sessions } => sessions,
            other => {
                tracing::info!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    gate = ?other,
                    "MEMORY_DREAM: gate check result, skipping"
                );
                return;
            }
        };

        tracing::info!(
            target: fuigo_telemetry::memory_log::TARGET,
            session_count = sessions.len(),
            "MEMORY_DREAM: gates passed, starting consolidation"
        );

        self.run_dream_inner(
            &storage,
            &lock,
            &sessions_dir,
            &sessions,
            Some(&sid8),
            "MEMORY_DREAM",
        )
        .await;
    }

    /// Run dream from the `/dream` slash command, bypassing the time and session gates.
    ///
    /// Returns what happened, as one line for the person who typed `/dream` (P150: every outcome, including
    /// "no session logs yet", is reported; it used to return silently). A skip is also sent as
    /// `MemoryDreamCompleted`, as before.
    pub(super) async fn run_dream_slash_command(&self) -> String {
        use crate::session::memory::dream_lock::sessions_since;

        let Some((storage, lock, sessions_dir, sid8)) = self.dream_context() else {
            return "skipped: memory storage is not available for this session".to_owned();
        };

        let sessions = match sessions_since(
            &sessions_dir,
            std::time::SystemTime::UNIX_EPOCH,
            Some(&sid8),
        ) {
            Ok(s) if s.is_empty() => {
                tracing::info!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    "MEMORY_DREAM_SLASH: no session logs found, nothing to consolidate"
                );
                let result = DREAM_NO_SESSION_LOGS.to_owned();
                self.send_fuigo_notification(FuigoSessionUpdate::MemoryDreamCompleted {
                    result: result.clone(),
                    path: None,
                })
                .await;
                return result;
            }
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    error = %e,
                    "MEMORY_DREAM_SLASH: failed to list sessions"
                );
                let result = "failed: the session logs could not be listed".to_owned();
                self.send_fuigo_notification(FuigoSessionUpdate::MemoryDreamCompleted {
                    result: result.clone(),
                    path: None,
                })
                .await;
                return result;
            }
        };

        tracing::info!(
            target: fuigo_telemetry::memory_log::TARGET,
            session_count = sessions.len(),
            "MEMORY_DREAM_SLASH: starting manual consolidation"
        );

        // `/dream` is user-initiated, so a skip must be surfaced rather than logged silently.
        match self
            .run_dream_inner(
                &storage,
                &lock,
                &sessions_dir,
                &sessions,
                None,
                "MEMORY_DREAM_SLASH",
            )
            .await
        {
            DreamAttempt::Ran(result) => result,
            DreamAttempt::Skipped(reason) => {
                let result = format!("skipped: {reason}");
                self.send_fuigo_notification(FuigoSessionUpdate::MemoryDreamCompleted {
                    result: result.clone(),
                    path: None,
                })
                .await;
                result
            }
        }
    }

    /// Shared dream execution: acquire the lock, re-check the gate under it, build the message,
    /// call the model, execute, and record the result.
    ///
    /// `recheck_sid8` is `Some` for the gated (auto) path: the gate is re-evaluated while holding the
    /// lock, so a waiter that passed the pre-check cannot run a second dream on a stale snapshot after
    /// the winner commits. `None` is the `/dream` slash path, which bypasses gates and consolidates
    /// the caller-supplied `sessions`.
    async fn run_dream_inner(
        &self,
        storage: &crate::session::memory::MemoryStorage,
        lock: &crate::session::memory::dream_lock::DreamLock,
        sessions_dir: &std::path::Path,
        sessions: &[String],
        recheck_sid8: Option<&str>,
        log_prefix: &str,
    ) -> DreamAttempt {
        use crate::session::memory::dream::*;

        // Acquire first, with a stale window floored above the whole dream, so a live lock is
        // never reclaimed mid-run.
        let stale_lock_secs = self
            .memory
            .dream_config
            .stale_lock_secs
            .max(DREAM_LOCK_STALE_FLOOR_SECS);
        let guard = match lock.acquire(stale_lock_secs) {
            Ok(Some(g)) => g,
            Ok(None) => {
                tracing::info!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    "{log_prefix}: lock held by another process, skipping"
                );
                return DreamAttempt::Skipped("another consolidation is already running");
            }
            Err(e) => {
                tracing::warn!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    error = %e,
                    "{log_prefix}: lock acquire failed"
                );
                return DreamAttempt::Skipped("could not acquire the consolidation lock");
            }
        };

        // Re-check the gate under the lock: the pre-check ran before we held it, so the winner may
        // have consolidated and closed the gate in the meantime.
        let rechecked_sessions;
        let sessions: &[String] = match recheck_sid8 {
            Some(sid8) => {
                match check_dream_gates(&self.effective_dream(), lock, sessions_dir, Some(sid8)) {
                    DreamGate::Open { sessions } => {
                        rechecked_sessions = sessions;
                        &rechecked_sessions
                    }
                    other => {
                        tracing::info!(
                            target: fuigo_telemetry::memory_log::TARGET,
                            gate = ?other,
                            "{log_prefix}: gate closed under lock, skipping"
                        );
                        return DreamAttempt::Skipped("nothing new to consolidate");
                    }
                }
            }
            None => sessions,
        };

        let generation = match storage.generation() {
            Ok(epoch) => epoch,
            Err(_) => return DreamAttempt::Skipped("memory generation could not be read"),
        };
        let existing_memory = match storage.read_dream_memory() {
            Ok(content) => content,
            Err(_) => return DreamAttempt::Skipped("existing memory could not be read"),
        };

        let insights = self.effective_dream().insights;
        let input = if insights {
            // Not the running session's signals: they are still growing.
            let running = MemoryStorage::session_suffix(&self.session_info.id.0);
            build_dream_user_message_with_signals(
                sessions_dir,
                sessions,
                existing_memory.as_deref(),
                Some(&running),
            )
        } else {
            build_dream_user_message_checked(sessions_dir, sessions, existing_memory.as_deref())
        };
        let dream_msg = match input {
            Ok(msg) => msg,
            Err(reason) => {
                tracing::info!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    %reason,
                    "{log_prefix}: dream input not built, skipping"
                );
                return DreamAttempt::Skipped(reason.as_str());
            }
        };

        let model_response = match tokio::time::timeout(
            DREAM_MODEL_TIMEOUT,
            self.run_dream_model_call(&dream_msg.content, insights),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::warn!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    error = %crate::sampling::error::acp_error_text(&e),
                    "{log_prefix}: model call failed"
                );
                self.memory.record_dream_result(false);
                return DreamAttempt::Ran(
                    "failed: the model call failed; retry remains open".to_owned(),
                );
            }
            Err(_) => {
                tracing::warn!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    "{log_prefix}: model call timed out (30m)"
                );
                self.memory.record_dream_result(false);
                return DreamAttempt::Ran(
                    "failed: the model call timed out; retry remains open".to_owned(),
                );
            }
        };

        let (memory_part, insights_part) = if insights {
            crate::session::memory::dream_insights::split_dream_response(&model_response)
        } else {
            (model_response.as_str(), None)
        };
        let result = match storage.with_generation(generation, || {
            Ok(execute_dream(
                storage,
                memory_part,
                sessions.len(),
                existing_memory.as_deref().unwrap_or(""),
            ))
        }) {
            Ok(result) => result,
            Err(_) => return DreamAttempt::Skipped("memory was cleared during consolidation"),
        };

        // Commit for Completed and NothingToConsolidate to close the gate; a Failed guard stays
        // uncommitted so its drop releases the mutex and reopens the gate for a retry. A commit that
        // cannot durably write the marker returns false: leave the gate open and do not claim success.
        let mut marker_failed = false;
        let dream_path = match &result.status {
            DreamStatus::Completed { .. } => {
                let path = storage.workspace_memory_file();
                let indexed = self
                    .memory
                    .open_index(storage)
                    .and_then(|mut index| {
                        index
                            .reindex_file(&path, storage.classify_source(&path))
                            .ok()
                    })
                    .is_some();
                if !indexed {
                    self.memory.record_dream_result(false);
                    let result = "failed: memory saved with recovery but indexing failed; retry remains open";
                    self.send_fuigo_notification(FuigoSessionUpdate::MemoryDreamCompleted {
                        result: result.into(),
                        path: Some(path.display().to_string()),
                    })
                    .await;
                    return DreamAttempt::Ran(result.to_owned());
                }
                self.memory
                    .reindex_and_embed(&path, storage.classify_source(&path))
                    .await;

                // Raw sources stay on disk. The success marker records exact source hashes.

                // Commit last, after reindex and cleanup, so a mid-run cancel or failure releases the
                // lock without stamping the marker. Only record success once the marker lands.
                if storage
                    .with_generation(generation, || {
                        Ok(guard.commit_sources(&dream_msg.source_snapshots))
                    })
                    .unwrap_or(false)
                {
                    self.memory.record_dream_result(true);
                    Some(path.display().to_string())
                } else {
                    marker_failed = true;
                    self.memory.record_dream_result(false);
                    tracing::warn!(
                        target: fuigo_telemetry::memory_log::TARGET,
                        "{log_prefix}: consolidation marker failed to write; gate stays open to retry"
                    );
                    None
                }
            }
            DreamStatus::NothingToConsolidate => {
                if storage
                    .with_generation(generation, || {
                        Ok(guard.commit_sources(&dream_msg.source_snapshots))
                    })
                    .unwrap_or(false)
                {
                    self.memory.record_dream_neutral();
                } else {
                    marker_failed = true;
                    self.memory.record_dream_result(false);
                    tracing::warn!(
                        target: fuigo_telemetry::memory_log::TARGET,
                        "{log_prefix}: consolidation marker failed to write; gate stays open to retry"
                    );
                }
                None
            }
            DreamStatus::Failed(_) => {
                self.memory.record_dream_result(false);
                None
            }
        };

        // Only once the sources are recorded as processed: after a failure the same sessions come back, and would give
        // the same suggestions twice. Insights never change the dream's own result.
        let mut report_skipped = false;
        if !marker_failed
            && !matches!(result.status, DreamStatus::Failed(_))
            && let Some(part) = insights_part
        {
            match storage.with_generation(generation, || {
                crate::session::memory::dream_insights::save_insights(
                    storage,
                    part,
                    &dream_msg,
                    &crate::session::memory::check_suggested_rule,
                )
            }) {
                Ok((added, skipped)) => {
                    report_skipped = skipped;
                    tracing::info!(
                        target: fuigo_telemetry::memory_log::TARGET,
                        added,
                        "{log_prefix}: insights saved"
                    );
                }
                Err(error) => tracing::warn!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    %error,
                    "{log_prefix}: insights could not be saved"
                ),
            }
        }

        let mut dream_result_str = if marker_failed {
            "failed: success marker could not be saved; retry remains open".into()
        } else {
            match &result.status {
                DreamStatus::Completed { chars_written } => {
                    format!("written ({chars_written} chars)")
                }
                DreamStatus::NothingToConsolidate => "nothing to consolidate".into(),
                DreamStatus::Failed(err) => format!("failed: {err}"),
            }
        };
        if report_skipped {
            dream_result_str.push_str(
                ". Kept the edited or unrecognized .insights/report.md. Rename it to resume report updates.",
            );
        }
        let report = match &dream_path {
            Some(path) => format!("{dream_result_str} \u{2192} {path}"),
            None => dream_result_str.clone(),
        };
        self.send_fuigo_notification(FuigoSessionUpdate::MemoryDreamCompleted {
            result: dream_result_str,
            path: dream_path,
        })
        .await;

        tracing::info!(
            target: fuigo_telemetry::memory_log::TARGET,
            status = ?result.status,
            sessions_eligible = result.sessions_eligible,
            sessions_retained = dream_msg.processed_stems.len(),
            "{log_prefix}: consolidation complete"
        );

        DreamAttempt::Ran(report)
    }

    /// Make the dream model call using the session's sampling client.
    async fn run_dream_model_call(
        &self,
        user_message: &str,
        insights: bool,
    ) -> Result<String, acp::Error> {
        let sampling_client = self
            .prepare_chat_completion(false, crate::session::acp_session::CallRole::Side)
            .await?;
        let model = self
            .chat_state_handle
            .get_sampling_config()
            .await
            .map(|c| c.model)
            .unwrap_or_default();
        let session_id = self.session_info.id.to_string();
        let request = ConversationRequest {
            purpose: fuigo_sampling_types::RequestPurpose::Memory,
            items: vec![
                ConversationItem::system(crate::session::memory::dream::dream_system_prompt(
                    insights,
                )),
                ConversationItem::user(user_message),
            ],
            model: Some(model),
            x_fuigo_conv_id: Some(format!("dream-{}", uuid::Uuid::new_v4())),
            x_fuigo_req_id: Some(format!("fuigo-dream-{}", uuid::Uuid::new_v4())),
            x_fuigo_session_id: Some(session_id),
            x_fuigo_agent_id: Some(fuigo_telemetry::id::agent_id()),
            ..Default::default()
        };
        let chat = self.chat_state_handle.clone();
        let response = sampling_client
            .conversation_collect_with_usage(
                request,
                std::time::Duration::from_secs(300),
                move |model, usage, cost, _| {
                    if let Some(usage) = usage {
                        chat.record_model_call_usage(Some(model), usage, None, cost);
                    }
                },
            )
            .await
            .map_err(|e| {
                crate::acp_error::internal_error(format!("dream model call failed: {e}"))
            })?;
        Ok(response.assistant_text())
    }

    /// Run a memory flush turn that summarizes recent conversation into a session log.
    /// Sets `is_flushing` to suppress auto-compact during the call.
    ///
    /// Flush failure is non-fatal; compaction proceeds regardless.
    ///
    /// Returns `true` if a flush was executed, `false` if skipped because another flush is already in progress.
    pub(super) async fn run_memory_flush(
        &self,
        trigger: &str,
        snapshot: Option<MemoryFlushSnapshot>,
    ) -> bool {
        use fuigo_memory::flush::*;

        // Atomically acquire the flushing lock. If another flush is already running (idle timer, pre-compaction, or user-requested), skip.
        if !self.memory.try_acquire_flush_lock() {
            tracing::info!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_FLUSH: skipped — another flush is already in progress (trigger={trigger})"
            );
            return false;
        }

        tracing::info!(target: fuigo_telemetry::memory_log::TARGET, "MEMORY_FLUSH: starting");
        let flush_start = std::time::Instant::now();
        let Some(flush_generation) = self
            .memory
            .storage()
            .and_then(|storage| storage.generation().ok())
        else {
            self.memory.release_flush_lock();
            return false;
        };

        let flush_turn = self.chat_state_handle.get_conversation_counts().await.total;
        self.send_fuigo_notification(FuigoSessionUpdate::MemoryFlushStarted)
            .await;

        let result = async {
            let sampling_client = self.prepare_chat_completion(false, crate::session::acp_session::CallRole::Side).await?;
            let MemoryFlushSnapshot {
                counts,
                chat_history,
            } = match snapshot {
                Some(snapshot) => snapshot,
                None => self.snapshot_memory_flush_state().await,
            };
            fuigo_telemetry::session_ctx::log_event(
                fuigo_telemetry::memory_telemetry::MemoryFlushStart {
                    session_id: self.session_info.id.to_string(),
                    trigger: trigger.to_owned(),
                    conversation_len: counts.total,
                    user_message_count: counts.user,
                },
            );
            tracing::info!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_FLUSH: conversation has {user} user, {assistant} assistant, {tool} tool messages ({total} total)",
                user = counts.user,
                assistant = counts.assistant,
                tool = counts.tool_result,
                total = counts.total,
            );
            let recent = crate::session::helpers::memory_flush_window::select_flush_window(
                chat_history,
                20,
            );

            let flush_count = self.memory.flush_count.load(std::sync::atomic::Ordering::Relaxed);
            let system_prompt = if flush_count > 0 {
                if let Some(prev) = self.memory.last_flush_content.borrow().as_deref() {
                    format!("{FLUSH_DELTA_SYSTEM_PROMPT}{prev}")
                } else {
                    FLUSH_SYSTEM_PROMPT.to_owned()
                }
            } else {
                FLUSH_SYSTEM_PROMPT.to_owned()
            };
            let mut items: Vec<ConversationItem> = vec![ConversationItem::system(system_prompt)];
            tracing::info!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_FLUSH: sending {n} recent messages to model (+ system prompt + user closer)",
                n = recent.len(),
            );
            items.extend(
                fuigo_chat_state::compaction_utils::ModelRequestHistory::from_raw(recent).into_items(),
            );
            items.push(ConversationItem::user(
                "Now write the memory summary as described in the system prompt.",
            ));

            let session_model = self
                .chat_state_handle
                .get_sampling_config()
                .await
                .map(|c| c.model);
            let flush_model = self.memory.flush_config.flush_model.clone();
            let Some(model) = self.models_manager.with_helper_catalog(|allowlist, models| {
                crate::agent::models::flush_wire_model(
                    allowlist,
                    models,
                    flush_model.as_deref(),
                    session_model.as_deref(),
                )
            }) else {
                return Err(crate::acp_error::internal_error(
                    "memory flush skipped: no model the organization's policy admits",
                ));
            };
            tracing::info!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_FLUSH: using model={model}"
            );
            let session_id = self.session_info.id.to_string();
            let request = ConversationRequest {
                purpose: fuigo_sampling_types::RequestPurpose::Memory,
                items,
                model: Some(model),
                x_fuigo_conv_id: Some(format!("flush-{}", uuid::Uuid::new_v4())),
                x_fuigo_req_id: Some(format!("fuigo-flush-{}", uuid::Uuid::new_v4())),
                x_fuigo_session_id: Some(session_id.clone()),
                x_fuigo_agent_id: Some(fuigo_telemetry::id::agent_id()),
                ..Default::default()
            };

            // Run on the multi-threaded runtime so it doesn't block the session's LocalSet
            let step = fuigo_sampler::retry::StepSends::current();
            let handle = tokio::spawn(step.scope(async move {
                let response = sampling_client
                    .conversation_collect(request)
                    .await
                    .map_err(|e| format!("flush model call failed: {e}"))?;
                Ok::<_, String>(response.assistant_text())
            }));
            // Abort the spawned task if this future is dropped (session cancellation), preventing orphan HTTP streams
            struct AbortOnDrop(tokio::task::AbortHandle);
            impl Drop for AbortOnDrop {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _guard = AbortOnDrop(handle.abort_handle());
            handle
                .await
                .map_err(|e| {
                    crate::acp_error::internal_error(format!("flush stream task panicked: {e}"))
                })?
                .map_err(crate::acp_error::internal_error)
        }
        .await;

        // (outcome_string, response_length, accepted_length, was_truncated, written_path)
        let (outcome, response_len, accepted_len, was_truncated, flush_path) = match result {
            Ok(response_text) => {
                let resp_len = response_text.len();
                match process_flush_response(&response_text, &self.memory.flush_config) {
                    FlushResult::NothingToStore => {
                        tracing::debug!("memory flush: nothing to store");
                        ("nothing to store".to_string(), resp_len, 0, false, None)
                    }
                    FlushResult::Accepted(content) => {
                        let acc_len = content.len();
                        let truncated = acc_len < resp_len;

                        // Semantic dedup: check if this content overlaps with existing memory chunks before writing
                        let is_sem_dup = if let Some(storage) = self.memory.storage() {
                            if let Some(index) = self.memory.open_index(&storage) {
                                let provider = if let Some(ref params) = self.memory.backend_params
                                {
                                    params.make_embedding_provider().await
                                } else {
                                    None
                                };
                                let threshold = self
                                    .memory
                                    .flush_config
                                    .semantic_dedup_threshold
                                    .unwrap_or(SEMANTIC_DEDUP_SIMILARITY_THRESHOLD);
                                is_semantically_duplicate(
                                    &content,
                                    &index,
                                    provider.as_ref().map(|p| {
                                        p as &dyn crate::session::memory::embedding::EmbeddingProvider
                                    }),
                                    threshold,
                                )
                                .await
                            } else {
                                false
                            }
                        } else {
                            false
                        };

                        if is_sem_dup {
                            tracing::info!(
                                "memory flush: semantic duplicate detected, skipping write"
                            );
                            (
                                "semantic duplicate".to_string(),
                                resp_len,
                                acc_len,
                                truncated,
                                None,
                            )
                        } else if let Some(storage) = self.memory.storage() {
                            let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
                            let session_id = &self.session_info.id.0;
                            let persisted = fuigo_memory::safety::capture_record(
                                &content,
                                session_id,
                                &storage.workspace_path().display().to_string(),
                                "flush_model",
                                flush_turn,
                            );
                            match storage.with_generation(flush_generation, || {
                                let persisted = persisted.ok_or_else(|| {
                                    std::io::Error::other("unsafe flush content rejected")
                                })?;
                                storage
                                    .write_daily_log(&date, trigger, session_id, &persisted, true)
                            }) {
                                Ok(path) => {
                                    tracing::info!("memory flush wrote session log");
                                    self.reindex_and_embed(&path, "session").await;
                                    *self.memory.last_flush_content.borrow_mut() = Some(content);
                                    (
                                        "written".to_string(),
                                        resp_len,
                                        acc_len,
                                        truncated,
                                        Some(path.display().to_string()),
                                    )
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "memory flush write failed");
                                    (
                                        format!("write failed: {e}"),
                                        resp_len,
                                        acc_len,
                                        truncated,
                                        None,
                                    )
                                }
                            }
                        } else {
                            (
                                "storage not configured".to_string(),
                                resp_len,
                                acc_len,
                                truncated,
                                None,
                            )
                        }
                    }
                    FlushResult::Rejected(reason) => {
                        tracing::warn!(reason = %reason, "memory flush response rejected");
                        (format!("rejected: {reason}"), resp_len, 0, false, None)
                    }
                }
            }
            Err(e) => {
                let detail = memory_flush_error_detail(&e);
                tracing::warn!(error = %detail, "memory flush failed, skipping");
                (format!("skipped: {detail}"), 0, 0, false, None)
            }
        };

        // Also when nothing was worth a log: a routine session is where the repeated prompts are.
        if self.effective_dream().insights
            && let Some(storage) = self.memory.storage()
        {
            self.save_session_signals(&storage, flush_generation).await;
        }

        tracing::info!(target: fuigo_telemetry::memory_log::TARGET, outcome = %outcome, "MEMORY_FLUSH: completed");
        let flush_outcome = if outcome.starts_with("written") {
            "written"
        } else if outcome.starts_with("nothing") {
            "nothing_to_store"
        } else if outcome.starts_with("rejected") {
            "rejected"
        } else if outcome.starts_with("semantic duplicate") {
            "nothing_to_store"
        } else {
            "error"
        };
        self.memory.record_flush_result(flush_outcome);
        fuigo_telemetry::session_ctx::log_event(
            fuigo_telemetry::memory_telemetry::MemoryFlushComplete {
                session_id: self.session_info.id.to_string(),
                trigger: trigger.to_owned(),
                outcome: flush_outcome.to_owned(),
                duration_ms: flush_start.elapsed().as_millis() as u64,
                response_length: response_len,
                accepted_length: accepted_len,
                was_truncated,
            },
        );

        let flush_trigger = match trigger {
            "slash_command" => fuigo_telemetry::events::MemoryFlushTrigger::SlashCommand,
            "interval" => fuigo_telemetry::events::MemoryFlushTrigger::Interval,
            "pre_compaction" => fuigo_telemetry::events::MemoryFlushTrigger::PreCompaction,
            _ => fuigo_telemetry::events::MemoryFlushTrigger::UserRequested,
        };
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::MemoryFlushed {
            trigger: flush_trigger,
            success: flush_outcome == "written",
            duration_ms: flush_start.elapsed().as_millis() as u64,
            response_length: response_len,
        });

        self.memory.release_flush_lock();
        self.send_fuigo_notification(FuigoSessionUpdate::MemoryFlushCompleted {
            result: outcome,
            path: flush_path,
        })
        .await;
        true
    }

    /// Capture the flush inputs before compaction mutates conversation history.
    pub(super) async fn snapshot_memory_flush_state(&self) -> MemoryFlushSnapshot {
        let (counts, conversation) = tokio::join!(
            self.chat_state_handle.get_conversation_counts(),
            self.chat_state_handle.get_conversation_for_model(),
        );
        let chat_history =
            fuigo_chat_state::compaction_utils::prepare_conversation_for_summarization(
                conversation,
            );
        MemoryFlushSnapshot {
            counts,
            chat_history,
        }
    }

    /// Rewrite a raw memory note into well-structured markdown via a one-shot LLM call to `grok-4.6`.
    ///
    /// Same pattern as [`handle_ai_suggest`]: prepare a sampling client, build a system and user prompt, collect with a short idle timeout.
    /// Write a user note to the workspace `MEMORY.md`. Refused, with nothing written, unless this session has memory on.
    ///
    /// The check and the append happen with no `.await` between them. The session actor is single threaded (a `LocalSet`),
    /// and `/memory off|on` flips the storage handle synchronously on that same thread, so a toggle can never land between
    /// the check and the write: the note is written entirely before the toggle, or refused entirely after it. Do not
    /// move the append onto `spawn_blocking`: that would reopen the window.
    pub(super) async fn save_memory_note(&self, text: &str) -> Result<String, acp::Error> {
        let Some(storage) = self.memory.storage() else {
            return Err(crate::acp_error::invalid_request(
                "memory is not enabled for this session",
            ));
        };
        let path = storage.append_user_note(text).map_err(|e| {
            if e.kind() == std::io::ErrorKind::Unsupported {
                crate::acp_error::invalid_request(e.to_string())
            } else {
                crate::acp_error::internal_error(format!("memory note write failed: {e}"))
            }
        })?;
        // Indexing re-reads the session's own state; if memory was turned off meanwhile it indexes nothing new
        self.reindex_and_embed(&path, storage.classify_source(&path))
            .await;
        Ok(path.display().to_string())
    }

    pub(super) async fn handle_rewrite_memory_note(
        &self,
        raw_text: &str,
        context_summary: &str,
    ) -> Result<String, String> {
        // Upper-bound check to prevent unbounded LLM input.
        const MAX_INPUT_BYTES: usize = 32 * 1024;
        let combined_len = raw_text.len() + context_summary.len();
        if combined_len > MAX_INPUT_BYTES {
            return Err(format!(
                "memory note input too large ({combined_len} bytes, max {MAX_INPUT_BYTES})"
            ));
        }

        let sampling_client = self
            .prepare_chat_completion(false, crate::session::acp_session::CallRole::Side)
            .await
            .map_err(|e| {
                format!(
                    "failed to prepare client: {}",
                    crate::sampling::error::acp_error_text(&e)
                )
            })?;

        let system = "You are a memory note formatter. Rewrite the user's note into \
            well-structured markdown suitable for a persistent MEMORY.md file. The note should be:\n\
            - Concise but complete\n\
            - Start with a descriptive ## heading\n\
            - Include enough context to be useful months later\n\
            - Reference specific files, decisions, or patterns when relevant\n\
            - Use bullet points for multiple items\n\
            - Do NOT include timestamps or session IDs\n\
            - Do NOT add information that is not present in the original note\n\n\
            Return ONLY the formatted markdown, no explanations.";

        let user_msg = format!(
            "Session context:\n{context_summary}\n\nRewrite this note as a memory entry:\n\n{raw_text}"
        );

        let items = vec![
            ConversationItem::system(system.to_owned()),
            ConversationItem::user(user_msg),
        ];

        let session_model = self
            .chat_state_handle
            .get_sampling_config()
            .await
            .map(|c| c.model);
        let Some(model) = self
            .models_manager
            .with_helper_catalog(|allowlist, models| {
                crate::agent::models::rewrite_note_wire_model(
                    allowlist,
                    models,
                    session_model.as_deref(),
                )
            })
        else {
            return Err("no model the organization's policy admits".to_owned());
        };
        let request = ConversationRequest {
            purpose: fuigo_sampling_types::RequestPurpose::Memory,
            items,
            tools: vec![],
            model: Some(model),
            temperature: Some(0.3),
            max_output_tokens: Some(1024),
            ..Default::default()
        };

        // Collect via the client so the LengthPolicy gate applies: a note truncated at the 1024-token cap must not persist to MEMORY.md
        match sampling_client
            .conversation_collect_with_idle_timeout(request, std::time::Duration::from_secs(15))
            .await
        {
            Ok(response) => {
                let text = response.assistant_text();
                if text.is_empty() {
                    Err("LLM returned empty response".to_string())
                } else {
                    Ok(text)
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, "memory note rewrite inference failed");
                Err(format!("rewrite inference failed: {e}"))
            }
        }
    }
}

/// Why a memory flush failed.
///
/// Not only the `warn` record: the detail is formatted into `skipped: {detail}`, which becomes the
/// flush `outcome` the client is sent as `FuigoSessionUpdate::MemoryFlushCompleted { result }` on
/// `_fuigo/session_notification`, and which headless runs print as `AcpLine::MemoryFlushCompleted`.
/// So this is a client-visible surface, not a log line.
///
/// It used to read `data` as a string, which is a shape no shell error has carried since 1.0.18 typed
/// every `data` as an object -- so every failure told the user `memory flush failed` and nothing else.
fn memory_flush_error_detail(err: &acp::Error) -> String {
    crate::sampling::error::acp_error_message(err)
}

#[cfg(test)]
mod dream_usage_tests {
    use super::super::support::create_test_actor;
    use fuigo_sampling_types::ApiBackend;
    use fuigo_test_support::{MockInferenceServer, ScriptedResponse, SseEvent, sse};
    use serde_json::json;
    use tokio::sync::mpsc::unbounded_channel;

    async fn dream(
        backend: ApiBackend,
        reply: ScriptedResponse,
        succeeds: bool,
    ) -> fuigo_chat_state::UsageLedger {
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = MockInferenceServer::start().await.unwrap();
                let path = match backend {
                    ApiBackend::ChatCompletions => "/v1/chat/completions",
                    ApiBackend::Responses => "/v1/responses",
                    ApiBackend::Messages => "/v1/messages",
                };
                server.enqueue_response(path, reply);
                let (gateway, _updates) = unbounded_channel();
                let (persistence, _writes) = unbounded_channel();
                let actor = create_test_actor(91, 256_000, 85, gateway, persistence).await;
                let chat = &actor.chat_state_handle;
                let mut config = chat.get_sampling_config().await.unwrap();
                config.base_url = server.url();
                config.api_backend = backend;
                chat.update_sampling_config(config);
                let mut creds = chat.get_credentials().await;
                creds.api_key = Some("fixture".into());
                chat.update_credentials(creds);

                let result = actor.run_dream_model_call("summarize", false).await;
                assert_eq!(result.is_ok(), succeeds, "{result:?}");
                assert_eq!(server.request_count(), 1);
                assert_eq!(chat.get_total_tokens().await, 91);
                assert_eq!(chat.get_estimated_total_tokens().await, 91);
                assert!(chat.get_last_turn_usage().await.is_none());
                let ledger = chat.try_get_session_usage().await.unwrap();
                let prompt = chat.try_get_prompt_usage().await.unwrap();
                assert_eq!(
                    prompt.as_ref(),
                    (ledger.totals.model_calls > 0).then_some(&ledger)
                );
                ledger
            })
            .await
    }

    #[tokio::test]
    async fn dream_records_one_call_under_the_served_model_without_growing_context() {
        let reply = ScriptedResponse::sse(sse::responses_api_script_exact("done", "served"));
        let ledger = dream(ApiBackend::Responses, reply, true).await;
        assert_eq!(ledger.totals.model_calls, 1);
        let row = &ledger.by_model["served"];
        assert_eq!((row.input_tokens, row.output_tokens), (10, 5));
        assert_eq!(row.cost_usd_ticks, None);
    }

    #[tokio::test]
    async fn dream_counts_a_failed_terminal_reply() {
        let failed = json!({
            "type": "response.failed", "sequence_number": 1,
            "response": {
                "id": "reply", "object": "response", "created_at": 1,
                "status": "failed", "model": "served", "output": [],
                "error": {"code": "server_error", "message": "failed"},
                "usage": {
                    "input_tokens": 9, "input_tokens_details": {"cached_tokens": 4},
                    "output_tokens": 2, "output_tokens_details": {"reasoning_tokens": 1},
                    "total_tokens": 11, "cost_in_usd_ticks": 29
                }
            }
        });
        let reply = ScriptedResponse::sse(vec![SseEvent::data(failed.to_string())]);
        let ledger = dream(ApiBackend::Responses, reply, false).await;
        assert_eq!(ledger.totals.model_calls, 1);
        assert_eq!(ledger.by_model["served"].total_tokens(), 11);
        assert_eq!(ledger.totals.cost_usd_ticks, Some(29));
    }

    #[tokio::test]
    async fn dream_keeps_only_the_last_report_when_the_stream_fails() {
        let mut events = sse::chat_completion_script_exact("partial", "served");
        events.pop();
        let report = json!({
            "id": "reply", "object": "chat.completion.chunk", "created": 1,
            "model": "served", "choices": [],
            "usage": {"prompt_tokens": 10, "completion_tokens": 4,
                      "total_tokens": 14, "cost_in_usd_ticks": 37}
        });
        events.push(SseEvent::data(report.to_string()));
        events.push(SseEvent::data(r#"{"error":{"message":"failed"}}"#));
        let ledger = dream(
            ApiBackend::ChatCompletions,
            ScriptedResponse::sse(events),
            false,
        )
        .await;
        assert_eq!(ledger.totals.model_calls, 1);
        assert_eq!(ledger.by_model["served"].total_tokens(), 14);
        assert_eq!(ledger.totals.cost_usd_ticks, Some(37));
    }

    #[tokio::test]
    async fn dream_keeps_usage_on_a_provider_error() {
        let body = json!({
            "error": {"message": "failed"}, "model": "served",
            "usage": {"input_tokens": 8, "output_tokens": 2, "cache_read_input_tokens": 3,
                      "cache_creation_input_tokens": 5}
        });
        let ledger = dream(
            ApiBackend::Messages,
            ScriptedResponse::json(500, body),
            false,
        )
        .await;
        assert_eq!(ledger.totals.model_calls, 1);
        let row = &ledger.by_model["served"];
        assert_eq!((row.input_tokens, row.output_tokens), (16, 2));
        assert_eq!((row.cached_read_tokens, row.cache_creation_tokens), (3, 5));
    }

    #[tokio::test]
    async fn dream_without_usage_records_nothing() {
        let mut events = sse::chat_completion_script_exact("done", "served");
        events.retain(|event| !event.data.contains("\"usage\""));
        let ledger = dream(
            ApiBackend::ChatCompletions,
            ScriptedResponse::sse(events),
            true,
        )
        .await;
        assert_eq!(ledger, fuigo_chat_state::UsageLedger::default());
    }
}

#[cfg(test)]
mod memory_flush_error_detail_tests {
    use super::memory_flush_error_detail;
    use agent_client_protocol as acp;

    /// The skip record is what the client is shown -- `skipped: {detail}` on
    /// `_fuigo/session_notification` and in headless output -- so it has to name the failure.
    #[test]
    fn a_failed_flush_records_why_not_a_placeholder() {
        let err = crate::acp_error::internal_error("empty response from model (reasoning_only)");
        assert_eq!(
            memory_flush_error_detail(&err),
            "empty response from model (reasoning_only)"
        );
    }

    /// An error with no `data` at all still reads as words, never as an empty string.
    #[test]
    fn an_error_without_data_falls_back_to_its_json_rpc_message() {
        assert_eq!(
            memory_flush_error_detail(&acp::Error::internal_error()),
            "Internal error"
        );
    }

    /// The detail is not a log line. It is formatted into the flush `outcome` and sent to the client,
    /// so pin it on the wire shape the client actually receives.
    #[test]
    fn the_skip_outcome_reaches_the_client_carrying_the_reason() {
        let err = crate::acp_error::internal_error("empty response from model (reasoning_only)");
        let detail = memory_flush_error_detail(&err);
        let update = crate::extensions::notification::SessionUpdate::MemoryFlushCompleted {
            result: format!("skipped: {detail}"),
            path: None,
        };
        let wire = serde_json::to_value(&update).expect("serialize the notification");
        assert_eq!(wire["sessionUpdate"], "memory_flush_completed");
        assert_eq!(
            wire["result"], "skipped: empty response from model (reasoning_only)",
            "the client is told why the flush was skipped: {wire}"
        );
    }
}
