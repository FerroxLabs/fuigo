//! Early-session auto-title refresh on `SessionActor`.
//!
//! The first title comes from the fast first-prompt path ([`crate::session::summary::SummaryGenerator`]).
//! This side-call refreshes it from the whole conversation at [`crate::session::helpers::session_summary::TITLE_REFRESH_TURNS`] and then freezes.
//! A weak first prompt therefore doesn't leave the session mistitled.
//! The refresh is best-effort and generation-guarded; a manual `/rename` always wins (enforced by the `RegenerateTitle` persistence path).

use super::*;

use crate::session::helpers::{session_recap, session_summary};

/// Upper bound on the title-refresh model call so a hung backend cannot hold the one-at-a-time refresh slot indefinitely.
const TITLE_REFRESH_MODEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

impl SessionActor {
    /// Spawn a title refresh after a successful turn, unless the title is frozen or one is already running.
    /// No-op for subagents, for non-interactive attachments (`fuigo -p`, SDK), and when post-turn side-calls are disabled (title refresh shares the `turn_summary_enabled` gate).
    /// By default it also needs an attached client that displays it (one that did not set `fuigo/postTurnDisplay` to `false`).
    /// At most one refresh runs at a time and it is left to finish; the checkpoint decision and freeze happen in [`Self::refresh_title`].
    pub(crate) fn maybe_refresh_title(self: &Arc<Self>) {
        if !self
            .title_refresh_enabled
            .open(self.session_info.id.0.as_ref())
            || self.startup_hints.is_subagent
            || self.attach_non_interactive.get()
        {
            return;
        }
        if self.next_title_refresh_idx.get() >= session_summary::TITLE_REFRESH_TURNS.len() {
            return;
        }
        // P189: owed to unpark while the session parks
        if crate::session::quiesce::owe(self.session_info.id.0.as_ref(), |o| o.title_refresh = true)
        {
            return;
        }
        // One refresh at a time: a whole-conversation title doesn't need the very latest turn
        // Letting the in-flight call finish (rather than aborting and respawning every turn) guarantees the checkpoint is eventually consumed
        // That holds even when the model keeps failing
        // The check is `is_finished` (not just `is_some`) so a panicked task can't wedge the slot shut
        if self
            .title_refresh_task
            .borrow()
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let generation = self.title_refresh_generation.get();
        let actor = self.clone();
        let task = tokio::task::spawn_local(async move {
            actor.refresh_title(generation).await;
            if actor.title_refresh_generation.get() == generation {
                *actor.title_refresh_task.borrow_mut() = None;
            }
        });
        *self.title_refresh_task.borrow_mut() = Some(task);
    }

    /// React to a `/rename`.
    /// A manual rename freezes the auto refresh (so a racing in-flight refresh can't flip the title and no later refresh fights the user's title).
    /// `/rename --auto` reopens it so the whole-conversation refresh can re-title.
    /// Aborts any in-flight refresh either way and persists the new checkpoint so the decision survives resume.
    pub(crate) fn on_title_renamed(&self, manual: bool) {
        self.abort_title_refresh();
        let idx = if manual {
            session_summary::TITLE_REFRESH_TURNS.len()
        } else {
            0
        };
        self.next_title_refresh_idx.set(idx);
        session_summary::save_title_refresh_watermark(
            self.rebuild_spec.session_writer.as_ref(),
            idx,
        );
    }

    /// Bumps the generation so a task that finishes after the abort neither persists its result nor consumes a checkpoint.
    /// Called on rewind (the snapshot is now stale) and shutdown (free the actor `Arc`); a new prompt deliberately does not abort it.
    pub(crate) fn abort_title_refresh(&self) {
        self.title_refresh_generation
            .set(self.title_refresh_generation.get().wrapping_add(1));
        if let Some(task) = self.title_refresh_task.borrow_mut().take() {
            task.abort();
        }
    }

