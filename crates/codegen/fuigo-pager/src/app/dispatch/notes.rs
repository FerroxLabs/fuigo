//! Feedback, remember-note, btw, and recap dispatchers.

use super::ctx::{NO_SESSION_NOTICE, with_active_agent};
use crate::app::actions::{Effect, FeedbackTraceChoice};
use crate::app::agent::AgentId;
use crate::app::agent_view::{AgentView, PromptInputMode};
use crate::app::app_view::{ActiveView, AppView};
use crate::scrollback::block::RenderBlock;
use crate::scrollback::blocks::{SessionEvent, ToolCallBlock};
use crate::views::question_view::{LocalQuestionKind, QuestionViewState};
use agent_client_protocol as acp;
use fuigo_tools::implementations::fuigo_build::ask_user_question::Question;
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic counter for correlating async rewrite responses with the modal that requested them.
/// It prevents stale results from populating a different note's review modal when the user closes and re-opens quickly.
static REWRITE_NONCE: AtomicU64 = AtomicU64::new(0);

fn next_rewrite_nonce() -> u64 {
    REWRITE_NONCE.fetch_add(1, Ordering::Relaxed)
}

pub(crate) use crate::views::question_view::FEEDBACK_QUESTION_LABEL;

/// Minimal mode cannot show a toast, so the notice goes to the transcript instead.
fn feedback_notice(app: &mut AppView, message: &str) {
    if app.screen_mode.is_minimal() {
        with_active_agent(app, |agent| {
            agent
                .scrollback
                .push_block(RenderBlock::system(message.to_string()));
        });
    } else {
        app.show_toast(message);
    }
}

/// Why the bare `/feedback` pane refuses to open, if anything blocks it.
fn feedback_pane_blocked(agent: &AgentView) -> Option<&'static str> {
    if agent.active_subagent.is_some() {
        // A fullscreen subagent view hides the prompt, so the pane would have nowhere to draw while still swallowing every key.
        Some("Close the subagent view before sending feedback")
    } else if agent.question_view.is_some() {
        Some("Finish answering the current question first")
    } else if !agent.no_input_overlay_pending()
        || agent.key_owner() != crate::app::agent_view::KeyOwner::Pane
    {
        // Two ways the pane cannot work here
        // A permission or plan approval holds the composer, even parked in the scrollback, so the pane would hand it the wrong draft on the way out
        // A viewer outranks every card for keys, so the box would be untypeable
        Some("Close or answer what's open before sending feedback")
    } else if agent.session.session_id.is_none() {
        Some(NO_SESSION_NOTICE)
    } else {
        None
    }
}

/// Open the freeform report pane.
/// Early exits drop `images`, whose owner cleans up the staged temp files.
pub(super) fn dispatch_open_feedback_pane(
    app: &mut AppView,
    prefill: Option<String>,
    mut images: crate::views::prompt_widget::FeedbackImages,
) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };

    let blocked = {
        let Some(agent) = app.agents.get(&id) else {
            return vec![];
        };
        feedback_pane_blocked(agent)
    };
    if let Some(message) = blocked {
        feedback_notice(app, message);
        return vec![];
    }

    // An individual coding-data opt-out does not suppress the offer: the card is how opted-out users switch sharing back on
    // ZDR/team locks have no self-serve path, so they still suppress it
    // Minimal mode never offers: its `/feedback <text>` path documents sends without a consent card
    let offer_trace = app.feedback_trace_offer()
        && app.coding_data_sharing_lock().is_none()
        && app.team_name.is_none()
        && !app.is_zdr
        && !app.screen_mode.is_minimal();
    let offer_reenables_sharing = app.coding_data_retention_opt_out;
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let question = Question {
        question: FEEDBACK_QUESTION_LABEL.to_string(),
        options: vec![],
        multi_select: Some(false),
        id: None,
    };
    let stashed = agent.prompt.stash();
    let mut state = QuestionViewState::new(
        format!("feedback-{}", uuid::Uuid::new_v4()),
        vec![question],
        stashed,
    )
    .with_local_kind(LocalQuestionKind::Feedback);
    state.feedback_offer_trace = offer_trace;
    state.feedback_offer_reenables_sharing = offer_reenables_sharing;
    let prefill_text = prefill.filter(|s| !s.is_empty());
    if let Some(text) = prefill_text.as_ref()
        && let Some(slot) = state.per_question_freeform.get_mut(0)
    {
        *slot = text.clone();
    }
    let freeform = state.activate_freeform_input();
    agent.prompt.set_text_preserving(&freeform);
    // Inline `/feedback` composed alongside pasted images: the prefill kept their `[Image #N]` placeholders as plain text
    // Rebind the drained records to them so the pane shows live, removable chips
    let image_count = images.len();
    agent.prompt.adopt_images(images.take());

    let session_id = agent.session.session_id.clone();
    let report = prefill_text.unwrap_or_default();
    crate::unified_log::info(
        "feedback.pane_open",
        session_id.as_ref().map(|s| s.0.as_ref()),
        Some(serde_json::json!({
            "prefill_chars": report.chars().count(),
            "prefill_images": image_count,
            "offer_trace": offer_trace,
            "screen_mode": app.screen_mode.meta_label(),
        })),
    );
    agent.question_view = Some(state);
    vec![]
}

