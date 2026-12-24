//! Sign in with Flux Router from the browser: a loopback PKCE authorization that mints a Flux key.
//!
//! The browser opens `fluxrouter.ai/desktop/authorize`; Fuigo itself only ever posts the code to the
//! desktop token endpoint, through the exact-recipient client. The minted key is stored exactly like a
//! pasted one, marked as minted here so that [`sign_out`] revokes it at Flux before deleting it. Ships behind [`FLUX_BROWSER_SIGNIN`]; until then the paste box is the only Flux sign-in.

use super::subscription::{SubscriptionError, serve_callback};
use crate::agent::config::Config;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use fuigo_extra_ca::subscription::{Recipient, SubscriptionClient, SubscriptionRequestBuilder};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Off until Flux registers the `fuigo` client in production and a real round trip has passed.
/// `FUIGO_FLUX_BROWSER_SIGNIN=1` turns it on for hands-on testing.
pub const FLUX_BROWSER_SIGNIN: bool = false;
/// Where a user deletes a Flux key.
pub const FLUX_KEYS_PAGE: &str = "https://fluxrouter.ai/home/keys";
const AUTHORIZE_URL: &str = "https://fluxrouter.ai/desktop/authorize";
const TOKEN_URL: &str = "https://fluxrouter.ai/api/desktop/token";
const REVOKE_URL: &str = "https://fluxrouter.ai/api/desktop/revoke";
/// Fuigo's client id at Flux; stored with a minted key as the client it was obtained for.
pub(super) const CLIENT_ID: &str = "fuigo";
const CALLBACK_PATH: &str = "/callback";
/// How long one attempt waits for the browser.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(600);
const POST_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_BODY: usize = 65536;
const REVOKE_TIMEOUT: Duration = Duration::from_secs(10);
const REVOKE_ATTEMPTS: u32 = 3;
const REVOKE_RETRY_SECS: u64 = 5;
/// A longer `Retry-After` is not waited out.
const REVOKE_MAX_RETRY_SECS: u64 = 10;

/// Whether the browser sign-in may run: the build switch (or its env override), a Flux-operated API
/// base, and key sign-in allowed by policy. The picker, the CLI and [`FluxSignIn::start`] all ask this.
pub fn available(config: &Config) -> bool {
    available_with(
        FLUX_BROWSER_SIGNIN
            || std::env::var_os("FUIGO_FLUX_BROWSER_SIGNIN").is_some_and(|v| v == "1"),
        fuigo_extra_ca::fluxrouter::is_fluxrouter_operated_url(effective_base(
            &config.endpoints.fuigo_api_base_url,
            API_BASE_OVERRIDE.get().map(String::as_str),
        )),
        &config.fuigo_com_config,
    )
}

/// The `--fuigo-api-base-url` flag, when given. Only the running process knows it (the disk config does not),
/// and it decides where a minted key would be sent, so the gate must see it.
static API_BASE_OVERRIDE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Records the `--fuigo-api-base-url` flag for [`available`].
pub fn set_api_base_override(url: &str) {
    let _ = API_BASE_OVERRIDE.set(url.to_owned());
}

fn effective_base<'a>(configured: &'a str, over: Option<&'a str>) -> &'a str {
    over.unwrap_or(configured)
}

