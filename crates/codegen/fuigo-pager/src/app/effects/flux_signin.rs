//! Sign in with Flux Router from inside the TUI.
//!
//! The browser flow is `fuigo_shell::auth::flux_signin`; this module carries its URL to the screen and
//! decides what a minted key does. The decision is made once, in the task that ran the exchange:
//! - a key the user pasted on the same screen wins, and the minted one is not saved;
//! - otherwise the key is saved to `auth.json` first, so no minted key is ever lost;
//! - then a visible attempt (or one hidden with Esc while nothing else was signed in) is applied
//!   with `fuigo/setApiKey` and `authenticate`; a hidden one replaces nothing in use, and the user
//!   is told to restart.

use super::helpers::{acp_error_user_text, flux_sign_out, send_authenticate};
use crate::app::actions::TaskResult;
use agent_client_protocol as acp;
use fuigo_acp_lib::{AcpAgentTx, acp_send};
use fuigo_shell::auth::flux_signin::{self, Finished, FluxSignIn};
use std::sync::Mutex;

struct Shared {
    seq: u64,
    url: Option<String>,
    /// Esc hid this attempt.
    hidden: bool,
    /// Hidden while no credential was in use: apply the key anyway, there is nothing to replace.
    apply_when_hidden: bool,
}

/// Attempts whose screen had a key pasted: that key wins over one the attempt mints. Kept by attempt, not in
/// [`SHARED`], so a newer attempt cannot hide it from an older exchange still in flight. Held across the save,
/// so a paste cannot land between the check and the write.
static PASTED: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn pasted() -> std::sync::MutexGuard<'static, Vec<u64>> {
    PASTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
/// An attempt hidden before its task began: `(seq, apply)`. Only touched with [`SHARED`] locked.
static HIDDEN_EARLY: Mutex<Option<(u64, bool)>> = Mutex::new(None);

fn hidden_early() -> std::sync::MutexGuard<'static, Option<(u64, bool)>> {
    HIDDEN_EARLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn shared() -> std::sync::MutexGuard<'static, Option<Shared>> {
    SHARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn with(seq: u64, f: impl FnOnce(&mut Shared)) {
    if let Some(s) = shared().as_mut().filter(|s| s.seq == seq) {
        f(s);
    }
}

/// The URL attempt `seq` published.
pub(in crate::app) fn published_url(seq: u64) -> Option<String> {
    shared()
        .as_ref()
        .filter(|s| s.seq == seq)
        .and_then(|s| s.url.clone())
}

/// Esc hid attempt `seq`. `apply` = no credential is in use, so a later approval may still sign in.
pub(in crate::app) fn hide(seq: u64, apply: bool) {
    let mut shared = shared();
    match shared.as_mut().filter(|s| s.seq == seq) {
        Some(s) => {
            s.hidden = true;
            s.apply_when_hidden = apply;
        }
        None => *hidden_early() = Some((seq, apply)),
    }
}

/// The user chose Flux again while attempt `seq` was still waiting: show it instead of minting another key.
pub(in crate::app) fn unhide(seq: u64) {
    with(seq, |s| s.hidden = false);
}

/// A key was pasted on attempt `seq`'s screen.
pub(in crate::app) fn mark_pasted(seq: u64) {
    let mut pasted = pasted();
    pasted.push(seq);
    // Only the few newest attempts can still have an exchange running.
    if pasted.len() > 16 {
        pasted.remove(0);
    }
}

fn begin(seq: u64) {
    let mut shared = shared();
    let early = hidden_early().take().filter(|(s, _)| *s == seq);
    *shared = Some(Shared {
        seq,
        url: None,
        hidden: early.is_some(),
        apply_when_hidden: early.is_some_and(|(_, apply)| apply),
    });
}

pub(super) async fn run(tx: &AcpAgentTx, seq: u64) -> TaskResult {
    begin(seq);
    let config = match tokio::task::spawn_blocking(fuigo_shell::config::load_agent_config_disk_only)
        .await
    {
        Ok(Ok(config)) => config,
        _ => return failed(seq, flux_signin::FluxSignInError::Unavailable),
    };
    let attempt = match FluxSignIn::start(&config).await {
        Ok(attempt) => attempt,
        Err(error) => return failed(seq, error),
    };
    let url = attempt.authorization_url().to_owned();
    with(seq, |s| s.url = Some(url.clone()));
    tokio::task::spawn_blocking(move || {
        let _ = fuigo_shell::auth::open_browser(&url);
    });
    let home = fuigo_dirs::resolve_fuigo_home();
    let result = attempt
        .finish(
            tokio_util::sync::CancellationToken::new(),
            flux_signin::ATTEMPT_TIMEOUT,
            std::future::pending(),
            move |key| persist(seq, home, key),
        )
        .await;
    match result {
        Ok(Finished::Minted(key) | Finished::Pasted(key)) => complete(tx, seq, key).await,
        Err(error) => failed(seq, error),
    }
}

