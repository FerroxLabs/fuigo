#![allow(
    clippy::disallowed_methods,
    reason = "fixture files are in the test's temporary Remote store"
)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::task::Poll;

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};

use super::*;

const HOST: &str = "remote-auth.test";
const ORIGIN: &str = "https://remote-auth.test";
const ISSUER: &str = "https://remote-auth.test/auth/v1";
pub(crate) const PUBLIC_KEY: &str = "synthetic-project";
pub(crate) const ADDRESS: &str = "member@example.test";
pub(crate) const CODE: &str = "fake-code";
pub(crate) const REFRESH: &str = "synthetic-refresh";
pub(crate) const ROTATED: &str = "synthetic-rotated-refresh";
const SUBJECT: Uuid = Uuid::from_u128(42);
const SESSION_ID: Uuid = Uuid::from_u128(43);

#[derive(Default)]
struct Counts {
    otp: AtomicUsize,
    verify: AtomicUsize,
    user: AtomicUsize,
    refresh: AtomicUsize,
    logout: AtomicUsize,
    jwks: AtomicUsize,
    behavior: AtomicU8,
    refresh_tokens: Mutex<Vec<String>>,
    refresh_reply: Mutex<Option<(u16, Value)>>,
    refresh_delay_ms: AtomicU64,
    user_reply: Mutex<Option<(u16, Value)>>,
    jwks_down: AtomicBool,
    /// The key id of a renewed token when set: none, or one the key set does not name.
    refresh_kid: Mutex<Option<Option<&'static str>>>,
    jwks_duplicate: AtomicBool,
}

fn reply(status: u16, body: &Value) -> Response {
    let status = axum::http::StatusCode::from_u16(status).unwrap();
    (status, axum::Json(body.clone())).into_response()
}

struct Fake {
    counts: Arc<Counts>,
    jwks: Value,
    encoding: EncodingKey,
    address: std::net::SocketAddr,
    ca_pem: String,
}

impl Fake {
    fn token(&self, expiry: u64) -> String {
        self.sign(&Self::claims(expiry))
    }

    fn claims(expiry: u64) -> Value {
        json!({
            "iss": ISSUER, "aud": "authenticated", "sub": SUBJECT, "session_id": SESSION_ID,
            "exp": expiry, "iat": now(), "role": "authenticated", "is_anonymous": false,
            "app_metadata": { "email_verified": true }
        })
    }

    fn sign(&self, claims: &Value) -> String {
        self.sign_with_kid(claims, Some("fake-signing-key"))
    }

    fn sign_with_kid(&self, claims: &Value, kid: Option<&str>) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = kid.map(str::to_owned);
        jsonwebtoken::encode(&header, claims, &self.encoding).unwrap()
    }
}