/// How long the background trace upload may run before it is reported as failed; longer than the shell's own upload timeout so its error wins.
pub(crate) const FEEDBACK_TRACE_UPLOAD_TIMEOUT_MS: u64 = 150_000;

/// The `[telemetry] trace_upload = true` write the /feedback card's "Yes" collects.
pub(super) fn persist_trace_upload_consent() -> Effect {
    Effect::PersistSetting {
        key: "trace_upload",
        value: crate::settings::SettingValue::Bool(true),
        rollback_value: crate::settings::SettingValue::Bool(false),
    }
}

/// Enter remember mode: visual change to prompt bar (remember accent, `#` prefix).
/// No side effects: the user types a memory note and presses Enter to send.
pub(super) fn dispatch_enter_remember_mode(app: &mut AppView) -> Vec<Effect> {
    with_active_agent(app, |agent| {
        agent.prompt_input_mode = PromptInputMode::Remember;
        agent.prompt.set_text("");
    });
    vec![]
}

/// Close the trace-consent funnel opened by `FeedbackTraceCardShown`.
/// Every outcome of a shown card (answer, Esc, displacement) must log exactly once.
pub(crate) fn log_trace_consent_selected(reenables_sharing: bool, choice: FeedbackTraceChoice) {
    use fuigo_telemetry::events::{FeedbackTraceConsentChoice, FeedbackTraceConsentSelected};
    fuigo_telemetry::session_ctx::log_event(FeedbackTraceConsentSelected {
        choice: match choice {
            FeedbackTraceChoice::AlwaysUpload => FeedbackTraceConsentChoice::TurnOn,
            FeedbackTraceChoice::NeverAsk => FeedbackTraceConsentChoice::NeverAsk,
            FeedbackTraceChoice::NoUpload => FeedbackTraceConsentChoice::NoUpload,
        },
        reenables_sharing,
    });
}

/// The `feedback.send` unified log plus the POST effect for a committed report.
/// This is the single writer for both, shared with the displaced-card path.
pub(crate) fn feedback_send_effect(
    agent_id: AgentId,
    session_id: agent_client_protocol::SessionId,
    text: String,
    images: Vec<fuigo_shell::session::FeedbackImage>,
    trace: Option<FeedbackTraceChoice>,
    displaced: bool,
) -> Effect {
    let mut payload = serde_json::json!({
        "chars": text.chars().count(),
        "images": images.len(),
        "trace": match trace {
            Some(choice) => format!("{choice:?}"),
            None => "NotOffered".to_string(),
        },
    });
    if displaced {
        payload["displaced"] = serde_json::Value::Bool(true);
    }
    crate::unified_log::info("feedback.send", Some(session_id.0.as_ref()), Some(payload));
    Effect::SendFeedback {
        agent_id,
        session_id,
        feedback_text: text,
        images,
    }
}

/// Commit a report: encode images (with the dropped-attachment notice), close the consent funnel, and build the send effect.
/// The "no text and no surviving images means do not send" rule lives only here.
/// [`dispatch_send_feedback`] and the displaced-consent-card path in `acp_handler` both call this; `displaced` selects that path's user-facing copy.
pub(crate) fn commit_feedback(
    agent: &mut crate::app::agent_view::AgentView,
    coding_data_retention_opt_out: bool,
    id: AgentId,
    session_id: agent_client_protocol::SessionId,
    text: String,
    images: crate::views::prompt_widget::FeedbackImages,
    trace: Option<FeedbackTraceChoice>,
    displaced: bool,
) -> Option<Effect> {
    // Encode before the emptiness check: encoding can drop attachments, and a report left with no text and no images must not go out blank
    let (encoded_images, dropped) = encode_feedback_images(images);
    if let Some(notice) = dropped {
        agent.scrollback.push_block(RenderBlock::system(notice));
    }

    // A shown consent card closes its funnel exactly once, sent or not.
    if let Some(choice) = trace {
        log_trace_consent_selected(coding_data_retention_opt_out, choice);
    }

    let trimmed = text.trim().to_string();
    if trimmed.is_empty() && encoded_images.is_empty() {
        agent.scrollback.push_block(RenderBlock::system(
            if displaced {
                "/feedback cancelled because another question opened."
            } else {
                "Please provide feedback text."
            }
            .to_string(),
        ));
        return None;
    }

    // P152: the thanks waits for the send to succeed (`TaskResult::FeedbackComplete`, see [`FEEDBACK_THANKS`]); a report
    // that is refused (feedback disabled) or fails is reported once, with its reason, never thanked for first.
    if displaced {
        agent.scrollback.push_block(RenderBlock::system(
            "Another question interrupted /feedback. Your report will be sent without a trace."
                .to_string(),
        ));
    }

    Some(feedback_send_effect(
        id,
        session_id,
        trimmed,
        encoded_images,
        trace,
        displaced,
    ))
}

