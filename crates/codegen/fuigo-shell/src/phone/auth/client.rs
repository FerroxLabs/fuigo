use std::time::{Duration, Instant};

use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use reqwest::{Method, Url};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::{AuthError, Result, Session, Tokens, now};

pub(super) struct Pins {
    pub origin: &'static str,
    pub issuer: &'static str,
    pub audience: &'static str,
    pub public_key: &'static str,
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    RequestCode,
    VerifyCode,
    User,
    Jwks,
    Refresh,
    LocalLogout,
    GlobalLogout,
}

impl Operation {
    fn request(self) -> (Method, &'static str) {
        match self {
            Self::RequestCode => (Method::POST, "/auth/v1/otp"),
            Self::VerifyCode => (Method::POST, "/auth/v1/verify"),
            Self::User => (Method::GET, "/auth/v1/user"),
            Self::Jwks => (Method::GET, "/auth/v1/.well-known/jwks.json"),
            Self::Refresh => (Method::POST, "/auth/v1/token?grant_type=refresh_token"),
            Self::LocalLogout => (Method::POST, "/auth/v1/logout?scope=local"),
            Self::GlobalLogout => (Method::POST, "/auth/v1/logout?scope=global"),
        }
    }

    fn destination(self, pins: &Pins) -> Result<(Method, Url)> {
        let (method, route) = self.request();
        let raw = format!("{}{route}", pins.origin);
        let url = Url::parse(&raw).map_err(|_| AuthError::Unavailable)?;
        if url.as_str() != raw
            || url.scheme() != "https"
            || url.port_or_known_default() != Some(443)
            || url
                .host_str()
                .is_none_or(|host| format!("https://{host}") != pins.origin)
        {
            return Err(AuthError::Unavailable);
        }
        crate::auth::session_delivery::service_session_url_gate(
            &raw,
            Some(pins.origin),
            "remote_members_auth",
        )
        .map_err(|_| AuthError::Unavailable)?;
        Ok((method, url))
    }
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Key>,
}

#[derive(Deserialize)]
struct Key {
    kid: Option<String>,
    kty: String,
    crv: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    key_ops: Option<Vec<String>>,
    x: Option<String>,
    y: Option<String>,
}

struct Cache {
    keys: Vec<Key>,
    fetched: Instant,
    /// False after a failed fetch: a missing key id is then unknown, not wrong.
    complete: bool,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    sub: Uuid,
    session_id: Uuid,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
    role: String,
    is_anonymous: bool,
    app_metadata: AppMetadata,
}

#[derive(Deserialize)]
struct AppMetadata {
    email_verified: bool,
}

#[derive(Deserialize)]
struct User {
    id: Uuid,
    email: String,
    is_anonymous: bool,
}

/// Members Auth sends `code` as the HTTP status number and the name in `error_code`; older answers put the name in
/// `code`. Only string values are names.
#[derive(Default, Deserialize)]
struct ErrorBody {
    error_code: Option<Value>,
    code: Option<Value>,
    msg: Option<Value>,
}

impl ErrorBody {
    fn names(&self) -> impl Iterator<Item = &str> {
        [&self.error_code, &self.code]
            .into_iter()
            .filter_map(|value| value.as_ref()?.as_str())
    }

    fn named(&self, names: &[&str]) -> bool {
        self.names().any(|name| names.contains(&name))
    }
}

/// R-408: a revoked session, a deleted or banned user and a bad token, the same list as the relay.
const SIGNED_OUT: &[&str] = &[
    "session_not_found",
    "session_expired",
    "user_not_found",
    "bad_jwt",
    "user_banned",
];
/// R-409: the token request's own refusals of a refresh token.
const REFRESH_REFUSED: &[&str] = &["refresh_token_not_found", "refresh_token_already_used"];

pub(super) struct AuthClient {
    pins: Pins,
    http: reqwest::Client,
    jwks: Mutex<Option<Cache>>,
}

impl AuthClient {
    pub(super) fn production() -> Result<Self> {
        Self::build(super::MEMBERS.ok_or(AuthError::Unavailable)?, |builder| {
            builder
        })
    }