    /// If the real-user-turn count has reached the next refresh checkpoint, generate a whole-conversation title and persist it.
    ///
    /// `generation` is the spawn-time token.
    /// A completed attempt consumes the checkpoint (advancing the index, freezing once past the last one) even when generation *failed*.
    /// A persistently failing model therefore cannot keep spawning side-calls forever.
    /// Only a stale attempt, one whose generation was bumped by an abort (prompt, rewind, shutdown), bails without consuming.
    /// The newer path then retries.
    async fn refresh_title(&self, generation: u64) {
        let conversation =
            crate::session::model_facing_reads::title_refresh_conversation(&self.chat_state_handle)
                .await;
        let turns = session_recap::main_turn_count(&conversation);

        let idx = self.next_title_refresh_idx.get();
        let mut target_idx = session_summary::checkpoints_reached(turns);
        if target_idx <= idx {
            return;
        }

        let on_demand = self.title_refresh_enabled
            == crate::session::post_turn_display::PostTurnGate::WhenDisplayed
            && crate::session::post_turn_display::on_demand_only(self.session_info.id.0.as_ref());
        let title = if on_demand && !session_summary::title_needs_context(&conversation) {
            None
        } else {
            if on_demand {
                target_idx = session_summary::TITLE_REFRESH_TURNS.len();
            }
            self.generate_refreshed_title(conversation).await
        };

        // No await past here, so an abort can only land before the commit.
        if self.title_refresh_generation.get() != generation {
            return;
        }
        self.next_title_refresh_idx.set(target_idx);
        // Persist the checkpoint (even on a failed attempt) so the freeze is durable and a failing model can't keep re-attempting after resume
        session_summary::save_title_refresh_watermark(
            self.rebuild_spec.session_writer.as_ref(),
            target_idx,
        );
        if let Some(title) = title {
            tracing::info!(turns, chars = title.len(), "session title refreshed");
            // The persistence actor overwrites an auto title but never a manual `/rename` (checked under the summary lock)
            // It notifies clients only when the write lands
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::RegenerateTitle(title));
        }
    }

    /// One model call, which never runs tools, producing a cleaned whole-conversation title, or `None` on any setup/model failure or empty output.
    async fn generate_refreshed_title(
        &self,
        conversation: Vec<ConversationItem>,
    ) -> Option<String> {
        let setup = match self.prepare_side_call().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %crate::sampling::error::acp_error_text(&e), "title refresh: failed to prepare sampling client");
                return None;
            }
        };
        let instruction = session_summary::title_refresh_instruction(self.reminder_wrapper_tag());
        let items = session_recap::budget_instruction_items(
            conversation,
            instruction,
            setup.strip_reasoning,
            setup.context_window,
        );
        // Same tools as the main turn so the call shares its prompt cache; `conversation_collect` never runs them.
        let request = self
            .side_call_request(
                &setup,
                items,
                format!("title-refresh-{}", uuid::Uuid::new_v4()),
                format!("fuigo-title-refresh-{}", uuid::Uuid::new_v4()),
            )
            .await
            .with_purpose(fuigo_sampling_types::RequestPurpose::TitleRefresh);

        let response = match tokio::time::timeout(
            TITLE_REFRESH_MODEL_TIMEOUT,
            setup.client.conversation_collect(request),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "title refresh: model call failed");
                return None;
            }
            Err(_) => {
                tracing::warn!(
                    timeout_secs = TITLE_REFRESH_MODEL_TIMEOUT.as_secs(),
                    "title refresh: model call timed out"
                );
                return None;
            }
        };
        super::side_call::log_prompt_cache_usage(
            "title_refresh",
            setup.client.api_backend(),
            &response,
        );
        let title = session_summary::clean_title_text(&response.assistant_text());
        if title.is_empty() {
            tracing::debug!("title refresh: model returned empty title");
            return None;
        }
        Some(title)
    }
}
