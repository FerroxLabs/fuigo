//! Fuigo-owned subscription sessions. No external credential imports.
//! Protocol constants adapted from Ferrox Labs Wayland Core oauth/chatgpt.rs,
//! oauth/xai.rs and Wayland xaiOAuthCore.ts (Apache-2.0, Copyright 2026 Ferrox Labs).
// CLI printer: stdout goes through `fuigo_tty_utils::cli_println!` (a raw `println!` aborts the
// process when stdout's reader is gone, R060).
#![deny(clippy::print_stdout)]
pub mod catalog;
mod flow;
pub(crate) mod inference;
mod manual;
mod plan;
pub use plan::{PLAN_NOTICE, PLAN_USAGE, plan_enabled, plan_sign_in_for_tui, take_plan_notice};
mod storage;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
pub(in crate::auth) use flow::serve_callback;
pub use flow::{LoginAttempt, cli_login, cli_plan_login, sign_in_for_tui};
pub use inference::cli_models;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
pub use storage::SubscriptionStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionProvider {
    Chatgpt,
    Xai,
    #[serde(rename = "chatgpt-plan", skip_deserializing)]
    Plan,
}

impl clap::ValueEnum for SubscriptionProvider {
    fn value_variants<'a>() -> &'a [Self] {
        if plan_enabled() {
            &[Self::Chatgpt, Self::Xai, Self::Plan]
        } else {
            &Self::ALL
        }
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        let value = clap::builder::PossibleValue::new(self.name());
        Some(if *self == Self::Xai {
            value.alias("grok")
        } else {
            value
        })
    }
}

impl SubscriptionProvider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Chatgpt => "chatgpt",
            Self::Xai => "xai",
            Self::Plan => "chatgpt-plan",
        }
    }
    fn issuer(self) -> &'static str {
        match self {
            Self::Chatgpt | Self::Plan => "https://auth.openai.com",
            Self::Xai => "https://auth.x.ai",
        }
    }
    fn client_id(self) -> &'static str {
        match self {
            Self::Plan => "dynamic_agent_client",
            Self::Chatgpt => "app_EMoamEEZ73f0CkXaXp7hrann",
            Self::Xai => "b1a00492-073a-47ea-816f-4c329264a828",
        }
    }
    fn scope(self) -> &'static str {
        match self {
            Self::Chatgpt => "openid profile email offline_access",
            Self::Plan => {
                "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
            }
            Self::Xai => "openid profile email offline_access grok-cli:access api:access",
        }
    }
    fn token_url(self) -> &'static str {
        match self {
            Self::Chatgpt => "https://auth.openai.com/oauth/token",
            Self::Plan => "https://auth.openai.com/api/accounts/oauth/token",
            Self::Xai => "https://auth.x.ai/oauth2/token",
        }
    }
    fn authorize_url(self) -> &'static str {
        match self {
            Self::Chatgpt => "https://auth.openai.com/oauth/authorize",
            Self::Plan => "https://auth.openai.com/api/accounts/authorize",
            Self::Xai => "https://auth.x.ai/oauth2/authorize",
        }
    }
}

