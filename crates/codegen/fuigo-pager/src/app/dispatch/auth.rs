//! Login, logout, account switching, and auth-code submission dispatchers.

use super::ctx::{restore_auth_return_view, show_welcome};
use super::queue::{maybe_drain_queue, note_peek_page_flip};
use super::router::dispatch;
use super::session::lifecycle::{clear_startup_actions, drain_startup_actions};
use crate::app::actions::{Action, Effect};
use crate::app::agent::AgentId;
use crate::app::agent_view::AgentView;
use crate::app::app_view::{ActiveView, AppView, AuthMode, AuthState, CancelledSignIn, SignInKind};
use crate::scrollback::block::RenderBlock;
use crate::scrollback::blocks::SessionEvent;

// ---------------------------------------------------------------------------
// Auth dispatch
// ---------------------------------------------------------------------------

/// `/logout`: ask the shell to clear auth, then return to the login screen.
pub(super) fn dispatch_logout(app: &mut AppView) -> Vec<Effect> {
    supersede_subscription_sign_ins();
    let mut effects = stop_cancelled_sign_in(app);
    if signing_out_asks_flux() {
        app.show_toast(SIGNING_OUT_OF_FLUX);
    }
    effects.push(Effect::Logout);
    effects
}

/// Signing out: a subscription sign-in approved earlier may still be exchanging its code, whatever task started it, and
/// must not be saved from here on. (`SubscriptionStore` does this itself for a subscription sign-out and a new sign-in.)
fn supersede_subscription_sign_ins() {
    use fuigo_shell::auth::subscription::{SubscriptionProvider, default_store};
    if let Ok(store) = default_store() {
        for provider in SubscriptionProvider::available() {
            store.supersede_sign_ins(provider);
        }
    }
}

/// Remove a subscription's stored accounts.
pub(super) fn dispatch_sign_out_subscription(
    app: &mut AppView,
    provider: fuigo_shell::auth::subscription::SubscriptionProvider,
) -> Vec<Effect> {
    let mut effects = stop_cancelled_sign_in(app);
    effects.push(Effect::SubscriptionSignOut { provider });
    effects
}

/// Ensure `login_method_id` is populated from stored auth methods.
/// On the eager-auth path (cached token) `login_method_id` is never set, because the user skipped the login screen.
///
/// Does **not** invent `grok.com` when no interactive method is advertised (`preferred_method=api_key` with no key leaves `auth_methods` empty).
/// Callers already show "No login method available" when this leaves `login_method_id` unset.
pub(super) fn ensure_login_method(app: &mut AppView) {
    if app.login_method_id.is_some() {
        return;
    }
    let (label, method_id, start_mode) =
        crate::acp::find_interactive_login_method(&app.auth_methods);
    if let Some(id) = method_id {
        app.login_label = label;
        app.login_method_id = Some(id);
        app.auth_start_mode = match start_mode {
            crate::acp::AuthStartMode::Pending => AuthMode::Pending,
            crate::acp::AuthStartMode::Command => AuthMode::Command,
        };
    }
    // No interactive method: leave login_method_id unset (fail-closed).
}

/// Error when no interactive login method is available (empty auth_methods, e.g. `preferred_method=api_key` with no credentials).
/// When the list is empty, prefer the shell's `PREFERRED_API_KEY_UNAVAILABLE` copy.
fn no_login_method_error(app: &AppView) -> String {
    if app.auth_methods.is_empty() {
        fuigo_shell::agent::auth_method::PREFERRED_API_KEY_UNAVAILABLE.to_string()
    } else {
        "No login method available".to_string()
    }
}

/// Abort any in-flight Authenticate/SwitchAccount task *and* its URL poll (single-flight).
/// A new login must not stack device-code mints or let a stale poll steal the successor's URL.
/// No-op when not authenticating or when the abort handles have not been installed yet.
fn abort_prior_auth(app: &mut AppView) {
    if let AuthState::Authenticating {
        handle,
        request_seq,
        ..
    } = &mut app.auth_state
        && let Some(h) = handle.take()
    {
        tracing::debug!(
            request_seq,
            "aborting prior in-flight auth task for single-flight"
        );
        h.abort();
        if app.subscription_signin == SignInKind::Flux {
            crate::app::effects::flux_signin::SAVE_NOTICE.notify_one();
        }
    }
    if let Some((seq, h)) = app.auth_url_poll_handle.take() {
        tracing::debug!(
            request_seq = seq,
            "aborting prior auth URL poll for single-flight"
        );
        h.abort();
    }
}

/// W-TUI-77: stop the sign-in Esc left running, because the user starts another one or signs out.
/// The shell runs its own login itself, so it is told to stop that attempt too.
fn stop_cancelled_sign_in(app: &mut AppView) -> Vec<Effect> {
    let Some(left) = app.cancelled_sign_in.take() else {
        return vec![];
    };
    let (request_seq, provider) = (left.request_seq, left.provider);
    let abort = left.abort.clone();
    drop(left);
    match provider {
        SignInKind::Shell => return vec![Effect::CancelAuth { request_seq }],
        // Its port is its own (any free one): nothing to wait for, and nothing for the shell to cancel.
        SignInKind::Flux => {
            crate::app::effects::flux_signin::SAVE_NOTICE.notify_one();
            return vec![];
        }
        SignInKind::Subscription(_) => {}
    }
    // The callback port is fixed and comes free when a runtime worker drops the task: let that happen, briefly, or the
    // next sign-in can find the port taken
    let start = std::time::Instant::now();
    while !abort.is_finished() && start.elapsed() < std::time::Duration::from_millis(100) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    vec![]
}

