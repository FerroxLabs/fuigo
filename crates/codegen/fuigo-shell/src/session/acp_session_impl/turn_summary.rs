//! `SessionActor` methods that start, abort, and commit the per-turn dashboard summary.
//!
//! Pure prompt helpers live in [`crate::session::helpers::turn_summary`].
//! Shared sampling setup is in [`super::side_call`].

use super::*;

impl SessionActor {
    pub(super) fn summary_login(&self) -> Option<String> {
        self.auth_manager.as_ref()?.with_inner_read(|auth| {
            auth.map(|auth| {
                auth.login_generation
                    .clone()
                    .unwrap_or_else(|| fuigo_telemetry::config::deployment_id_from_key(&auth.key))
            })
        })
    }

    /// (Re)start the per-turn dashboard summary side-call for the turn `prompt_id` that just completed successfully.
    /// Any generation still running is aborted: its result would describe an older turn.
    ///
    /// Abort is safe mid-call: the persist and broadcast commit block in `generate_turn_summary` has no await points.
    /// Cancellation can only land before that block, never inside it.
    /// Generation is also checked immediately before commit, so a task that finishes after abort cannot write a stale summary.
    pub(crate) fn restart_turn_summary(self: &Arc<Self>, prompt_id: String) {
        // Dashboard-only: a non-interactive attachment (`fuigo -p`, SDK) shows no dashboard and exits on the prompt response,
        // so a summary started here is paid for and then aborted at shutdown
        // By default it also needs an attached client that displays the result (did not set `fuigo/postTurnDisplay` to `false`)
        if !self
            .turn_summary_enabled
            .open(self.session_info.id.0.as_ref())
            || self.startup_hints.is_subagent
            || self.attach_non_interactive.get()
        {
            return;
        }
        // A queued follow-up promoted by `maybe_start_running_task` is already running when this fires from the completion arm
        // A snapshot taken now would contain that turn's user message, so bail; the running turn's own completion re-fires
        if self
            .current_prompt_id
            .lock()
            .expect("current_prompt_id mutex poisoned")
            .is_some()
        {
            return;
        }
        // P189: a turn that ended while the session parks owes its summary to unpark instead of calling the model now
        let session_id = self.session_info.id.0.as_ref();
        self.abort_turn_summary();
        let generation = self.turn_summary_generation.get();
        if crate::session::quiesce::owe(session_id, |o| {
            o.turn_summary = Some((prompt_id.clone(), generation));
        }) {
            return;
        }
        crate::session::quiesce::note_turn_summary(session_id, &prompt_id);
        let actor = self.clone();
        let task = tokio::task::spawn_local(async move {
            use crate::session::post_turn_display::{PostTurnGate, wait_for_summary_view};

            let ready = actor.turn_summary_enabled == PostTurnGate::Always
                || wait_for_summary_view(actor.session_info.id.0.as_ref()).await;
            if ready && !actor.attach_non_interactive.get() {
                actor.generate_turn_summary(&prompt_id, generation).await;
            }
            // Drop the slot only if we are still the registered task
            // An abort-and-respawn can replace the handle before we finish
            if actor.turn_summary_generation.get() == generation {
                *actor.turn_summary_task.borrow_mut() = None;
            }
        });
        *self.turn_summary_task.borrow_mut() = Some(task);
    }

    /// Abort a running turn-summary generation.
    /// Callers: real prompt accept ([`Self::invalidate_side_calls_for_new_prompt`]), conversation rewind, and session shutdown.
    /// Cancel is not one of them: a running summary describes a prior successful turn, so it finishes and shows until the next one replaces it.
    pub(crate) fn abort_turn_summary(&self) {
        // Invalidate so a finishing aborted task cannot clear a later spawn or pass the pre-commit generation gate.
        self.turn_summary_generation
            .set(self.turn_summary_generation.get().wrapping_add(1));
        if let Some(task) = self.turn_summary_task.borrow_mut().take() {
            task.abort();
        }
    }

    /// The turn-summary side-call body: snapshot, one tool-free model call, then persist to `summary.json` and broadcast transiently to clients.
    /// Display-only and best-effort: failures log and drop, the turn is already over.
    /// `generation` is the spawn-time token; if it no longer matches at commit time, this result is stale and is dropped.
    async fn generate_turn_summary(&self, prompt_id: &str, generation: u64) {
        use crate::session::helpers::turn_summary;

        let tools = self.side_call_tool_specs().await;
        let conversation = crate::session::model_facing_reads::turn_summary_conversation(
            &self.chat_state_handle,
            &tools,
        )
        .await;
        let Some(anchor) = turn_summary::last_user_anchor(&conversation) else {
            return;
        };

        let setup = match self.prepare_side_call().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %crate::sampling::error::acp_error_text(&e), "turn summary: failed to prepare sampling client");
                return;
            }
        };
        let instruction =
            turn_summary::turn_summary_instruction(self.reminder_wrapper_tag(), &anchor);
        let items = crate::session::helpers::session_recap::budget_instruction_items(
            conversation,
            instruction,
            setup.strip_reasoning,
            setup.context_window,
        );
        let request = self
            .side_call_request(
                &setup,
                items,
                format!("turn-summary-{}", uuid::Uuid::new_v4()),
                format!("fuigo-turn-summary-{}", uuid::Uuid::new_v4()),
            )
            .await
            .with_purpose(fuigo_sampling_types::RequestPurpose::TurnSummary);

        // Preparing the client can itself adopt credentials from a later sign-in.
        if let Some((model, credentials, login)) = self.turn_summary_origin.borrow().as_ref()
            && (model != &setup.model
                || *credentials != self.chat_state_handle.credentials_revision()
                || *login != self.summary_login())
        {
            return;
        }
        let response = match setup.client.conversation_collect(request).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "turn summary: model call failed");
                return;
            }
        };
        super::side_call::log_prompt_cache_usage(
            "turn_summary",
            setup.client.api_backend(),
            &response,
        );
        let summary = turn_summary::clean_turn_summary_text(&response.assistant_text());
        if summary.is_empty() {
            tracing::debug!("turn summary: model returned empty summary");
            return;
        }

        // Stale after an abort or a newer spawn: do not persist or broadcast
        if self.turn_summary_generation.get() != generation {
            tracing::debug!("turn summary: discarded stale generation");
            return;
        }

        // Commit block: no await between here and the end, so an abort can never leave the persisted and broadcast copies disagreeing
        tracing::info!(chars = summary.len(), "turn summary generated");
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::LastTurnSummary(Some((
                summary.clone(),
                prompt_id.to_string(),
            ))));
        self.send_fuigo_notification_transient(
            crate::extensions::notification::SessionUpdate::LastTurnSummary {
                summary,
                prompt_id: Some(prompt_id.to_string()),
            },
        );
    }
}