/// Deliberately contains no underlying HTTP, JSON, URL or token error text.
#[derive(Debug, thiserror::Error)]
pub enum SubscriptionError {
    #[error("subscription credential storage failed; no successful persistence can be claimed")]
    Storage,
    #[error("subscription credential lock timed out")]
    LockTimeout,
    #[error("subscription login required for the selected provider/account")]
    LoginRequired,
    #[error("subscription response has invalid credentials or changed account binding")]
    InvalidCredentials,
    #[error("subscription token request failed (HTTP {0}); no provider fallback was attempted")]
    Http(u16),
    #[error("{}", fuigo_sampling_types::SamplingError::ChatgptRouteClosed(None))]
    RouteClosed(u16),
    #[error("subscription token request was not sent to the provider")]
    Network,
    /// This machine's TLS configuration stopped the request before any bytes were sent:
    /// the HTTPS client could not be built, or the provider's certificate did not verify
    /// against a configured extra CA bundle. Retrying cannot help until the named file (or
    /// trust store) is fixed. The detail names a local file path only, never response or
    /// token content.
    #[error(
        "subscription local TLS/CA configuration error: {0}; no request was sent, and \
         retrying will not help until it is fixed"
    )]
    LocalTls(String),
    /// The provider accepted the request but its outcome was lost (the response body
    /// failed mid-read after a success status, or the bounded exchange timed out).
    /// A rotated single-use refresh token may already have been consumed.
    #[error("subscription token exchange outcome is unknown; the token may already be rotated")]
    AmbiguousExchange,
    #[error("subscription callback rejected")]
    Callback,
    #[error("subscription login cancelled")]
    Cancelled,
    #[error("subscription login timed out")]
    Timeout,
    #[error("subscription callback listener unavailable")]
    Listener,
    #[error("subscription terminal input unavailable")]
    Terminal,
    #[error("{0}")]
    Plan(&'static str),
    #[error(
        "Signed out locally. OpenAI revocation was not confirmed. Disconnect Fuigo in ChatGPT settings."
    )]
    Revocation,
    #[error("The session expired. Sign in again with ChatGPT.")]
    ExpiredGrant,
}
pub type Result<T> = std::result::Result<T, SubscriptionError>;

impl SubscriptionError {
    /// Whether a failed token exchange may have left the provider holding a rotated
    /// (therefore consumed) refresh token. `true` means the durable `refresh_pending`
    /// marker must stay set and only a fresh login can recover; `false` means the
    /// provider issued nothing, so the marker must be cleared or a transient failure
    /// would permanently sign the user out.
    ///
    /// Only meaningful for errors returned by the refresh exchange itself.
    pub(super) fn may_have_consumed_refresh_token(&self) -> bool {
        match self {
            // A refused client was never authorized to rotate the refresh token.
            Self::RouteClosed(_) => false,
            Self::Http(code) => (400..500).contains(code) && *code != 429,
            // The request never left this host: egress denial, DNS, connect or TLS
            // handshake failure (`flow::exchange_send_error` reports anything later as
            // `AmbiguousExchange`).
            Self::Network => false,
            // No client existed, or the handshake failed before the request was written.
            Self::LocalTls(_) => false,
            // Raised around persistence, not around the exchange.
            Self::Storage | Self::LockTimeout => false,
            // The provider answered, or may have answered, and we lost the reply.
            Self::AmbiguousExchange => true,
            // A malformed or mis-bound token response: the provider did issue something.
            Self::InvalidCredentials => true,
            // Not produced by the exchange; fail closed rather than guess.
            Self::LoginRequired
            | Self::Callback
            | Self::Cancelled
            | Self::Timeout
            | Self::Listener
            | Self::Revocation
            | Self::ExpiredGrant
            | Self::Plan(_)
            | Self::Terminal => true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Credential {
    provider: SubscriptionProvider,
    issuer: String,
    client_id: String,
    account: String,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
    #[serde(default)]
    refresh_pending: bool,
}
impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubscriptionCredential([REDACTED])")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubscriptionStatus {
    pub provider: SubscriptionProvider,
    pub account: String,
    pub selected: bool,
    pub expires_at: u64,
    pub login_required: bool,
}

/// Bearer is never included in Debug/Display. Only selected inference may use it.
#[derive(Clone)]
pub struct SubscriptionAccess {
    pub provider: SubscriptionProvider,
    pub account: String,
    pub expires_at: u64,
    token: String,
    unpersisted: bool,
}
impl std::fmt::Debug for SubscriptionAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubscriptionAccess([REDACTED])")
    }
}
impl SubscriptionAccess {
    pub fn bearer(&self) -> Result<&str> {
        if self.expires_at <= now() {
            return Err(SubscriptionError::LoginRequired);
        }
        Ok(&self.token)
    }
    /// True when this credential came from a successful refresh the store could not save.
    /// It works for this process only; the user should fix the disk before restarting.
    pub fn is_unpersisted(&self) -> bool {
        self.unpersisted
    }
    fn unpersisted(mut self) -> Self {
        self.unpersisted = true;
        self
    }
}
/// The display name from the most recent sign-in, held in memory only (never written to disk) so
/// the closing "Signed in to ..." line can use it once.
static SIGNIN_IDENTITY: std::sync::Mutex<Option<(SubscriptionProvider, String)>> =
    std::sync::Mutex::new(None);
