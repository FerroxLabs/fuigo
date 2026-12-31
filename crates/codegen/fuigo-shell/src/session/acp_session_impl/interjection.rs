//! Mid-turn interjection handling for `SessionActor`: buffer type, formatting, broadcast, and drain.
//! Also hosts `inject_synthetic_user_message`, the shared synthetic-user-message injector the permission-panel followup path reuses.

use super::*;

// The shared queue handles ordering. Shell entries also carry in-memory Task receipts across retries.
#[allow(unused_imports)]
pub(crate) use fuigo_interjection_core::{
    INTERRUPT_NOTE, InterjectionAuthority, format_interjection, format_parent_agent_interjection,
    format_peer_interjection, frame_user_turn,
};

/// Keep the dispatch id and outcome with each slash position across restoration and fallback.
pub(super) type SkillDispatches = std::collections::BTreeMap<usize, SkillDispatch>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SkillDispatch {
    pub id: String,
    pub result: Option<String>,
    pub outcome: Option<ToolLoop>,
}

#[derive(Default)]
pub(crate) struct PendingInterjection {
    pub text: crate::extensions::prompt_meta::PromptText,
    pub attachments: Vec<acp::ImageContent>,
    pub authority: InterjectionAuthority,
    pub(super) dispatches: SkillDispatches,
    pub(super) stopped_row: Option<Box<InputItem>>,
}

pub(crate) type InterjectionBuffer = fuigo_interjection_core::EventQueue<PendingInterjection>;

/// Prompt-id prefix for interjections that missed their turn and were converted into standalone prompt turns.
/// They arrived while the session was idle, or after the running turn's final drain.
/// The prefix keeps the turn's user echo persist-only.
/// Every pane already rendered the text from the `fuigo/session/interjection` broadcast, so a live echo would duplicate it.
pub(crate) const INTERJECT_FALLBACK_PROMPT_PREFIX: &str = "interject-fallback-";

pub(crate) fn is_interject_fallback(prompt_id: &str) -> bool {
    prompt_id.starts_with(INTERJECT_FALLBACK_PROMPT_PREFIX)
}

impl SessionActor {
    pub(super) fn buffer_interjection(&self, entry: PendingInterjection) {
        if matches!(entry.authority, InterjectionAuthority::User)
            && let Some(screen) = &self.screen
        {
            screen.correct();
        }
        self.pending_interjections.push(entry);
    }

    /// Convert a stranded interjection into a queued prompt turn.
    ///
    /// An interjection is only merged into a *running* turn (`drain_pending_interjections`).
    /// One that arrives while the session is idle, or lands after the running turn's final drain, would sit in `pending_interjections` forever.
    /// The user's message would be silently lost (the pager already rendered it and said "Interjection sent").
    /// Queue it as its own prompt turn instead; the caller kicks `maybe_start_running_task`.
    ///
    /// `front` puts the converted turn ahead of already-queued prompts: the user asked for "now", queued rows asked for "later".
    /// Front placement is re-validated under the state lock, because the caller's "no turn running" check ran unlocked.
    /// A concurrent promotion (MCP-init release, plan-approval resume) may have pinned a running prompt at the front in the meantime.
    /// Displacing it would desync `handle_completion`'s front pop, so in that case the item lands right behind the running front.
    /// `authority` decides whose words these are. A stranded entry that came
    /// from the owning parent agent must be re-queued as
    /// `PromptOrigin::ParentAgentMessage`, never as a genuine user prompt:
    /// `InputAuthority::ModelAuthoredUntrusted` is the boundary that keeps a
    /// parent agent out of the human slash/workflow resolver, out of prompt
    /// history, and out of the "the user re-engaged" task-wake gate.
    pub(super) async fn queue_interjection_fallback_prompt(
        &self,
        entry: PendingInterjection,
        front: bool,
    ) {
        let Some(item) = self.interjection_fallback_item(entry, front) else {
            return;
        };
        let mut state = self.state.lock().await;
        if front {
            // Never displace the running front.
            let insert_at = usize::from(matches!(
                (state.pending_inputs.front(), state.running_prompt_id()),
                (Some(front_item), Some(running)) if front_item.prompt_id == running
            ));
            state.pending_inputs.insert(insert_at, item);
        } else {
            state.pending_inputs.push_back(item);
        }
        tracing::info!("Converted stranded interjection into a queued prompt turn");
    }