fn failed(seq: u64, error: flux_signin::FluxSignInError) -> TaskResult {
    shared().take_if(|s| s.seq == seq);
    TaskResult::AuthFailed {
        request_seq: seq,
        error: error.to_string(),
    }
}

// The exchange can outlive the UI task that normally reports its result.
static SAVED: Mutex<Vec<u64>> = Mutex::new(Vec::new());
pub(in crate::app) static SAVE_NOTICE: tokio::sync::Notify = tokio::sync::Notify::const_new();
const SAVED_LINE: &str = "Background sign-in saved a Flux Router key on this machine.";

fn saved() -> std::sync::MutexGuard<'static, Vec<u64>> {
    SAVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(in crate::app) fn reported(seq: u64) {
    saved().retain(|id| *id != seq);
}

pub(in crate::app) fn show_unreported_saves(
    app: &mut crate::app::app_view::AppView,
    exiting: bool,
) {
    use crate::app::app_view::AuthState;
    saved().retain(|seq| {
        if !exiting
            && (matches!(&app.auth_state, AuthState::Authenticating { request_seq, .. } if request_seq == seq)
                || app.cancelled_sign_in.as_ref().is_some_and(|left| left.request_seq == *seq))
        {
            return true;
        }
        if exiting {
            app.leader_notices.push(SAVED_LINE.into());
        } else if !app.screen_mode.is_minimal() {
            app.show_toast(SAVED_LINE);
        } else {
            app.note_leader_notice(SAVED_LINE.into());
        }
        false
    });
}

/// Runs in the exchange task, so it also runs when the TUI task was dropped after the callback.
async fn persist(
    seq: u64,
    home: Option<std::path::PathBuf>,
    key: String,
) -> flux_signin::Result<()> {
    tokio::task::spawn_blocking(move || {
        let pasted = pasted();
        if pasted.contains(&seq) {
            // The pasted key is the user's choice; this one stays unused (see the Keys page).
            return Ok(());
        }
        let home = home.ok_or(flux_signin::FluxSignInError::Storage)?;
        fuigo_shell::auth::store_browser_api_key(&home, &key)
            .map_err(|_| flux_signin::FluxSignInError::Storage)?;
        saved().push(seq);
        SAVE_NOTICE.notify_one();
        Ok(())
    })
    .await
    .map_err(|_| flux_signin::FluxSignInError::Storage)?
}

/// The key is on disk. Apply it unless the attempt was hidden while a credential was in use.
async fn complete(tx: &AcpAgentTx, seq: u64, key: String) -> TaskResult {
    let apply = shared()
        .take_if(|s| s.seq == seq)
        .is_some_and(|s| !s.hidden || s.apply_when_hidden);
    if !apply {
        return TaskResult::FluxStored { request_seq: seq };
    }
    match set_api_key(tx, key).await {
        Ok(_) => {
            send_authenticate(
                tx,
                seq,
                acp::AuthMethodId::new(fuigo_shell::agent::auth_method::FUIGO_API_KEY_METHOD_ID),
                false,
                false,
            )
            .await
        }
        // The key is saved already; say so rather than lose it.
        Err(_) => TaskResult::FluxStored { request_seq: seq },
    }
}

async fn set_api_key(
    tx: &AcpAgentTx,
    key: String,
) -> Result<Option<flux_signin::SignedOut>, String> {
    let params = serde_json::value::to_raw_value(&serde_json::json!({ "key": key }))
        .map_err(|_| "the request could not be built".to_string())?;
    acp_send(acp::ExtRequest::new("fuigo/setApiKey", params.into()), tx)
        .await
        .map(|response| flux_sign_out(&response))
        .map_err(|error| acp_error_user_text(&error))
}