/// Shown once the shell confirms the report was sent (`TaskResult::FeedbackComplete`).
pub(crate) const FEEDBACK_THANKS: &str = "Thanks for the feedback! The Fuigo team is on it.";

/// The POST is a background effect; the thank-you follows its success (P152).
/// The composer is not cleared: the text arrives with the action, not from the prompt.
/// Early exits drop `images`, whose owner cleans up the staged temp files.
pub(super) fn dispatch_send_feedback(
    app: &mut AppView,
    text: String,
    images: crate::views::prompt_widget::FeedbackImages,
    trace: Option<FeedbackTraceChoice>,
) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let coding_data_retention_opt_out = app.coding_data_retention_opt_out;
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };

    agent.ephemeral_tip.clear_on_submit();

    let Some(session_id) = agent.session.session_id.clone() else {
        agent
            .scrollback
            .push_block(RenderBlock::system(NO_SESSION_NOTICE.to_string()));
        return vec![];
    };

    let Some(send) = commit_feedback(
        agent,
        coding_data_retention_opt_out,
        id,
        session_id.clone(),
        text,
        images,
        trace,
        false,
    ) else {
        // Nothing went out, so no trace-upload side effects either.
        return vec![];
    };

    let mut effects = vec![send];
    match trace {
        None | Some(FeedbackTraceChoice::NoUpload) => {}
        Some(FeedbackTraceChoice::NeverAsk) => {
            app.feedback_trace_choice_latched = true;
            effects.push(Effect::PersistSetting {
                key: "feedback_trace_card",
                value: crate::settings::SettingValue::Bool(false),
                rollback_value: crate::settings::SettingValue::Bool(false),
            });
        }
        Some(FeedbackTraceChoice::AlwaysUpload) => {
            app.feedback_trace_choice_latched = true;
            // The storage proxy rejects uploads while the account is opted out of coding-data sharing
            // An opted-out account flips sharing first and parks the upload on that write generation
            let mut park_seq = None;
            if app.coding_data_retention_opt_out {
                let (sharing, outcome) = super::status::set_coding_data_sharing_tracked(
                    app,
                    true,
                    fuigo_telemetry::events::CodingDataConsentSource::FeedbackTraceCard,
                );
                effects.extend(sharing);
                match outcome {
                    super::status::SharingWriteOutcome::Claimed(seq) => park_seq = Some(seq),
                    // Sharing is already on (the opt-out mirror was stale): nothing to wait on, upload now
                    super::status::SharingWriteOutcome::AlreadySet => {}
                    // The guard refused the opt-in this consent depends on: send the report alone
                    // No upload, no persisted consent, and no latch, since nothing happened
                    super::status::SharingWriteOutcome::Refused => {
                        app.feedback_trace_choice_latched = false;
                        return effects;
                    }
                }
            }
            match park_seq {
                // The consent persist also waits for the confirm
                // Written now, a failed opt-in would leave `trace_upload = true` on disk while the storage proxy keeps rejecting uploads
                Some(seq) => {
                    app.feedback_trace_upload_pending =
                        Some(crate::app::app_view::PendingFeedbackTraceUpload {
                            seq,
                            agent_id: id,
                            session_id,
                        });
                }
                None => {
                    effects.push(Effect::UploadFeedbackTrace {
                        agent_id: id,
                        session_id,
                    });
                    effects.push(persist_trace_upload_consent());
                }
            }
        }
    }
    effects
}

/// The `#` composer path. Nothing else records the note, so this records it.
pub(super) fn dispatch_send_remember_note(app: &mut AppView, text: String) -> Vec<Effect> {
    send_remember_note(app, text, true)
}

/// The `/remember <text>` path. `dispatch_send_prompt_inner` already recorded the typed command.
pub(super) fn dispatch_send_remember_note_from_command(
    app: &mut AppView,
    text: String,
) -> Vec<Effect> {
    send_remember_note(app, text, false)
}