    fn interjection_fallback_item(
        &self,
        entry: PendingInterjection,
        front: bool,
    ) -> Option<InputItem> {
        let PendingInterjection {
            text,
            attachments: images,
            authority,
            dispatches,
            stopped_row,
        } = entry;
        if let Some(mut item) = stopped_row {
            item.input_origin.dispatches = dispatches;
            return Some(*item);
        }
        let prompt_id = match &authority {
            InterjectionAuthority::Peer { message_id, from } if is_machine_peer(from) => {
                format!("peer-message-{message_id}")
            }
            _ => format!("{INTERJECT_FALLBACK_PROMPT_PREFIX}{}", uuid::Uuid::now_v7()),
        };
        let mut prompt_blocks = vec![text.into_block(None)];
        prompt_blocks.extend(images.into_iter().map(acp::ContentBlock::Image));
        // Respect an active plan mode: the interjection was aimed at a turn that ran under it, so its fallback turn must not escape the gate
        let prompt_mode = if self.plan_mode.lock().is_active() {
            crate::session::plan_mode::PromptMode::Plan
        } else {
            crate::session::plan_mode::PromptMode::Agent
        };
        let (respond_to, _) = tokio::sync::oneshot::channel();
        let mut input_origin = match authority {
            InterjectionAuthority::User => InputOrigin::new(super::super::PromptOrigin::User),
            InterjectionAuthority::ParentAgent {
                message_id,
                sender_session_id,
            } => {
                // The message's origin was recorded under its own row's id; this turn runs under the new one.
                let scopes = &self.tool_context.prompt_scope;
                let row_id = super::parent_message::parent_message_prompt_id(&message_id);
                let origin = scopes.take_internal_origin(&row_id).flatten();
                scopes.set_internal_origin(&prompt_id, origin);
                InputOrigin::new(super::super::PromptOrigin::ParentAgentMessage {
                    message_id,
                    sender_session_id,
                })
            }
            // S1.5: a stranded peer entry comes back as a peer prompt, never as a user prompt.
            InterjectionAuthority::Peer { message_id, from } => {
                // The stranded message is tracked again so it is rechecked when this row runs as its own turn; if admission
                // never saw it, it stays untracked and the recheck refuses it.
                let key = (from.clone(), message_id.clone());
                self.peer_admission.retrack_stranded(&key);
                if is_machine_peer(&from)
                    && self
                        .peer_admission
                        .check_remote_queue_commit(
                            &key,
                            crate::session::peer_admission::now_mono(),
                            &self.peer_live(),
                        )
                        .is_err()
                {
                    return None;
                }
                InputOrigin::new(super::super::PromptOrigin::PeerMessage { message_id, from })
            }
        };
        input_origin.dispatches = dispatches;
        let is_peer_fallback = input_origin.as_prompt_origin().is_peer();
        // A real user message (this skips queue_input) invalidates the in-flight
        // recap now; `queue_input` gates the same call on human intent, so a
        // parent agent's fallback must not cancel side calls either.
        if input_origin.policy().authority.is_human_intent() {
            self.invalidate_side_calls_for_new_prompt();
            // S5.6: same reset as `queue_input` (this path skips it).
            if crate::session::peer_message::peer_messaging_enabled() {
                self.peer_admission.human_prompt();
            }
        }
        Some(InputItem {
            prompt_id,
            prompt_blocks,
            prompt_mode,
            trace_gcs_config: None,
            artifact_tracker: None,
            client_identifier: None,
            screen_mode: None,
            // A peer entry is already wrapped; it must reach the model exactly as wrapped.
            verbatim: is_peer_fallback,
            json_schema: None,
            input_origin,
            task_wake_fallback: None,
            tool_overrides_update: None,
            respond_to,
            persist_ack: None,
            parsed_prompt_tx: None,
            initial_child_prompt_ready: None,
            queue_meta: None,
            queue_mutation_policy: QueueMutationPolicy::hidden(),
            // Send-now placement (see doc): a later real send-now must not leapfrog this fallback in `queue_input`'s FIFO scan
            send_now: front,
            traceparent: None,
        })
    }