/// Log out, then start a new login flow in a single sequential task.
pub(super) fn dispatch_switch_account(app: &mut AppView) -> Vec<Effect> {
    ensure_login_method(app);

    let Some(method_id) = app.login_method_id.clone() else {
        app.set_auth_state(AuthState::Pending {
            error: Some(no_login_method_error(app)),
        });
        return vec![];
    };

    supersede_subscription_sign_ins();
    abort_prior_auth(app);
    let mut effects = stop_cancelled_sign_in(app);

    let request_seq = app.next_auth_request_seq;
    app.next_auth_request_seq += 1;
    app.auth_code_input.reset();
    app.set_auth_state(AuthState::Authenticating {
        request_seq,
        handle: None,
        auth_url: None,
        mode: app.auth_start_mode,
    });

    effects.extend([
        Effect::SwitchAccount {
            request_seq,
            method_id,
            use_oauth: app.auth_use_oauth,
        },
        Effect::PollAuthUrl { request_seq },
    ]);
    effects
}

/// Scan the trailing run of session-event / system blocks for a [`SessionEvent::ReAuthRequired`] prompt.
/// Used by the `PromptResponse` handler to suppress the redundant "Turn failed" block after a 401.
/// The re-auth prompt is pushed by the `RetryState` handler, which runs first.
pub(super) fn scrollback_has_recent_reauth_prompt(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    trailing_session_events(scrollback).any(|(_, ev)| matches!(ev, SessionEvent::ReAuthRequired))
}

/// True if the trailing run of session/system blocks has a terminal context-overflow block ([`SessionEvent::ContextTooLarge`] or `CompactionFailed`).
/// Lets `PromptResponse` suppress the redundant `TurnFailed`, mirroring reauth.
pub(super) fn scrollback_has_recent_context_too_large(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    trailing_session_events(scrollback).any(|(_, ev)| {
        matches!(
            ev,
            SessionEvent::ContextTooLarge | SessionEvent::CompactionFailed { .. }
        )
    })
}

pub(crate) fn scrollback_has_recent_disk_full(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    trailing_session_events(scrollback).any(|(_, ev)| matches!(ev, SessionEvent::DiskFull))
}

/// True if the trailing run already has a dedicated terminal error banner that replaces `TurnFailed`.
/// `CompactionFailed` is deliberately excluded: it can appear mid-turn.
/// On the reconcile/viewer paths a stale one must not swallow the only banner an unrelated error gets.
pub(in crate::app) fn scrollback_has_recent_error_banner(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    trailing_session_events(scrollback).any(|(_, ev)| {
        matches!(
            ev,
            SessionEvent::ReAuthRequired
                | SessionEvent::ContextTooLarge
                | SessionEvent::DiskFull
                | SessionEvent::RequestFailed { .. }
        )
    })
}

/// True if the trailing run already has a formatted [`SessionEvent::RequestFailed`] banner.
/// Lets `PromptResponse` skip the redundant `TurnFailed`.
/// Deliberately does not match `RetryFailed`.
/// The special cases that keep it (legacy_auth, encrypted_content_mismatch) keep their pre-existing marker behavior.
pub(super) fn scrollback_has_recent_request_failed(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    trailing_session_events(scrollback)
        .any(|(_, ev)| matches!(ev, SessionEvent::RequestFailed { .. }))
}