/// Token exchanges running now. They outlive the task that started them, so a quitting app waits for them.
static EXCHANGES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct ExchangeGuard;
impl Drop for ExchangeGuard {
    fn drop(&mut self) {
        EXCHANGES.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Waits (at most `max`) for a running token exchange to finish and save its key; quitting first would lose a key
/// Flux already minted.
pub async fn wait_for_exchanges(max: Duration) {
    let deadline = tokio::time::Instant::now() + max;
    while EXCHANGES.load(std::sync::atomic::Ordering::SeqCst) > 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How long a quitting app waits for an exchange: its POST limit plus the save.
pub const EXCHANGE_QUIT_WAIT: Duration = Duration::from_secs(27);

/// The pure core of [`available`]: the switch, whether the API base is Flux-operated, and policy.
pub fn available_with(switched_on: bool, flux_base: bool, policy: &super::FuigoComConfig) -> bool {
    switched_on && flux_base && policy.allows_acp_terminal_login()
}

/// Fixed texts only: no response body, URL or key ever reaches one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FluxSignInError {
    #[error("Browser sign-in to Flux is not available here. Paste a key instead.")]
    Unavailable,
    #[error("Flux sign-in could not listen for the browser callback. Paste a key instead.")]
    Listener,
    #[error("Flux sign-in was cancelled.")]
    Cancelled,
    #[error(
        "Flux sign-in was declined in the browser. Choose Flux again to restart, or paste a key."
    )]
    Declined,
    #[error("Flux sign-in expired or could not issue a key. Choose Flux again to restart.")]
    Timeout,
    #[error("Flux sign-in expired or could not issue a key. Choose Flux again to restart.")]
    Expired,
    #[error("Flux sign-in failed (Fuigo bug: {0}). Paste a key instead.")]
    Bug(&'static str),
    #[error(
        "Flux sign-in could not reach Flux Router. Check your connection, then choose Flux again."
    )]
    Network,
    #[error(
        "Flux sign-in did not hear back from Flux Router. Choose Flux again to restart; check \
         https://fluxrouter.ai/home/keys for a key it may have made."
    )]
    Ambiguous,
    #[error(
        "Flux issued a key Fuigo could not read. Delete it on https://fluxrouter.ai/home/keys and update Fuigo."
    )]
    BadKey,
    #[error(
        "Fuigo could not save the Flux key. Delete it on https://fluxrouter.ai/home/keys and choose Flux again."
    )]
    Storage,
}
pub type Result<T> = std::result::Result<T, FluxSignInError>;

/// How an attempt ended. The key is never in `Debug`.
pub enum Finished {
    /// Flux minted this key; the `persist` step already ran.
    Minted(String),
    /// The user pasted this key before the browser finished.
    Pasted(String),
}
impl std::fmt::Debug for Finished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Minted(_) => "Minted([REDACTED])",
            Self::Pasted(_) => "Pasted([REDACTED])",
        })
    }
}

/// One attempt: the loopback listener and its PKCE material. Dropping it frees the port.
pub struct FluxSignIn {
    listener: TcpListener,
    redirect: String,
    state: String,
    verifier: String,
    authorize: String,
    client: TokenClient,
}

impl FluxSignIn {
    /// Checks the gates itself, so no caller can start a sign-in the picker would not offer.
    pub async fn start(config: &Config) -> Result<Self> {
        if !available(config) {
            return Err(FluxSignInError::Unavailable);
        }
        Self::bind(
            AUTHORIZE_URL,
            &crate::phone::RemoteConfig::explicit_machine_label(),
        )
        .await
    }

