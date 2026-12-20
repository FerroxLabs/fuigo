//! Voice mode enable, toggle, and stop dispatchers.

use super::session::lifecycle::dispatch_new_session;
use crate::app::actions::Effect;
use crate::app::agent::AgentId;
use crate::app::app_view::{ActiveView, AppView, VoiceState, VoiceTarget};

/// End the dictation that a submit implies, promoting any live interim into the
/// bound prompt first.
///
/// The teardown differs by transport, and getting it wrong destroys words the
/// user has already spoken.
///
/// **Batch** delivers nothing until its upload finishes, so a hard reset here
/// sends the transcript to a session that no longer exists and it is dropped
/// with no toast. Both live states must therefore survive the submit:
/// `Recording` is stopped but kept, and `Stopping` -- the state the Enter
/// interception itself puts the user in, one keystroke before it tells them to
/// press Enter again -- is left exactly as it is. Either way the binding
/// outlives the submit and the words land in the box they were dictated into.
///
/// **Streaming** must still tear down. Its interim was merged into the
/// submission just above, and the server's trailing `speech_final` is a clean
/// re-transcription of the whole turn, so keeping the session would append a
/// second copy of what was just sent.
///
/// Anything that is not a live session (a queued cold start with nothing
/// captured yet) is cancelled outright: there is no recording to preserve.
pub(super) fn voice_stop_on_submit(app: &mut AppView) -> Option<String> {
    let interim = crate::voice::commit_interim_into_prompt(app);
    let batch = app.voice_config.stt_mode == fuigo_voice::SttMode::Batch;
    let live_batch_session = batch
        && matches!(
            app.voice_state,
            VoiceState::Recording { .. } | VoiceState::Stopping { .. }
        );
    if live_batch_session {
        // A no-op when already `Stopping`, which is the point: that session is
        // still owed a transcript and must keep its binding.
        app.voice_stop_keeping_final();
    } else {
        app.voice_reset();
    }
    interim
}

/// Merge interim into a payload captured before [`voice_stop_on_submit`].
pub(super) fn merge_prompt_with_voice_interim(existing: String, interim: Option<String>) -> String {
    match interim {
        Some(interim) => crate::voice::combine_prompt_with_voice_text(&existing, &interim),
        None => existing,
    }
}

/// The prompt box dictation should target for the current view.
/// That is a top-level row's peek reply when one is open, the new-agent dispatch input otherwise, or the active agent's prompt.
/// `None` off those views.
/// A non-top-level peek (subagent / roster, which can't accept a reply) maps to the dispatch box.
/// `enforce_voice_session_bound` then stops that session since a peek is open.
fn voice_target_for_view(app: &AppView) -> Option<VoiceTarget> {
    use crate::views::dashboard::DashboardRowId;
    match app.active_view {
        ActiveView::Agent(id) => Some(VoiceTarget::Agent(id)),
        ActiveView::AgentDashboard => {
            let dashboard = app.dashboard.as_ref();
            // The attached-agent popup hides the dispatch/peek inputs; don't bind dictation to a box the user can't see (no overlay, finals lost)
            if dashboard.is_some_and(|d| d.attached_agent.is_some()) {
                return None;
            }
            Some(
                match dashboard.and_then(|d| d.peek.as_ref()).map(|p| &p.row) {
                    Some(DashboardRowId::TopLevel(id)) => VoiceTarget::DashboardPeekReply(*id),
                    _ => VoiceTarget::DashboardDispatch,
                },
            )
        }
        _ => None,
    }
}

/// Tell the user voice is unavailable when a tier-restricted (free / X Basic) user tries to start it via the Ctrl+Space / F8 keybinding.
/// That keybinding bypasses the slash registry (`/voice` is instead hidden and blocked via the deny list).
/// Mirrors the slash-command notice: a Q&A modal on an agent screen ([`super::billing::open_restricted_command_upsell`]).
/// On the dashboard it is the feedback toast (no modal there).
/// Elsewhere (e.g. the welcome screen, which has no agent to host a modal) it is a silent no-op.
/// Never starts voice; always returns no effects.
fn open_voice_tier_upsell(app: &mut AppView) -> Vec<Effect> {
    let login_method = app.login_method_id.as_ref().map(|id| id.0.to_string());
    match app.active_view {
        ActiveView::Agent(id) => {
            if let Some(agent) = app.agents.get_mut(&id) {
                super::billing::open_restricted_command_upsell(agent, login_method);
            }
        }
        ActiveView::AgentDashboard => {
            if let Some(d) = app.dashboard.as_mut() {
                d.set_error_toast(&format!(
                    "/voice is not available for your account. Billing: {}",
                    super::billing::UPSELL_URL_UPGRADE
                ));
            }
        }
        _ => {}
    }
    vec![]
}