async fn handle(State(fake): State<Arc<Fake>>, req: Request<Body>) -> Response {
    use axum::http::{Method, StatusCode as Status};
    let (parts, body) = req.into_parts();
    let bearer = parts.headers.get("authorization").is_some();
    assert!(
        parts
            .headers
            .get("apikey")
            .is_some_and(|key| key == PUBLIC_KEY)
    );
    assert!(parts.headers.get("cookie").is_none());
    let body = axum::body::to_bytes(body, 4_096).await.unwrap();
    let request = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    let state = fake.counts.behavior.load(Ordering::SeqCst);
    let response = |status, value| (status, axum::Json(value)).into_response();
    match (parts.method, parts.uri.path(), parts.uri.query()) {
        (Method::POST, "/auth/v1/otp", None) => {
            assert!(!bearer);
            assert!(request == json!({"email": ADDRESS, "create_user": false}));
            fake.counts.otp.fetch_add(1, Ordering::SeqCst);
            match state {
                1 => response(Status::BAD_REQUEST, json!({"error_code":"captcha_failed"})),
                2 => response(Status::BAD_REQUEST, json!({"error_code":"user_not_found"})),
                3 => response(Status::TOO_MANY_REQUESTS, json!({})),
                8 => (
                    Status::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/auth/v1/user")],
                )
                    .into_response(),
                _ => Status::NO_CONTENT.into_response(),
            }
        }
        (Method::POST, "/auth/v1/verify", None) => {
            assert!(!bearer);
            fake.counts.verify.fetch_add(1, Ordering::SeqCst);
            if state == 1 {
                return response(Status::BAD_REQUEST, json!({"error_code":"captcha_failed"}));
            }
            if request != json!({"email": ADDRESS, "token": CODE, "type":"email"}) || state == 4 {
                return Status::UNAUTHORIZED.into_response();
            }
            response(
                Status::OK,
                json!({"access_token":fake.token(now() + 30),"refresh_token":REFRESH}),
            )
        }
        (Method::GET, "/auth/v1/.well-known/jwks.json", None) => {
            assert!(!bearer && body.is_empty());
            fake.counts.jwks.fetch_add(1, Ordering::SeqCst);
            if fake.counts.jwks_down.load(Ordering::SeqCst) {
                return Status::SERVICE_UNAVAILABLE.into_response();
            }
            if fake.counts.jwks_duplicate.load(Ordering::SeqCst) {
                let key = fake.jwks["keys"][0].clone();
                return response(Status::OK, json!({"keys": [key.clone(), key]}));
            }
            response(Status::OK, fake.jwks.clone())
        }
        (Method::GET, "/auth/v1/user", None) => {
            assert!(bearer && body.is_empty());
            fake.counts.user.fetch_add(1, Ordering::SeqCst);
            if let Some((status, body)) = fake.counts.user_reply.lock().unwrap().as_ref() {
                return reply(*status, body);
            }
            if state == 8 {
                return (
                    Status::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/auth/v1/otp")],
                )
                    .into_response();
            }
            let email = if state == 5 {
                "wrong@example.test"
            } else {
                ADDRESS
            };
            response(
                Status::OK,
                json!({"id": SUBJECT, "email": email, "is_anonymous":false}),
            )
        }
        (Method::POST, "/auth/v1/token", Some("grant_type=refresh_token")) => {
            assert!(!bearer);
            let token = request["refresh_token"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            fake.counts.refresh_tokens.lock().unwrap().push(token);
            fake.counts.refresh.fetch_add(1, Ordering::SeqCst);
            if state == 8 {
                return (
                    Status::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/auth/v1/user")],
                )
                    .into_response();
            }
            let delay = fake.counts.refresh_delay_ms.load(Ordering::SeqCst);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            if let Some((status, body)) = fake.counts.refresh_reply.lock().unwrap().as_ref() {
                return reply(*status, body);
            }
            if state == 6 {
                return Response::new(Body::from_stream(futures::stream::once(async {
                    Err::<&'static [u8], _>(io::Error::other("fixture lost the issued response"))
                })));
            }
            let kid = fake
                .counts
                .refresh_kid
                .lock()
                .unwrap()
                .unwrap_or(Some("fake-signing-key"));
            let access = fake.sign_with_kid(&Fake::claims(now() + 3600), kid);
            response(
                Status::OK,
                json!({"access_token":access,"refresh_token":ROTATED}),
            )
        }
        (Method::POST, "/auth/v1/logout", Some("scope=local" | "scope=global")) => {
            assert!(bearer && request == json!({}));
            fake.counts.logout.fetch_add(1, Ordering::SeqCst);
            if state == 7 {
                Status::SERVICE_UNAVAILABLE.into_response()
            } else {
                Status::NO_CONTENT.into_response()
            }
        }
        _ => panic!("unexpected local Auth operation"),
    }
}

async fn local_fake() -> (Arc<Counts>, impl Fn() -> AuthClient, Arc<Fake>) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut config = CertificateParams::new(Vec::<String>::new()).unwrap();
    config.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = config.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec![HOST.to_owned()])
        .unwrap()
        .signed_by(&key, &ca, &ca_key)
        .unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend.local_addr().unwrap();
    let tls_front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front_addr = tls_front.local_addr().unwrap();
    let counts = Arc::new(Counts::default());
    let signing = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let der = signing.public_key_der();
    let point = &der[der.len() - 65..];
    assert_eq!(point[0], 4);
    let fake = Arc::new(Fake {
        counts: counts.clone(),
        jwks: json!({"keys":[{"kid":"fake-signing-key","kty":"EC","alg":"ES256","crv":"P-256",
            "x":URL_SAFE_NO_PAD.encode(&point[1..33]), "y":URL_SAFE_NO_PAD.encode(&point[33..65])
        }]}),
        encoding: EncodingKey::from_ec_der(&signing.serialize_der()),
        address: front_addr,
        ca_pem: ca.pem(),
    });
    let app = Router::new().fallback(handle).with_state(fake.clone());
    tokio::spawn(async move { axum::serve(backend, app).await.unwrap() });
    tokio::spawn(async move {
        while let Ok((socket, _)) = tls_front.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(socket).await
                    && let Ok(mut backend) = tokio::net::TcpStream::connect(backend_addr).await
                {
                    let _ = tokio::io::copy_bidirectional(&mut tls, &mut backend).await;
                }
            });
        }
    });
    let front = fake.clone();
    (
        counts,
        move || pinned_client(front.address, front.ca_pem.as_bytes()),
        fake,
    )
}

fn pinned_client(address: std::net::SocketAddr, ca_pem: &[u8]) -> AuthClient {
    pinned_client_with(address, ca_pem, None)
}