    pub(super) async fn bind(authorize_base: &str, device: &str) -> Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| FluxSignInError::Listener)?;
        let port = listener
            .local_addr()
            .map_err(|_| FluxSignInError::Listener)?
            .port();
        // Built once: this exact string goes in the authorize URL and the token body.
        let redirect = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
        let pkce = crate::auth::oidc::protocol::generate_pkce();
        let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let mut authorize =
            url::Url::parse(authorize_base).map_err(|_| FluxSignInError::Bug("authorize_url"))?;
        authorize.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", redirect.as_str()),
            ("code_challenge", pkce.code_challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state.as_str()),
            ("device", device),
        ]);
        Ok(Self {
            listener,
            redirect,
            state,
            verifier: pkce.code_verifier,
            authorize: authorize.into(),
            client: TokenClient::new()?,
        })
    }

    #[cfg(test)]
    pub(super) fn with_endpoint(mut self, endpoint: String) -> Self {
        self.client.endpoint = Some(endpoint);
        self
    }

    /// The page the browser opens.
    pub fn authorization_url(&self) -> &str {
        &self.authorize
    }

    /// Waits for the browser callback or a pasted key, whichever comes first. Once a code arrives the
    /// listener is dropped and the exchange runs in a task of its own, which also runs `persist` on the
    /// minted key: a caller that gives up after the callback still gets the key saved.
    pub async fn finish<F, Fut>(
        self,
        cancel: CancellationToken,
        timeout: Duration,
        pasted: impl Future<Output = String>,
        persist: F,
    ) -> Result<Finished>
    where
        F: FnOnce(String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send,
    {
        enum Got {
            Code(String),
            Pasted(String),
        }
        let wait = async {
            tokio::select! {
                code = serve_callback(&self.listener, None, CALLBACK_PATH, &self.state) => match code {
                    Ok(code) => Ok(Got::Code(code)),
                    Err(SubscriptionError::Callback) => Err(FluxSignInError::Declined),
                    Err(_) => Err(FluxSignInError::Listener),
                },
                key = pasted => Ok(Got::Pasted(key)),
            }
        };
        let got = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(FluxSignInError::Cancelled),
            got = tokio::time::timeout(timeout, wait) => got.map_err(|_| FluxSignInError::Timeout)??,
        };
        let code = match got {
            Got::Pasted(key) => return Ok(Finished::Pasted(key)),
            Got::Code(code) => code,
        };
        let Self {
            listener,
            redirect,
            verifier,
            client,
            ..
        } = self;
        drop(listener);
        // Counted before the spawn so a quit cannot slip between the callback and the task starting.
        EXCHANGES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let guard = ExchangeGuard;
        tokio::spawn(async move {
            let _guard = guard;
            let key = client.exchange(&code, &verifier, &redirect).await?;
            persist(key.clone()).await?;
            Ok(Finished::Minted(key))
        })
        .await
        .map_err(|_| FluxSignInError::Ambiguous)?
    }

    /// The CLI flow: a minted key is saved to `home` as soon as Flux returns it; a pasted key is
    /// returned for the caller to save.
    pub async fn race_with_paste(
        self,
        home: PathBuf,
        cancel: CancellationToken,
        pasted: impl Future<Output = String>,
    ) -> Result<Finished> {
        self.finish(cancel, ATTEMPT_TIMEOUT, pasted, move |key| save(home, key))
            .await
    }
}

/// Saves the minted `key` as the Flux key in `home`'s `auth.json`, off the async runtime.
pub async fn save(home: PathBuf, key: String) -> Result<()> {
    tokio::task::spawn_blocking(move || crate::auth::store_browser_api_key(&home, &key))
        .await
        .ok()
        .and_then(|r| r.ok())
        .ok_or(FluxSignInError::Storage)
}

/// What a completed Flux sign-out did; the key it signed out is no longer on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SignedOut {
    /// Flux revoked the key.
    Revoked,
    /// Flux did not recognize the key, so it may still work.
    NotRecognized,
    /// Another key was saved while this one was being signed out.
    NewerKeyKept,
    /// Both of the above.
    NotRecognizedNewerKeyKept,
}

impl SignedOut {
    /// The field `fuigo/auth/logout` and `fuigo/setApiKey` report it in.
    pub const FIELD: &str = "fluxSignOut";

    pub fn message(self) -> &'static str {
        match self {
            Self::Revoked => "Signed out of Flux Router.",
            Self::NotRecognized => {
                "Removed the Flux key from this computer. It may still work: check https://fluxrouter.ai/home/keys."
            }
            Self::NewerKeyKept => {
                "The old key was removed. A newer key was saved in the meantime and is still in use."
            }
            Self::NotRecognizedNewerKeyKept => {
                "Removed the old Flux key, which may still work: check https://fluxrouter.ai/home/keys. A newer key is in use."
            }
        }
    }
}