    pub(super) async fn hold_stopped_interjections(&self, entries: Vec<PendingInterjection>) {
        if entries.is_empty() {
            return;
        }
        let mut state = self.state.lock().await;
        state.hook_block_hold = HookBlockHold::Stopped;
        for entry in entries.into_iter().rev() {
            if let Some(mut item) = entry.stopped_row {
                item.input_origin.dispatches = entry.dispatches;
                let reply = std::mem::replace(&mut item.respond_to, oneshot::channel().0);
                state.pending_inputs.push_front(*item);
                let _ = reply.send(Ok(PromptTurnOk {
                    left_out: Default::default(),
                    stop_reason: acp::StopReason::Cancelled,
                    total_tokens: 0,
                    turn_snapshot: None,
                    completion_kind: PromptCompletionKind::Cancelled {
                        category: None,
                        context: Some(crate::session::commands::CancellationContext {
                            reason: Some(crate::session::prompt_queue::STOPPED_PROMPT_KIND.into()),
                            ..Default::default()
                        }),
                    },
                    structured_output: None,
                    usage: None,
                    tool_overrides: None,
                }));
            }
        }
        self.broadcast_queue_changed(&state);
    }

    /// Convert interjections that missed their turn's final drain into queued prompt turns, front of the queue in original order.
    /// Returns the count.
    pub(super) async fn flush_stranded_interjections(&self) -> usize {
        let stranded = self.pending_interjections.drain_all();
        let count = stranded.len();
        // Reversed push_fronts keep entry 0 front-most.
        for entry in stranded.into_iter().rev() {
            self.queue_interjection_fallback_prompt(entry, true).await;
        }
        count
    }
    /// Normalize interjection images for injection (shared pipeline above); notices append to `wrapped` (TEXT side only).
    /// Returns the images to attach structurally.
    /// Sessions whose template rejects inline images instead transcribe normalized survivors into the text via the describe pipeline.
    /// Failing that, the images are dropped with a notice.
    async fn prepare_interjection_images(
        &self,
        wrapped: &mut String,
        images: Vec<acp::ImageContent>,
    ) -> Vec<acp::ImageContent> {
        if images.is_empty() {
            return images;
        }
        let is_cursor = self.is_cursor_harness();
        let (images, _) = self
            .normalize_images_with_notices(wrapped, images, is_cursor)
            .await;
        if !is_cursor {
            return images;
        }
        if !images.is_empty() {
            match self.transcribe_user_images(wrapped.clone(), &images).await {
                Ok(new_text) => *wrapped = new_text,
                Err(e) => {
                    tracing::warn!(?e, "interjection image processing failed; dropping images");
                    wrapped.push_str(
                        "\n\n[Note: the user attached image(s) to this message, but they could \
                         not be processed in this session and were dropped.]",
                    );
                }
            }
        }
        Vec::new()
    }

    /// Broadcast a mid-turn interjection to every attached client.
    /// The originator uses `id` to claim its optimistic prompt block; other clients render the notification normally.
    pub(super) fn broadcast_interjection(&self, text: &str, id: Option<&str>) {
        let mut payload = serde_json::json!({
            "sessionId": self.session_info.id.0.as_ref(),
            "text": text,
        });
        if let Some(id) = id {
            payload["interjectionId"] = serde_json::json!(id);
        }
        if let Ok(params) = serde_json::value::to_raw_value(&payload) {
            self.notifications
                .gateway
                .forward_fire_and_forget(acp::ExtNotification::new(
                    "fuigo/session/interjection",
                    params.into(),
                ));
        }
    }