/// The trailing run of session events, newest first: yields `(index, event)` for each session-event block at the tail of the scrollback.
/// It skips interleaved system messages and stops at the first substantive block.
/// Banners for the finishing turn live in this run; they were pushed just before its `PromptResponse` arrived.
pub(super) fn trailing_session_events(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> impl Iterator<Item = (usize, &SessionEvent)> {
    use crate::scrollback::block::RenderBlock;
    (0..scrollback.len())
        .rev()
        .map(|idx| (idx, scrollback.entry(idx).map(|e| &e.block)))
        .take_while(|(_, block)| {
            matches!(
                block,
                Some(RenderBlock::SessionEvent(_) | RenderBlock::System(_))
            )
        })
        .filter_map(|(idx, block)| match block {
            Some(RenderBlock::SessionEvent(ev)) => Some((idx, &ev.event)),
            _ => None,
        })
}

/// Strip the trailing run of auth-error blocks (the `ReAuthRequired` prompt plus any stale `RetryFailed` / `TurnFailed`) from an agent's scrollback.
/// Called after a successful mid-session re-auth so the prompt disappears once the user returns to the session.
/// Mirrors how the credit-limit upsell strips its stale blocks.
pub(super) fn strip_trailing_auth_error_blocks(agent: &mut AgentView) {
    let to_remove: Vec<usize> = trailing_session_events(&agent.scrollback)
        .filter(|(_, ev)| {
            matches!(
                ev,
                SessionEvent::ReAuthRequired
                    | SessionEvent::RequestFailed { .. }
                    | SessionEvent::RetryFailed { .. }
                    | SessionEvent::TurnFailed { .. }
            )
        })
        .map(|(idx, _)| idx)
        .collect();
    for idx in to_remove {
        agent.scrollback.remove_from(idx);
    }
}

/// Start an interactive login flow. Triggered by pressing 'l' on the welcome screen or by the `/login` slash command.
///
/// Only the welcome view renders the auth UI (the external auth provider's sign-in URL and status).
/// A mid-session invocation therefore stashes the caller's view in `auth_return_view` and switches to `Welcome` so the flow is visible.
/// The prior view is restored once auth completes or is cancelled.
pub(super) fn dispatch_login(app: &mut AppView) -> Vec<Effect> {
    ensure_login_method(app);
    let Some(method_id) = app.login_method_id.clone() else {
        app.set_auth_state(AuthState::Pending {
            error: Some(no_login_method_error(app)),
        });
        return vec![];
    };

    // Show the auth UI when triggered from inside a session
    // `show_welcome` resets ephemeral state here, covering the AuthComplete / cancel-login fallbacks too (`auth_return_view` is only ever set here)
    if !matches!(app.active_view, ActiveView::Welcome) {
        app.auth_return_view = Some(app.active_view);
        show_welcome(app);
    }

    abort_prior_auth(app);
    let mut effects = stop_cancelled_sign_in(app);

    let request_seq = app.next_auth_request_seq;
    app.next_auth_request_seq += 1;
    app.auth_code_input.reset();
    app.set_auth_state(AuthState::Authenticating {
        request_seq,
        handle: None,
        auth_url: None,
        mode: app.auth_start_mode,
    });

    effects.extend([
        Effect::Authenticate {
            request_seq,
            method_id,
            use_oauth: app.auth_use_oauth,
            force_interactive: true,
        },
        Effect::PollAuthUrl { request_seq },
    ]);
    effects
}

/// Cancel a login that was started from inside a session and restore the caller's view.
/// Only meaningful when `auth_return_view` is set (a mid-session `/login` or 401 re-auth prompt).
/// Aborts the in-flight auth task and tells the shell to cancel its device/loopback flow so a retry does not race a still-polling prior mint.
/// Bump the seq so a fresh login does not collide with a late `AuthComplete`/`AuthFailed`.
pub(super) fn dispatch_cancel_login(app: &mut AppView) -> Vec<Effect> {
    let Some(return_view) = app.auth_return_view.take() else {
        return vec![];
    };
    // Capture the attempt's request_seq before abort clears Authenticating, so the shell cancel is scoped to this attempt only
    // A delayed RPC must not cancel a fast re-login
    let cancel_seq = match &app.auth_state {
        AuthState::Authenticating { request_seq, .. } => Some(*request_seq),
        _ => None,
    };
    abort_prior_auth(app);
    app.next_auth_request_seq += 1;
    app.set_auth_state(AuthState::Done);
    app.picker_modal = false;
    app.picker_page = crate::app::pending_menu::PickerPage::Main;
    app.subscription_signin = SignInKind::Shell;
    app.auth_show_raw_url = false;
    app.auth_code_input.reset();
    restore_auth_return_view(app, return_view);
    // W-TUI-01: a Ctrl+N pressed on the sign-in screen must not fire at some later sign-in
    clear_startup_actions(app);
    // The user bailed out of re-auth: drop stashed prompts and strip the stale re-auth prompt from scrollback
    // This runs on all agents because the login may have been started from the dashboard
    // Clearing the stash alone is not enough
    // A leftover `ReAuthRequired` block would let a later `PromptResponse` re-detect it via `scrollback_has_recent_reauth_prompt`
    // The prompt would be re-stashed, and a subsequent unrelated login could silently resubmit it
    // Mirrors the strip in the `AuthComplete` path
    for agent in app.agents.values_mut() {
        agent.reauth_stashed_prompt = None;
        strip_trailing_auth_error_blocks(agent);
    }
    // Ask the shell to cancel its in-flight interactive auth (device poll / loopback wait)
    // Fire-and-forget: UI state is already restored
    match cancel_seq {
        Some(request_seq) => vec![Effect::CancelAuth { request_seq }],
        None => vec![],
    }
}

/// `/login`: open the sign-in picker, the same rows the first-run welcome screen shows.
///
/// Mid-session the caller's view is stashed (as for any login flow) and restored by
/// [`dispatch_cancel_picker`] or when a sign-in completes. Nothing is contacted.
pub(super) fn dispatch_open_sign_in_picker(app: &mut AppView) -> Vec<Effect> {
    abort_prior_auth(app);
    if !matches!(app.active_view, ActiveView::Welcome) {
        app.auth_return_view = Some(app.active_view);
        show_welcome(app);
    }
    app.refresh_sign_in_status();
    app.picker_modal = true;
    app.picker_page = crate::app::pending_menu::PickerPage::Main;
    app.subscription_signin = SignInKind::Shell;
    app.sign_in_notice = None;
    app.welcome_menu_index = None;
    app.welcome_prompt_focused = false;
    app.auth_code_input.reset();
    app.auth_show_raw_url = false;
    app.set_auth_state(AuthState::Pending { error: None });
    vec![]
}

/// Close the `/login` picker without changing anything and return to where the user was.
pub(super) fn dispatch_cancel_picker(app: &mut AppView) -> Vec<Effect> {
    if !app.picker_modal {
        return vec![];
    }
    abort_prior_auth(app);
    app.next_auth_request_seq += 1;
    app.picker_modal = false;
    app.picker_page = crate::app::pending_menu::PickerPage::Main;
    app.subscription_signin = SignInKind::Shell;
    app.auth_show_raw_url = false;
    app.auth_code_input.reset();
    app.set_auth_state(AuthState::Done);
    if let Some(return_view) = app.auth_return_view.take() {
        restore_auth_return_view(app, return_view);
        clear_startup_actions(app);
    }
    vec![]
}

/// Start the browser sign-in for a subscription.
pub(super) fn dispatch_sign_in_subscription(
    app: &mut AppView,
    provider: fuigo_shell::auth::subscription::SubscriptionProvider,
    account: Option<usize>,
) -> Vec<Effect> {
    if !matches!(app.active_view, ActiveView::Welcome) {
        app.auth_return_view = Some(app.active_view);
        show_welcome(app);
    }
    abort_prior_auth(app);
    let mut effects = stop_cancelled_sign_in(app);
    let request_seq = app.next_auth_request_seq;
    app.next_auth_request_seq += 1;
    app.auth_code_input.reset();
    app.sign_in_notice = None;
    app.subscription_signin = SignInKind::Subscription(provider);
    let plan = provider == fuigo_shell::auth::subscription::SubscriptionProvider::Plan;
    app.set_auth_state(AuthState::Authenticating {
        request_seq,
        handle: None,
        auth_url: None,
        mode: if plan {
            AuthMode::Command
        } else {
            AuthMode::Pending
        },
    });
    effects.push(Effect::SubscriptionSignIn {
        request_seq,
        provider,
        account,
    });
    if !plan {
        effects.push(Effect::PollSubscriptionUrl { request_seq });
    }
    effects
}

/// Esc during a sign-in: show the picker again. The attempt keeps waiting for the browser, so one the user approves
/// there is not lost (W-TUI-77); see [`stop_cancelled_sign_in`] for what ends it.
pub(super) fn dispatch_cancel_sign_in(app: &mut AppView) -> Vec<Effect> {
    if let AuthState::Authenticating {
        request_seq,
        handle,
        ..
    } = &mut app.auth_state
        && let Some(abort) = handle.take()
    {
        if app.subscription_signin == SignInKind::Flux {
            // Nothing is signed in yet (the first-run picker): an approval later has nothing to replace.
            let nothing_in_use = !app.picker_modal
                && matches!(
                    app.sign_in_status.flux,
                    fuigo_shell::auth::provider_status::FluxState::NotSet
                )
                && app.sign_in_status.subscriptions.is_empty();
            crate::app::effects::flux_signin::hide(*request_seq, nothing_in_use);
        } else {
            crate::app::effects::subscription_signin::hide(*request_seq);
        }
        app.cancelled_sign_in = Some(CancelledSignIn {
            request_seq: *request_seq,
            provider: app.subscription_signin,
            abort,
        });
    }
    // The URL poll only: the attempt itself was kept above
    abort_prior_auth(app);
    app.next_auth_request_seq += 1;
    app.subscription_signin = SignInKind::Shell;
    app.auth_show_raw_url = false;
    app.auth_code_input.reset();
    app.set_auth_state(AuthState::Pending { error: None });
    vec![]
}

/// A model chosen on the welcome "Pick a model:" page. The choice starts the session on that model
/// and its route. The user's own default is left alone unless "make my pick the default" was on.
pub(super) fn dispatch_pick_welcome_model(app: &mut AppView, index: usize) -> Vec<Effect> {
    let usable = app.models.usable_models();
    let Some(pick) = usable.get(index).cloned() else {
        return vec![];
    };
    let make_default = app.pick_make_default;
    app.pick_make_default = false;
    app.set_auth_state(AuthState::Done);
    app.picker_page = crate::app::pending_menu::PickerPage::Main;
    app.welcome_menu_index = None;
    app.welcome_prompt_focused = true;
    app.models.set_current(pick.id.clone(), None);
    let mut effects = Vec::new();
    if let Some(aid) = app.home_session_agent
        && let Some(agent) = app.agents.get_mut(&aid)
    {
        agent.session.models.set_current(pick.id.clone(), None);
        match agent.session.session_id.clone() {
            Some(session_id) => {
                agent.session.model_switch_pending = true;
                effects.push(Effect::SwitchModel {
                    agent_id: aid,
                    session_id,
                    model_id: pick.id.clone(),
                    effort: None,
                    prev_model_id: None,
                    source: "picker",
                    confirm_token: None,
                });
            }
            None => {
                agent.session.deferred_model_switch =
                    Some(crate::app::agent::DeferredModelSwitch {
                        model_id: pick.id.clone(),
                        effort: None,
                        prev_model_id: None,
                        source: "picker",
                    });
            }
        }
    }
    let route = if pick.badge.is_empty() {
        String::new()
    } else {
        format!(" ({})", pick.badge)
    };
    if make_default {
        effects.push(Effect::PersistPreferredModel {
            model_id: pick.id.clone(),
            reasoning_effort: None,
        });
        app.sign_in_notice = Some(format!(
            "Using {}{route}, saved as your default model. /model changes it.",
            pick.name
        ));
    } else {
        // A completed switch normally saves the model as the default; this one is for this session.
        app.session_only_model = Some(pick.id.clone());
        app.sign_in_notice = Some(format!(
            "Using {}{route} for this session. Your default model is unchanged; /model changes it.",
            pick.name
        ));
    }
    effects
}

/// A row of the provider-key page: say whether the key is usable and how to bind a model.
/// Third-party keys stay in the environment; Fuigo writes only the variable NAME (`/provider`).
pub(super) fn dispatch_provider_key_info(app: &mut AppView, id: &str) -> Vec<Effect> {
    use fuigo_shell::auth::provider_status::ConnectionId;
    let note = if id == "other" {
        "Other OpenAI-compatible endpoint: add a [model.<name>] with base_url and env_key to \
         ~/.fuigo/config.toml (docs/connect-a-model.md, Advanced). The key stays in your environment."
            .to_string()
    } else {
        app.sign_in_status
            .connections()
            .into_iter()
            .find(|c| matches!(c.id, ConnectionId::Key(k) if k == id))
            .map(|c| {
                if c.ready {
                    format!(
                        "{} is ready. Type /provider {id} <model-id> to route a model through it.",
                        c.name
                    )
                } else {
                    format!("{}: {}, then restart Fuigo.", c.name, c.state)
                }
            })
            .unwrap_or_else(|| format!("Unknown provider {id}."))
    };
    app.sign_in_notice = Some(note);
    vec![]
}

/// Open the API-key entry screen.
///
/// Unlike [`dispatch_login`] this starts no flow and contacts nothing: it just
/// puts the welcome screen into a state that draws a masked input box. There is
/// no provider to poll and no URL to wait for, so no `Effect` is returned and
/// `handle` stays `None`.
///
/// The `request_seq` is still allocated so a late `AuthComplete` or `AuthFailed`
/// from a previously abandoned interactive login cannot land on this attempt.
pub(super) fn dispatch_enter_api_key(app: &mut AppView) -> Vec<Effect> {
    if !matches!(app.active_view, ActiveView::Welcome) {
        app.auth_return_view = Some(app.active_view);
        show_welcome(app);
    }
    abort_prior_auth(app);
    let effects = stop_cancelled_sign_in(app);

    let request_seq = app.next_auth_request_seq;
    app.next_auth_request_seq += 1;
    app.auth_code_input.reset();
    app.set_auth_state(AuthState::Authenticating {
        request_seq,
        handle: None,
        auth_url: None,
        mode: AuthMode::ApiKey,
    });
    effects
}

/// Apply the Nth credential discovered in the environment.
///
/// The key is re-read here rather than carried in the action. `Action` and
/// `Effect` are both `#[derive(Debug)]`, so a secret held in a variant is one
/// stray `{:?}` away from a log file or a crash report; an index is inert.
///
/// Only `discover_appliable()` is consulted. That excludes every third-party
/// provider, because `fuigo/setApiKey` is provider-blind — it stores whatever
/// it is handed as *the* credential and it is then sent as the bearer to
/// `[endpoints].fuigo_api_base_url`. Applying an OpenAI key that way would
/// send an OpenAI secret to FluxRouter.
///
/// Matching on the variable NAME rather than a position means a variable
/// that disappeared between render and keypress simply yields nothing, rather
/// than applying whichever key slid into that slot.
pub(super) fn dispatch_use_detected_key(app: &mut AppView, env_var: String) -> Vec<Effect> {
    let found = fuigo_shell::agent::key_discovery::discover_appliable();
    let Some(discovered) = found.iter().find(|d| d.env_var == env_var) else {
        // The variable vanished between render and keypress. Do nothing rather
        // than fall back to a neighbouring row.
        return vec![];
    };
    let key = discovered.key().to_owned();
    // Reuse the manual path's state transition so there is one way to become
    // authenticated, then submit immediately instead of showing a paste box.
    let mut effects = dispatch_enter_api_key(app);
    effects.extend(dispatch_submit_api_key(app, key));
    effects
}

/// User submitted an API key.
///
/// An empty submission is ignored rather than sent: `fuigo/setApiKey` treats an
/// empty key as "clear the stored credential", which is the opposite of what
/// someone pressing Enter on a blank box wants.
pub(super) fn dispatch_submit_api_key(app: &mut AppView, key: String) -> Vec<Effect> {
    let request_seq = match &app.auth_state {
        AuthState::Authenticating { request_seq, .. } => *request_seq,
        _ => return vec![],
    };
    let key = key.trim().to_owned();
    if key.is_empty() {
        return vec![];
    }
    if app.subscription_signin == SignInKind::Flux {
        // The pasted key wins: the browser attempt stops, and a key it already minted is not saved.
        crate::app::effects::flux_signin::mark_pasted(request_seq);
        abort_prior_auth(app);
    }
    vec![Effect::SubmitApiKey {
        request_seq,
        key: crate::app::actions::SecretKey(key),
    }]
}

/// User submitted a manually-pasted auth token in loopback mode.
pub(super) fn dispatch_submit_auth_code(app: &mut AppView, code: String) -> Vec<Effect> {
    let request_seq = match &app.auth_state {
        AuthState::Authenticating { request_seq, .. } => *request_seq,
        _ => return vec![],
    };

    if matches!(app.subscription_signin, SignInKind::Subscription(_)) {
        return vec![Effect::SubscriptionCode {
            request_seq,
            code: crate::app::actions::SecretKey(code),
        }];
    }
    vec![Effect::SubmitAuthCode { request_seq, code }]
}

// TaskResult handlers.

/// W-TUI-77: the user approved, in the browser, a sign-in they had left with Esc. Still at the picker, it completes as
/// usual; the hidden subscription task did not authenticate the agent, so that happens here. Anywhere else they moved
/// on: a subscription is stored and reported, and nothing is switched, here or in the agent. The shell's own login has
/// already changed the shell's account by then, so its details are applied and the notice names the account.
fn finish_cancelled_sign_in(
    app: &mut AppView,
    left: CancelledSignIn,
    meta: Option<serde_json::Value>,
) -> Vec<Effect> {
    let (request_seq, provider) = (left.request_seq, left.provider);
    let label = match provider {
        SignInKind::Subscription(p) => p.label(),
        SignInKind::Shell | SignInKind::Flux => "your account",
    };
    let at_picker = matches!(app.auth_state, AuthState::Pending { .. })
        && app.picker_page != crate::app::pending_menu::PickerPage::PickModel;
    // A hidden Flux attempt only authenticates when nothing else was in use, and has done so already.
    if provider == SignInKind::Flux {
        let effects = if at_picker {
            app.subscription_signin = SignInKind::Flux;
            app.set_auth_state(AuthState::Authenticating {
                request_seq,
                handle: None,
                auth_url: None,
                mode: AuthMode::ApiKey,
            });
            handle_auth_complete(app, request_seq, meta)
        } else {
            app.refresh_sign_in_status();
            vec![]
        };
        app.sign_in_notice = Some("Signed in to Flux Router. Key saved on this machine.".into());
        show_notice_off_welcome(app);
        return effects;
    }
    let effects = if at_picker {
        app.subscription_signin = provider;
        app.set_auth_state(AuthState::Authenticating {
            request_seq,
            handle: None,
            auth_url: None,
            mode: AuthMode::Pending,
        });
        if provider != SignInKind::Shell {
            return vec![Effect::Authenticate {
                request_seq,
                method_id: agent_client_protocol::AuthMethodId::new(
                    fuigo_shell::agent::auth_method::FUIGO_API_KEY_METHOD_ID,
                ),
                use_oauth: false,
                force_interactive: false,
            }];
        }
        let effects = handle_auth_complete(app, request_seq, meta);
        app.sign_in_notice = Some(format!("Signed in to {label}."));
        effects
    } else if provider == SignInKind::Shell {
        apply_auth_meta_value(app, meta.as_ref());
        app.refresh_sign_in_status();
        let account = app.account_email.as_deref().unwrap_or(label);
        app.sign_in_notice = Some(format!(
            "Signed in to {account}, now the active account. Your current model is unchanged; /model changes it."
        ));
        if app.usage_visible {
            vec![Effect::FetchAppBilling { nonce: 0 }]
        } else {
            vec![]
        }
    } else {
        app.refresh_sign_in_status();
        app.sign_in_notice = Some(format!(
            "Signed in to {label}. Your current model is unchanged; /model changes it."
        ));
        vec![]
    };
    show_notice_off_welcome(app);
    show_plan_notice(app, provider);
    effects
}

fn show_plan_notice(app: &mut AppView, provider: SignInKind) {
    use fuigo_shell::auth::subscription::{PLAN_NOTICE, SubscriptionProvider, take_plan_notice};
    if provider != SignInKind::Subscription(SubscriptionProvider::Plan) || !take_plan_notice() {
        return;
    }
    if matches!(app.active_view, ActiveView::Agent(_) | ActiveView::Welcome) {
        let _ = super::status::dispatch_show_release_notes(
            app,
            "You're using your ChatGPT plan".into(),
            format!("{PLAN_NOTICE}\n\nGot it (Esc)"),
        );
    } else {
        app.show_toast(PLAN_NOTICE);
    }
}

/// The notice line is on the welcome screen only: anywhere else it is a toast.
fn show_notice_off_welcome(app: &mut AppView) {
    if !matches!(app.active_view, ActiveView::Welcome)
        && let Some(notice) = app.sign_in_notice.clone()
    {
        if app.screen_mode.is_minimal() {
            app.note_leader_notice(notice);
        } else {
            app.show_toast(&notice);
        }
    }
}

/// "Flux account ••••1234" (or "key ••••1234" off Flux Router's own API), from the key on disk.
fn flux_account(app: &mut AppView) -> String {
    use fuigo_shell::auth::provider_status::FluxState;
    app.refresh_sign_in_status();
    let masked = match &app.sign_in_status.flux {
        FluxState::Saved { masked } | FluxState::Env { masked, .. } => masked.clone(),
        FluxState::NotSet => String::new(),
    };
    let what = if app.sign_in_status.flux_operated {
        "Flux account"
    } else {
        "key"
    };
    format!("{what} {masked}").trim_end().to_string()
}

/// The Flux variable in the environment, if one is set: it outranks a saved key at every start.
fn flux_env_var() -> Option<&'static str> {
    fuigo_shell::agent::key_discovery::discover_appliable()
        .first()
        .map(|d| d.env_var)
}