/// Why the key is still saved. Fixed texts, short enough for a toast.
#[derive(Debug, thiserror::Error)]
pub enum SignOutError {
    #[error(
        "Flux sign-out didn't finish; the key still works. Sign out again, or revoke it at fluxrouter.ai/home/keys."
    )]
    Incomplete,
    /// The limit is shared by a whole network, or Flux's counter is down: not something the user did.
    #[error(
        "Not signed out of Flux; your key is kept. Try again later, or revoke it at fluxrouter.ai/home/keys."
    )]
    TryLater,
    #[error("{0}")]
    Storage(#[from] std::io::Error),
}

/// The key saved in `home` and whether the browser sign-in minted it.
fn saved_key(home: &Path) -> Option<(String, bool)> {
    let auth = crate::auth::read_auth_json(&crate::auth::auth_json_path(home))
        .ok()?
        .remove(crate::auth::model::API_KEY_SCOPE)?;
    let minted = auth.oidc_client_id.as_deref() == Some(CLIENT_ID);
    Some((auth.key, minted))
}

/// Whether [`sign_out`] has a key to revoke, which can take a while.
pub fn has_browser_key(home: &Path) -> bool {
    saved_key(home).is_some_and(|(_, minted)| minted)
}

/// The one sign-out of a browser-minted key: revoke it at Flux, then delete it here. `None`: the saved key, if any,
/// is not one, and was neither sent anywhere nor touched.
pub async fn sign_out(home: &Path) -> std::result::Result<Option<SignedOut>, SignOutError> {
    if has_browser_key(home) {
        remove_saved_key(home).await
    } else {
        Ok(None)
    }
}

/// Deletes the saved key, whatever its origin; a browser-minted one is revoked first. `None`: a pasted key (or none)
/// was cleared. The `auth.json` lock is not held while Flux answers, so only the key read here is deleted.
pub(crate) async fn remove_saved_key(
    home: &Path,
) -> std::result::Result<Option<SignedOut>, SignOutError> {
    let saved = saved_key(home);
    let outcome = match &saved {
        Some((key, true)) => {
            let client = TokenClient::new().map_err(|_| SignOutError::Incomplete)?;
            Some(client.revoke(key).await?)
        }
        _ => None,
    };
    let key = saved.as_ref().map(|(key, _)| key.as_str());
    if crate::auth::clear_api_key_async(home, key).await? {
        Ok(outcome)
    } else if outcome == Some(SignedOut::NotRecognized) {
        Ok(Some(SignedOut::NotRecognizedNewerKeyKept))
    } else {
        Ok(Some(SignedOut::NewerKeyKept))
    }
}