    /// Persist and optionally notify the pager for a synthetic user message.
    async fn persist_synthetic_user_message(
        &self,
        text: &str,
        notify_pager: bool,
        images: &[acp::ImageContent],
    ) {
        let model_id = self.current_model_id().await;
        self.persist_synthetic_user_message_with_model(text, None, images, &model_id, false);

        // Notify pager (skipped for interjections; the pager has a local block)
        if notify_pager {
            let user_chunk_meta = serde_json::json!({ "modelId": model_id })
                .as_object()
                .cloned();
            self.send_update(
                acp::SessionUpdate::UserMessageChunk(
                    acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                        text.to_string(),
                    )))
                    .meta(user_chunk_meta),
                ),
                None,
            )
            .await;
        }
    }

    /// Persistence half of `persist_synthetic_user_message`, synchronous (model id
    /// pre-fetched) so the interjection drain can keep the batch submit and its
    /// persisted user chunks on the same side of any cancellation point.
    fn persist_synthetic_user_message_with_model(
        &self,
        text: &str,
        interjection_display_text: Option<&str>,
        images: &[acp::ImageContent],
        model_id: &str,
        machine_peer: bool,
    ) {
        let mut user_chunk_meta = serde_json::Map::new();
        user_chunk_meta.insert("modelId".into(), serde_json::json!(model_id));
        if machine_peer {
            user_chunk_meta.insert(
                crate::session::storage::AUTOMATIC_TURN_META_KEY.into(),
                serde_json::json!(true),
            );
        }
        let mut text_block = acp::TextContent::new(text.to_string());
        if let Some(display_text) = interjection_display_text {
            user_chunk_meta.insert(
                crate::session::storage::INTERJECTION_META_KEY.into(),
                serde_json::json!(true),
            );
            let mut text_meta = serde_json::Map::new();
            text_meta.insert("displayText".into(), serde_json::json!(display_text));
            text_block = text_block.meta(Some(text_meta));
        }
        let user_chunk_meta = Some(user_chunk_meta);

        // Persist to updates.jsonl: one UserMessageChunk per content block (text first, then any images; Image chunks already round-trip)
        let mut content_blocks = vec![acp::ContentBlock::Text(text_block)];
        content_blocks.extend(images.iter().cloned().map(acp::ContentBlock::Image));
        let notification_meta = self.build_notification_meta();
        for content_block in content_blocks {
            let update = acp::SessionUpdate::UserMessageChunk(
                acp::ContentChunk::new(content_block).meta(user_chunk_meta.clone()),
            );
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::Update(SessionUpdate::Acp(Box::new(
                    acp::SessionNotification::new(self.session_info.id.clone(), update)
                        .meta(notification_meta.clone().as_object().cloned()),
                ))));
        }
    }

    /// Inject a synthetic user message: persist, optionally notify pager, and push to the conversation as a standalone synthetic user message.
    pub(super) async fn inject_synthetic_user_message(
        &self,
        text: &str,
        item: ConversationItem,
        notify_pager: bool,
        images: &[acp::ImageContent],
    ) {
        self.persist_synthetic_user_message(text, notify_pager, images)
            .await;
        self.chat_state_handle.push_user_message(item);
    }

    /// Expand skill slash references in interjection text into the `<skill_information>` envelope (loaded and substituted SKILL.md bodies).
    ///
    /// Interjections bypass turn-start slash resolution (`slash_commands::resolve`).
    /// Without this, a queued `/skill` row force-sent mid-turn, or a typed `/skill` interjection, reaches the model as a bare, unexpanded slash command.
    /// Returns `None` when the text references no known skill.
    async fn interjection_skill_information(
        &self,
        text: &str,
    ) -> Option<slash_commands::PreparedSkills> {
        // Mirror turn-start gating (`parse_slash_prefix`): only a leading slash invokes skills
        // "don't run /commit yet" is steering text, not an invocation
        if !text.trim_start().starts_with('/') {
            return None;
        }
        let slash_skills = self.slash_skills_for_resolve().await;
        // Availability without `command_availability()`'s goal-reconciliation side effects; this runs mid-turn inside the drain
        let tool_names = self.registered_tool_names().await;
        let has_workflow_runs = !self.workflow_tracker().await.lock().list().is_empty();
        let availability = self.build_command_availability(&tool_names, has_workflow_runs);
        let parsed = slash_commands::parse_skill_references(text, &slash_skills, availability)?;
        // Deliberately lighter telemetry than turn start: no `skill.activated` span, `PluginUsed`, or `active_skill` stamp
        // Those attribute the turn, which this skill did not start
        // `SkillDispatched` still carries `plugin_source`, so dispatch counts stay complete
        for sk in &parsed {
            self.ship_guard.on_typed_skill(&sk.name, &sk.args);
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::SlashCommandUsed {
                command: sk.name.clone(),
                args_provided: !sk.args.is_empty(),
            });
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::SkillDispatched {
                skill_name: sk.name.clone(),
                plugin_source: sk.plugin_name.clone(),
                trigger: fuigo_telemetry::events::SkillTrigger::SlashCommand,
            });
        }
        slash_commands::build_skill_information_for_refs(
            &parsed,
            &slash_skills,
            &self.session_id_string(),
        )
        .await
    }

    /// Expand a skill slash reference in an owning parent agent's message, using
    /// the SAME narrow rule its own turn would have used
    /// (`InputAuthority::ModelAuthoredUntrusted`, `turn.rs`): only the single
    /// leading command, resolved against the child-visible catalog, and only
    /// when the child can actually load skill content.
    ///
    /// `interjection_skill_information` is the human rule — it scans the whole
    /// text with the full `build_command_availability` and no skill-loader gate.
    /// Running a parent's text through it would let a parent agent invoke
    /// skills its child was never advertised.
    ///
    /// `AuthorityResolution::StaticBuiltin` cannot reach here:
    /// `promote_parent_agent_messages` leaves a builtin row queued so it runs on
    /// its own turn, where `handle_turn_input` actually executes it. Returning
    /// `None` for one would inject the raw `/compact ...` text and drop the
    /// action.
    async fn parent_agent_skill_information(
        &self,
        text: &str,
    ) -> Option<slash_commands::PreparedSkills> {
        let prompt_blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(
            text.to_string(),
        ))];
        let crate::session::slash_authority::AuthorityResolution::ModelAuthoredSkillCandidate {
            command_name,
            args,
        } = crate::session::slash_authority::resolve(
            crate::session::InputAuthority::ModelAuthoredUntrusted,
            &prompt_blocks,
            slash_commands::BUILTIN_COMMANDS,
        )
        else {
            return None;
        };
        let command_name = command_name.to_string();
        let args = args.to_string();
        let slash_skills = self.slash_skills_for_resolve().await;
        let availability = self.command_availability_for_skill_projection().await;
        let bridge = self.tool_bridge_handle();
        let has_skill_loader = bridge
            .tool_for_kind(fuigo_tools::types::tool::ToolKind::Read)
            .await
            .is_some()
            || bridge
                .tool_for_kind(fuigo_tools::types::tool::ToolKind::Skill)
                .await
                .is_some();
        let Err(SlashCommandOutcome::InvokeSkill { skills, .. }) =
            slash_commands::resolve_model_authored_skill(
                prompt_blocks,
                &command_name,
                &args,
                &slash_skills,
                availability,
                has_skill_loader,
            )
        else {
            return None;
        };
        for sk in &skills {
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::SkillDispatched {
                skill_name: sk.name.clone(),
                plugin_source: sk.plugin_name.clone(),
                trigger: fuigo_telemetry::events::SkillTrigger::SlashCommand,
            });
        }
        slash_commands::build_skill_information_for_refs(
            &skills,
            &slash_skills,
            &self.session_id_string(),
        )
        .await
    }

    /// When follow-up behavior is Steer, promote held queue rows into interjections, then drain.
    /// Call after a tool batch, at loop top, and before the turn returns to the user.
    /// Returns `true` if any interjections were drained (caller may `continue` so the model sees them next).
    pub(super) async fn drain_interjections_at_safe_point(&self) -> Result<bool, ToolLoop> {
        // A message from the owning parent agent is not a human follow-up: it is
        // promoted unconditionally, because `follow_up_behavior` is the user's
        // preference about their own queue and defaults to Queue, which would
        // otherwise hold the parent's correction until turn end.
        self.promote_parent_agent_messages().await;
        // Queue (default) must not re-parse config on every tool, model, or turn-end drain
        // `follow_up_steer_enabled` is mtime-keyed on config.toml, so a live pager settings write is visible without restarting the shell agent
        // The pager is a separate process; an unchanged mtime is a cheap stat
        if crate::util::config::follow_up_steer_enabled().await {
            let has_held = {
                let state = self.state.lock().await;
                let running = state.running_prompt_id();
                // Only editable human rows are promotable; protected pins and queue-hidden fallbacks must not trigger steer promotion
                running.is_some()
                    && state.pending_inputs.iter().any(|item| {
                        item.is_queue_editable() && Some(item.prompt_id.as_str()) != running
                    })
            };
            if has_held {
                self.promote_queued_as_interjections().await;
            }
        }
        self.drain_pending_interjections().await
    }

    pub(super) async fn drain_pending_interjections(&self) -> Result<bool, ToolLoop> {
        // Manual drain (not `drain_formatted`): skill parsing needs the raw text
        // Parsed after wrapping, the envelope's closing `</user_query>` tag would pollute the trailing skill's args
        //
        // The guard owns the drained entries until the batch is submitted: every await below is a
        // point where a turn abort (send-now or cancel) can drop this future, and entries gone
        // from the buffer but never handed to chat state would be unrecoverable
        let mut guard = RestoreOnCancel {
            buffer: self.pending_interjections.clone(),
            entries: self.pending_interjections.drain_all(),
        };
        if guard.entries.is_empty() {
            return Ok(false);
        }

        let eligible = |entry: &PendingInterjection| match &entry.authority {
            InterjectionAuthority::Peer { message_id, from } if is_machine_peer(from) => {
                self.peer_admission.recheck_queued(
                    &(from.clone(), message_id.clone()),
                    crate::session::peer_admission::now_mono(),
                    &self.peer_live(),
                )
            }
            _ => true,
        };
        guard.entries.retain(&eligible);
        if guard.entries.is_empty() {
            return Ok(false);
        }
        // Remote content taken in without asking seals the turn's tools from here (no await since the recheck).
        if guard.entries.iter().any(|entry| {
            matches!(&entry.authority, InterjectionAuthority::Peer { message_id, from }
                if is_machine_peer(from)
                    && self
                        .peer_admission
                        .delivered_without_asking(&(from.clone(), message_id.clone())))
        }) {
            let defs = self
                .agent
                .borrow()
                .tool_bridge()
                .toolset()
                .tool_definitions();
            self.peer_admission.gate().seal_turn_tools(&defs);
        }
        let mut outcome = None;
        let mut prepared = Vec::with_capacity(guard.entries.len());
        for PendingInterjection {
            text,
            attachments,
            authority,
            dispatches,
            ..
        } in &mut guard.entries
        {
            // The sanitizer rewrites `[Image #N: <path>]` to `[Image #N]` before the text reaches the model
            // It covers legacy-client raw text AND text harvested from queued rows sent as interjections
            // Wrapping and truncation stay in the shared crate (`format_interjection`)
            // A peer entry is left byte-for-byte as the receive path wrapped it.
            let sanitized = if matches!(authority, InterjectionAuthority::Peer { .. }) {
                text.text.clone()
            } else {
                crate::session::placeholder_images::strip_paths_from_image_placeholders(
                    text.text.clone(),
                )
            };
            // An owning parent agent's message is model-authored and untrusted:
            // it keeps the narrow leading-command resolver and its own envelope,
            // never the human interjection note (see `InterjectionAuthority`).
            let (skill_information, mut wrapped) = match authority {
                InterjectionAuthority::User if text.is_literal() => {
                    (None, format_interjection(sanitized.clone()))
                }
                InterjectionAuthority::User => (
                    self.interjection_skill_information(&sanitized).await,
                    format_interjection(sanitized.clone()),
                ),
                InterjectionAuthority::ParentAgent { .. } => (
                    self.parent_agent_skill_information(&sanitized).await,
                    format_parent_agent_interjection(sanitized.clone()),
                ),
                // S1.2/S1.3: no skill scan and no slash resolution of any kind for peer text.
                InterjectionAuthority::Peer { .. } => {
                    (None, format_peer_interjection(sanitized.clone()))
                }
            };
            // The pipeline consumes a clone; the guard keeps the original attachments restorable
            let images = self
                .prepare_interjection_images(&mut wrapped, attachments.clone())
                .await;
            // Model-visible text: <skill_information> follows the wrapped <user_query>, the same order as turn-start prompt assembly
            // It is appended after the image pipeline so the template-specific transcription rewrite cannot mangle the envelope
            // The persisted user chunk stays envelope-only (no SKILL.md body); the typed text rides in `displayText` for replay
            let skill_information = self
                .dispatch_skill_forks(skill_information, dispatches, &mut outcome)
                .await;
            let model_text = match &skill_information {
                Some(skill_information) => {
                    tracing::info!("expanded skill references in mid-turn interjection");
                    format!("{wrapped}\n{skill_information}")
                }
                None => wrapped.clone(),
            };
            let mut item = match authority {
                InterjectionAuthority::User => ConversationItem::interjection(model_text),
                // Same class the message's own turn would have recorded
                // (`CompactionClass::ConversationalAgentAnchor`,
                // `AnalyticsClass::AgentMessage`).
                InterjectionAuthority::ParentAgent { .. } => {
                    ConversationItem::agent_message(model_text)
                }
                // S1.5: its own reason, never `AgentMessage` and never the user's interjection.
                InterjectionAuthority::Peer { .. } => ConversationItem::peer_message(model_text),
            };
            for img in &images {
                item.add_image(pick_user_image_url(img));
            }
            let machine_peer = matches!(authority,
                InterjectionAuthority::Peer { from, .. } if is_machine_peer(from));
            prepared.push((wrapped, sanitized, images, machine_peer, item));
        }
        // Last await before the submit; from here persistence is deliberately synchronous so no
        // cancellation point can separate the submitted batch from its persisted user chunks
        let model_id = self.current_model_id().await;
        let mut prepared = prepared.into_iter();
        let mut accepted = Vec::with_capacity(prepared.len());
        guard.entries.retain(|entry| {
            // One prepared row per entry; if one were missing, keep the entry rather than drop the user's input.
            let Some(item) = prepared.next() else {
                return true;
            };
            if eligible(entry) {
                accepted.push(item);
                true
            } else {
                false
            }
        });
        let prepared = accepted;
        if prepared.is_empty() {
            return outcome.map_or(Ok(false), Err);
        }
        let (persist_parts, chat_items): (Vec<_>, Vec<_>) = prepared
            .into_iter()
            .map(|(wrapped, typed, images, machine_peer, item)| {
                ((wrapped, typed, images, machine_peer), item)
            })
            .unzip();
        if self
            .chat_state_handle
            .try_push_user_messages_batch(chat_items)
            .is_err()
        {
            // The guard restores the entries so `flush_stranded_interjections` can still deliver them
            tracing::error!(
                session_id = %self.session_info.id.0,
                "interjection drain skipped: chat-state actor unavailable"
            );
            return outcome.map_or(Ok(false), Err);
        }
        // Persist only after the submit succeeded: on the failure/cancel paths the entries go back
        // to the buffer and the fallback-prompt turn persists them, so persisting here too would
        // duplicate the user chunks in updates.jsonl
        for (wrapped, typed, images, machine_peer) in persist_parts {
            self.persist_synthetic_user_message_with_model(
                &wrapped,
                Some(&typed),
                &images,
                &model_id,
                machine_peer,
            );
        }
        // A joined message never runs as its own turn, so its recorded origin is dropped here.
        for entry in &mut guard.entries {
            if let InterjectionAuthority::ParentAgent { message_id, .. } = &entry.authority {
                let row_id = super::parent_message::parent_message_prompt_id(message_id);
                self.tool_context.prompt_scope.take_internal_origin(&row_id);
            }
            if let Some(item) = entry.stopped_row.take() {
                self.broadcast_interjection(&entry.text.text, Some(&item.prompt_id));
                Self::respond_removed_prompt(item.respond_to);
            }
        }
        guard.defuse();
        if self.pending_interjections.is_empty()
            && let Some(screen) = &self.screen
        {
            screen.resume_after_correction();
        }
        tracing::info!("Injected mid-turn interjections as standalone synthetic user messages");
        outcome.map_or(Ok(true), Err)
    }
}

/// Cancel-safety guard for `drain_pending_interjections`: a turn abort drops the drain future at
/// one of its awaits (skill resolution, image pipeline, model-id fetch). Entries already drained
/// but not yet submitted to chat state would vanish — `flush_stranded_interjections` would find an
/// empty buffer with nothing to convert into fallback prompts. On drop, unsubmitted entries go
/// back to the front of the buffer, ahead of anything pushed since, keeping arrival order.
#[must_use]
struct RestoreOnCancel {
    buffer: InterjectionBuffer,
    entries: Vec<PendingInterjection>,
}

impl RestoreOnCancel {
    /// The batch was submitted; the entries are chat state's responsibility now.
    fn defuse(mut self) {
        self.entries.clear();
    }
}

impl Drop for RestoreOnCancel {
    fn drop(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        tracing::warn!(
            count = self.entries.len(),
            "interjection drain aborted before submit; restoring entries for a later drain or flush"
        );
        self.buffer.restore_front(std::mem::take(&mut self.entries));
    }
}

fn is_machine_peer(from: &str) -> bool {
    fuigo_peer::host::parse_remote_target(from).is_ok_and(|value| value.is_some())
}