/// Start the Flux Router browser sign-in. A hidden attempt still waiting for the browser is shown
/// again instead, so choosing Flux twice never mints two keys.
pub(super) fn dispatch_sign_in_flux(app: &mut AppView) -> Vec<Effect> {
    if !matches!(app.active_view, ActiveView::Welcome) {
        app.auth_return_view = Some(app.active_view);
        show_welcome(app);
    }
    abort_prior_auth(app);
    app.auth_code_input.reset();
    app.sign_in_notice = None;
    if let Some(left) = app
        .cancelled_sign_in
        .take_if(|left| left.provider == SignInKind::Flux && !left.abort.is_finished())
    {
        // Keep the attempt running: dropping `left` would abort it.
        let left = std::mem::ManuallyDrop::new(left);
        let request_seq = left.request_seq;
        crate::app::effects::flux_signin::unhide(request_seq);
        app.subscription_signin = SignInKind::Flux;
        app.set_auth_state(AuthState::Authenticating {
            request_seq,
            handle: Some(left.abort.clone()),
            auth_url: crate::app::effects::flux_signin::published_url(request_seq),
            mode: AuthMode::ApiKey,
        });
        return vec![];
    }
    let mut effects = stop_cancelled_sign_in(app);
    let request_seq = app.next_auth_request_seq;
    app.next_auth_request_seq += 1;
    app.subscription_signin = SignInKind::Flux;
    app.set_auth_state(AuthState::Authenticating {
        request_seq,
        handle: None,
        auth_url: None,
        mode: AuthMode::ApiKey,
    });
    effects.extend([
        Effect::FluxSignIn { request_seq },
        Effect::PollSubscriptionUrl { request_seq },
    ]);
    effects
}

