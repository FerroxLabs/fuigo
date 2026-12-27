//! Subscription sign-in from inside the TUI.
//!
//! The browser flow is the existing exact-recipient one (`fuigo_shell::auth::subscription`); this
//! module only carries the URL to the screen, a pasted xAI code to the flow, and the result to the
//! agent. Dropping the task (Esc) drops the attempt, which frees the callback port.
//!
//! There is a single sign-in at a time; `seq` ties every call to the attempt that made it, so a
//! late call from an abandoned attempt cannot reach the current one.

use super::helpers::send_authenticate;
use fuigo_acp_lib::{AcpAgentTx, acp_send};
use crate::app::actions::TaskResult;
use agent_client_protocol as acp;
use fuigo_shell::auth::subscription::{self, SubscriptionError, SubscriptionProvider};
use std::sync::Mutex;

struct Shared {
    seq: u64,
    provider: SubscriptionProvider,
    url: Option<String>,
    code_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Esc hid this attempt (W-TUI-77).
    hidden: bool,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
/// An attempt hidden before its task published it in [`SHARED`]. Only touched with that lock held.
static HIDDEN_EARLY: Mutex<Option<u64>> = Mutex::new(None);

fn hidden_early() -> std::sync::MutexGuard<'static, Option<u64>> {
    HIDDEN_EARLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn shared() -> std::sync::MutexGuard<'static, Option<Shared>> {
    SHARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The URL the attempt published, if it is the attempt `seq`.
pub(super) fn published_url(seq: u64) -> Option<String> {
    shared()
        .as_ref()
        .filter(|s| s.seq == seq)
        .and_then(|s| s.url.clone())
}

/// Esc hid attempt `seq`: it keeps waiting for the browser, but no longer authenticates the agent by itself.
pub(in crate::app) fn hide(seq: u64) {
    let mut shared = shared();
    match shared.as_mut().filter(|s| s.seq == seq) {
        Some(s) => s.hidden = true,
        None => *hidden_early() = Some(seq),
    }
}

/// How the screen presents the attempt: xAI may show a code to paste; ChatGPT only redirects.
pub(super) fn url_mode(seq: u64) -> &'static str {
    match shared().as_ref().filter(|s| s.seq == seq).map(|s| s.provider) {
        Some(SubscriptionProvider::Chatgpt) => "command",
        _ => "loopback",
    }
}

/// Hand a pasted code to attempt `seq`. Anything for another attempt is dropped.
pub(super) fn send_code(seq: u64, code: String) {
    if let Some(s) = shared().as_ref().filter(|s| s.seq == seq)
        && let Some(tx) = &s.code_tx
    {
        let _ = tx.send(code);
    }
}

/// What the user is told when a sign-in ends without credentials. The text of a
/// [`SubscriptionError`] is fixed and carries no token, URL or response body.
pub(super) fn failure_text(provider: SubscriptionProvider, error: &SubscriptionError) -> String {
    match error {
        SubscriptionError::RouteClosed(_) => fuigo_sampling_types::error::CHATGPT_ROUTE_CLOSED.into(),
        SubscriptionError::Plan(text) => (*text).to_owned(),
        SubscriptionError::Cancelled | SubscriptionError::Timeout => {
            format!("{} sign-in did not finish. Choose it again to retry.", provider.label())
        }
        SubscriptionError::Listener => format!(
            "{} sign-in could not listen for the browser callback (is another Fuigo signing in?).",
            provider.label()
        ),
        other => format!("{} sign-in failed: {other}", provider.label()),
    }
}