fn encode_feedback_images(
    images: crate::views::prompt_widget::FeedbackImages,
) -> (Vec<fuigo_shell::session::FeedbackImage>, Option<String>) {
    use base64::Engine as _;
    use fuigo_shell::session::{
        MAX_FEEDBACK_IMAGE_BYTES, MAX_FEEDBACK_IMAGE_TOTAL_BYTES, MAX_FEEDBACK_IMAGES,
        feedback_image_extension,
    };

    let mut encoded = Vec::new();
    let mut over_count = 0usize;
    let mut unsupported = 0usize;
    let mut too_large = 0usize;
    let mut unreadable = 0usize;
    let mut total_bytes = 0usize;
    for image in images.as_slice() {
        let Some((bytes, mime_type)) = crate::prompt_images::load_for_send(image) else {
            unreadable += 1;
            continue;
        };
        if encoded.len() >= MAX_FEEDBACK_IMAGES {
            over_count += 1;
            continue;
        }
        if feedback_image_extension(&mime_type).is_none() {
            unsupported += 1;
            continue;
        }
        if bytes.len() > MAX_FEEDBACK_IMAGE_BYTES
            || total_bytes + bytes.len() > MAX_FEEDBACK_IMAGE_TOTAL_BYTES
        {
            too_large += 1;
            continue;
        }
        total_bytes += bytes.len();
        encoded.push(fuigo_shell::session::FeedbackImage {
            data: base64::engine::general_purpose::STANDARD.encode(&bytes),
            mime_type,
            file_name: image
                .source_path
                .as_deref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
        });
    }
    // Encoding is done with the records; dropping the owner deletes the staged temp files
    drop(images);

    let dropped = over_count + unsupported + too_large + unreadable;
    let notice = (dropped > 0).then(|| {
        const MIB: usize = 1024 * 1024;
        let mut reasons = Vec::new();
        if over_count > 0 {
            reasons.push(format!(
                "{over_count} over the {MAX_FEEDBACK_IMAGES}-image limit"
            ));
        }
        if unsupported > 0 {
            reasons.push(format!(
                "{unsupported} in a format feedback can't carry (PNG, JPEG, or GIF only)"
            ));
        }
        if too_large > 0 {
            reasons.push(format!(
                "{too_large} over the size limit ({} MB each, {} MB combined)",
                MAX_FEEDBACK_IMAGE_BYTES / MIB,
                MAX_FEEDBACK_IMAGE_TOTAL_BYTES / MIB,
            ));
        }
        if unreadable > 0 {
            reasons.push(format!("{unreadable} unreadable"));
        }
        let plural = if dropped == 1 { "" } else { "s" };
        format!(
            "Dropped {dropped} image{plural} from the feedback: {}.",
            reasons.join(", ")
        )
    });
    (encoded, notice)
}

/// A UX hint, never a gate: the shell said, in `AvailableCommandsUpdate.meta.memoryEnabled`, that this session has memory
/// off. The pager warns and carries on, because the cache can be stale in either direction (another client may have turned
/// memory on or off, or the first update may not have been seen). The shell decides at write time (`fuigo/memory/save_note`)
/// and its refusal is shown to the user.
pub(crate) fn memory_hint_says_off(agent: &AgentView) -> bool {
    agent.session.tracker.memory_enabled() == Some(false)
}

fn memory_hint_notice() -> String {
    "Memory looks turned off for this session (--no-memory or memory.enabled = false). The note will only be saved if the agent says memory is on."
        .to_string()
}

/// Send a raw remember note for LLM-powered rewriting via `fuigo/memory/rewrite`.
/// Clears remember mode and prompts the LLM to reformat the note with session context.
/// Falls back to direct `SaveMemoryNote` when no session is available.
fn send_remember_note(app: &mut AppView, text: String, record_in_history: bool) -> Vec<Effect> {
    use crate::views::modal::ActiveModal;

    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };

    agent.prompt_input_mode = PromptInputMode::Normal;
    agent.prompt.set_text("");
    agent.ephemeral_tip.clear_on_submit();

    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        agent.scrollback.push_block(RenderBlock::system(
            "Please provide a memory note.".to_string(),
        ));
        return vec![];
    }

    if memory_hint_says_off(agent) {
        agent
            .scrollback
            .push_block(RenderBlock::system(memory_hint_notice()));
    }

    agent.note_draft_consumed();
    if record_in_history {
        // The note is stored without the `#`; recall decodes a prefix back into its mode, which would turn `# Context` into a note
        agent.record_prompt_in_history(&trimmed);
    }

    let cwd = agent.session.cwd.clone();

    let Some(session_id) = agent.session.session_id.clone() else {
        // No session: open the modal with raw content only (no LLM rewrite)
        agent.active_modal = Some(ActiveModal::RememberNoteReview {
            raw_content: trimmed.clone(),
            enhanced_content: None, // No session, so no LLM rewrite and Tab is disabled
            showing_enhanced: false,
            scroll: 0,
            window: crate::views::modal_window::ModalWindowState::new(),
            cached_lines: None,
            cwd,
            agent_id: id,
            rewrite_nonce: Default::default(), // no rewrite in flight, nonce unused
        });
        return vec![];
    };

    // Open modal with raw content, LLM rewrite in flight.
    let nonce = next_rewrite_nonce();
    agent.active_modal = Some(ActiveModal::RememberNoteReview {
        raw_content: trimmed.clone(),
        enhanced_content: None,
        showing_enhanced: false,
        scroll: 0,
        window: crate::views::modal_window::ModalWindowState::new(),
        cached_lines: None,
        cwd: cwd.clone(),
        agent_id: id,
        rewrite_nonce: nonce,
    });

    let context_summary = extract_session_context(agent);

    vec![Effect::RewriteMemoryNote {
        agent_id: id,
        session_id,
        raw_text: trimmed,
        context_summary,
        nonce,
    }]
}

