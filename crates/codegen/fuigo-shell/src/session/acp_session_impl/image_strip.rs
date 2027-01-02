//! Shell policy for sampler image strips: which strips may rewrite stored history, when, and what the user is told.
//!
//! - `RefusedImage` omits the submitted image from future requests while keeping the attachment.
//! - `ServerRejected` with one distinct URL can also rewrite the model history after a successful retry.
//! - The rewrite is deferred until that request's `Completed` proves the strip helped; `Failed` drops the buffer.
//! - The write is gated on a backup and acknowledged from disk ([`StripOutcome`]); only `Applied` claims the stored conversation changed.
//! - Scope: `chat_history.jsonl` only.
//!   A rebuild replaying `updates.jsonl` (e.g. a remote pull) restores the image and pays one more strip cycle.

use fuigo_chat_state::StripOutcome;
use fuigo_sampler::{RequestId, StripReason};

use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
use crate::session::acp_session::{PendingImageStrip, SessionActor};

const MAX_PENDING_IMAGE_STRIPS: usize = 16;

fn enforce_pending_image_strip_bound(
    pending: &mut std::collections::HashMap<RequestId, PendingImageStrip>,
    preferred: Option<&RequestId>,
) {
    if pending.len() <= MAX_PENDING_IMAGE_STRIPS {
        return;
    }
    let applying = pending.values().filter(|strip| strip.applying).count();
    let preferred_slots =
        usize::from(preferred.is_some_and(|request_id| {
            pending.get(request_id).is_some_and(|strip| !strip.applying)
        }));
    let remaining = MAX_PENDING_IMAGE_STRIPS
        .saturating_sub(applying)
        .saturating_sub(preferred_slots);
    let other_url_limit = pending
        .iter()
        .filter(|(request_id, strip)| {
            !strip.applying
                && !strip.urls.is_empty()
                && preferred.is_none_or(|preferred| preferred != *request_id)
        })
        .count()
        .min(remaining);
    let other_placeholder_limit = remaining.saturating_sub(other_url_limit);
    let mut retained_urls = 0usize;
    let mut retained_placeholders = 0usize;
    let before = pending.len();
    pending.retain(|request_id, strip| {
        strip.applying
            || preferred == Some(request_id)
            || if strip.urls.is_empty() {
                let retain = retained_placeholders < other_placeholder_limit;
                retained_placeholders += usize::from(retain);
                retain
            } else {
                let retain = retained_urls < other_url_limit;
                retained_urls += usize::from(retain);
                retain
            }
    });
    tracing::warn!(
        maximum = MAX_PENDING_IMAGE_STRIPS,
        applying,
        dropped = before.saturating_sub(pending.len()),
        "dropping excess timed-out image strips after pending-state bound was exceeded"
    );
}

impl SessionActor {
    pub(crate) fn should_defer_image_strip(
        stripped_urls: &[std::sync::Arc<str>],
        reason: &StripReason,
    ) -> bool {
        let Some(first) = stripped_urls.first() else {
            return false;
        };
        reason == &StripReason::ServerRejected
            && stripped_urls
                .iter()
                .all(|url| url.as_ref() == first.as_ref())
    }

    /// Drop abandoned strips at a turn boundary while retaining timed-out requests whose terminal event still owes one request-scoped side effect.
    pub(crate) fn retain_timed_out_image_strips_for_new_turn(&self) {
        let ownership = self.turn_stream_drained.lock();
        let mut pending = self.pending_image_strip.lock();
        pending.retain(|request_id, strip| match ownership.get(request_id) {
            Some(waiter) if waiter.is_none() => {
                strip.timed_out = true;
                true
            }
            Some(_) => false,
            None => strip.timed_out || strip.applying,
        });
        for request_id in ownership
            .iter()
            .filter_map(|(request_id, waiter)| waiter.is_none().then_some(request_id))
        {
            pending
                .entry(request_id.clone())
                .or_insert_with(|| PendingImageStrip {
                    urls: Vec::new(),
                    timed_out: true,
                    applying: false,
                    // Unknown here (a turn boundary): no id rather than the next turn's.
                    scope: None,
                });
            enforce_pending_image_strip_bound(&mut pending, Some(request_id));
        }
    }