/// Remove the saved key through the agent (empty `setApiKey`), then have it rebuild its model list.
pub(super) async fn sign_out(tx: &AcpAgentTx) -> TaskResult {
    match set_api_key(tx, String::new()).await {
        Ok(outcome) => {
            if let Ok(params) = serde_json::value::to_raw_value(&serde_json::json!({})) {
                let reload = acp::ExtRequest::new("fuigo/internal/reload_models", params.into());
                if let Err(e) = acp_send(reload, tx).await {
                    tracing::warn!(error = ?e, "model reload after Flux sign-out failed");
                }
            }
            match outcome {
                Some(outcome) => TaskResult::FluxRevoked { outcome, logged_out: false },
                None => TaskResult::FluxSignedOut { error: None },
            }
        }
        Err(error) => TaskResult::FluxSignedOut { error: Some(error) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_acp_lib::AcpAgentMessage;

    /// A stand-in agent that answers every request and records what it was sent.
    fn agent(
        fail_set_key: bool,
    ) -> (AcpAgentTx, tokio::task::JoinHandle<Vec<String>>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(message) = rx.recv().await {
                match message {
                    AcpAgentMessage::ExtMethod(args) => {
                        let method = args.request.method.to_string();
                        let fail = fail_set_key && method == "fuigo/setApiKey";
                        seen.push(method);
                        let empty = serde_json::value::to_raw_value(&serde_json::json!({})).unwrap();
                        let _ = args.response_tx.send(if fail {
                            Err(acp::Error::internal_error())
                        } else {
                            Ok(acp::ExtResponse::new(empty.into()))
                        });
                    }
                    AcpAgentMessage::Authenticate(args) => {
                        seen.push("authenticate".into());
                        let _ = args.response_tx.send(Ok(acp::AuthenticateResponse::new()));
                    }
                    _ => seen.push("other".into()),
                }
            }
            seen
        });
        (tx, task)
    }

    async fn finish(hidden: Option<bool>, fail_set_key: bool) -> (TaskResult, Vec<String>) {
        let seq = 41_041;
        begin(seq);
        if let Some(apply) = hidden {
            hide(seq, apply);
        }
        finish_begun(seq, fail_set_key).await
    }

    async fn finish_begun(seq: u64, fail_set_key: bool) -> (TaskResult, Vec<String>) {
        let (tx, agent) = agent(fail_set_key);
        let result = complete(&tx, seq, "sk\x2dflux-minted-key-0000000000".into()).await;
        drop(tx);
        (result, agent.await.unwrap())
    }

    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn a_visible_completion_sets_the_key_once_and_authenticates_once() {
        let (result, seen) = finish(None, false).await;
        assert_eq!(seen, ["fuigo/setApiKey", "authenticate"]);
        assert!(matches!(result, TaskResult::AuthComplete { request_seq: 41_041, .. }));
    }

    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn hidden_with_nothing_in_use_still_signs_in() {
        let (result, seen) = finish(Some(true), false).await;
        assert_eq!(seen, ["fuigo/setApiKey", "authenticate"]);
        assert!(matches!(result, TaskResult::AuthComplete { .. }));
    }

    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn hidden_with_a_credential_in_use_replaces_nothing() {
        let (result, seen) = finish(Some(false), false).await;
        assert!(seen.is_empty(), "{seen:?}");
        assert!(matches!(result, TaskResult::FluxStored { request_seq: 41_041 }));
    }

    /// Esc can come before the task has begun.
    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn a_hide_before_the_task_began_still_counts() {
        *shared() = None;
        hide(41_041, false);
        begin(41_041);
        let (result, seen) = finish_begun(41_041, false).await;
        assert!(seen.is_empty(), "{seen:?}");
        assert!(matches!(result, TaskResult::FluxStored { .. }));
    }

    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn a_failed_set_api_key_reports_the_saved_key() {
        let (result, seen) = finish(None, true).await;
        assert_eq!(seen, ["fuigo/setApiKey"]);
        assert!(matches!(result, TaskResult::FluxStored { .. }));
    }

    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn a_save_after_the_sign_in_task_is_gone_shows_only_a_notice() {
        let home = tempfile::tempdir().unwrap();
        let mut app = crate::app::app_view::tests::test_app_with_agent();
        let id = crate::app::agent::AgentId(0);
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        saved().clear();
        persist(u64::MAX, Some(home.path().into()), "sample".into())
            .await
            .unwrap();
        show_unreported_saves(&mut app, false);
        let agent = app.agents.get_mut(&id).unwrap();
        let (notice, _) = agent.toast.take().expect("the background save is visible");
        assert_eq!(
            notice,
            "Background sign-in saved a Flux Router key on this machine."
        );
        show_unreported_saves(&mut app, false);
        assert!(app.agents[&id].toast.is_none());
    }

    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn a_minted_key_is_saved_unless_a_key_was_pasted() {
        let home = tempfile::tempdir().unwrap();
        begin(700005);
        persist(700005, Some(home.path().into()), "sk\x2dflux-browser-key-000000".into())
            .await
            .unwrap();
        assert_eq!(
            fuigo_shell::auth::read_api_key(home.path()).as_deref(),
            Some("sk\x2dflux-browser-key-000000")
        );
        // A later attempt overwrites the saved key.
        begin(700006);
        persist(700006, Some(home.path().into()), "sk\x2dflux-second-key-0000000".into())
            .await
            .unwrap();
        assert_eq!(
            fuigo_shell::auth::read_api_key(home.path()).as_deref(),
            Some("sk\x2dflux-second-key-0000000")
        );
        // Paste first: the browser's key is not saved over the pasted one.
        begin(700007);
        mark_pasted(700007);
        fuigo_shell::auth::store_api_key(home.path(), "sk\x2dflux-pasted-key-0000000").unwrap();
        persist(700007, Some(home.path().into()), "sk\x2dflux-browser-late-00000".into())
            .await
            .unwrap();
        assert_eq!(
            fuigo_shell::auth::read_api_key(home.path()).as_deref(),
            Some("sk\x2dflux-pasted-key-0000000")
        );
        // A newer attempt must not hide the paste from an older exchange still in flight.
        begin(700009);
        mark_pasted(700009);
        begin(700010);
        persist(700009, Some(home.path().into()), "sk\x2dflux-browser-late-00001".into())
            .await
            .unwrap();
        assert_eq!(
            fuigo_shell::auth::read_api_key(home.path()).as_deref(),
            Some("sk\x2dflux-pasted-key-0000000")
        );
        *shared() = None;
        // The TUI task is gone (aborted after the callback): the key is still saved.
        let gone = tempfile::tempdir().unwrap();
        persist(700008, Some(gone.path().into()), "sk\x2dflux-orphan-saved-00000".into())
            .await
            .unwrap();
        assert_eq!(
            fuigo_shell::auth::read_api_key(gone.path()).as_deref(),
            Some("sk\x2dflux-orphan-saved-00000")
        );
    }

    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn sign_out_clears_the_key_then_reloads_models() {
        let (tx, agent) = agent(false);
        let result = sign_out(&tx).await;
        drop(tx);
        assert_eq!(
            agent.await.unwrap(),
            ["fuigo/setApiKey", "fuigo/internal/reload_models"]
        );
        assert!(matches!(result, TaskResult::FluxSignedOut { error: None }));
    }

    /// Answers one extension request with `reply` and returns its method and params.
    async fn answer_one(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<AcpAgentMessage>,
        reply: Result<serde_json::Value, acp::Error>,
    ) -> (String, serde_json::Value) {
        let Some(AcpAgentMessage::ExtMethod(args)) = rx.recv().await else {
            panic!("an extension request");
        };
        let seen = (
            args.request.method.to_string(),
            serde_json::from_str(args.request.params.get()).unwrap(),
        );
        let _ = args.response_tx.send(reply.map(|value| {
            acp::ExtResponse::new(serde_json::value::to_raw_value(&value).unwrap().into())
        }));
        seen
    }

    #[tokio::test]
    async fn what_flux_answered_reaches_the_app_from_both_sign_outs() {
        use flux_signin::SignedOut;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (result, _) = tokio::join!(sign_out(&tx), async {
            let reply = serde_json::json!({ "result": { "ok": true, "fluxSignOut": "notRecognized" } });
            answer_one(&mut rx, Ok(reply)).await;
            answer_one(&mut rx, Ok(serde_json::json!({}))).await
        });
        assert!(matches!(
            result,
            TaskResult::FluxRevoked { outcome: SignedOut::NotRecognized, logged_out: false }
        ));
        let (result, _) = tokio::join!(
            sign_out(&tx),
            answer_one(&mut rx, Err(acp::Error::new(-32603, "the key still works")))
        );
        assert!(matches!(
            result,
            TaskResult::FluxSignedOut { error: Some(e) } if e == "the key still works"
        ));
        for keep in [false, true] {
            let reply = serde_json::json!({ "ok": true, "fluxSignOut": "revoked" });
            let (result, seen) = tokio::join!(
                super::super::helpers::send_logout(&tx, keep),
                answer_one(&mut rx, Ok(reply))
            );
            assert_eq!(result, Ok(Some(SignedOut::Revoked)));
            assert_eq!(seen.0, "fuigo/auth/logout");
            assert_eq!(seen.1["keepSavedKey"], keep);
        }
    }

    #[tokio::test]
    #[serial_test::serial(flux_signin_shared)]
    async fn only_the_browser_key_is_saved_as_one_to_revoke() {
        let home = tempfile::tempdir().unwrap();
        begin(700011);
        persist(700011, Some(home.path().into()), "sk\x2dflux-browser-key-0000000".into())
            .await
            .unwrap();
        *shared() = None;
        assert!(flux_signin::has_browser_key(home.path()));
        fuigo_shell::auth::store_api_key(home.path(), "sk\x2dflux-pasted-key-0000000").unwrap();
        assert!(!flux_signin::has_browser_key(home.path()));
    }
}