/// Save the currently displayed remember note from the review modal.
pub(super) fn dispatch_save_remember_note_from_modal(app: &mut AppView) -> Vec<Effect> {
    use crate::views::modal::ActiveModal;

    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };

    let (content, cwd) = if let Some(ActiveModal::RememberNoteReview {
        ref raw_content,
        ref enhanced_content,
        showing_enhanced,
        ref cwd,
        ..
    }) = agent.active_modal
    {
        let text = if showing_enhanced {
            enhanced_content.as_deref().unwrap_or(raw_content)
        } else {
            raw_content
        };
        (text.trim().to_string(), cwd.clone())
    } else {
        return vec![];
    };

    agent.active_modal = None;
    let Some(session_id) = agent.session.session_id.clone() else {
        agent.scrollback.push_block(RenderBlock::system(format!(
            "There is no session to save the note to, so it was not saved: {content}"
        )));
        return vec![];
    };
    agent
        .scrollback
        .push_block(RenderBlock::system("Saving memory note...".to_string()));

    vec![Effect::SaveMemoryNote {
        agent_id: id,
        session_id,
        text: content,
        cwd,
    }]
}

/// Extract session context for the LLM memory rewrite request.
///
/// Walks scrollback in reverse, collecting:
/// - Last 5 user prompts
/// - File paths from recent tool calls (Read, Edit, ListDir)
/// - CWD and git branch
fn extract_session_context(agent: &AgentView) -> String {
    let mut user_prompts: Vec<String> = Vec::new();
    let mut file_paths: Vec<String> = Vec::new();

    // Walk scrollback entries in reverse to collect recent context.
    let len = agent.scrollback.len();
    for i in (0..len).rev() {
        let Some(entry) = agent.scrollback.entry(i) else {
            continue;
        };
        match &entry.block {
            RenderBlock::UserPrompt(prompt) => {
                if user_prompts.len() < 5 {
                    let text = if prompt.text.len() > 200 {
                        let end = prompt
                            .text
                            .char_indices()
                            .map(|(i, _)| i)
                            .take_while(|&i| i <= 200)
                            .last()
                            .unwrap_or(0);
                        format!("{}...", &prompt.text[..end])
                    } else {
                        prompt.text.clone()
                    };
                    user_prompts.push(text);
                }
            }
            RenderBlock::ToolCall(tc) => {
                if file_paths.len() < 20 {
                    match tc {
                        ToolCallBlock::Read(b) => {
                            file_paths.push(b.path.clone());
                        }
                        ToolCallBlock::Edit(b) => {
                            file_paths.push(b.path.clone());
                        }
                        ToolCallBlock::ListDir(b) => {
                            file_paths.push(b.path.clone());
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if user_prompts.len() >= 5 && file_paths.len() >= 20 {
            break;
        }
    }

    let mut parts: Vec<String> = Vec::new();

    // CWD
    parts.push(format!("CWD: {}", agent.session.cwd.display()));

    // Git branch
    if let Some(ref branch) = agent.current_branch {
        parts.push(format!("Branch: {branch}"));
    }

    // Recent prompts (chronological order)
    if !user_prompts.is_empty() {
        user_prompts.reverse();
        parts.push("Recent prompts:".to_string());
        for p in &user_prompts {
            parts.push(format!("- {p}"));
        }
    }

    // Recent file paths (deduplicated, preserving first-seen order)
    if !file_paths.is_empty() {
        let mut seen = std::collections::HashSet::new();
        file_paths.retain(|p| seen.insert(p.clone()));
        parts.push("Recent files:".to_string());
        for p in &file_paths {
            parts.push(format!("- {p}"));
        }
    }

    parts.join("\n")
}

/// Send a /btw side question.
/// Bypasses the prompt queue, so it works even while the agent is mid-turn.
/// Fires an ACP ext method and shows a loading overlay.
pub(super) fn dispatch_send_btw(
    app: &mut AppView,
    question: String,
    mut images: Vec<crate::prompt_images::PastedImage>,
) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        drop_btw_images(app, &mut images);
        return vec![];
    };
    let minimal = app.screen_mode.is_minimal();
    let Some(agent) = app.agents.get_mut(&id) else {
        drop_btw_images(app, &mut images);
        return vec![];
    };
    start_side_question(agent, id, minimal, question, images)
}

/// A side question with no agent view to ask in: its images go, and the user is told.
fn drop_btw_images(app: &mut AppView, images: &mut Vec<crate::prompt_images::PastedImage>) {
    if !images.is_empty() {
        app.pending_image_notices.push(format!(
            "{NO_SESSION_NOTICE} (attached image(s) were not sent)"
        ));
        app.flush_image_notices_if_root();
    }
    crate::prompt_images::drain_and_cleanup(images);
}

/// Tell the user in the surface the mode has: a toast, or a transcript line in minimal mode (which renders no toasts).
fn notify_btw(agent: &mut crate::app::agent_view::AgentView, minimal: bool, message: &str) {
    if minimal {
        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::system(
                message.to_string(),
            ));
    } else {
        agent.show_toast(message);
    }
}

/// Start a side question on `agent`: paints the loading state and returns the `SendBtw` effect.
/// A tab with no session toasts and drops the images, as the typed path always did.
/// The drain of a question held during a load calls this too, so both paths share one wire shape.
pub(super) fn start_side_question(
    agent: &mut crate::app::agent_view::AgentView,
    id: AgentId,
    minimal: bool,
    question: String,
    mut images: Vec<crate::prompt_images::PastedImage>,
) -> Vec<Effect> {
    use crate::views::btw_overlay::{BtwOverlayState, BtwTab};

    if !minimal
        && (agent.btw_history_pending || agent.btw_history_retry || agent.session.loading_replay)
    {
        agent
            .session
            .enqueue_side_question(&question, images, Vec::new(), false);
        return vec![];
    }
    let (session_id, request_id, blocks) = {
        let Some(session_id) = agent.session.session_id.clone() else {
            let notice = if images.is_empty() {
                NO_SESSION_NOTICE.to_string()
            } else {
                format!("{NO_SESSION_NOTICE} (attached image(s) were not sent)")
            };
            notify_btw(agent, minimal, &notice);
            crate::prompt_images::drain_and_cleanup(&mut images);
            return vec![];
        };
        // Image-bearing side question: the same helper as the interjection path builds text and image
        // content blocks (orphan-placeholder recovery, allowlist, size cap). Text-only stays on the legacy wire.
        let blocks = if images.is_empty() {
            None
        } else {
            let (kept, omitted) = images_within_btw_cap(std::mem::take(&mut images));
            let mut blocks = crate::prompt_images::build_content_blocks_with_workspace(
                question.clone(),
                kept,
                Some(std::path::Path::new(&agent.session.cwd)),
            );
            if omitted > 0 {
                notify_btw(agent, minimal, &btw_image_omit_notice(omitted));
            }
            if omitted > 0
                && let Some(acp::ContentBlock::Text(text)) = blocks
                    .iter_mut()
                    .find(|block| matches!(block, acp::ContentBlock::Text(_)))
            {
                text.text.push_str("\n\n");
                text.text.push_str(&btw_image_omit_notice(omitted));
            }
            Some(blocks)
        };

        // Composer clearing belongs to the submit funnel: `dispatch_send_prompt_inner` clears it when `consume_input` is set
        // Draft-preserving callers (the palette, an edited queue row) keep theirs
        let request_id = if minimal {
            Some(crate::minimal_api::start_minimal_btw(
                agent,
                question.clone(),
            ))
        } else {
            let request_id = uuid::Uuid::new_v4();
            agent.btw_tabs.push(BtwTab {
                request_id: Some(request_id),
                state: BtwOverlayState::Loading {
                    question: question.clone(),
                },
                unread: false,
            });
            agent.show_btw_tab(agent.btw_tabs.len() - 1);
            // Keep the composer available while the new answer is in flight.
            agent.return_btw_focus_to_prompt();
            Some(request_id)
        };
        (session_id, request_id, blocks)
    };

    vec![Effect::SendBtw {
        agent_id: id,
        session_id,
        question,
        blocks,
        request_id,
    }]
}

/// Side-question payload cap. Matches the shell's per-request bound so one screenshot
/// under 50MB is never dropped; extra images past this total are omitted.
const BTW_IMAGE_AGGREGATE_CAP: usize = 50_000_000;

/// Keep attachments in order until the aggregate cap is hit; the rest are cleaned up and counted.
fn images_within_btw_cap(
    images: Vec<crate::prompt_images::PastedImage>,
) -> (Vec<crate::prompt_images::PastedImage>, usize) {
    let mut kept = Vec::new();
    let mut omitted = Vec::new();
    let mut total = 0usize;
    for image in images {
        let size = image.byte_len;
        if total.saturating_add(size) > BTW_IMAGE_AGGREGATE_CAP {
            tracing::warn!(
                bytes = size,
                total,
                cap = BTW_IMAGE_AGGREGATE_CAP,
                "skipping /btw image: aggregate payload cap"
            );
            omitted.push(image);
            continue;
        }
        total += size;
        kept.push(image);
    }
    let omitted_count = omitted.len();
    crate::prompt_images::drain_and_cleanup(&mut omitted);
    (kept, omitted_count)
}

fn btw_image_omit_notice(omitted: usize) -> String {
    format!("{omitted} attached image(s) were not included (over the 50MB side-question limit).")
}

/// Toast when a manual `/recap` produces no summary.
/// Empty sessions get a clear empty-state message; anything else (model failure, empty summary, etc.) keeps the generic failure toast.
pub(crate) fn recap_unavailable_toast(has_user_messages: bool) -> &'static str {
    if has_user_messages {
        "Couldn't generate recap"
    } else {
        "No messages yet"
    }
}

/// Whether scrollback already has a user prompt.
/// Scans entries rather than `turn_count` so it stays correct during `begin_batch`/`end_batch` session load.
/// There `push` defers `rebuild_turns`, so `turn_count` can stay 0 while replayed prompts are already present.
pub(crate) fn scrollback_has_user_messages(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    scrollback
        .iter_entries()
        .any(|(_, entry)| entry.block.is_user_prompt())
}

/// Request a session recap.
/// Bypasses the prompt queue, so it works even while the agent is mid-turn.
/// Fires the `fuigo/recap` ext method; the recap arrives asynchronously as a `SessionRecap` notification (rendered in scrollback).
///
/// `auto` is `false` for an explicit `/recap` and `true` for the automatic return-from-away recap.
/// The manual path clears the prompt and shows a toast when no session exists yet.
/// The auto path is best-effort and silently no-ops without an active session.
pub(super) fn dispatch_send_recap(app: &mut AppView, auto: bool) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };

    // The shell is authoritative (remote settings, config, env)
    // Skip client requests entirely when the feature is off so we never hit `fuigo/recap`
    if !app.session_recap_available {
        if !auto {
            agent.show_toast("Session recap is not enabled");
        }
        return vec![];
    }

    let Some(session_id) = agent.session.session_id.clone() else {
        if !auto {
            agent.show_toast(NO_SESSION_NOTICE);
        }
        return vec![];
    };

    if !auto {
        agent.prompt.set_text("");
        // Nothing to summarize yet: show a clear empty-state toast instead of a spinner that ends in "Couldn't generate recap"
        //
        // Skip the short-circuit while session replay is still loading (prompts may not have arrived yet)
        // Prefer an entry scan over `turn_count()` so mid-batch resume (deferred `rebuild_turns`) still sees history
        if !agent.session.loading_replay && !scrollback_has_user_messages(&agent.scrollback) {
            agent.show_toast(recap_unavailable_toast(false));
            return vec![];
        }
        // Show an immediate loading block with the animated "running" sidebar so the user has feedback that a recap is being generated
        // The `SessionRecap` handler fills this entry in and stops the animation
        // Reuse an existing in-flight loading block instead of stacking spinners when `/recap` is pressed repeatedly
        let already_loading = agent.pending_recap_entry.is_some_and(|eid| {
            agent
                .scrollback
                .get_by_id(eid)
                .is_some_and(|entry| entry.is_running)
        });
        if !already_loading {
            let entry_id =
                agent
                    .scrollback
                    .push(crate::scrollback::entry::ScrollbackEntry::running(
                        RenderBlock::session_event(SessionEvent::Recap {
                            summary: String::new(),
                            auto: false,
                        }),
                    ));
            agent.pending_recap_entry = Some(entry_id);
        }
    } else {
        // Retry backoff only: do not consume the away period on dispatch
        // The shell often no-ops auto recap until at least 3 min since the last main turn
        // mark_recap_shown runs when any SessionRecap arrives (auto or manual `/recap`)
        app.notification_service
            .focus_tracker
            .note_auto_recap_attempt();
    }

    vec![Effect::SendRecap { session_id, auto }]
}