fn pinned_client_with(
    address: std::net::SocketAddr,
    ca_pem: &[u8],
    timeout: Option<Duration>,
) -> AuthClient {
    let ca = reqwest::Certificate::from_pem(ca_pem).unwrap();
    AuthClient::build(
        client::Pins {
            origin: ORIGIN,
            issuer: ISSUER,
            audience: "authenticated",
            public_key: PUBLIC_KEY,
        },
        |builder| {
            let builder = builder
                .no_proxy()
                .resolve(HOST, address)
                .add_root_certificate(ca.clone());
            match timeout {
                Some(timeout) => builder.timeout(timeout),
                None => builder,
            }
        },
    )
    .unwrap()
}

/// Signed in with made-up secrets at a local fake Members Auth, for the link's sentinel test. The closure lists every
/// refresh token Auth received and the access tokens it issued are signed by the fake's own key.
pub(crate) async fn signed_in(home: &Path) -> (Sessions, impl Fn() -> (usize, Vec<String>)) {
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home, Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    (sessions, move || {
        (
            seen.refresh.load(Ordering::SeqCst),
            seen.refresh_tokens.lock().unwrap().clone(),
        )
    })
}

async fn candidate(sessions: &Sessions) -> Candidate {
    let attempt = sessions.request_code(ADDRESS.to_owned()).await.unwrap();
    sessions.verify_code(attempt, CODE).await.unwrap()
}

#[tokio::test]
async fn empty_release_pins_are_signed_out_without_creating_a_store() {
    let home = tempfile::tempdir().unwrap();
    let sessions = Sessions::new(home.path());
    assert!(sessions.state().is_none());
    assert!(matches!(
        sessions.request_code(ADDRESS.to_owned()).await,
        Err(AuthError::Unavailable)
    ));
    assert!(!sessions.root.exists());
}