/// Remove the saved Flux key (`/login`).
pub(super) fn dispatch_sign_out_flux(app: &mut AppView) -> Vec<Effect> {
    let mut effects = stop_cancelled_sign_in(app);
    if signing_out_asks_flux() {
        app.sign_in_notice = Some(SIGNING_OUT_OF_FLUX.to_string());
    }
    effects.push(Effect::FluxSignOut);
    effects
}

const SIGNING_OUT_OF_FLUX: &str = "Signing out of Flux Router\u{2026}";

/// A browser-minted key is revoked at Flux first, which can take a while: say so.
fn signing_out_asks_flux() -> bool {
    fuigo_dirs::resolve_fuigo_home()
        .is_some_and(|home| fuigo_shell::auth::flux_signin::has_browser_key(&home))
}

/// A key from the browser was saved but not applied: a credential was in use, or the agent could not
/// take it. The running session keeps what it has.
pub(super) fn handle_flux_stored(app: &mut AppView, request_seq: u64) -> Vec<Effect> {
    let mut notice = if let Some(left) = app
        .cancelled_sign_in
        .take_if(|left| left.request_seq == request_seq)
    {
        drop(left);
        app.refresh_sign_in_status();
        "Signed in to Flux Router. Key saved. Restart Fuigo to use it.".to_string()
    } else if matches!(&app.auth_state, AuthState::Authenticating { request_seq: seq, .. } if *seq == request_seq)
    {
        app.subscription_signin = SignInKind::Shell;
        app.auth_code_input.reset();
        app.set_auth_state(AuthState::Pending { error: None });
        format!(
            "Signed in to {}. Restart Fuigo to use it.",
            flux_account(app)
        )
    } else {
        return vec![];
    };
    crate::app::effects::flux_signin::reported(request_seq);
    if let Some(var) = flux_env_var() {
        notice.push_str(&format!(" {var} in your environment stays in use."));
    }
    app.sign_in_notice = Some(notice);
    show_notice_off_welcome(app);
    vec![]
}