/// Publish attempt `seq` to the screen. Returns where its pasted code arrives.
fn begin(seq: u64, provider: SubscriptionProvider) -> tokio::sync::mpsc::UnboundedReceiver<String> {
    let (code_tx, code_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut shared = shared();
    *shared = Some(Shared {
        seq,
        provider,
        url: None,
        code_tx: Some(code_tx),
        hidden: hidden_early().take() == Some(seq),
    });
    code_rx
}

pub(super) async fn run(tx: &AcpAgentTx, seq: u64, provider: SubscriptionProvider, account: Option<usize>) -> TaskResult {
    let code_rx = begin(seq, provider);
    let result = if provider == SubscriptionProvider::Plan {
        subscription::plan_sign_in_for_tui(account).await
    } else {
        subscription::sign_in_for_tui(
            provider,
            |url| {
                if let Some(s) = shared().as_mut().filter(|s| s.seq == seq) {
                    s.url = Some(url);
                }
            },
            code_rx,
        )
        .await
    };
    if let Err(error) = result {
        shared().take_if(|s| s.seq == seq);
        return TaskResult::AuthFailed {
            request_seq: seq,
            error: failure_text(provider, &error),
        };
    }
    adopt(tx, seq).await
}

/// The credential is stored. The agent built its model list before this sign-in existed: rebuild it from disk so the
/// subscription's models are there, then let the agent adopt the credential.
///
/// `authenticate` changes the agent's auth method, so a hidden attempt stops before it (W-TUI-77): the user may have
/// left the picker and be working on another sign-in. `finish_cancelled_sign_in` sends it if they are still there.
async fn adopt(tx: &AcpAgentTx, seq: u64) -> TaskResult {
    let reload = acp::ExtRequest::new(
        "fuigo/internal/reload_models",
        serde_json::value::to_raw_value(&serde_json::json!({}))
            .expect("serialize reload params")
            .into(),
    );
    if let Err(e) = acp_send(reload, tx).await {
        tracing::warn!(error = ?e, "model reload after subscription sign-in failed");
    }
    let hidden = shared()
        .take_if(|s| s.seq == seq)
        .is_none_or(|s| s.hidden);
    if hidden {
        return TaskResult::AuthComplete {
            request_seq: seq,
            meta: None,
        };
    }
    send_authenticate(
        tx,
        seq,
        acp::AuthMethodId::new(fuigo_shell::agent::auth_method::FUIGO_API_KEY_METHOD_ID),
        false,
        false,
    )
    .await
}

/// Rebuild the model list after signing out, even when remote revocation was not confirmed.
pub(super) async fn sign_out(tx: &AcpAgentTx, provider: SubscriptionProvider) -> TaskResult {
    let error = match subscription::default_store() {
        Ok(store) => store.logout(provider, None).await.err().map(|e| e.to_string()),
        Err(e) => Some(e.to_string()),
    };
    if error.is_none() || provider == SubscriptionProvider::Plan {
        let reload = acp::ExtRequest::new(
            "fuigo/internal/reload_models",
            serde_json::value::to_raw_value(&serde_json::json!({}))
                .expect("serialize reload params")
                .into(),
        );
        if let Err(e) = acp_send(reload, tx).await {
            tracing::warn!(error = ?e, "model reload after subscription sign-out failed");
        }
    }
    TaskResult::SubscriptionSignedOut { provider, error }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plan_sign_out_clears_every_registration() {
        if fuigo_test_support::env::rerun_in_own_process() { return; }
        let home = tempfile::tempdir().unwrap();
        let _home = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        let _switch = fuigo_test_support::EnvGuard::set("FUIGO_CHATGPT_PLAN", "1");
        let root = home.path().join("subscriptions");
        std::fs::create_dir_all(&root).unwrap();
        let registration = |id: &str| serde_json::json!({
            "client_id":id, "subject":id,
            "tokens":{"access_token":"initial","scope":"chatgpt.tokens.use.direct",
                      "expires_at":4102444800_u64,"refresh_pending":false}
        });
        let data = serde_json::json!({
            "ext_agent_host_id":format!("urn:uuid:{}", uuid::Uuid::new_v4()),
            "selected":0, "welcomed":true, "registrations":[registration("first"), registration("second")]
        });
        let path = root.join("credentials-plan.json");
        std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        let result = sign_out(&tx, SubscriptionProvider::Plan).await;
        assert!(matches!(result, TaskResult::SubscriptionSignedOut { error: Some(e), .. }
            if e == SubscriptionError::Revocation.to_string()));
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let rows = saved["registrations"].as_array().unwrap();
        assert!(rows.len() == 2 && rows.iter().all(|r| r["tokens"].is_null()));
    }

    #[test]
    #[serial_test::serial(subscription_signin_shared)]
    fn a_late_call_from_an_abandoned_attempt_is_ignored() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        *shared() = Some(Shared {
            seq: 7,
            provider: SubscriptionProvider::Xai,
            url: Some("https://auth.example/authorize".into()),
            code_tx: Some(tx),
            hidden: false,
        });
        assert_eq!(published_url(7).as_deref(), Some("https://auth.example/authorize"));
        assert_eq!(published_url(6), None);
        send_code(6, "stale".into());
        assert!(rx.try_recv().is_err(), "a code for another attempt must not arrive");
        send_code(7, "fresh".into());
        assert_eq!(rx.try_recv().unwrap(), "fresh");
        assert_eq!(url_mode(7), "loopback");
        *shared() = None;
    }

    #[test]
    #[serial_test::serial(subscription_signin_shared)]
    fn chatgpt_presents_as_a_browser_status_not_a_paste_box() {
        *shared() = Some(Shared {
            seq: 9,
            provider: SubscriptionProvider::Chatgpt,
            url: None,
            code_tx: None,
            hidden: false,
        });
        assert_eq!(url_mode(9), "command");
        *shared() = None;
    }

    /// W-TUI-77: the agent's auth method changes on `authenticate` only. A sign-in hidden with Esc must not send it, or
    /// an SSO user who went back to work would be switched to the api-key method. Esc can come before the task has started.
    #[tokio::test]
    #[serial_test::serial(subscription_signin_shared)]
    async fn w_tui_77_a_hidden_sign_in_reloads_the_models_but_never_authenticates() {
        use fuigo_acp_lib::AcpAgentMessage;
        for (hidden, early) in [(true, true), (true, false), (false, false)] {
            let seq = 77_077;
            *shared() = None;
            if early {
                hide(seq);
            }
            let _code_rx = begin(seq, SubscriptionProvider::Chatgpt);
            hide(seq + 1);
            if hidden && !early {
                hide(seq);
            }
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = tokio::spawn(async move {
                let mut seen = Vec::new();
                while let Some(message) = rx.recv().await {
                    match message {
                        AcpAgentMessage::ExtMethod(args) => {
                            seen.push(args.request.method.to_string());
                            let empty = serde_json::value::to_raw_value(&serde_json::json!({}));
                            let _ = args
                                .response_tx
                                .send(Ok(acp::ExtResponse::new(empty.unwrap().into())));
                        }
                        AcpAgentMessage::Authenticate(args) => {
                            seen.push(format!("authenticate {}", args.request.method_id.0));
                            let _ = args.response_tx.send(Ok(acp::AuthenticateResponse::new()));
                        }
                        _ => seen.push("other".into()),
                    }
                }
                seen
            });
            let result = adopt(&tx, seq).await;
            drop(tx);
            assert!(
                matches!(result, TaskResult::AuthComplete { request_seq, .. } if request_seq == seq)
            );
            let mut expected = vec!["fuigo/internal/reload_models".to_string()];
            if !hidden {
                expected.push(format!(
                    "authenticate {}",
                    fuigo_shell::agent::auth_method::FUIGO_API_KEY_METHOD_ID
                ));
            }
            assert_eq!(agent.await.unwrap(), expected, "early: {early}");
            assert!(shared().is_none());
        }
    }

    #[test]
    fn closed_chatgpt_sign_in_offers_model_and_key_choices() {
        assert_eq!(
            failure_text(SubscriptionProvider::Chatgpt, &SubscriptionError::RouteClosed(400)),
            "OpenAI no longer accepts this ChatGPT sign-in. Choose a Flux Router model or a model with your own key: /model (add a key with /login)."
        );
    }

    #[test]
    fn failure_text_names_the_provider_and_never_a_secret() {
        for error in [
            SubscriptionError::Cancelled,
            SubscriptionError::Listener,
            SubscriptionError::Http(401),
            SubscriptionError::InvalidCredentials,
        ] {
            let text = failure_text(SubscriptionProvider::Xai, &error);
            assert!(text.contains("Grok subscription"), "{text}");
            assert!(!text.to_lowercase().contains("grok build"));
        }
    }
}