    /// Drop the ordering waiter while retaining request-scoped strip ownership.
    /// The placeholder admits a queued `ImagesStripped` event even if cancel clears ordinary stream ownership before the event drainer reaches it.
    pub(crate) fn mark_stream_drain_timed_out(&self, request_id: &RequestId) {
        let mut ownership = self.turn_stream_drained.lock();
        let Some(waiter) = ownership.get_mut(request_id) else {
            return;
        };
        waiter.take();
        let mut pending = self.pending_image_strip.lock();
        pending
            .entry(request_id.clone())
            .or_insert_with(|| PendingImageStrip {
                urls: Vec::new(),
                timed_out: true,
                applying: false,
                scope: crate::session::prompt_scope::PromptScope::current(),
            })
            .timed_out = true;
        enforce_pending_image_strip_bound(&mut pending, Some(request_id));
    }

    /// Relinquish normal stream ownership immediately when cancellation claims a turn.
    /// Retain only work still owned by a timeout from older turns; late events for the cancelled request are otherwise stale.
    pub(crate) fn cancel_active_sampling_requests(&self) {
        self.turn_stream_drained.lock().clear();
        self.pending_image_strip
            .lock()
            .retain(|_, strip| strip.timed_out || strip.applying);
    }

    /// Invalidate queued strip work synchronously when rewind claims history.
    pub(crate) fn cancel_pending_image_strips_for_rewind(&self) {
        self.pending_image_strip.lock().clear();
    }