/// Enable session voice mode and start recording.
/// The start primitive reached by the toggle ([`dispatch_voice_toggle`], i.e. `/voice` / Ctrl+Space when idle) and the Ctrl+Space hold-to-talk press.
///
/// **Gated on the remote settings flag and the subscription tier.**
/// When voice isn't available (flag off, or a build without audio capture) this is a **silent no-op** with no toast.
/// Users who don't have the feature see nothing.
/// When voice IS available but the user is on a restricted tier (free / X Basic), it shows the unavailable notice instead of starting a session.
/// This is the enforcement point for the keybinding, which bypasses the slash registry (see [`open_voice_tier_upsell`]).
/// Otherwise dictation routes into a prompt box: the active agent's prompt, or the dashboard's dispatch (new-agent) input.
/// On the session-less welcome screen (first launch) a session is created first, so voice works from a cold start in one press.
/// That goes via the gated [`dispatch_new_session`], so auth and folder-trust are respected.
/// Any other view with no visible box (off-screen, or the dashboard behind a popup) is a silent no-op.
///
/// `from_hold` marks a Ctrl+Space hold-press start (`VoiceState::*::hold`).
/// The matching Ctrl+Space release (see [`dispatch_voice_stop`]) then ends *this* session and only this one.
/// `/voice` and the toggle pass `false` so a Ctrl+Space release can't stop them.
pub(super) fn dispatch_enable_voice_mode(app: &mut AppView, from_hold: bool) -> Vec<Effect> {
    // Remote-flag gate only. Silent when unavailable.
    if !app.voice_mode_enabled || !fuigo_voice::AUDIO_SUPPORTED {
        return vec![];
    }
    // Tier gate: free / X Basic personal users can't use voice (the server zero-limits these tiers)
    // The Ctrl+Space / F8 keybinding bypasses the slash registry, so this is the enforcement point for it
    // Show the unavailable notice instead of starting a doomed session (`/voice` itself is separately hidden via the deny list)
    // Lifted for `[voice].local_stt_url` (D4): that dictation never reaches the cloud, so the tier costs nothing
    if !app.speaker.enabled()
        && app.is_voice_tier_restricted()
        && app.voice_config.local_stt_url.is_none()
    {
        return open_voice_tier_upsell(app);
    }
    // The session-less welcome screen (first launch) has no prompt box, so create a session there, letting voice dictate into it from a cold start
    // That goes via the gated `dispatch_new_session`, so auth and folder-trust hold
    // `switch_to_agent` makes the new agent the active view, which the target lookup below then binds
    let mut effects = Vec::new();
    if matches!(app.active_view, ActiveView::Welcome) && app.session_startup_allowed() {
        effects = dispatch_new_session(app);
    }

    // Bind the dictation target at press time (the cold-start path defers capture to the event loop, where the view could have changed)
    // `None` means a view with no box (occluded dashboard, or a welcome the gate kept closed), so stay a silent no-op
    let Some(target) = voice_target_for_view(app) else {
        return effects;
    };

    if !app.voice_listening() {
        if let VoiceTarget::Agent(id) = target {
            let prompt = app
                .agents
                .get(&id)
                .and_then(|agent| agent.session.current_prompt_id.as_deref());
            app.speaker.recording_started(id, prompt);
        } else {
            app.speaker.interrupt();
        }
    }
    app.voice_ui_active = true;
    show_local_stt_notice_once(app, target);
    if app.voice_cmd_tx.is_some() {
        // Pipeline already up. Start a new recording now; if one is already live leave it (and its hold-ownership) untouched.
        // A press over an existing session doesn't take it over
        if !app.voice_listening() {
            app.voice_begin_recording(target, from_hold);
        }
    } else if !app.voice_state.pending_cold_start() {
        // Pipeline still spawning. Queue a cold-start, but only if one isn't already pending.
        // A second toggle/press must re-affirm the first start, not clobber its hold-ownership or its bound target
        // Hold-ownership decides whether a Ctrl+Space release cancels the start
        // The event loop opens the mic once the pipeline is live
        app.voice_state = VoiceState::ColdStart {
            hold: from_hold,
            target,
            submit_snapshot: app.voice_submit_snapshot(target),
        };
    }
    effects
}