/// `sk-flux-` then 8 to 256 characters with no whitespace or control character: the check the Flux
/// server itself applies. For the desktop-token response only; a pasted key is judged by a real call.
fn well_formed(key: &str) -> bool {
    key.strip_prefix("sk-flux-").is_some_and(|rest| {
        (8..=256).contains(&rest.chars().count())
            && !rest.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}

struct TokenClient {
    client: SubscriptionClient,
    #[cfg(test)]
    endpoint: Option<String>,
}

impl TokenClient {
    fn new() -> Result<Self> {
        Ok(Self {
            client: SubscriptionClient::new(Recipient::FluxDesktopAuth)
                .map_err(|_| FluxSignInError::Network)?,
            #[cfg(test)]
            endpoint: tests::ENDPOINT.with(|e| e.borrow().clone()),
        })
    }

    async fn send(
        &self,
        url: &str,
        fill: impl FnOnce(SubscriptionRequestBuilder) -> SubscriptionRequestBuilder,
    ) -> std::result::Result<reqwest::Response, fuigo_extra_ca::dispatch::DispatchError> {
        let request = fill(self.client.request(reqwest::Method::POST, url)).build()?;
        #[cfg(test)]
        if let Some(endpoint) = &self.endpoint {
            let mut request = request;
            let path = request.url().path().to_owned();
            *request.url_mut() = endpoint
                .parse()
                .map_err(|_| fuigo_extra_ca::dispatch::DispatchError::Denied("test endpoint"))?;
            request.url_mut().set_path(&path);
            let client = fuigo_extra_ca::build_reqwest_client(|b| {
                b.redirect(reqwest::redirect::Policy::none())
            })
            .map_err(|_| fuigo_extra_ca::dispatch::DispatchError::Denied("test client"))?;
            return fuigo_extra_ca::dispatch::execute(&client, request).await;
        }
        self.client.execute(request).await
    }

    /// Asks Flux to revoke `key`. Only a 503 is retried; any reply the contract does not name keeps the key.
    async fn revoke(&self, key: &str) -> std::result::Result<SignedOut, SignOutError> {
        for attempt in 1..=REVOKE_ATTEMPTS {
            let reply = tokio::time::timeout(REVOKE_TIMEOUT, async {
                let response = self.send(REVOKE_URL, |r| r.bearer_auth(key)).await.ok()?;
                let status = response.status().as_u16();
                let wait = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()?.parse().ok())
                    .unwrap_or(REVOKE_RETRY_SECS);
                let invalid_token = status == 401
                    && read_bounded(response)
                        .await
                        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                        .is_some_and(|v| v["error"] == "invalid_token");
                Some((status, wait, invalid_token))
            })
            .await
            .ok()
            .flatten();
            match reply {
                Some((204, ..)) => return Ok(SignedOut::Revoked),
                Some((401, _, true)) => return Ok(SignedOut::NotRecognized),
                Some((429, ..)) => return Err(SignOutError::TryLater),
                Some((503, wait, _))
                    if attempt < REVOKE_ATTEMPTS && wait <= REVOKE_MAX_RETRY_SECS =>
                {
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                _ => break,
            }
        }
        Err(SignOutError::Incomplete)
    }

    /// One POST, never repeated: the code is single-use, so any failure restarts the sign-in.
    async fn exchange(&self, code: &str, verifier: &str, redirect: &str) -> Result<String> {
        let body = serde_json::json!({
            "code": code,
            "code_verifier": verifier,
            "redirect_uri": redirect,
        })
        .to_string();
        let (success, bytes) = tokio::time::timeout(POST_TIMEOUT, async {
            let response = self
                .send(TOKEN_URL, |r| r.json_body(body))
                .await
                .map_err(|error| {
                    // Only a failure before the request left this host proves nothing was minted.
                    if error.is_connect()
                        || matches!(error, fuigo_extra_ca::dispatch::DispatchError::Denied(_))
                    {
                        FluxSignInError::Network
                    } else {
                        FluxSignInError::Ambiguous
                    }
                })?;
            let success = response.status().is_success();
            Ok::<_, FluxSignInError>((success, read_bounded(response).await))
        })
        .await
        .map_err(|_| FluxSignInError::Ambiguous)??;
        let parsed = bytes.and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
        if !success {
            let code = parsed
                .as_ref()
                .and_then(|v| v.get("error")?.as_str().map(str::to_owned));
            return Err(match code.as_deref() {
                Some("invalid_grant" | "expired_grant" | "key_issuance_failed") => {
                    FluxSignInError::Expired
                }
                Some("invalid_request") => FluxSignInError::Bug("invalid_request"),
                Some("redirect_uri_mismatch") => FluxSignInError::Bug("redirect_uri_mismatch"),
                _ => FluxSignInError::Bug("unknown"),
            });
        }
        // A success whose body was lost may still have minted a key.
        let parsed = parsed.ok_or(FluxSignInError::Ambiguous)?;
        match parsed.get("api_key").and_then(|v| v.as_str()) {
            Some(key) if well_formed(key) => Ok(key.to_owned()),
            _ => Err(FluxSignInError::BadKey),
        }
    }
}

async fn read_bounded(mut response: reqwest::Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_BODY {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

#[cfg(test)]
#[path = "flux_signin_tests.rs"]
mod tests;