/// The saved Flux key is gone (or could not be removed). The `/login` modal stays open.
pub(super) fn handle_flux_signed_out(app: &mut AppView, error: Option<String>) -> Vec<Effect> {
    app.refresh_sign_in_status();
    // Only a browser key is asked about at Flux, and it is still saved when that failed.
    let still_signed_in = error.is_some() && signing_out_asks_flux();
    let notice = match error {
        Some(e) => format!("Could not remove the saved key: {e}"),
        None if app.sign_in_status.flux_operated => format!(
            "Removed your Flux key from this machine. The key stays valid until you delete it on the Keys page ({}).",
            fuigo_shell::auth::flux_signin::FLUX_KEYS_PAGE
        ),
        None => "Removed the saved key from this machine.".to_string(),
    };
    show_signed_out_notice(app, notice);
    if still_signed_in {
        // The modal may have been closed while Flux was asked.
        show_notice_off_welcome(app);
    }
    vec![]
}

/// Flux answered the sign-out of a browser-minted key.
pub(super) fn handle_flux_revoked(
    app: &mut AppView,
    outcome: fuigo_shell::auth::flux_signin::SignedOut,
) {
    app.refresh_sign_in_status();
    show_signed_out_notice(app, outcome.message().to_string());
    // The modal may have been closed while Flux was asked.
    show_notice_off_welcome(app);
}

