use super::*;
use SubscriptionError::{InvalidCredentials, LoginRequired, Storage};
use SubscriptionProvider::Plan;
use flow::TokenClient;
use reqwest::Method;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

const RESOURCE: &str = "https://api.openai.com/v1";
const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
pub(super) const NO_PERMISSION: SubscriptionError = SubscriptionError::Plan(
    "ChatGPT plan use is not enabled. Choose a Flux Router model with /model or configure your own API key.",
);
pub const PLAN_USAGE: &str = "Using ChatGPT plan · Manage usage https://chatgpt.com/settings/usage";
pub const PLAN_NOTICE: &str = "You're using your ChatGPT plan. Eligible requests on this route use your ChatGPT plan or credits. Manage usage at https://chatgpt.com/settings/usage.";
static NOTICE: AtomicBool = AtomicBool::new(false);

pub fn take_plan_notice() -> bool {
    NOTICE.swap(false, Ordering::Relaxed)
}

pub fn plan_enabled() -> bool {
    fuigo_config::env_bool("FUIGO_CHATGPT_PLAN")
        .or_else(|| {
            fuigo_config::load_from_disk()
                .ok()?
                .get("features")?
                .get("chatgpt_plan")?
                .as_bool()
        })
        .unwrap_or(false)
}

fn enabled() -> Result<()> {
    plan_enabled().then_some(()).ok_or(LoginRequired)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Accounts {
    ext_agent_host_id: String,
    selected: Option<usize>,
    welcomed: bool,
    registrations: Vec<Registration>,
}

impl Default for Accounts {
    fn default() -> Self {
        Self {
            ext_agent_host_id: format!("urn:uuid:{}", uuid::Uuid::new_v4()),
            selected: None,
            welcomed: false,
            registrations: Vec::new(),
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    client_id: String,
    subject: String,
    tokens: Option<Tokens>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    scope: String,
    expires_at: u64,
    refresh_pending: bool,
}

// Only the selected registration can renew. A failed directory sync may already have replaced the latch.
struct Renewal {
    host: String,
    index: usize,
    latched: Registration,
    renewed: Registration,
}

fn renewals() -> MutexGuard<'static, BTreeMap<PathBuf, Renewal>> {
    static STASH: Mutex<BTreeMap<PathBuf, Renewal>> = Mutex::new(BTreeMap::new());
    STASH
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn take_renewal(path: &Path, account: Option<&str>) -> Option<Renewal> {
    let mut stash = renewals();
    if let Some(a) = account
        && a != (stash.get(path)?.index + 1).to_string()
    {
        return None;
    }
    stash.remove(path)
}

impl Renewal {
    fn restore(&self, data: &mut Accounts) -> bool {
        let Some(r) = data.registrations.get_mut(self.index) else {
            return false;
        };
        if self.host != data.ext_agent_host_id || (*r != self.latched && *r != self.renewed) {
            return false;
        }
        *r = self.renewed.clone();
        true
    }
}

impl Tokens {
    fn parse(body: &Value, previous: Option<&Self>) -> Result<Self> {
        let field = |key: &str| body[key].as_str().filter(|s| !s.is_empty());
        for key in ["access_token", "refresh_token", "id_token"] {
            if let Some(value) = field(key) {
                fuigo_secrets::sent_credentials::record(value);
            }
        }
        if !field("token_type").is_some_and(|s| s.eq_ignore_ascii_case("bearer")) {
            return Err(InvalidCredentials);
        }
        let refresh_token = field("refresh_token").map(str::to_owned);
        if previous.is_some() && refresh_token.is_none() {
            return Err(InvalidCredentials);
        }
        let expires_at = body["expires_in"]
            .as_u64()
            .filter(|n| *n > 0)
            .and_then(|n| now().checked_add(n))
            .ok_or(InvalidCredentials)?;
        Ok(Self {
            access_token: field("access_token").ok_or(InvalidCredentials)?.into(),
            refresh_token,
            scope: match body.get("scope") {
                Some(scope) => scope.as_str().unwrap_or_default().into(),
                None => previous.map(|t| t.scope.clone()).unwrap_or_default(),
            },
            expires_at,
            refresh_pending: false,
        })
    }

    fn permitted(&self) -> bool {
        self.scope
            .split_ascii_whitespace()
            .any(|s| s == "chatgpt.tokens.use.direct")
    }

    fn usable(&self) -> bool {
        self.permitted()
            && !self.refresh_pending
            && (self.expires_at > now() || self.refresh_token.is_some())
    }

    fn access(&self, index: usize) -> Result<SubscriptionAccess> {
        if !self.permitted() {
            return Err(NO_PERMISSION);
        }
        if self.refresh_pending || self.expires_at <= now() {
            return Err(LoginRequired);
        }
        Ok(SubscriptionAccess {
            provider: Plan,
            account: (index + 1).to_string(),
            expires_at: self.expires_at,
            token: self.access_token.clone(),
            unpersisted: false,
        })
    }
}

fn issued(id: &str) -> bool {
    id != Plan.client_id() && !id.is_empty() && id.bytes().all(|b| b.is_ascii_graphic())
}

impl SubscriptionStore {
    fn plan_exists(&self) -> Result<bool> {
        match std::fs::symlink_metadata(self.plan_path()) {
            Ok(meta) if meta.is_file() => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            _ => Err(Storage),
        }
    }

    fn registrations(&self) -> Result<Accounts> {
        enabled()?;
        self.read_registrations()
    }

    fn read_registrations(&self) -> Result<Accounts> {
        let data: Accounts = self.read_file(&self.plan_path())?;
        let uuid = uuid::Uuid::parse_str(&data.ext_agent_host_id).map_err(|_| Storage)?;
        let mut ids = std::collections::HashSet::new();
        if uuid.get_version_num() != 4
            || data.ext_agent_host_id != format!("urn:uuid:{uuid}")
            || data.selected.is_none() != data.registrations.is_empty()
            || data.selected.is_some_and(|i| i >= data.registrations.len())
            || data.registrations.iter().any(|r| {
                !issued(&r.client_id)
                    || !ids.insert(&r.client_id)
                    || r.subject.is_empty()
                    || r.tokens.as_ref().is_some_and(|t| {
                        t.access_token.is_empty() || t.refresh_token.as_deref() == Some("")
                    })
            })
        {
            return Err(Storage);
        }
        for t in data.registrations.iter().filter_map(|r| r.tokens.as_ref()) {
            fuigo_secrets::sent_credentials::record(&t.access_token);
            if let Some(refresh) = &t.refresh_token {
                fuigo_secrets::sent_credentials::record(refresh);
            }
        }
        Ok(data)
    }

    pub(super) fn plan_status(&self) -> Result<Vec<SubscriptionStatus>> {
        enabled()?;
        if !self.plan_exists()? {
            return Ok(Vec::new());
        }
        self.check_root()?;
        let mut data = self.registrations()?;
        if let Some(entry) = renewals().get(&self.plan_path()) {
            entry.restore(&mut data);
        }
        Ok(data
            .registrations
            .iter()
            .enumerate()
            .map(|(i, r)| SubscriptionStatus {
                provider: Plan,
                account: (i + 1).to_string(),
                selected: data.selected == Some(i),
                expires_at: r.tokens.as_ref().map_or(0, |t| t.expires_at),
                login_required: !r.tokens.as_ref().is_some_and(Tokens::usable),
            })
            .collect())
    }

    pub(super) async fn plan_access(
        &self,
        account: Option<&str>,
        client: TokenClient,
    ) -> Result<SubscriptionAccess> {
        enabled()?;
        let _lock = self.lock().await?;
        let mut data = self.registrations()?;
        let path = self.plan_path();
        let i = data.selected.ok_or(LoginRequired)?;
        if account.is_some_and(|a| a != (i + 1).to_string()) {
            return Err(LoginRequired);
        }
        // Saved for its own account, also when another one is selected by now.
        if let Some(entry) = take_renewal(&path, account)
            && entry.restore(&mut data)
            && let Err(error) = self.write_retrying(&path, &data).await
        {
            renewals().insert(path, entry);
            let t = data.registrations[i].tokens.as_ref().ok_or(LoginRequired)?;
            if t.expires_at <= now() + 120 {
                return Err(error);
            }
            return t.access(i).map(SubscriptionAccess::unpersisted);
        }
        let r = &data.registrations[i];
        let t = r.tokens.as_ref().ok_or(LoginRequired)?;
        if !t.permitted()
            || t.refresh_pending
            || t.expires_at > now() + 120
            || t.refresh_token.is_none()
        {
            return t.access(i);
        }
        let id = r.client_id.clone();
        let refresh = t.refresh_token.clone().ok_or(LoginRequired)?;
        data.registrations[i]
            .tokens
            .as_mut()
            .unwrap()
            .refresh_pending = true;
        self.write_file(&path, &data)?;
        let response = client
            .grant(&[
                ("grant_type", "refresh_token"),
                ("client_id", &id),
                ("refresh_token", &refresh),
                ("resource", RESOURCE),
            ])
            .await;
        let latched = data.registrations[i].clone();
        let slot = &mut data.registrations[i].tokens;
        match response {
            Ok(body) => *slot = Some(Tokens::parse(&body, slot.as_ref())?),
            Err(SubscriptionError::ExpiredGrant) => *slot = None,
            Err(error) => {
                if !matches!(
                    error,
                    SubscriptionError::AmbiguousExchange | InvalidCredentials
                ) {
                    slot.as_mut().unwrap().refresh_pending = false;
                    self.write_file(&path, &data)?;
                }
                return Err(error);
            }
        }
        if let Err(error) = self.write_retrying(&path, &data).await {
            let Some(t) = &data.registrations[i].tokens else {
                return Err(error);
            };
            renewals().insert(
                path,
                Renewal {
                    host: data.ext_agent_host_id,
                    index: i,
                    latched,
                    renewed: data.registrations[i].clone(),
                },
            );
            tracing::warn!(
                "ChatGPT plan renewal could not be saved. Using it for this session only."
            );
            return t.access(i).map(SubscriptionAccess::unpersisted);
        }
        data.registrations[i]
            .tokens
            .as_ref()
            .ok_or(SubscriptionError::ExpiredGrant)?
            .access(i)
    }

    pub(super) async fn plan_logout(
        &self,
        account: Option<&str>,
        client: Result<TokenClient>,
    ) -> Result<()> {
        self.supersede_sign_ins(Plan);
        let path = self.plan_path();
        let pending = take_renewal(&path, account);
        if !self.plan_exists()? && (!plan_enabled() || !path.parent().is_some_and(Path::exists)) {
            return Ok(());
        }
        let _lock = self.lock().await?;
        let pending = take_renewal(&path, account).or(pending);
        let cleanup = self.sweep_temps(false);
        if !self.plan_exists()? {
            return cleanup;
        }
        let mut data = self.read_registrations()?;
        if let Some(entry) = pending {
            entry.restore(&mut data);
        }
        let mut confirmed = true;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for (i, r) in data.registrations.iter_mut().enumerate() {
            if account.is_some_and(|a| a != (i + 1).to_string()) {
                continue;
            }
            if let Some(t) = &r.tokens {
                if let Some(refresh) = &t.refresh_token {
                    confirmed &= match &client {
                        Ok(c) => matches!(
                            tokio::time::timeout_at(deadline, c.revoke(&r.client_id, refresh))
                                .await,
                            Ok(true)
                        ),
                        Err(_) => false,
                    };
                } else {
                    confirmed = false;
                }
                r.tokens = None;
            }
        }
        self.write_retrying(&path, &data).await?;
        if account.is_none_or(|a| data.selected.is_some_and(|i| a == (i + 1).to_string())) {
            self.forget_model_cache(Plan);
        }
        cleanup?;
        if confirmed {
            Ok(())
        } else {
            Err(SubscriptionError::Revocation)
        }
    }
}

impl TokenClient {
    async fn send_plan(
        &self,
        url: &str,
        form: Option<&[(&str, &str)]>,
    ) -> Result<reqwest::Response> {
        let method = if form.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let client = if url == DISCOVERY || url == Plan.token_url() {
            self.client.clone()
        } else {
            self.client
                .plan_endpoint(method.clone(), url)
                .ok_or(InvalidCredentials)?
        };
        let builder = client.request(method, url);
        let request = match form {
            Some(fields) => builder.form(fields),
            None => builder,
        }
        .build()
        .map_err(|_| SubscriptionError::Network)?;
        #[cfg(test)]
        if self.endpoint.is_some() {
            return self.send_local(request).await;
        }
        client
            .execute(request)
            .await
            .map_err(|e| flow::exchange_send_error(&e, flow::configured_ca_bundle()))
    }

    #[cfg(test)]
    async fn send_local(&self, mut request: reqwest::Request) -> Result<reqwest::Response> {
        let mut local = url::Url::parse(self.endpoint.as_deref().unwrap()).unwrap();
        assert!(local.host_str() == Some("127.0.0.1"));
        local.set_path(request.url().path());
        *request.url_mut() = local;
        let client =
            fuigo_extra_ca::build_reqwest_client(|b| b.redirect(reqwest::redirect::Policy::none()))
                .unwrap();
        fuigo_extra_ca::dispatch::execute(&client, request)
            .await
            .map_err(|e| flow::exchange_send_error(&e, None))
    }

    async fn grant(&self, form: &[(&str, &str)]) -> Result<Value> {
        tokio::time::timeout(Duration::from_secs(25), async {
            let response = self.send_plan(Plan.token_url(), Some(form)).await?;
            let status = response.status().as_u16();
            if status == 200 {
                return flow::read_response(response).await;
            }
            if (400..500).contains(&status)
                && status != 429
                && let Ok(body) = flow::read_body(response, 65536).await
            {
                return Err(grant_error(&body, status));
            }
            Err(SubscriptionError::Http(status))
        })
        .await
        .map_err(|_| SubscriptionError::AmbiguousExchange)?
    }

    async fn discover(&self, field: &str) -> Result<String> {
        let doc = flow::read_response(self.send_plan(DISCOVERY, None).await?).await?;
        if doc["issuer"] != Plan.issuer() {
            return Err(InvalidCredentials);
        }
        doc[field]
            .as_str()
            .filter(|url| *url != DISCOVERY && *url != Plan.token_url())
            .map(str::to_owned)
            .ok_or(InvalidCredentials)
    }

    async fn revoke(&self, id: &str, refresh: &str) -> bool {
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let Ok(url) = self.discover("revocation_endpoint").await else {
                continue;
            };
            if let Ok(response) = self
                .send_plan(
                    &url,
                    Some(&[
                        ("client_id", id),
                        ("token", refresh),
                        ("token_type_hint", "refresh_token"),
                    ]),
                )
                .await
                && !response.status().is_server_error()
            {
                return response.status().as_u16() == 200;
            }
        }
        false
    }

    async fn subject(&self, token: &str, client_id: &str, nonce: &str) -> Result<String> {
        use jsonwebtoken::{Algorithm, DecodingKey, Validation};
        crate::auth::jwt::ensure_jwt_crypto_provider();
        let header = jsonwebtoken::decode_header(token).map_err(|_| InvalidCredentials)?;
        if header.alg != Algorithm::RS256 {
            return Err(InvalidCredentials);
        }
        let kid = header.kid.ok_or(InvalidCredentials)?;
        let url = self.discover("jwks_uri").await?;
        let keys = flow::read_response(self.send_plan(&url, None).await?).await?;
        let matches: Vec<_> = keys["keys"]
            .as_array()
            .ok_or(InvalidCredentials)?
            .iter()
            .filter(|key| key["kid"] == kid)
            .collect();
        if matches.len() != 1
            || matches[0]["kty"] != "RSA"
            || !(matches[0]["alg"].is_null() || matches[0]["alg"] == "RS256")
            || !(matches[0]["use"].is_null() || matches[0]["use"] == "sig")
        {
            return Err(InvalidCredentials);
        }
        let jwks: jsonwebtoken::jwk::JwkSet =
            serde_json::from_value(keys).map_err(|_| InvalidCredentials)?;
        let key = DecodingKey::from_jwk(jwks.find(&kid).ok_or(InvalidCredentials)?)
            .map_err(|_| InvalidCredentials)?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[Plan.issuer()]);
        validation.set_audience(&[client_id]);
        validation.required_spec_claims = ["iss", "sub", "aud", "exp"]
            .into_iter()
            .map(String::from)
            .collect();
        let claims = jsonwebtoken::decode::<Value>(token, &key, &validation)
            .map_err(|_| InvalidCredentials)?
            .claims;
        if claims["nonce"] != nonce
            || claims["iss"] != Plan.issuer()
            || !(claims["aud"] == client_id
                || claims["aud"]
                    .as_array()
                    .is_some_and(|aud| aud.len() == 1 && aud[0] == client_id))
            || claims["exp"].as_u64().is_none_or(|exp| exp <= now())
        {
            return Err(InvalidCredentials);
        }
        claims["sub"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or(InvalidCredentials)
    }
}

fn grant_error(body: &Value, status: u16) -> SubscriptionError {
    match body["error"]["code"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .or_else(|| body["code"].as_str())
    {
        Some(
            "invalid_grant"
            | "invalid_refresh_token"
            | "token_expired"
            | "refresh_token_expired"
            | "refresh_token_invalidated"
            | "refresh_token_reused",
        ) => SubscriptionError::ExpiredGrant,
        Some("invalid_client") => SubscriptionError::Plan(
            "OpenAI rejected the registered client. Check the client configuration.",
        ),
        _ => SubscriptionError::Http(status),
    }
}

pub async fn plan_sign_in_for_tui(account: Option<usize>) -> Result<()> {
    login(account).await?;
    let _ = catalog::refresh_catalog(Plan).await;
    Ok(())
}

pub(super) async fn login(account: Option<usize>) -> Result<()> {
    enabled()?;
    let store = default_store()?.local_store();
    login_with(store, TokenClient::new(Plan)?, account, |url| {
        crate::auth::open_browser(url)
            .map_err(|_| SubscriptionError::Plan("Could not open the system browser."))
    })
    .await
}

// None resumes the last selection. Zero adds a registration. Positive numbers are stable picker labels.
async fn login_with(
    store: SubscriptionStore,
    client: TokenClient,
    account: Option<usize>,
    mut open: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    enabled()?;
    let generation = store.supersede_sign_ins(Plan);
    let data = {
        let _lock = store.lock().await?;
        let data = store.registrations()?;
        if !store.plan_exists()? {
            store.write_file(&store.plan_path(), &data)?;
        }
        data
    };
    let index = account.map(|n| n.checked_sub(1)).unwrap_or(data.selected);
    let saved = index
        .map(|i| data.registrations.get(i).ok_or(LoginRequired))
        .transpose()?;
    let mut client_id = saved.map(|r| r.client_id.clone());
    let mut retry = true;
    loop {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|_| SubscriptionError::Listener)?;
        let redirect = format!(
            "http://{}/auth/callback",
            listener
                .local_addr()
                .map_err(|_| SubscriptionError::Listener)?
        );
        let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let nonce = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let pkce = crate::auth::oidc::protocol::generate_pkce();
        let mut url =
            url::Url::parse(Plan.authorize_url()).map_err(|_| SubscriptionError::Callback)?;
        url.query_pairs_mut().extend_pairs([
            (
                "client_id",
                client_id.as_deref().unwrap_or(Plan.client_id()),
            ),
            ("ext_agent_host_id", &data.ext_agent_host_id),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", Plan.scope()),
            ("resource", RESOURCE),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &pkce.code_challenge),
            ("code_challenge_method", "S256"),
        ]);
        if client_id.is_none() {
            url.query_pairs_mut()
                .append_pair("agent_name_hint", "Fuigo");
        } else if saved
            .and_then(|r| r.tokens.as_ref())
            .is_some_and(|t| !t.permitted())
        {
            url.query_pairs_mut().append_pair("prompt", "consent");
        }
        open(url.as_str())?;
        let (code, ids) = tokio::time::timeout(
            Duration::from_secs(600),
            flow::callback_fields(&listener, None, "/auth/callback", &state),
        )
        .await
        .map_err(|_| SubscriptionError::Timeout)??;
        drop(listener);
        let id = match (client_id.as_deref(), ids.as_slice()) {
            (Some(id), []) => id,
            (Some(id), [returned]) if returned == id => id,
            (None, [id]) if issued(id) => id.as_str(),
            (None, _) => {
                return Err(SubscriptionError::Plan(
                    "ChatGPT registration is incomplete. Sign in again.",
                ));
            }
            _ => return Err(SubscriptionError::Callback),
        };
        fuigo_secrets::sent_credentials::record(&code);
        fuigo_secrets::sent_credentials::record(&pkce.code_verifier);
        let result = client
            .grant(&[
                ("grant_type", "authorization_code"),
                ("client_id", id),
                ("code", &code),
                ("code_verifier", &pkce.code_verifier),
                ("redirect_uri", &redirect),
                ("resource", RESOURCE),
            ])
            .await;
        if retry && matches!(result, Err(SubscriptionError::ExpiredGrant)) {
            client_id = Some(id.to_owned());
            retry = false;
            continue;
        }
        let body = result?;
        let tokens = Tokens::parse(&body, None)?;
        let id_token = body["id_token"].as_str().ok_or(InvalidCredentials)?;
        let subject = tokio::time::timeout(
            Duration::from_secs(20),
            client.subject(id_token, id, &nonce),
        )
        .await
        .map_err(|_| SubscriptionError::Timeout)??;
        let permitted = tokens.permitted();
        let _lock = store.lock().await?;
        let mut current = store.registrations()?;
        if generation != store.sign_in_generation(Plan)
            || data.ext_agent_host_id != current.ext_agent_host_id
        {
            return Err(SubscriptionError::Cancelled);
        }
        let existing = current.registrations.iter().position(|r| r.client_id == id);
        if existing != index
            || existing.is_some_and(|i| current.registrations[i].subject != subject)
        {
            return Err(InvalidCredentials);
        }
        if let Some(entry) = renewals().get(&store.plan_path()) {
            entry.restore(&mut current);
        }
        let i = index.unwrap_or(current.registrations.len());
        let record = Registration {
            client_id: id.to_owned(),
            subject,
            tokens: Some(tokens),
        };
        if index.is_some() {
            current.registrations[i] = record;
        } else {
            current.registrations.push(record);
        }
        let selected = current
            .selected
            .and_then(|j| current.registrations[j].tokens.as_ref());
        if permitted || !selected.is_some_and(Tokens::usable) {
            current.selected = Some(i);
            store.forget_model_cache(Plan);
        }
        let first = permitted && !current.welcomed;
        current.welcomed |= first;
        store.write_retrying(&store.plan_path(), &current).await?;
        renewals().remove(&store.plan_path());
        if first {
            NOTICE.store(true, Ordering::Relaxed);
        }
        return if permitted {
            Ok(())
        } else {
            Err(NO_PERMISSION)
        };
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "loopback fixtures and private temporary homes"
)]
mod tests;