/// D4: once per process, on first use, say where `[voice].local_stt_url` dictation goes.
/// A toast is one line, so the full text goes to the target's scrollback, as voice hints do.
fn show_local_stt_notice_once(app: &mut AppView, target: VoiceTarget) {
    static SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(url) = app.voice_config.local_stt_url.clone() else {
        return;
    };
    if SHOWN.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    app.show_toast(&format!("Voice: dictation goes to {url} on this machine."));
    if let VoiceTarget::Agent(id) | VoiceTarget::DashboardPeekReply(id) = target
        && let Some(agent) = app.agents.get_mut(&id)
    {
        agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::system(format!(
                "Dictation is going to {url} on this machine. Any local program listening \
                 there receives your audio. Its text waits for Enter, also in voice mode."
            )));
    }
}

/// Toggle mic capture: `Ctrl+Space`, Esc (while listening), the recording-row `[stop]`, and `Ctrl+Space` on terminals without key-release events.
/// While recording this stops; otherwise it starts, enabling voice mode and spawning the pipeline if needed, exactly like `/voice`.
/// Running `/voice` first is not required.
pub(super) fn dispatch_voice_toggle(app: &mut AppView) -> Vec<Effect> {
    if app.voice_listening() {
        // Stop always succeeds, even if the remote flag or `/voice` mode flipped mid-recording
        app.voice_stop_keeping_final();
        return vec![];
    }
    // Not recording: start. Mirrors `/voice` so the banner appears with one keypress (enables voice mode and spawns the pipeline if it isn't up yet).
    // Not a hold, so a stray Ctrl+Space release won't cancel a queued cold-start.
    dispatch_enable_voice_mode(app, /* from_hold */ false)
}

/// Ctrl+Space hold-to-talk key release: end the session a Ctrl+Space hold started.
/// That cancels a cold-start the hold queued (so a quick tap captures nothing) or stops a live hold recording.
/// A `/voice` / toggle session is left untouched, so a Ctrl+Space release can neither cancel its queued start nor stop its recording.
pub(super) fn dispatch_voice_stop(app: &mut AppView) -> Vec<Effect> {
    app.voice_hold_release();
    vec![]
}

pub(super) fn dispatch_voice_slash(app: &mut AppView, talk: bool) -> Vec<Effect> {
    if talk {
        dispatch_voice_talk(app, fuigo_shell::util::clipboard::is_remote_session());
        vec![]
    } else {
        app.disable_voice_talk();
        dispatch_voice_toggle(app)
    }
}

pub(in crate::app::dispatch) fn dispatch_voice_talk(app: &mut AppView, remote: bool) {
    if app.speaker.enabled() || app.speaker.checking() {
        app.disable_voice_talk();
        app.show_toast("Voice mode off.");
    } else if !app.voice_can_start_pipeline() {
        app.show_toast("Voice mode is unavailable.");
    } else if remote {
        app.show_toast("Voice mode needs local audio.");
    } else if let Some(auth) = app.voice_auth.clone() {
        if let Err(message) = app.speaker.check(&app.voice_config, auth) {
            app.show_toast(&message);
        }
    } else {
        app.show_toast(crate::voice::speak::NEEDS_KEY);
    }
}

pub(crate) fn submit_voice_turn(app: &mut AppView, id: AgentId) {
    let text = app.agents[&id].prompt.text().to_owned();
    let effects = super::prompt::dispatch_send_prompt_inner(
        app,
        fuigo_shell::extensions::prompt_meta::PromptText::dictated(text),
        true,
        false,
    );
    app.pending_effects.extend(effects);
}