fn show_signed_out_notice(app: &mut AppView, mut notice: String) {
    if let Some(var) = flux_env_var() {
        notice.push_str(&format!(" {var} in your environment is still in use."));
    }
    app.sign_in_notice = Some(notice);
}

/// Apply the account details a completed login returned.
fn apply_auth_meta_value(app: &mut AppView, meta: Option<&serde_json::Value>) {
    if let Some(meta) = meta
        && let Ok(meta) = serde_json::from_value::<fuigo_shell::auth::AuthMeta>(meta.clone())
    {
        app.apply_auth_meta(&meta);
    }
}

pub(super) fn handle_auth_complete(
    app: &mut AppView,
    request_seq: u64,
    meta: Option<serde_json::Value>,
) -> Vec<Effect> {
    if let Some(left) = app
        .cancelled_sign_in
        .take_if(|left| left.request_seq == request_seq)
    {
        crate::app::effects::flux_signin::reported(request_seq);
        return finish_cancelled_sign_in(app, left, meta);
    }
    if let AuthState::Authenticating {
        request_seq: current_seq,
        ..
    } = &app.auth_state
        && *current_seq == request_seq
    {
        crate::app::effects::flux_signin::reported(request_seq);
        apply_auth_meta_value(app, meta.as_ref());

        app.set_auth_state(AuthState::Done);
        app.auth_show_raw_url = false;
        app.welcome_prompt_focused = !app.is_access_blocked();
        app.auth_code_input.reset();
        app.picker_modal = false;
        app.picker_page = crate::app::pending_menu::PickerPage::Main;
        app.refresh_sign_in_status();
        let sign_in = std::mem::take(&mut app.subscription_signin);
        if let SignInKind::Subscription(provider) = sign_in {
            let explicit = fuigo_shell::config::load_agent_config_disk_only()
                .ok()
                .and_then(|config| config.models.default);
            app.sign_in_notice = Some(app.sign_in_status.login_summary(
                provider,
                explicit.as_deref(),
                true,
                fuigo_shell::auth::subscription::take_signin_identity(provider).as_deref(),
                "Use /model to switch.",
            ));
        }

        // Mid-session re-auth (`/login` or a 401 prompt): restore the view the user was on instead of running the startup load-session flow
        // The session state lives in `app.agents`, independent of `active_view`, so it is preserved across the auth detour
        if let Some(return_view) = app.auth_return_view.take() {
            restore_auth_return_view(app, return_view);
            // Mid-session re-auth returns to the existing session, not the startup flow
            // Discard any deferred startup stash rather than leaving it to fire later
            // One example: an incidental `Ctrl+N` pressed during /login that the chokepoint deferred
            clear_startup_actions(app);
            // Re-auth succeeded: hide the now-stale re-auth prompt (and any trailing error blocks) so the user returns to a clean session
            // Mirrors how the credit-limit upsell strips its stale blocks
            // Auth is global, so handle every agent (the login may have been started from the dashboard, not the agent that 401'd)
            let mut retry_effects = Vec::new();
            let mut page_flips = Vec::new();
            for agent in app.agents.values_mut() {
                strip_trailing_auth_error_blocks(agent);
                // Auto-resubmit the prompt that failed on the expired login so the user doesn't have to retype it
                // The user couldn't have queued another prompt during the auth detour, so a plain front-enqueue and drain is safe
                if let Some(prompt) = agent.reauth_stashed_prompt.take() {
                    agent.scrollback.push_block(RenderBlock::system(
                        "Re-authenticated. Retrying\u{2026}".to_string(),
                    ));
                    agent.session.enqueue_in_flight_prompt_front(prompt);
                    let drain = maybe_drain_queue(agent, &mut app.pending_image_notices);
                    retry_effects.extend(drain.effects);
                    page_flips.push((agent.session.id, drain.page_flip_entry));
                }
            }
            for (id, page_flip_entry) in page_flips {
                note_peek_page_flip(app, id, page_flip_entry);
            }
            let mut effects = dispatch(Action::RequestBundleStatus, app);
            if app.usage_visible {
                effects.push(Effect::FetchAppBilling { nonce: 0 });
            }
            show_plan_notice(app, sign_in);
            effects.extend(retry_effects);
            return effects;
        }

        show_plan_notice(app, sign_in);
        // Request bundle status only; the shell auto-syncs after auth
        let mut effects = dispatch(Action::RequestBundleStatus, app);

        // Start auto-checking subscription if gated.
        // Check immediately (don't wait 5s) then schedule the timer.
        if !app.has_access() {
            app.paywall_check_started = Some(std::time::Instant::now());
            effects.push(Effect::CheckSubscription { verify: None });
            effects.push(Effect::SchedulePaywallCheck);
        }
        // Fetch billing so the welcome screen can show a credit warning.
        if app.usage_visible {
            effects.push(Effect::FetchAppBilling { nonce: 0 });
        }
        // Fetch changelog (mirrors startup path for interactive login).
        effects.push(Effect::FetchChangelog);

        // ZDR-blocked users stay on the welcome screen; discard any deferred startup (they cannot start a session)
        if app.is_zdr_blocked() {
            clear_startup_actions(app);
            return effects;
        }

        // Replay deferred session startup once both gates are open
        // Auth is now Done, so `session_startup_allowed()` here means "is trust also resolved?"
        // If trust is still Pending its question renders next and its answer drains instead
        // The trust handlers use the same predicate, so the deferred startup runs exactly once after whichever gate resolves last
        if app.session_startup_allowed() {
            effects.extend(drain_startup_actions(app));
        }
        return effects;
    }
    vec![]
}