#[tokio::test]
async fn confirmed_login_and_two_callers_rotate_only_once() {
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let a = Sessions::with_client(home.path(), Some(client()));
    let b = Sessions::with_client(home.path(), Some(client()));
    let pending = candidate(&a).await;
    assert!(b.state().is_none());
    a.confirm(pending, true).await.unwrap();
    assert!(b.state().is_some_and(|session| session.sub == SUBJECT));
    // Let the client with the warm JWKS cache reach rotation before the second caller contends.
    let mut first = std::pin::pin!(a.relay_access(None));
    std::future::poll_fn(|cx| {
        assert!(first.as_mut().poll(cx).is_pending());
        if seen.refresh.load(Ordering::SeqCst) == 1 {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    let (two, one) = tokio::join!(biased; b.relay_access(None), first);
    let (one, two) = (one.unwrap(), two.unwrap());
    assert!(one.bearer() == two.bearer());
    assert_eq!(seen.refresh.load(Ordering::SeqCst), 1);
    assert_eq!(seen.jwks.load(Ordering::SeqCst), 1);
    assert_eq!(seen.user.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn two_processes_share_one_rotation() {
    const CHILD: &str = "FUIGO_TEST_REMOTE_ROTATION_HOME";
    const TEST: &str = "phone::auth::tests::two_processes_share_one_rotation";
    if let Some(home) = std::env::var_os(CHILD) {
        let home = PathBuf::from(home);
        let address: std::net::SocketAddr = std::fs::read_to_string(home.join("fixture-address"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(address.ip().is_loopback());
        let client = pinned_client(
            address,
            &std::fs::read(home.join("fixture-ca.pem")).unwrap(),
        );
        let sessions = Sessions::with_client(&home, Some(client));
        let access = sessions.relay_access(None).await.unwrap();
        assert!(access.session.expiry > now() + 60);
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let (seen, client, fake) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    std::fs::write(
        home.path().join("fixture-address"),
        fake.address.to_string(),
    )
    .unwrap();
    std::fs::write(home.path().join("fixture-ca.pem"), &fake.ca_pem).unwrap();
    let run = || {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command.env(CHILD, home.path()).args(["--exact", TEST]);
        async move { command.output().await.unwrap() }
    };
    let (first, second) = tokio::join!(run(), run());
    for output in [first, second] {
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }
    assert_eq!(seen.refresh.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancellation_wrong_code_captcha_throttle_and_wrong_email_do_not_replace_login() {
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    let generation = sessions.state().unwrap().login_generation;
    sessions
        .confirm(candidate(&sessions).await, false)
        .await
        .unwrap();
    assert_eq!(seen.logout.load(Ordering::SeqCst), 1);
    for mode in [1, 2, 3] {
        seen.behavior.store(mode, Ordering::SeqCst);
        let request = sessions.request_code(ADDRESS.to_owned()).await;
        assert!(match mode {
            1 => matches!(request, Err(AuthError::Captcha)),
            2 => request.is_ok(),
            _ => matches!(request, Err(AuthError::Throttled)),
        });
    }
    seen.behavior.store(0, Ordering::SeqCst);
    let mut attempt = sessions.request_code(ADDRESS.to_owned()).await.unwrap();
    assert_eq!(
        sessions.resend(&mut attempt).await,
        Err(AuthError::Throttled)
    );
    attempt.last_request -= Duration::from_secs(60);
    seen.behavior.store(1, Ordering::SeqCst);
    assert_eq!(sessions.resend(&mut attempt).await, Err(AuthError::Captcha));
    assert!(matches!(
        sessions.verify_code(attempt, CODE).await,
        Err(AuthError::Captcha)
    ));
    for mode in [0, 4, 5] {
        seen.behavior.store(mode, Ordering::SeqCst);
        let pending = sessions.request_code(ADDRESS.to_owned()).await.unwrap();
        let code = if mode == 0 { "wrong" } else { CODE };
        let verified = sessions.verify_code(pending, code).await;
        assert!(if mode == 5 {
            matches!(verified, Err(AuthError::EmailMismatch))
        } else {
            matches!(verified, Err(AuthError::Refused))
        });
    }
    assert_eq!(sessions.state().unwrap().login_generation, generation);
}

/// R-409 replaces the no-replay rule of design 3.1: a lost answer keeps the login and the same token is tried again.
#[tokio::test]
async fn lost_refresh_answer_retries_the_same_token_and_logout_prevents_pending_login() {
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    let pending = candidate(&sessions).await;
    seen.behavior.store(6, Ordering::SeqCst);
    assert!(sessions.relay_access(None).await.is_err());
    seen.behavior.store(0, Ordering::SeqCst);
    let restarted = Sessions::with_client(home.path(), Some(client()));
    assert!(restarted.state().is_some());
    assert!(restarted.relay_access(None).await.is_ok());
    assert!(
        seen.refresh_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token == REFRESH)
    );
    assert_eq!(restarted.logout(false).await.unwrap(), Logout::LocalOnly);
    assert_eq!(
        sessions.confirm(pending, true).await,
        Err(AuthError::SessionChanged)
    );
    assert!(sessions.state().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn loose_credentials_or_a_symlink_fail_closed() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    let disk = sessions.root.join(CREDENTIALS);
    std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(sessions.state().is_none());
    assert!(matches!(
        sessions.relay_access(None).await,
        Err(AuthError::Storage)
    ));
    let renamed = sessions.root.join("old");
    std::fs::rename(&disk, &renamed).unwrap();
    symlink(renamed, disk).unwrap();
    assert!(sessions.state().is_none());
    assert!(matches!(
        sessions.relay_access(None).await,
        Err(AuthError::Storage)
    ));
    assert_eq!(seen.refresh.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn jwt_claims_must_match_the_exact_members_contract_before_live_verification() {
    let (seen, client, fake) = local_fake().await;
    let client = client();
    let cases = [
        ("iss", json!("https://other.invalid/auth/v1")),
        ("iss", json!(format!("{ISSUER}/"))),
        ("aud", json!(["authenticated"])),
        ("aud", json!("other")),
        ("role", json!("anon")),
        ("sub", json!(null)),
        ("sub", json!("not-a-uuid")),
        ("session_id", json!(null)),
        ("session_id", json!(Uuid::nil())),
        ("is_anonymous", json!(true)),
        ("app_metadata", json!({})),
        ("app_metadata", json!({"email_verified":false})),
        ("app_metadata", json!({"email_verified":"true"})),
        ("exp", json!("now")),
        ("iat", json!("now + 60")),
        ("nbf", json!("now + 60")),
    ];
    for (name, value) in cases {
        let mut claims = Fake::claims(now() + 3600);
        // Read the clock for each case, just before it is verified, and stay 30 s past the 30 s allowance: signing and
        // verifying can take over a second in a full run, which moved `now + 31` inside the allowance.
        claims[name] = match value.as_str() {
            Some("now") => json!(now()),
            Some("now + 60") => json!(now() + 60),
            _ => value,
        };
        let tokens = Tokens {
            access_token: fake.sign(&claims),
            refresh_token: REFRESH.to_owned(),
        };
        assert!(
            matches!(
                client.verify(&tokens, 1, false).await,
                Err(AuthError::Refused)
            ),
            "claim {name}"
        );
    }
    let bad = Tokens {
        access_token: jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &Fake::claims(now() + 3600),
            &EncodingKey::from_secret(b"synthetic hmac secret").unwrap(),
        )
        .unwrap(),
        refresh_token: REFRESH.to_owned(),
    };
    assert!(matches!(
        client.verify(&bad, 1, false).await,
        Err(AuthError::Refused)
    ));
    assert_eq!(seen.jwks.load(Ordering::SeqCst), 1);
    assert_eq!(seen.user.load(Ordering::SeqCst), 0);
    let valid = Tokens {
        access_token: fake.token(now() + 3600),
        refresh_token: REFRESH.to_owned(),
    };
    assert!(client.verify(&valid, 1, false).await.is_ok());
    assert_eq!(seen.user.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Copy, Debug)]
enum Uncertain {
    Timeout,
    Throttled,
    Unavailable,
    LostAnswer,
    UnnamedRefusal,
    UnnamedForbidden,
    UserLookupDown,
    UserLookupUnnamed,
    KeyLookupDown,
    Crash,
    RenameFault,
    DirectorySyncFault,
}

impl Uncertain {
    const ALL: [Self; 12] = [
        Self::Timeout,
        Self::Throttled,
        Self::Unavailable,
        Self::LostAnswer,
        Self::UnnamedRefusal,
        Self::UnnamedForbidden,
        Self::UserLookupDown,
        Self::UserLookupUnnamed,
        Self::KeyLookupDown,
        Self::Crash,
        Self::RenameFault,
        Self::DirectorySyncFault,
    ];
}

fn saved_refresh_token(sessions: &Sessions) -> Option<String> {
    let record = sessions.read().ok()?;
    Some(record.credentials?.tokens.refresh_token.clone())
}

/// R-409: no network, a timeout, 429, 5xx, an unreadable answer, a 4xx without a named refusal, a failed key or
/// user lookup after the renewal, a crash before the save and a failed local save all keep the login; the next
/// call succeeds with the SAME saved refresh token.
#[tokio::test]
async fn an_uncertain_renewal_keeps_the_login_and_retries_the_same_token() {
    for case in Uncertain::ALL {
        let home = tempfile::tempdir().unwrap();
        let (seen, client, fake) = local_fake().await;
        let mut sessions = Sessions::with_client(home.path(), Some(client()));
        sessions
            .confirm(candidate(&sessions).await, true)
            .await
            .unwrap();
        let mut failing = None;
        match case {
            Uncertain::Timeout => {
                seen.refresh_delay_ms.store(3_000, Ordering::SeqCst);
                failing = Some(Sessions::with_client(
                    home.path(),
                    Some(pinned_client_with(
                        fake.address,
                        fake.ca_pem.as_bytes(),
                        Some(Duration::from_millis(300)),
                    )),
                ));
            }
            Uncertain::Throttled => *seen.refresh_reply.lock().unwrap() = Some((429, json!({}))),
            Uncertain::Unavailable => {
                *seen.refresh_reply.lock().unwrap() = Some((503, json!({"code": 503})));
            }
            Uncertain::LostAnswer => seen.behavior.store(6, Ordering::SeqCst),
            Uncertain::UnnamedRefusal => {
                *seen.refresh_reply.lock().unwrap() =
                    Some((400, json!({"code": 400, "error_code": "validation_failed"})));
            }
            Uncertain::UnnamedForbidden => {
                *seen.refresh_reply.lock().unwrap() = Some((403, json!({"msg": "forbidden"})));
            }
            Uncertain::UserLookupDown => {
                *seen.user_reply.lock().unwrap() = Some((503, json!({})));
            }
            Uncertain::UserLookupUnnamed => {
                *seen.user_reply.lock().unwrap() =
                    Some((401, json!({"error_code": "no_authorization"})));
            }
            Uncertain::KeyLookupDown => {
                seen.jwks_down.store(true, Ordering::SeqCst);
                failing = Some(Sessions::with_client(home.path(), Some(client())));
            }
            Uncertain::RenameFault => sessions.rotation_fault = Some(store::WriteFault::Rename),
            Uncertain::DirectorySyncFault => {
                sessions.rotation_fault = Some(store::WriteFault::DirectorySync);
            }
            // Members Auth rotates the token but its answer arrives only after the process died.
            Uncertain::Crash => seen.refresh_delay_ms.store(1_000, Ordering::SeqCst),
        }
        let failing = failing.as_ref().unwrap_or(&sessions);
        if matches!(case, Uncertain::Crash) {
            // The process dies after Members Auth received the renewal, before the answer is saved.
            let mut call = std::pin::pin!(failing.relay_access(None));
            std::future::poll_fn(|cx| {
                assert!(call.as_mut().poll(cx).is_pending());
                if seen.refresh.load(Ordering::SeqCst) == 1 {
                    Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
        } else {
            assert!(failing.relay_access(None).await.is_err(), "{case:?}");
        }
        assert!(
            saved_refresh_token(&sessions).is_some(),
            "{case:?} ended the login"
        );
        seen.refresh_delay_ms.store(0, Ordering::SeqCst);
        seen.behavior.store(0, Ordering::SeqCst);
        seen.jwks_down.store(false, Ordering::SeqCst);
        *seen.refresh_reply.lock().unwrap() = None;
        *seen.user_reply.lock().unwrap() = None;
        let restarted = Sessions::with_client(home.path(), Some(client()));
        assert!(restarted.state().is_some(), "{case:?}");
        let access = restarted.relay_access(None).await;
        assert!(access.is_ok(), "{case:?}: the next call did not succeed");
        let sent = seen.refresh_tokens.lock().unwrap().clone();
        assert!(
            !sent.is_empty() && sent.iter().all(|token| token == REFRESH),
            "{case:?}: {} renewals, not all with the saved token",
            sent.len()
        );
        assert!(restarted.state().is_some(), "{case:?}");
    }
}

/// R-409: a failed key lookup after a renewal (no key id, one the complete key set does not name, a duplicated key)
/// is uncertain and keeps the login; the next call succeeds with the SAME saved refresh token. At sign-in it refuses.
#[tokio::test]
async fn a_failed_key_lookup_after_a_renewal_keeps_the_login() {
    let cases = [
        ("no key id", Some(None), false),
        ("empty key id", Some(Some("")), false),
        ("unknown key id", Some(Some("unknown-signing-key")), false),
        ("duplicated key", None, true),
    ];
    for (case, kid, duplicate) in cases {
        let home = tempfile::tempdir().unwrap();
        let (seen, client, fake) = local_fake().await;
        let sessions = Sessions::with_client(home.path(), Some(client()));
        sessions
            .confirm(candidate(&sessions).await, true)
            .await
            .unwrap();
        *seen.refresh_kid.lock().unwrap() = kid;
        seen.jwks_duplicate.store(duplicate, Ordering::SeqCst);
        // A client without the key set cached, so the duplicated set is the one it fetches.
        let failing = Sessions::with_client(home.path(), Some(client()));
        assert_eq!(
            failing.relay_access(None).await.err(),
            Some(AuthError::Reconnecting),
            "{case}"
        );
        assert_eq!(
            saved_refresh_token(&sessions).as_deref(),
            Some(REFRESH),
            "{case} ended the login"
        );
        if let Some(kid) = kid {
            let tokens = Tokens {
                access_token: fake.sign_with_kid(&Fake::claims(now() + 3600), kid),
                refresh_token: REFRESH.to_owned(),
            };
            assert_eq!(
                client().verify(&tokens, 1, false).await.err(),
                Some(AuthError::Refused),
                "{case} at sign-in"
            );
        }
        *seen.refresh_kid.lock().unwrap() = None;
        seen.jwks_duplicate.store(false, Ordering::SeqCst);
        let restarted = Sessions::with_client(home.path(), Some(client()));
        assert!(restarted.relay_access(None).await.is_ok(), "{case}");
        let sent = seen.refresh_tokens.lock().unwrap().clone();
        assert!(
            sent.len() > 1 && sent.iter().all(|token| token == REFRESH),
            "{case}: {} renewals, not all with the saved token",
            sent.len()
        );
        assert!(restarted.state().is_some(), "{case}");
    }
}

/// A logout clears the record without the lock (it never waits for one); a renewal that held the lock meanwhile
/// does not save its pair over the cleared record, and ends that pair.
#[tokio::test]
async fn a_renewal_never_restores_a_login_cleared_meanwhile() {
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    seen.refresh_delay_ms.store(1_000, Ordering::SeqCst);
    let mut call = std::pin::pin!(sessions.relay_access(None));
    std::future::poll_fn(|cx| {
        assert!(call.as_mut().poll(cx).is_pending());
        if seen.refresh.load(Ordering::SeqCst) == 1 {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
    let generation = sessions.read().unwrap().generation + 1;
    sessions
        .write(&Record {
            generation,
            credentials: None,
        })
        .unwrap();
    assert_eq!(call.await.err(), Some(AuthError::SessionChanged));
    assert!(saved_refresh_token(&sessions).is_none());
    assert_eq!(sessions.read().unwrap().generation, generation);
    assert!(sessions.state().is_none());
    assert_eq!(seen.logout.load(Ordering::SeqCst), 1);
}

/// Logout clears this computer at once while another process holds the credentials lock.
#[tokio::test]
async fn logout_clears_this_computer_without_waiting_for_the_lock() {
    let home = tempfile::tempdir().unwrap();
    let (_, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    // As the product takes it: a process that another test starts at this moment inherits the lock until its exec.
    let held = store::lock(&sessions.root, LOCK).unwrap();
    let mut logout = std::pin::pin!(sessions.logout(false));
    let mut done = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while saved_refresh_token(&sessions).is_some() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "logout waited for the credentials lock"
        );
        if done.is_none() {
            done = tokio::time::timeout(Duration::from_millis(25), logout.as_mut())
                .await
                .ok();
        } else {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    assert!(sessions.state().is_none());
    drop(held);
    let result = match done {
        Some(result) => result,
        None => logout.await,
    };
    assert_eq!(result, Ok(Logout::LocalOnly));
}

/// REM/R2 review NOTE 5: a commit lock held elsewhere (a sandboxed command can flock it) waits on the timer, never
/// on the runtime thread.
#[tokio::test]
async fn a_held_commit_lock_never_blocks_the_runtime_thread() {
    let home = tempfile::tempdir().unwrap();
    let (sessions, _) = signed_in(home.path()).await;
    // As the product takes it: a process that another test starts at this moment inherits the lock until its exec.
    let held = store::lock(&sessions.root, COMMIT).unwrap();
    let mut logout = std::pin::pin!(sessions.logout(false));
    let started = std::time::Instant::now();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), logout.as_mut())
            .await
            .is_err()
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the lock wait blocked the runtime thread"
    );
    drop(held);
    assert_eq!(logout.await, Ok(Logout::LocalOnly));
}

/// NOTES-2 item 1: a commit lock held past both bounds leaves the login exactly as it was and says plainly that this
/// computer is NOT signed out; logout never writes without the lock.
#[tokio::test]
async fn a_logout_without_the_commit_lock_says_this_computer_is_not_signed_out() {
    let home = tempfile::tempdir().unwrap();
    let (sessions, _) = signed_in(home.path()).await;
    let before = std::fs::read(sessions.root.join(CREDENTIALS)).unwrap();
    // As the product takes it: a process that another test starts at this moment inherits the lock until its exec.
    let held = store::lock(&sessions.root, COMMIT).unwrap();
    let started = std::time::Instant::now();
    let result = sessions.logout(false).await;
    assert!(started.elapsed() > Duration::from_secs(10), "no second try");
    assert_eq!(result, Err(AuthError::NotSignedOut));
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("This computer is NOT signed out")
    );
    assert_eq!(
        std::fs::read(sessions.root.join(CREDENTIALS)).unwrap(),
        before
    );
    assert!(sessions.state().is_some());
    drop(held);
}

/// NOTES-2 item 1: a renewal still inside its commit window saves after the first lock bound; the logout's second
/// try clears after it, so a logout that reports success can never be undone by that save.
#[tokio::test]
async fn a_renewal_inside_its_window_never_brings_back_a_reported_logout() {
    let home = tempfile::tempdir().unwrap();
    let (sessions, _) = signed_in(home.path()).await;
    let renewed = std::fs::read(sessions.root.join(CREDENTIALS)).unwrap();
    let root = sessions.root.clone();
    // As the product takes it: a process that another test starts at this moment inherits the lock until its exec.
    let held = store::lock(&root, COMMIT).unwrap();
    let renewal = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(11));
        store::replace(&root, CREDENTIALS, |file| {
            use std::io::Write as _;
            file.write_all(&renewed)
        })
        .unwrap();
        drop(held);
    });
    let result = sessions.logout(false).await;
    renewal.join().unwrap();
    assert!(matches!(result, Ok(Logout::Confirmed | Logout::LocalOnly)));
    assert!(saved_refresh_token(&sessions).is_none());
    assert!(sessions.state().is_none());
}

/// R-409 and R-408: only a named refusal ends the login, as a string in `code` or `error_code`.
#[tokio::test]
async fn only_a_named_refusal_ends_the_login() {
    let cases = [
        (
            true,
            400,
            json!({"code": 400, "error_code": "refresh_token_not_found"}),
        ),
        (
            true,
            400,
            json!({"error_code": "refresh_token_already_used"}),
        ),
        (true, 400, json!({"code": "session_not_found"})),
        (true, 401, json!({"error_code": "session_expired"})),
        (
            true,
            403,
            json!({"code": 403, "error_code": "user_not_found"}),
        ),
        (true, 403, json!({"code": "bad_jwt"})),
        (true, 400, json!({"error_code": "user_banned"})),
        (false, 403, json!({"error_code": "session_not_found"})),
        (false, 401, json!({"code": "bad_jwt"})),
    ];
    for (renewal, status, body) in cases {
        let home = tempfile::tempdir().unwrap();
        let (seen, client, _) = local_fake().await;
        let sessions = Sessions::with_client(home.path(), Some(client()));
        sessions
            .confirm(candidate(&sessions).await, true)
            .await
            .unwrap();
        // `renewal`: the token request refuses; otherwise the live user check after the renewal does.
        let target = if renewal {
            &seen.refresh_reply
        } else {
            &seen.user_reply
        };
        *target.lock().unwrap() = Some((status, body.clone()));
        assert!(sessions.relay_access(None).await.is_err());
        assert!(
            saved_refresh_token(&sessions).is_none(),
            "{status} {body} kept the login"
        );
        assert!(sessions.state().is_none());
        *target.lock().unwrap() = None;
        let renewals = seen.refresh.load(Ordering::SeqCst);
        assert!(sessions.relay_access(None).await.is_err());
        assert_eq!(seen.refresh.load(Ordering::SeqCst), renewals);
    }
}

/// R-396(5): `fuigo remote logout` clears a damaged credential file, and creates nothing when never signed in.
#[cfg(unix)]
#[tokio::test]
async fn logout_clears_a_damaged_credential_file_and_creates_nothing_when_signed_out() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let (_, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    assert!(sessions.logout(false).await.is_ok());
    assert!(!sessions.root.exists());
    for damage in ["corrupt", "loose"] {
        sessions
            .confirm(candidate(&sessions).await, true)
            .await
            .unwrap();
        let disk = sessions.root.join(CREDENTIALS);
        match damage {
            "corrupt" => store::replace(&sessions.root, CREDENTIALS, |file| {
                use std::io::Write as _;
                file.write_all(br#"{"generation":1,"credentials":{"tokens":"synthetic-refresh"#)
            })
            .unwrap(),
            _ => std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o644)).unwrap(),
        }
        assert_eq!(
            sessions.logout(false).await,
            Ok(Logout::LocalOnly),
            "{damage}"
        );
        assert!(
            !std::fs::read_to_string(&disk)
                .unwrap_or_default()
                .contains(REFRESH),
            "{damage}: the refresh token is still on disk"
        );
        assert!(
            sessions
                .read()
                .is_ok_and(|record| record.credentials.is_none())
        );
    }
}

/// R-409: logout while the renewal is uncertain clears this computer and reports the server as unconfirmed.
#[tokio::test]
async fn logout_during_an_uncertain_renewal_clears_this_computer() {
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    *seen.refresh_reply.lock().unwrap() = Some((503, json!({})));
    assert_eq!(sessions.logout(false).await, Ok(Logout::LocalOnly));
    assert!(saved_refresh_token(&sessions).is_none());
    assert!(sessions.state().is_none());
}

#[tokio::test]
async fn account_change_never_inherits_a_device() {
    use crate::phone::devices::{Device, DeviceStore, PairingCounters};
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let previous = Uuid::from_u128(11);
    let mut counter = PairingCounters::default();
    let _observation = counter.observe(previous, 0);
    let mut devices = DeviceStore::new(home.path());
    devices
        .pair_confirmed(
            Device {
                sub: previous,
                device_id: "fixture".to_owned(),
                name: "Phone".to_owned(),
                x25519_pub: [3; 32],
                pairing_counter: 0,
                paired_unix: 1,
                last_seen_unix: 1,
                push: None,
                confirmation: String::new(),
            },
            &counter,
            &crate::phone::keys::StaticKey::from_bytes([5; 32]),
        )
        .unwrap();
    let sessions = Sessions::with_client(home.path(), Some(client()));
    assert_eq!(
        sessions.confirm(candidate(&sessions).await, true).await,
        Err(AuthError::OtherSubject)
    );
    assert!(sessions.state().is_none());
    assert_eq!(seen.logout.load(Ordering::SeqCst), 1);
    assert!(devices.devices()[0].sub == previous);
}

#[cfg(unix)]
#[tokio::test]
async fn a_wrong_owner_is_refused_before_sending_a_refresh() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    std::os::unix::fs::chown(sessions.root.join(CREDENTIALS), Some(1), None).unwrap();
    assert!(sessions.state().is_none());
    assert!(matches!(
        sessions.relay_access(None).await,
        Err(AuthError::Storage)
    ));
    assert_eq!(seen.refresh.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn read_only_credential_storage_refuses_rotation_before_contact() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(home.path(), Some(client()));
    sessions
        .confirm(candidate(&sessions).await, true)
        .await
        .unwrap();
    std::fs::set_permissions(&sessions.root, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = sessions.relay_access(None).await;
    std::fs::set_permissions(&sessions.root, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(result, Err(AuthError::Storage)));
    assert_eq!(seen.refresh.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn auth_does_not_follow_redirects_and_uses_explicit_logout_scopes() {
    let (seen, client, fake) = local_fake().await;
    let client = client();
    seen.behavior.store(8, Ordering::SeqCst);
    assert_eq!(
        client.request_code(ADDRESS).await,
        Err(AuthError::Unconfirmed)
    );
    assert_eq!(seen.user.load(Ordering::SeqCst), 0);
    // Fable N9(d): the renewal and the live user check do not follow a redirect either.
    assert_eq!(
        client.refresh(REFRESH).await.err(),
        Some(AuthError::Reconnecting)
    );
    assert_eq!(seen.user.load(Ordering::SeqCst), 0);
    let tokens = Tokens {
        access_token: fake.token(now() + 300),
        refresh_token: REFRESH.to_owned(),
    };
    assert_eq!(
        client.verify(&tokens, 1, false).await.err(),
        Some(AuthError::Reconnecting)
    );
    assert_eq!(seen.user.load(Ordering::SeqCst), 1);
    assert_eq!(seen.otp.load(Ordering::SeqCst), 1);
    seen.behavior.store(0, Ordering::SeqCst);
    let access = fake.token(now() + 300);
    client.logout(&access, false).await.unwrap();
    client.logout(&access, true).await.unwrap();
    assert_eq!(seen.logout.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_relative_home_stops_before_requesting_a_code() {
    let (seen, client, _) = local_fake().await;
    let sessions = Sessions::with_client(Path::new(".relative-fuigo"), Some(client()));
    assert!(matches!(
        sessions.request_code(ADDRESS.to_owned()).await,
        Err(AuthError::Storage)
    ));
    assert_eq!(seen.otp.load(Ordering::SeqCst), 0);
}
