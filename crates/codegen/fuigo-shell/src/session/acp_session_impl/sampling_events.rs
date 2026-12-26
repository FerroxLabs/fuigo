use super::*;

impl SessionActor {
    async fn send_thought_chunk(&self, text: String, chunk_index: u64) {
        // A retry-status mirror after this must start its own paragraph (see
        // `SessionActor::turn_thought_text_emitted`).
        self.turn_thought_text_emitted
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.send_update(
            acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new(text),
            ))),
            Some(chunk_index),
        )
        .await;
    }

    /// Translate one [`fuigo_sampler::SamplingEvent`] from the per-session sampler actor into the corresponding ACP / shell side-effects.
    ///
    /// Called from the drainer task spawned in `spawn_session_actor`, which loops `while let Some(event) = sampler_event_rx.recv().await`.
    /// This function only maps events; recovery (compaction, friendly errors) lives in [`Self::handle_sampling_failure`] in the turn loop.
    /// Recovery runs there because it needs per-turn state and may call back into `sampler_handle.update_config` or resubmit.
    pub(crate) async fn handle_sampling_event(
        self: &Arc<Self>,
        event: fuigo_sampler::SamplingEvent,
    ) {
        // Prompt scope (1.0.48): sampler events run on the actor loop, not the turn task, and belong to the running
        // turn. They take the scope that turn was bound with at its start, only while it is still the live one.
        match self.running_turn_scope() {
            Some(scope) if crate::session::prompt_scope::PromptScope::current().is_none() => {
                scope.scope(self.handle_sampling_event_scoped(event)).await
            }
            _ => self.handle_sampling_event_scoped(event).await,
        }
    }

    async fn handle_sampling_event_scoped(self: &Arc<Self>, event: fuigo_sampler::SamplingEvent) {
        use fuigo_sampler::{SamplingChannel, SamplingEvent};

        let request_owned = self
            .turn_stream_drained
            .lock()
            .contains_key(event.request_id());
        let owns_pending_strip = self
            .pending_image_strip
            .lock()
            .contains_key(event.request_id());
        // Presence in `turn_stream_drained` means the turn still owns every FIFO event for this request
        // `None` only means the ordering waiter timed out; queued chunks stay valid until the terminal event or a turn boundary removes the entry
        // A pending image strip admits only its own strip and terminal events
        // A late backend-tool completion may still close a visible tool card
        let closes_backend_tool = matches!(event, SamplingEvent::BackendToolCallCompleted { .. });
        let resolves_pending_strip = match &event {
            SamplingEvent::ImagesStripped {
                stripped_urls,
                reason,
                ..
            } => owns_pending_strip && Self::should_defer_image_strip(stripped_urls, reason),
            SamplingEvent::Completed { .. } | SamplingEvent::Failed { .. } => owns_pending_strip,
            _ => false,
        };
        if !request_owned && !closes_backend_tool && !resolves_pending_strip {
            return;
        }

        match event {
            SamplingEvent::AttemptAccounting {
                request_id,
                accounting,
            } => {
                // Attempt accounting is deliberately independent of accepted output.
                // The accepted aggregate is recorded through `Completed`; partial attempts
                // remain observable here even when cancellation makes a response impossible.
                self.unaccepted_output
                    .note_accounting(&request_id, accounting.clone());
                fuigo_telemetry::unified_log::info(
                    "shell.turn.attempt_accounting",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "sampler_request_id": request_id.as_str(),
                        "prompt_tokens": accounting.usage.as_ref().map(|u| u.prompt_tokens),
                        "completion_tokens": accounting.usage.as_ref().map(|u| u.completion_tokens),
                        "cost_usd_ticks": accounting.cost_usd_ticks,
                        "unknown_liability": accounting.unknown_liability,
                    })),
                );
            }
            SamplingEvent::StreamStarted {
                request_id,
                timestamp_ms,
            } => {
                // P188: the attempt's id on the wire is its stream start, unique within the session
                let timestamp_ms = self.unaccepted_output.claim_stream_start(timestamp_ms);
                // Begin a fresh per-generation segment
                // A new turn (the prompt id changed) resets the whole accumulator, so a capture from an earlier turn cannot leak into this trace
                // A same-turn restart, a doomloop's next reasoning-only generation, keeps the collected segments and just opens a new one
                // That way every generation survives instead of only the last
                // `current_prompt_id` / `current_turn_number` are set by the prompt handler before any sampler events arrive
                // Panic on lock poison to match the file convention
                {
                    let prompt_id = self
                        .current_prompt_id
                        .lock()
                        .expect("current_prompt_id mutex poisoned")
                        .clone();
                    let mut cap = self.streaming_turn_capture.lock();
                    if cap.prompt_id.as_deref() != prompt_id.as_deref() {
                        cap.begin_turn(prompt_id, self.current_turn_number.get());
                    }
                    cap.start_request_stream(request_id.as_str(), timestamp_ms);
                }
                self.chat_state_handle.record_stream_start(timestamp_ms);
            }
            SamplingEvent::FirstToken { .. } => {
                self.emit_event(crate::session::events::Event::FirstToken);
            }
            // Credentials can span deltas. Only the complete, scrubbed hook reply may be recorded.
            SamplingEvent::ChannelToken { .. } if self.is_hook_agent() => {}
            SamplingEvent::ChannelToken {
                request_id,
                channel,
                text,
                chunk_index,
            } => match channel {
                SamplingChannel::Text => {
                    // Append to the out-of-band trace accumulator; it never enters chat_state
                    // See `StreamingTurnCapture` for how the capture begins and ends
                    {
                        let mut cap = self.streaming_turn_capture.lock();
                        if cap.prompt_id.is_none() {
                            let prompt_id = self
                                .current_prompt_id
                                .lock()
                                .expect("current_prompt_id mutex poisoned")
                                .clone();
                            cap.begin_turn(prompt_id, self.current_turn_number.get());
                            // `StreamStarted` was dropped; count this generation so `attempt_count` matches the path where `StreamStarted` arrived
                            // No timestamp is available, so none is stamped
                            cap.attempt_count += 1;
                        }
                        cap.claim_current_request(request_id.as_str());
                        cap.append(false, &text);
                    }

                    // The phase change is emitted alongside each text delta so the UI flips to "streaming text" the moment content starts arriving
                    // The `PhaseChanged` event itself is idempotent on the consumer side
                    self.emit_event(crate::session::events::Event::PhaseChanged {
                        phase: crate::session::events::Phase::StreamingText,
                    });
                    // P188: a resend from here on owes clients a discard of this text
                    self.unaccepted_output.note_emitted();
                    self.send_update(
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            acp::ContentBlock::Text(acp::TextContent::new(text)),
                        )),
                        Some(chunk_index),
                    )
                    .await;
                }
                SamplingChannel::Reasoning => {
                    // Append to the out-of-band trace accumulator; it never enters chat_state
                    {
                        let mut cap = self.streaming_turn_capture.lock();
                        if cap.prompt_id.is_none() {
                            let prompt_id = self
                                .current_prompt_id
                                .lock()
                                .expect("current_prompt_id mutex poisoned")
                                .clone();
                            cap.begin_turn(prompt_id, self.current_turn_number.get());
                            // `StreamStarted` was dropped; count this generation so `attempt_count` matches the path where `StreamStarted` arrived
                            // No timestamp is available, so none is stamped
                            cap.attempt_count += 1;
                        }
                        cap.claim_current_request(request_id.as_str());
                        cap.append(true, &text);
                    }

                    self.emit_event(crate::session::events::Event::PhaseChanged {
                        phase: crate::session::events::Phase::StreamingReasoning,
                    });
                    self.unaccepted_output.note_emitted();
                    self.send_thought_chunk(text, chunk_index).await;
                }
            },
            SamplingEvent::ToolCallDelta {
                request_id,
                tool_index,
                id,
                name,
                arguments_delta,
            } => {
                // Mark the capture's phase so a partial taken now records it was cut off mid tool call rather than mid reasoning or response
                // Mark only an already-active capture: a tool-call-only turn has no reasoning or text, so its capture stays empty and never uploads
                {
                    let mut cap = self.streaming_turn_capture.lock();
                    if cap.prompt_id.is_some() {
                        cap.claim_current_request(request_id.as_str());
                        cap.phase = CapturePhase::ToolCall;
                    }
                }

                self.unaccepted_output.note_emitted();
                // Forward to clients as a `tool_call_delta_chunk` Ferrox Labs session update through the buffered path
                // This mirrors how AgentMessageChunk and AgentThoughtChunk are routed: no per-chunk hook dispatch, no persistence
                // The canonical acp::SessionUpdate::ToolCall is the source of truth for replay
                self.send_buffered_fuigo_update(FuigoSessionUpdate::ToolCallDeltaChunk {
                    tool_call_id: id,
                    tool_index,
                    name,
                    arguments_delta,
                })
                .await;
            }
            SamplingEvent::ResponseStarted {
                message_id,
                model,
                input_tokens,
                cache_read_input_tokens,
                cache_creation_input_tokens,
                ..
            } => {
                self.unaccepted_output.note_message_id(message_id.clone());
                // Ride the buffered chunk rail (the same FIFO `event_tx` as `send_update`) so this lands ahead of the response's first agent chunk
                // That lets partial framing in headless mode emit the real `message_start` id and input usage in order
                self.send_buffered_fuigo_update(FuigoSessionUpdate::ResponseStarted {
                    message_id: Some(message_id),
                    model: Some(model),
                    input_tokens,
                    cache_read_input_tokens,
                    cache_creation_input_tokens,
                })
                .await;
            }
            SamplingEvent::ReasoningCompleted { signature, .. } => {
                // Ride the buffered chunk rail so this lands right after the response's thought chunks and before its text
                // That lets partial framing in headless mode emit `signature_delta` before the thinking block's `content_block_stop`
                self.send_buffered_fuigo_update(FuigoSessionUpdate::ReasoningCompleted {
                    signature: Some(signature),
                })
                .await;
            }
            SamplingEvent::RedactedThinking { data, .. } => {
                // Same buffered rail as `ReasoningCompleted`: ordered with the response's thought chunks, so a headless
                // consumer places the redacted block exactly where the model put it
                self.send_buffered_fuigo_update(FuigoSessionUpdate::RedactedThinking { data })
                    .await;
            }
            SamplingEvent::DoomLoopSignals {
                request_id,
                triggers,
            } => {
                let matches_active_turn = self.turn_stream_drained.lock().contains_key(&request_id);
                if matches_active_turn {
                    self.doom_loop_turn_tally
                        .lock()
                        .merge_all_triggers(&triggers);
                }
            }
            SamplingEvent::Completed {
                request_id,
                response,
                metrics: _,
            } => {
                let request_updates_turn = request_owned;

                // Retry succeeded: the detached persistence task acquires rewrite ownership before it claims URLs
                // Rewind either clears queued work first, or waits until the durable strip finishes
                let strip_scope = self
                    .pending_image_strip
                    .lock()
                    .get(&request_id)
                    .map(|strip| strip.scope.clone());
                if let Some(strip_scope) = strip_scope {
                    let session = Arc::clone(self);
                    let rid = request_id.clone();
                    // A spawned task inherits no scope: it takes the one the request ran under (a late `Completed` runs in
                    // another turn, and the wrong id is worse than none).
                    tokio::task::spawn_local(async move {
                        let apply = session.apply_pending_image_strip(&rid);
                        match strip_scope {
                            Some(scope) => scope.scope(apply).await,
                            None => apply.await,
                        }
                    });
                }
                // The awaited result is the authoritative source for which doom-loop signals fired
                // This merge on the event side keeps direct-event tests working, and it is request-bound so a late event cannot enter the next turn
                if request_updates_turn {
                    let all_triggers: Vec<String> = response
                        .doom_loop_signals
                        .iter()
                        .map(|signal| signal.raw.clone())
                        .collect();
                    self.doom_loop_turn_tally
                        .lock()
                        .merge_all_triggers(&all_triggers);
                }

                // Telemetry: a completed response still carrying confident doom-loop signals after a resample counts as accepted after budget
                // With no prior resample (attempts 0, the observe-only `max_retries = 0` policy) nothing was discarded
                // The signals then only warn: no counter, no analytics event, no capture stamp
                if request_updates_turn && let Some(policy) = self.doom_loop_recovery {
                    let triggers = policy.confident_triggers(&response.doom_loop_signals);
                    if !triggers.is_empty() {
                        let (attempts, should_count, should_stamp) = {
                            let mut tally = self.doom_loop_turn_tally.lock();
                            let attempts = tally.recovery_attempt_count(request_id.as_str());
                            if attempts == 0 {
                                (0, false, false)
                            } else {
                                let count = tally.mark_accepted_request(request_id.as_str());
                                if count {
                                    tally.merge_recovery_triggers(&triggers);
                                }
                                let stamp =
                                    tally.mark_accepted_request_stamped(request_id.as_str());
                                (attempts, count, stamp)
                            }
                        };
                        if should_stamp {
                            // Stamped BEFORE `clear_current_segment` below, which folds a text-free stamped segment for the trace
                            self.streaming_turn_capture.lock().stamp_request_doom_loop(
                                request_id.as_str(),
                                crate::session::streaming_capture::DoomLoopSegmentStamp {
                                    doom_loop_triggers: triggers.clone(),
                                    attempt: attempts.saturating_add(1),
                                    aborted_at_chunk: None,
                                    action: "accepted_after_budget".to_string(),
                                },
                            );
                        }
                        if should_count {
                            self.signals_handle()
                                .record_doom_loop_accepted_after_budget(triggers);
                        }
                    }
                }

                // The canonical assistant response is being committed via `record_assistant_response` in `process_conversation_turn`
                // Discard the in-progress generation rather than wiping the whole capture
                // A same-turn doomloop generation must not erase earlier uncommitted ones
                // This committed generation is already in afterStateHistory
                // Its reasoning must not enter `segments` or count against the byte cap of later ones
                // A terminal event admitted only for a pending strip owns no stream and must not touch the partial capture kept for turn reporting
                if request_updates_turn {
                    self.streaming_turn_capture
                        .lock()
                        .clear_request_segment(request_id.as_str());
                }

                // Timing and inference metrics for a successful request are recorded from the awaited result
                // This ordered rail only mutates the capture and releases the terminal barrier
                // Release only after the terminal event is fully processed.
                // FIFO ordering then guarantees all preceding chunks and detector signals are visible before turn teardown proceeds
                let sender = self
                    .turn_stream_drained
                    .lock()
                    .remove(&request_id)
                    .flatten();
                if let Some(tx) = sender {
                    let _ = tx.send(());
                }
            }
            SamplingEvent::ModelMetadata { metadata, .. } => {
                self.handle_model_metadata_update(metadata).await;
            }
            SamplingEvent::ImagesStripped {
                request_id,
                stripped_urls,
                reason,
            } => {
                // Policy lives in `acp_session_impl/image_strip.rs`.
                self.handle_images_stripped(request_id, stripped_urls, reason)
                    .await;
            }
            SamplingEvent::Retrying {
                upstream,
                request_id,
                attempt,
                max_retries,
                kind,
                reason,
                doom_loop_triggers,
                doom_loop_aborted_at_chunk,
            } => {
                if !self.turn_stream_drained.lock().contains_key(&request_id) {
                    return;
                }
                if kind == fuigo_sampler::SamplingErrorKind::DoomLoopDetected {
                    let triggers = doom_loop_triggers.unwrap_or_default();
                    let (should_count, should_stamp) = {
                        let mut tally = self.doom_loop_turn_tally.lock();
                        let count =
                            tally.record_recovery_attempt(request_id.as_str(), attempt, &triggers);
                        let stamp =
                            tally.mark_recovery_attempt_stamped(request_id.as_str(), attempt);
                        (count, stamp)
                    };
                    if should_stamp {
                        // The ordered event rail owns attaching doom-loop stamps to capture segments
                        self.streaming_turn_capture.lock().stamp_request_doom_loop(
                            request_id.as_str(),
                            crate::session::streaming_capture::DoomLoopSegmentStamp {
                                doom_loop_triggers: triggers.clone(),
                                attempt,
                                aborted_at_chunk: doom_loop_aborted_at_chunk,
                                action: "resampled".to_string(),
                            },
                        );
                    }
                    if should_count {
                        self.signals_handle().record_doom_loop_recovery_attempt(
                            triggers,
                            doom_loop_aborted_at_chunk,
                        );
                    }
                }
                fuigo_telemetry::unified_log::warn(
                    "shell.turn.inference_retry",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "sampler_request_id": request_id.as_str(),
                        "attempt": attempt,
                        "max_retries": max_retries,
                        "kind": kind.as_str(),
                        "reason": fuigo_telemetry::sent_credentials::truncate_chars(&reason, 300).0,
                    })),
                );
                // One countable line per think-only resend; the sampler's Display headline names the reason
                if kind == fuigo_sampler::SamplingErrorKind::EmptyResponse
                    && reason.contains("(reasoning_only)")
                {
                    fuigo_telemetry::unified_log::warn(
                        "shell.turn.think_only_resend",
                        Some(self.session_info.id.0.as_ref()),
                        Some(serde_json::json!({
                            "sampler_request_id": request_id.as_str(),
                            "line": format!(
                                "think-only resend attempt {}/{max_retries} reason=think_only",
                                attempt + 1
                            ),
                            "attempt": attempt + 1,
                            "max_attempts": max_retries,
                            "reason": "think_only",
                        })),
                    );
                }
                self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
                    crate::extensions::notification::RetryState::Retrying {
                        attempt,
                        max_retries,
                        reason,
                        error_type: Some(kind.as_str().to_string()),
                        upstream,
                        verdicts: None,
                        discard_emitted: false,
                        message_id: None,
                        stream_start_ms: None,
                    },
                ))
                .await;
            }
            SamplingEvent::Failed { request_id, error } => {
                // The stripped retry (if any) did not rescue the turn: nothing durable may come of it
                // A timeout-owned failure may drop only this request's strip and record its terminal metric; fully unowned failures remain stale
                self.drop_pending_image_strip(&request_id);
                if !request_owned {
                    self.turn_stream_drained.lock().remove(&request_id);
                    return;
                }
                // This arm only records telemetry
                // The terminal error fires through `submit_and_collect`'s Result branch
                // The turn loop's `handle_sampling_failure` decides whether to compact or show a friendly message
                fuigo_telemetry::unified_log::error(
                    "shell.turn.inference_failed",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "sampler_request_id": request_id.as_str(),
                        "kind": error.kind.as_str(),
                        "status_code": error.status_code,
                        "is_retryable": error.is_retryable,
                        "message": fuigo_telemetry::sent_credentials::truncate_chars(&error.message, 300).0,
                    })),
                );
                self.signals_handle()
                    .record_error_typed(error.kind.as_str());
                if let Some(ref ctx) = error.empty_response_context {
                    tracing::info!(
                        empty_response = true,
                        empty_reason = ctx.reason.as_str(),
                        had_reasoning = ctx.had_reasoning,
                        finish_reason = ctx.finish_reason_str(),
                        model = %ctx.model,
                        "sampler reported empty response (will retry if retryable)",
                    );
                }
                // Terminal failures must flush the same FIFO barrier as completions
                // This keeps preceding detector labels in the current turn even when no response is accepted
                let sender = self
                    .turn_stream_drained
                    .lock()
                    .remove(&request_id)
                    .flatten();
                if let Some(tx) = sender {
                    let _ = tx.send(());
                }
            }
            // ── Backend-hosted tool progress ─────────────────────
            // These tools are executed server-side by the agentic sampler
            // We emit ACP ToolCall/ToolCallUpdate so the pager can show progress (e.g., "Searching the web…")
            SamplingEvent::BackendToolCallStarted { call_id, name, .. } => {
                self.signals_handle().record_tool_call(&name);
                let (title, kind, raw_input) = backend_tool_display(&name);
                self.send_update(
                    acp::SessionUpdate::ToolCall(
                        acp::ToolCall::new(
                            acp::ToolCallId::new(Arc::from(call_id.as_str())),
                            title,
                        )
                        .kind(kind)
                        .status(acp::ToolCallStatus::InProgress)
                        .content(vec![])
                        .locations(vec![])
                        .raw_input(Some(raw_input))
                        .meta(serde_json::json!({"backend": true}).as_object().cloned()),
                    ),
                    None,
                )
                .await;
                // P201: the row is visible output of this attempt, and it spins until its completion arrives. It is
                // registered once its `in_progress` update is queued, so a close can never be queued ahead of its row.
                self.unaccepted_output
                    .note_hosted_started(call_id.as_str(), &name);
            }
            SamplingEvent::BackendToolCallCompleted {
                call_id,
                name,
                result,
                ..
            } => {
                // Propagate the backend call's real success or failure: the payload's `status` decides the ACP terminal status
                // A backend-reported failure lands as `Failed`, reaching the headless `web_search_tool_result_error` branch
                let status = backend_tool_call_status(result.as_ref());
                if request_owned {
                    if status == acp::ToolCallStatus::Failed {
                        self.signals_handle().record_tool_failure(&name);
                    } else {
                        self.signals_handle().record_tool_success(&name);
                    }
                }
                self.unaccepted_output
                    .note_hosted_finished(call_id.as_str());
                let (title, _kind, _raw_input) = backend_tool_display(&name);
                self.send_update(
                    acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                        acp::ToolCallId::new(Arc::from(call_id.as_str())),
                        acp::ToolCallUpdateFields::new()
                            .status(Some(status))
                            .title(Some(title))
                            .raw_output(result),
                    )),
                    None,
                )
                .await;
            }
        }
    }
}

#[cfg(test)]
#[path = "sampling_events_tests.rs"]
mod tests;