// TaskResult handlers.

/// Confirmation for a saved note: the file the shell actually wrote (the workspace `MEMORY.md`, not the global one).
pub(super) fn memory_saved_message(path: &str) -> String {
    if path.is_empty() {
        return "Memory saved".to_owned();
    }
    format!("Memory saved to {}", crate::util::abbreviate_path(path))
}

pub(super) fn memory_save_failed_message(error: &str) -> String {
    format!("Memory note NOT saved: {error}")
}

pub(super) fn handle_memory_note_saved(
    app: &mut AppView,
    agent_id: AgentId,
    result: Result<String, String>,
) -> Vec<Effect> {
    if let Some(agent) = app.agents.get_mut(&agent_id) {
        match result {
            Ok(path) => {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(
                        memory_saved_message(&path),
                    ));
            }
            Err(error) => {
                agent
                    .scrollback
                    .push_block(crate::scrollback::block::RenderBlock::system(
                        memory_save_failed_message(&error),
                    ));
            }
        }
    }
    vec![]
}

pub(super) fn handle_btw_response(
    app: &mut AppView,
    agent_id: AgentId,
    result: Result<String, String>,
    request_id: Option<uuid::Uuid>,
) -> Vec<Effect> {
    use crate::views::btw_overlay::BtwOverlayState;

    let (Some(agent), Some(request_id)) = (app.agents.get_mut(&agent_id), request_id) else {
        return vec![];
    };
    let Some((index, tab)) = agent
        .btw_tabs
        .iter_mut()
        .enumerate()
        .find(|(_, tab)| tab.request_id == Some(request_id))
    else {
        crate::minimal_api::finish_minimal_btw(agent, request_id, result);
        return vec![];
    };
    let BtwOverlayState::Loading { question } = &tab.state else {
        return vec![];
    };
    let question = question.clone();
    let selected = index == agent.active_btw_tab;
    match result {
        Ok(response) => {
            tab.state = BtwOverlayState::done(question, response);
            tab.unread = !selected || app.active_view != ActiveView::Agent(agent_id);
        }
        Err(error) => {
            tab.state = BtwOverlayState::Error { question, error };
        }
    }
    if app.screen_mode.is_reader() && !agent.session.loading_replay {
        app.reader
            .get_or_insert_with(Default::default)
            .side_answer(&tab.state);
    }
    vec![]
}