    pub(super) fn build(
        pins: Pins,
        extend: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<Self> {
        if pins.public_key.is_empty() || pins.issuer.is_empty() || pins.audience.is_empty() {
            return Err(AuthError::Unavailable);
        }
        Operation::User.destination(&pins)?;
        let http = fuigo_extra_ca::build_reqwest_client(|builder| {
            extend(
                builder
                    .https_only(true)
                    .timeout(Duration::from_secs(15))
                    .redirect(reqwest::redirect::Policy::none()),
            )
        })
        .map_err(|_| AuthError::Unavailable)?;
        Ok(Self {
            pins,
            http,
            jwks: Mutex::new(None),
        })
    }

    async fn send(
        &self,
        op: Operation,
        body: Option<Value>,
        bearer: Option<&str>,
    ) -> Result<reqwest::Response> {
        let (method, url) = op.destination(&self.pins)?;
        fuigo_secrets::sent_credentials::record(self.pins.public_key);
        let mut key = reqwest::header::HeaderValue::from_str(self.pins.public_key)
            .map_err(|_| AuthError::Unavailable)?;
        key.set_sensitive(true);
        let mut req = self
            .http
            .request(method, url)
            .header("apikey", key)
            .header(reqwest::header::CACHE_CONTROL, "no-store");
        if let Some(bearer) = bearer {
            fuigo_secrets::sent_credentials::record(bearer);
            req = req.bearer_auth(bearer);
        }
        if let Some(body) = &body {
            req = req.json(body);
        }
        let response = fuigo_extra_ca::dispatch::send(req).await.map_err(|error| {
            if error.is_connect() {
                AuthError::NotConnected
            } else {
                AuthError::Unconfirmed
            }
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let error = response.json::<ErrorBody>().await.unwrap_or_default();
        // R-409 and R-408: a renewal or live check ends a login only on a named refusal; anything else is uncertain.
        let status_in = |codes: &[u16]| codes.contains(&status.as_u16());
        match op {
            Operation::Refresh
                if status_in(&[400, 401, 403])
                    && (error.named(REFRESH_REFUSED) || error.named(SIGNED_OUT)) =>
            {
                return Err(AuthError::SignedOut);
            }
            Operation::User if status_in(&[401, 403]) && error.named(SIGNED_OUT) => {
                return Err(AuthError::SignedOut);
            }
            _ => {}
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(AuthError::Throttled);
        }
        if matches!(op, Operation::Refresh | Operation::User | Operation::Jwks) {
            return Err(AuthError::Reconnecting);
        }
        if error.named(&["captcha_failed"])
            || error
                .msg
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|msg| msg.to_ascii_lowercase().contains("captcha"))
        {
            return Err(AuthError::Captcha);
        }
        if matches!(op, Operation::RequestCode) && error.named(&["otp_disabled", "user_not_found"])
        {
            return Err(AuthError::CheckEmail);
        }
        Err(if status.is_client_error() {
            AuthError::Refused
        } else {
            AuthError::Unconfirmed
        })
    }

    pub(super) async fn request_code(&self, email: &str) -> Result<()> {
        fuigo_secrets::sent_credentials::record(email);
        let body = serde_json::json!({"email": email, "create_user": false});
        match self.send(Operation::RequestCode, Some(body), None).await {
            Ok(_) | Err(AuthError::CheckEmail) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn verify_code(&self, email: &str, code: &str) -> Result<Tokens> {
        fuigo_secrets::sent_credentials::record(code);
        self.send(
            Operation::VerifyCode,
            Some(serde_json::json!({
                "email": email, "token": code, "type": "email"
            })),
            None,
        )
        .await?
        .json()
        .await
        .map_err(|_| AuthError::Refused)
    }

    pub(super) async fn refresh(&self, token: &str) -> Result<Tokens> {
        fuigo_secrets::sent_credentials::record(token);
        self.send(
            Operation::Refresh,
            Some(serde_json::json!({"refresh_token": token})),
            None,
        )
        .await?
        .json()
        .await
        .map_err(|_| AuthError::Unconfirmed)
    }

    pub(super) async fn logout(&self, token: &str, global: bool) -> Result<()> {
        let op = if global {
            Operation::GlobalLogout
        } else {
            Operation::LocalLogout
        };
        self.send(op, Some(serde_json::json!({})), Some(token))
            .await
            .map(|_| ())
    }

    pub(super) async fn relay_logout(&self, token: &str, global: bool) -> Result<()> {
        // The link's exact destination gate: no relay pin, no logout call.
        let url = super::super::link::Destination::release()
            .ok_or(AuthError::Unavailable)?
            .control(if global { "logout-all" } else { "logout" })
            .map_err(|_| AuthError::Unavailable)?;
        fuigo_secrets::sent_credentials::record(token);
        let response = fuigo_extra_ca::dispatch::send(
            self.http
                .post(url)
                .header(reqwest::header::CACHE_CONTROL, "no-store")
                .bearer_auth(token)
                .json(&serde_json::json!({})),
        )
        .await
        .map_err(|_| AuthError::Unconfirmed)?;
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            Ok(())
        } else {
            Err(AuthError::Unconfirmed)
        }
    }

    async fn key(&self, kid: &str) -> Result<DecodingKey> {
        let mut cache = self.jwks.lock().await;
        let reload = cache.as_ref().is_none_or(|current| {
            current.fetched.elapsed() >= Duration::from_secs(300)
                || (current.fetched.elapsed() >= Duration::from_secs(30)
                    && !current
                        .keys
                        .iter()
                        .any(|key| key.kid.as_deref() == Some(kid)))
        });
        if reload {
            // Stamp the cache before requesting so an outage cannot trigger a request storm; keep the keys it had.
            let keys = cache.take().map(|old| old.keys).unwrap_or_default();
            *cache = Some(Cache {
                fetched: Instant::now(),
                keys,
                complete: false,
            });
            let fetched = match self.send(Operation::Jwks, None, None).await {
                Ok(response) => response
                    .json::<Jwks>()
                    .await
                    .map_err(|_| AuthError::Reconnecting),
                Err(error) => Err(error),
            };
            if let (Ok(fetched), Some(current)) = (fetched, cache.as_mut()) {
                current.keys = fetched.keys;
                current.complete = true;
            }
        }
        let current = cache.as_ref().ok_or(AuthError::Reconnecting)?;
        let mut matches = current
            .keys
            .iter()
            .filter(|key| key.kid.as_deref() == Some(kid));
        let Some(key) = matches.next() else {
            return Err(if current.complete {
                AuthError::Refused
            } else {
                AuthError::Reconnecting
            });
        };
        if matches.next().is_some()
            || key.kty != "EC"
            || key.crv.as_deref() != Some("P-256")
            || key.alg.as_deref().is_some_and(|alg| alg != "ES256")
            || key.usage.as_deref().is_some_and(|usage| usage != "sig")
            || key
                .key_ops
                .as_ref()
                .is_some_and(|ops| !ops.iter().any(|op| op == "verify"))
        {
            return Err(AuthError::Refused);
        }
        DecodingKey::from_ec_components(
            key.x.as_deref().ok_or(AuthError::Refused)?,
            key.y.as_deref().ok_or(AuthError::Refused)?,
        )
        .map_err(|_| AuthError::Refused)
    }

    /// `renewal`: R-409, a failed key lookup for a renewed token is uncertain, not a refusal; at sign-in it refuses.
    pub(super) async fn verify(
        &self,
        tokens: &Tokens,
        generation: u64,
        renewal: bool,
    ) -> Result<(Session, String)> {
        let header =
            jsonwebtoken::decode_header(&tokens.access_token).map_err(|_| AuthError::Refused)?;
        if header.alg != Algorithm::ES256 || tokens.refresh_token.is_empty() {
            return Err(AuthError::Refused);
        }
        let lookup = |error| match error {
            AuthError::Refused if renewal => AuthError::Reconnecting,
            error => error,
        };
        let kid = header
            .kid
            .as_deref()
            .filter(|kid| !kid.is_empty())
            .ok_or(AuthError::Refused)
            .map_err(lookup)?;
        let key = self.key(kid).await.map_err(lookup)?;
        let mut validation = Validation::new(Algorithm::ES256);
        // Typed claims below require exact string audience and check the same clock for exp, iat and nbf.
        validation.validate_exp = false;
        validation.validate_aud = false;
        let claims = jsonwebtoken::decode::<Claims>(&tokens.access_token, &key, &validation)
            .map_err(|_| AuthError::Refused)?
            .claims;
        let now = now();
        if claims.iss != self.pins.issuer
            || claims.aud != self.pins.audience
            || claims.role != "authenticated"
            || !claims.app_metadata.email_verified
            || claims.is_anonymous
            || claims.sub.is_nil()
            || claims.session_id.is_nil()
            || claims.exp <= now
            || claims.iat > now.saturating_add(30)
            || claims.nbf.is_some_and(|nbf| nbf > now.saturating_add(30))
        {
            return Err(AuthError::Refused);
        }
        let user: User = self
            .send(Operation::User, None, Some(&tokens.access_token))
            .await?
            .json()
            .await
            .map_err(|_| AuthError::Reconnecting)?;
        if user.id != claims.sub
            || user.is_anonymous
            || user.email.is_empty()
            || claims.exp <= super::now()
        {
            return Err(AuthError::Refused);
        }
        Ok((
            Session {
                sub: claims.sub,
                session_id: claims.session_id,
                expiry: claims.exp,
                login_generation: generation,
            },
            user.email,
        ))
    }
}