pub(super) fn handle_auth_url_ready(
    app: &mut AppView,
    request_seq: u64,
    auth_url: Option<String>,
    external: bool,
    mode: Option<String>,
) -> Vec<Effect> {
    if let AuthState::Authenticating {
        request_seq: current_seq,
        auth_url: current_url,
        mode: current_mode,
        ..
    } = &mut app.auth_state
        && *current_seq == request_seq
    {
        *current_url = auth_url;
        // The Flux screen stays the key screen: Enter always submits a pasted key.
        if app.subscription_signin == SignInKind::Flux {
            app.invalidate_welcome_input();
            return vec![];
        }
        // Prefer `mode`; fall back to `external` for older agents
        // An old-agent device login lands on Loopback (harmless paste box; the background poll still completes)
        *current_mode = match mode.as_deref() {
            Some("device") => AuthMode::Device,
            Some("command") => AuthMode::Command,
            Some("loopback") => AuthMode::Loopback,
            _ if external => AuthMode::Command,
            _ => AuthMode::Loopback,
        };
        app.invalidate_welcome_input();
    }
    vec![]
}

pub(super) fn handle_mcp_auth_trigger_done(
    app: &mut AppView,
    agent_id: AgentId,
    request_id: uuid::Uuid,
    server_name: String,
    result: Result<crate::app::actions::McpAuthTriggerOutcome, String>,
) -> Vec<Effect> {
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    if let Some(ref mut modal) = agent.extensions_modal {
        if modal
            .mcp_sign_in
            .as_ref()
            .is_none_or(|auth| auth.request_id != request_id)
        {
            return vec![];
        }
        modal.mcp_sign_in = None;
        modal.pending_action = None;
        modal.pending_entry_index = None;
        match result {
            Ok(crate::app::actions::McpAuthTriggerOutcome::Authenticated) => {}
            Ok(crate::app::actions::McpAuthTriggerOutcome::SetupRequired(setup)) => {
                let setup_values = match &modal.mcps_data {
                    crate::views::extensions_modal::TabDataState::Loaded(servers) => servers
                        .iter()
                        .find(|server| server.name == server_name)
                        .map(|server| server.setup_values.clone())
                        .unwrap_or_default(),
                    _ => std::collections::HashMap::new(),
                };
                if let Some(form) = crate::views::extensions_modal::McpSetupFormState::from_setup(
                    server_name.clone(),
                    setup,
                    setup_values,
                ) {
                    modal.mcp_setup = Some(form);
                } else {
                    modal.modal_message =
                        Some(crate::views::extensions_modal::ModalMessage::Error(
                            format!("{server_name}: setup schema is not supported in this UI"),
                        ));
                }
                return vec![];
            }
            Err(e) => {
                let msg = if e.starts_with("To authenticate") {
                    format!("{server_name}: {e}")
                } else if e.contains(&server_name) {
                    format!("Auth failed: {e}")
                } else {
                    format!("{server_name} auth failed: {e}")
                };
                modal.modal_message =
                    Some(crate::views::extensions_modal::ModalMessage::Error(msg));
                if let Some(session_id) = agent.session.session_id.clone() {
                    return vec![Effect::FetchMcpsList {
                        agent_id,
                        session_id,
                        cache: false,
                    }];
                }
                return vec![];
            }
        }
    }
    // No toast on success: the row transition from the FetchMcpsList refresh below is the confirmation
    let Some(session_id) = agent.session.session_id.clone() else {
        return vec![];
    };
    vec![Effect::FetchMcpsList {
        agent_id,
        session_id,
        cache: false,
    }]
}

pub(super) fn handle_mcp_setup_submit_done(
    app: &mut AppView,
    agent_id: AgentId,
    request_id: uuid::Uuid,
    server_name: String,
    result: Result<(), String>,
) -> Vec<Effect> {
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    let Some(modal) = agent.extensions_modal.as_mut() else {
        return vec![];
    };
    if modal
        .mcp_sign_in
        .as_ref()
        .is_none_or(|auth| auth.request_id != request_id)
    {
        return vec![];
    }
    let session_id = result.and_then(|()| {
        agent
            .session
            .session_id
            .clone()
            .ok_or_else(|| "no active session for authentication".to_string())
    });
    let session_id = match session_id {
        Ok(id) => id,
        Err(e) => {
            modal.mcp_sign_in = None;
            modal.pending_action = None;
            modal.pending_entry_index = None;
            modal.modal_message = Some(crate::views::extensions_modal::ModalMessage::Error(
                format!("{server_name} setup failed: {e}"),
            ));
            return vec![];
        }
    };
    modal.pending_action = Some(format!("Authenticating {server_name}..."));
    modal.pending_entry_index = None;
    vec![Effect::McpAuthTrigger {
        request_id,
        agent_id,
        session_id,
        server_name,
    }]
}