pub(super) fn remember_signin_identity(provider: SubscriptionProvider, identity: Option<String>) {
    if let Ok(mut slot) = SIGNIN_IDENTITY.lock() {
        *slot = identity.map(|name| (provider, name));
    }
}
/// Take (and forget) the display name the last sign-in of `provider` carried, if any.
pub fn take_signin_identity(provider: SubscriptionProvider) -> Option<String> {
    let mut slot = SIGNIN_IDENTITY.lock().ok()?;
    match slot.take() {
        Some((p, name)) if p == provider => Some(name),
        other => {
            *slot = other;
            None
        }
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn claims(token: &str) -> Option<serde_json::Value> {
    let mut parts = token.split('.');
    parts.next()?;
    let body = parts.next()?;
    if parts.next().is_none() || parts.next().is_some() {
        return None;
    }
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()
}

impl Credential {
    fn validate(&self, provider: SubscriptionProvider, account: &str) -> Result<()> {
        if self.provider != provider
            || self.issuer != provider.issuer()
            || self.client_id != provider.client_id()
            || self.account != account
            || account.is_empty()
            || self.access_token.is_empty()
        {
            return Err(SubscriptionError::InvalidCredentials);
        }
        Ok(())
    }
    fn access(&self) -> Result<SubscriptionAccess> {
        if self.refresh_pending || self.expires_at <= now() {
            return Err(SubscriptionError::LoginRequired);
        }
        Ok(SubscriptionAccess {
            provider: self.provider,
            account: self.account.clone(),
            expires_at: self.expires_at,
            token: self.access_token.clone(),
            unpersisted: false,
        })
    }
}

/// Read one secret line from the controlling terminal with echo off (a Flux key at `fuigo login`).
/// No terminal is an error; the secret never touches argv, the environment or a log.
pub async fn prompt_secret() -> Result<String> {
    prompt_secret_with_prompt(|| {}).await
}

/// Read a secret from the controlling terminal and show the prompt only after echo is disabled.
pub async fn prompt_secret_with_prompt(show_prompt: impl FnOnce()) -> Result<String> {
    #[cfg(unix)]
    {
        let file = manual::open_terminal().map_err(|_| SubscriptionError::Terminal)?;
        manual::read_after_hiding(file, show_prompt).await
    }
    #[cfg(windows)]
    {
        manual::read_hidden_line(show_prompt).await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = show_prompt;
        Err(SubscriptionError::Terminal)
    }
}

pub async fn cli_status(provider: SubscriptionProvider) -> Result<()> {
    let store = default_store()?;
    let statuses = store.status(provider).await?;
    if statuses.is_empty() {
        fuigo_tty_utils::cli_println!("{}: signed out", provider.name());
    }
    for status in statuses {
        // JSON escaping prevents account metadata from injecting terminal controls.
        fuigo_tty_utils::cli_println!(
            "{}",
            serde_json::to_string(&status).map_err(|_| SubscriptionError::Storage)?
        );
    }
    Ok(())
}
pub fn default_store() -> Result<SubscriptionStore> {
    let home = fuigo_dirs::resolve_fuigo_home().ok_or(SubscriptionError::Storage)?;
    Ok(SubscriptionStore::new(Path::new(&home)))
}