    /// Wait for any active strip write before validating and restoring history.
    pub(crate) async fn prepare_image_strips_for_rewind(
        &self,
    ) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.image_strip_rewrite_barrier.lock_rewind().await
    }

    /// Handle `SamplingEvent::ImagesStripped`: buffer a persistable strip for [`Self::apply_pending_image_strip`].
    /// A request-local strip instead notifies the user immediately.
    pub(crate) async fn handle_images_stripped(
        &self,
        request_id: RequestId,
        stripped_urls: Vec<std::sync::Arc<str>>,
        reason: StripReason,
    ) {
        let stripped = stripped_urls.len();
        if reason == StripReason::RefusedImage {
            let _guard = self.image_strip_rewrite_barrier.lock_strip().await;
            if !self.turn_stream_drained.lock().contains_key(&request_id) {
                return;
            }
            let outcome = self
                .chat_state_handle
                .omit_conversation_images(stripped_urls)
                .await;
            let note = if stripped == 1 {
                "The provider refused an image. It is still in the chat and will be left out of future requests."
            } else {
                "The provider refused the request over one or more images. The affected images are still in the chat and will be left out of future requests."
            };
            let note = match outcome {
                StripOutcome::Applied { .. } => {
                    let not_saved =
                        crate::session::storage::jsonl::load_repair::image_strip_not_saved_note(
                            &self.session_info,
                            self.rebuild_spec.session_writer.as_ref(),
                        );
                    not_saved
                        .map_or_else(|| note.to_string(), |warning| format!("{note} {warning}"))
                }
                StripOutcome::WriteFailed { .. } => {
                    format!("{note} The change could not be saved.")
                }
                StripOutcome::NoMatch | StripOutcome::ActorUnavailable => return,
            };
            self.send_fuigo_notification(FuigoSessionUpdate::ImageDropped { notes: vec![note] })
                .await;
            return;
        }
        // Blame is judged on unique URLs: the same image attached twice is still one suspect
        // Distinct images are ambiguous, so the strip stays request-local
        let persist_deferred = Self::should_defer_image_strip(&stripped_urls, &reason);
        let mut unique = stripped_urls;
        unique.sort();
        unique.dedup();
        let in_question = self
            .chat_state_handle
            .get_conversation_for_model()
            .await
            .iter()
            .rfind(|item| fuigo_chat_state::compaction_utils::is_real_user_turn(item))
            .is_some_and(|item| {
                matches!(item, fuigo_sampling_types::ConversationItem::User(user) if user.content.iter().any(|part| {
                    matches!(part, fuigo_sampling_types::ContentPart::Image { url } if unique.contains(url))
                }))
            });
        self.compaction
            .left_out
            .borrow_mut()
            .insert(if in_question {
                "questionImages"
            } else {
                "history"
            });
        if persist_deferred {
            let mut pending = self.pending_image_strip.lock();
            let timed_out = pending
                .get(&request_id)
                .is_some_and(|strip| strip.timed_out);
            // A strip already held for a timed-out request keeps the scope it was submitted under.
            let scope = match pending.get(&request_id) {
                Some(strip) => strip.scope.clone(),
                None => crate::session::prompt_scope::PromptScope::current(),
            };
            pending.insert(
                request_id.clone(),
                PendingImageStrip {
                    urls: unique,
                    timed_out,
                    applying: false,
                    scope,
                },
            );
            enforce_pending_image_strip_bound(&mut pending, Some(&request_id));
        }
        fuigo_telemetry::unified_log::warn(
            "shell.turn.images_stripped",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "sampler_request_id": request_id.as_str(),
                "stripped": stripped,
                "reason": reason.as_str(),
                "persist_deferred": persist_deferred,
            })),
        );
        if !persist_deferred {
            // Request-local only: tell the user now, on the same channel as load-time image drops, rendered as a system scrollback note
            self.send_fuigo_notification(FuigoSessionUpdate::ImageDropped {
                notes: vec![format!(
                    "This request failed over its images (or was too large); \
                     {stripped} image(s) were left out of the retry."
                )],
            })
            .await;
        }
    }

    /// On `Completed`: the stripped retry succeeded, so the buffered strip is now blamed with evidence.
    /// Persist it and tell the user once the disk write is acknowledged.
    pub(crate) async fn apply_pending_image_strip(&self, request_id: &RequestId) {
        // Acquire rewrite ownership before claiming URLs
        // Rewind either clears queued work first, or waits until this proven strip finishes
        let _rewrite_guard = self.image_strip_rewrite_barrier.lock_strip().await;
        let urls = {
            let mut pending = self.pending_image_strip.lock();
            let Some(strip) = pending.get_mut(request_id) else {
                return;
            };
            if strip.urls.is_empty() {
                if !strip.applying {
                    pending.remove(request_id);
                }
                return;
            }
            strip.applying = true;
            std::mem::take(&mut strip.urls)
        };
        let outcome = self.chat_state_handle.strip_conversation_images(urls).await;
        let still_owned = self
            .pending_image_strip
            .lock()
            .remove(request_id)
            .is_some_and(|strip| strip.applying);
        if !still_owned {
            return;
        }
        let (outcome_label, persisted) = match outcome {
            StripOutcome::Applied { stripped } => ("applied", stripped),
            StripOutcome::NoMatch => ("no_match", 0),
            StripOutcome::WriteFailed { .. } => ("write_failed", 0),
            StripOutcome::ActorUnavailable => ("actor_unavailable", 0),
        };
        fuigo_telemetry::unified_log::warn(
            "shell.turn.images_strip_persisted",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "sampler_request_id": request_id.as_str(),
                "outcome": outcome_label,
                "persisted": persisted,
            })),
        );
        // Every outcome answered without the user's image, so every outcome says so
        // Only `Applied` may also claim the stored conversation changed (a failed or missed write leaves the image on disk)
        // While a load-time history repair owes its backup the history file is not rewritten, so whatever the outcome says,
        // the saved history still holds the image: the note says so and why (P123, K14).
        let not_saved = crate::session::storage::jsonl::load_repair::image_strip_not_saved_note(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
        );
        let notes = match outcome {
            _ if not_saved.is_some() => vec![format!(
                "The server could not process an image, so it was left out of this request. {}",
                not_saved.unwrap_or_default()
            )],
            StripOutcome::Applied { .. } => vec![
                "The server could not process an image, so it was removed from \
                 the conversation. Re-attach it if it is still needed."
                    .to_string(),
            ],
            StripOutcome::NoMatch
            | StripOutcome::WriteFailed { .. }
            | StripOutcome::ActorUnavailable => vec![
                "The server could not process an image, so it was left out of \
                 this request."
                    .to_string(),
            ],
        };
        self.send_fuigo_notification(FuigoSessionUpdate::ImageDropped { notes })
            .await;
    }

    /// On `Failed`: the stripped retry did not rescue the turn, so the buffered strip proves nothing and is dropped.
    /// Stored history keeps its images; the next turn starts fresh.
    pub(crate) fn drop_pending_image_strip(&self, request_id: &RequestId) {
        if self.pending_image_strip.lock().remove(request_id).is_some() {
            tracing::debug!(
                sampler_request_id = request_id.as_str(),
                "dropping buffered image strip: the stripped retry did not complete"
            );
        }
    }
}