/// Resume the one history snapshot for this session binding after either load path.
pub(crate) fn fetch_btw_history_after_load(
    agent: &mut crate::app::agent_view::AgentView,
) -> Option<Effect> {
    if agent.btw_history_loaded || agent.btw_history_pending {
        return None;
    }
    let session_id = agent.session.session_id.clone()?;
    agent.btw_history_pending = true;
    agent.btw_history_retry = false;
    Some(Effect::FetchBtwHistory {
        agent_id: agent.session.id,
        session_id,
        binding_epoch: agent.session_binding_epoch,
    })
}

pub(crate) fn release_held_btw_after_load(app: &mut AppView, agent_id: AgentId) -> Vec<Effect> {
    if app.reconnect_pending
        || !app.agents.get(&agent_id).is_some_and(|agent| {
            !agent.btw_history_pending
                && !agent.btw_history_retry
                && !agent.session.loading_replay
                && agent
                    .session
                    .pending_prompts
                    .iter()
                    .any(|row| row.kind == crate::app::agent::QueueEntryKind::SideQuestion)
        })
    {
        return vec![];
    }
    super::queue::maybe_drain_queue_and_note_peek(app, agent_id)
}

pub(super) fn handle_btw_history_loaded(
    app: &mut AppView,
    agent_id: AgentId,
    binding_epoch: u32,
    result: Result<crate::views::btw_overlay::BtwSavedHistory, String>,
) -> Vec<Effect> {
    use crate::views::btw_overlay::{BtwOverlayState, BtwTab};

    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    if agent.session_binding_epoch != binding_epoch || !agent.btw_history_pending {
        return vec![];
    }
    agent.btw_history_pending = false;
    // The bridge fails requests it lost BEFORE the status change reaches the app, so `reconnect_pending` can still be
    // false here. A lost-connection failure is not final: the next connection asks again and the held question waits.
    let connection_lost = result
        .as_ref()
        .is_err_and(|error| crate::acp::leader_bridge::is_transport_loss_error(error));
    agent.btw_history_loaded = result.is_ok() || !(app.reconnect_pending || connection_lost);
    agent.btw_history_retry = connection_lost;
    match result {
        Ok(history) => {
            let mut answers = history.answers;
            agent.btw_history_truncated = history.truncated.unwrap_or(false);
            if history.truncated.is_some() {
                answers.reverse();
            }
            let mut restored: Vec<BtwTab> = answers
                .into_iter()
                .map(|answer| BtwTab {
                    request_id: None,
                    state: BtwOverlayState::done(answer.question, answer.answer),
                    unread: false,
                })
                .collect();
            // An answer already shown live is also in the snapshot: each live tab absorbs one matching saved answer.
            // The saved question can carry an image-omission notice the live tab never showed.
            let same = |a: &BtwOverlayState, b: &BtwOverlayState| match (a, b) {
                (
                    BtwOverlayState::Done {
                        question: qa,
                        content: ca,
                        ..
                    },
                    BtwOverlayState::Done {
                        question: qb,
                        content: cb,
                        ..
                    },
                ) => {
                    // Whole questions; the saved one may only add the exact image-omission notice the live tab never showed.
                    let (qa, qb) = (qa.trim(), qb.trim());
                    // Whitespace of any length may sit before the notice; older files can hold more than one.
                    let is_notice = |s: &str| {
                        s.split_once(' ')
                            .and_then(|(n, _)| n.parse().ok())
                            .is_some_and(|n| s == btw_image_omit_notice(n))
                    };
                    let notice_only = qa.strip_prefix(qb).is_some_and(|rest| {
                        rest.is_empty()
                            || (rest.starts_with(char::is_whitespace)
                                && rest.trim_start().split("\n\n").all(is_notice))
                    });
                    notice_only && ca.text().trim() == cb.text().trim()
                }
                _ => false,
            };
            for live in &agent.btw_tabs {
                if let Some(at) = restored
                    .iter()
                    .position(|tab| same(&tab.state, &live.state))
                {
                    restored.remove(at);
                }
            }
            let added = restored.len();
            agent.active_btw_tab = if agent.btw_tabs.is_empty() {
                added.saturating_sub(1)
            } else {
                agent.active_btw_tab + added
            };
            agent.btw_tabs.splice(..0, restored);
        }
        Err(error) => tracing::debug!(%error, "could not restore /btw tabs"),
    }
    if connection_lost {
        return vec![];
    }
    release_held_btw_after_load(app, agent_id)
}
