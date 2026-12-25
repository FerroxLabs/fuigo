use super::*;
use axum::extract::{Query, State};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const MINTED: &str = "sk\x2dflux-ABCDEFGHIJKLMNOPQRSTUVWX1234";
const NEWER: &str = "sk\x2dflux-NEWERNEWERNEWERNEWER5678";

#[derive(Default)]
struct Seen {
    /// The `redirect_uri` the browser was sent with, per challenge.
    challenges: HashMap<String, String>,
    posts: Vec<serde_json::Value>,
    post_headers: Vec<Vec<String>>,
}

/// A local stand-in for the Flux desktop sign-in: `/desktop/authorize` redirects the "browser" to the
/// callback with a code; `/api/desktop/token` checks PKCE and the byte-identical `redirect_uri`, then answers
/// with `respond`; `/v1/models` lists one model.
struct MockFlux {
    base: String,
    seen: Arc<Mutex<Seen>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for MockFlux {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Respond = Arc<dyn Fn() -> (u16, serde_json::Value) + Send + Sync>;

async fn mock_flux(
    respond: impl Fn() -> (u16, serde_json::Value) + Send + Sync + 'static,
) -> MockFlux {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let respond: Respond = Arc::new(respond);
    let app = Router::new()
        .route(
            "/desktop/authorize",
            get(
                |State((seen, _)): State<(Arc<Mutex<Seen>>, Respond)>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let redirect = q["redirect_uri"].clone();
                    seen.lock()
                        .unwrap()
                        .challenges
                        .insert(q["code_challenge"].clone(), redirect.clone());
                    let mut to = url::Url::parse(&redirect).unwrap();
                    to.query_pairs_mut()
                        .append_pair("code", "code-1")
                        .append_pair("state", &q["state"]);
                    (
                        axum::http::StatusCode::FOUND,
                        [(axum::http::header::LOCATION, to.to_string())],
                    )
                },
            ),
        )
        .route(
            "/api/desktop/token",
            post(
                |State((seen, respond)): State<(Arc<Mutex<Seen>>, Respond)>,
                 headers: axum::http::HeaderMap,
                 Json(body): Json<serde_json::Value>| async move {
                    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(
                        body["code_verifier"].as_str().unwrap().as_bytes(),
                    ));
                    let mut seen = seen.lock().unwrap();
                    seen.posts.push(body.clone());
                    seen.post_headers
                        .push(headers.keys().map(|k| k.as_str().to_owned()).collect());
                    let bound = seen.challenges.get(&challenge).cloned();
                    let (status, reply) = if bound.as_deref() != body["redirect_uri"].as_str()
                        || body["code"] != "code-1"
                    {
                        (400, serde_json::json!({"error": "invalid_grant"}))
                    } else {
                        respond()
                    };
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        Json(reply),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/v1/models",
            get(|| async { Json(serde_json::json!({"data": [{"id": "flux-pinned-x"}]})) }),
        )
        .with_state((seen.clone(), respond));
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    MockFlux { base, seen, task }
}

fn ok_body(key: &str) -> (u16, serde_json::Value) {
    (
        200,
        serde_json::json!({
            "api_key": key, "key_prefix": "sk\x2dflux-ABCD", "name": "Fuigo on Linux",
            "key_id": "k1", "account_id": "a1", "scopes": ["inference"]
        }),
    )
}

async fn attempt(mock: &MockFlux, device: &str) -> FluxSignIn {
    FluxSignIn::bind(&format!("{}/desktop/authorize", mock.base), device)
        .await
        .unwrap()
        .with_endpoint(format!("{}/api/desktop/token", mock.base))
}

/// The "browser": follow the authorize URL to the loopback callback.
#[allow(clippy::disallowed_methods)] // the in-process fixture on loopback
async fn approve(url: String) {
    let client = reqwest::Client::new();
    let _ = client.get(url).send().await;
}

fn query(url: &str) -> Vec<(String, String)> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

async fn run(
    mock: &MockFlux,
    sink: Arc<Mutex<Vec<String>>>,
) -> std::result::Result<Finished, FluxSignInError> {
    let flux = attempt(mock, "Fuigo on Linux").await;
    let url = flux.authorization_url().to_owned();
    tokio::spawn(approve(url));
    flux.finish(
        CancellationToken::new(),
        Duration::from_secs(20),
        std::future::pending(),
        move |key| async move {
            sink.lock().unwrap().push(key);
            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn the_authorize_url_carries_the_contract_and_no_scope() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let flux = attempt(&mock, "a&redirect_uri=x&code_challenge=y").await;
    let pairs = query(flux.authorization_url());
    let get = |k: &str| -> Vec<&str> {
        pairs
            .iter()
            .filter(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
            .collect()
    };
    assert_eq!(get("client_id"), ["fuigo"]);
    assert_eq!(get("response_type"), ["code"]);
    assert_eq!(get("code_challenge_method"), ["S256"]);
    assert_eq!(get("device"), ["a&redirect_uri=x&code_challenge=y"]);
    assert_eq!(get("redirect_uri").len(), 1);
    assert_eq!(get("code_challenge").len(), 1);
    assert!(get("scope").is_empty());
    let state = get("state");
    assert_eq!(state.len(), 1);
    assert!(
        (8..=256).contains(&state[0].len())
            && state[0]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "{}",
        state[0]
    );
    let redirect = get("redirect_uri")[0];
    assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"));
    assert!(redirect.len() <= 256);
}

#[tokio::test]
async fn the_listener_is_ipv4_loopback_only() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let flux = attempt(&mock, "d").await;
    assert_eq!(
        flux.listener.local_addr().unwrap().ip(),
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    );
}

#[tokio::test]
async fn a_round_trip_returns_the_key_and_sends_the_same_redirect() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let sink = Arc::new(Mutex::new(Vec::new()));
    let result = run(&mock, sink.clone()).await;
    assert!(
        matches!(&result, Ok(Finished::Minted(k)) if k == MINTED),
        "{result:?}"
    );
    assert_eq!(*sink.lock().unwrap(), [MINTED]);
    let seen = mock.seen.lock().unwrap();
    assert_eq!(seen.posts.len(), 1);
    let post = &seen.posts[0];
    assert_eq!(post.as_object().unwrap().len(), 3, "{post}");
    assert_eq!(post["code_verifier"].as_str().unwrap().len(), 43);
    assert_eq!(
        Some(post["redirect_uri"].as_str().unwrap()),
        seen.challenges.values().next().map(String::as_str)
    );
    for header in &seen.post_headers[0] {
        assert!(
            header != "authorization" && !header.starts_with("x-fuigo-"),
            "{header}"
        );
    }
}

#[tokio::test]
async fn each_error_code_maps_to_its_text_and_the_post_is_sent_once() {
    let expired = "Flux sign-in expired or could not issue a key. Choose Flux again to restart.";
    for (status, code, text) in [
        (400, "invalid_grant", expired.to_string()),
        (400, "expired_grant", expired.to_string()),
        (500, "key_issuance_failed", expired.to_string()),
        (
            400,
            "invalid_request",
            "Flux sign-in failed (Fuigo bug: invalid_request). Paste a key instead.".to_string(),
        ),
        (
            400,
            "redirect_uri_mismatch",
            "Flux sign-in failed (Fuigo bug: redirect_uri_mismatch). Paste a key instead."
                .to_string(),
        ),
        (
            400,
            "<script>",
            "Flux sign-in failed (Fuigo bug: unknown). Paste a key instead.".to_string(),
        ),
    ] {
        let mock = mock_flux(move || (status, serde_json::json!({ "error": code }))).await;
        let sink = Arc::new(Mutex::new(Vec::new()));
        let error = run(&mock, sink.clone()).await.unwrap_err();
        assert_eq!(error.to_string(), text, "{code}");
        assert_eq!(mock.seen.lock().unwrap().posts.len(), 1, "{code}");
        assert!(sink.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_key_of_the_wrong_shape_is_refused_without_echoing_it() {
    let long: &'static str = Box::leak(format!("sk-flux-{}", "A".repeat(257)).into_boxed_str());
    for bad in [
        "sk\x2dflux-ABCDEFGHIJKLMNOPQRSTUV\r\nX-Evil: 1",
        "sk\x2dflux-ABCDEFGHIJKLMNOPQRSTUV\nX",
        "sk\x2dflux-ABCDEFG",
        long,
        "sk\x2dflux-ABCD EFGHIJKLMNOP",
        "sk\x2dopenai-ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefgh",
    ] {
        let mock = mock_flux(move || ok_body(bad)).await;
        let sink = Arc::new(Mutex::new(Vec::new()));
        let error = run(&mock, sink.clone()).await.unwrap_err();
        let text = error.to_string();
        assert_eq!(
            text,
            "Flux issued a key Fuigo could not read. Delete it on https://fluxrouter.ai/home/keys and update Fuigo."
        );
        assert!(!format!("{error:?}").contains("ABCDEFGH"));
        assert!(sink.lock().unwrap().is_empty());
    }
}

#[test]
fn the_key_shape_is_the_one_flux_checks() {
    let desktop = format!("sk-flux-{}", "a1_-".repeat(10) + "xyz");
    assert_eq!(desktop.len() - "sk-flux-".len(), 43);
    assert!(well_formed(&desktop));
    assert!(well_formed("sk\x2dflux-prod-0123456789abcdef"));
    assert!(well_formed(&format!("sk-flux-{}", "B".repeat(8))));
    assert!(well_formed(&format!("sk-flux-{}", "B".repeat(256))));
    assert!(!well_formed(&format!("sk-flux-{}", "B".repeat(7))));
    assert!(!well_formed(&format!("sk-flux-{}", "B".repeat(257))));
    assert!(!well_formed("sk\x2dflux-ABCDEFGH\r\n"));
    assert!(!well_formed("sk\x2dflux-ABCD\tEFGH"));
    assert!(!well_formed("sk\x2dflux-ABCD\u{7f}EFGH"));
    assert!(!well_formed("sk\x2dfx-ABCDEFGHIJKL"));
}

#[tokio::test]
async fn a_43_character_desktop_key_round_trips() {
    const DESKTOP: &str = "sk\x2dflux-0123456789abcdefghijABCDEFGHIJ_-xyzQRSTUVWX";
    let mock = mock_flux(|| ok_body(DESKTOP)).await;
    let sink = Arc::new(Mutex::new(Vec::new()));
    assert_eq!(DESKTOP.len() - "sk-flux-".len(), 43);
    let result = run(&mock, sink.clone()).await;
    assert!(
        matches!(&result, Ok(Finished::Minted(k)) if k == DESKTOP),
        "{result:?}"
    );
}

#[tokio::test]
async fn foreign_callbacks_are_ignored_then_the_attempt_times_out() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let flux = attempt(&mock, "d").await;
    let pairs = query(flux.authorization_url());
    let state = pairs.iter().find(|(k, _)| k == "state").unwrap().1.clone();
    let redirect = pairs
        .iter()
        .find(|(k, _)| k == "redirect_uri")
        .unwrap()
        .1
        .clone();
    let base = redirect.trim_end_matches("/callback").to_owned();
    #[allow(clippy::disallowed_methods)] // the in-process fixture on loopback
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        for url in [
            format!("{redirect}?code=c&state=wrong"),
            format!("{redirect}?code=c&state={state}&state={state}"),
            format!("{redirect}?code=c"),
            format!("{base}/other?code=c&state={state}"),
        ] {
            let _ = client.get(url).send().await;
        }
    });
    let error = flux
        .finish(
            CancellationToken::new(),
            Duration::from_secs(2),
            std::future::pending(),
            |_| async { Ok(()) },
        )
        .await
        .unwrap_err();
    assert_eq!(error, FluxSignInError::Timeout);
    assert_eq!(
        error.to_string(),
        "Flux sign-in expired or could not issue a key. Choose Flux again to restart."
    );
    assert!(mock.seen.lock().unwrap().posts.is_empty());
}

#[tokio::test]
async fn a_browser_error_ends_the_attempt() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let flux = attempt(&mock, "d").await;
    let pairs = query(flux.authorization_url());
    let state = pairs.iter().find(|(k, _)| k == "state").unwrap().1.clone();
    let redirect = pairs
        .iter()
        .find(|(k, _)| k == "redirect_uri")
        .unwrap()
        .1
        .clone();
    tokio::spawn(approve(format!(
        "{redirect}?error=access_denied&state={state}"
    )));
    let error = flux
        .finish(
            CancellationToken::new(),
            Duration::from_secs(20),
            std::future::pending(),
            |_| async { Ok(()) },
        )
        .await
        .unwrap_err();
    assert_eq!(error, FluxSignInError::Declined);
}

#[tokio::test]
async fn the_deadline_releases_the_port() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let flux = attempt(&mock, "d").await;
    let addr = flux.listener.local_addr().unwrap();
    let error = flux
        .finish(
            CancellationToken::new(),
            Duration::from_millis(50),
            std::future::pending(),
            |_| async { Ok(()) },
        )
        .await
        .unwrap_err();
    assert_eq!(error, FluxSignInError::Timeout);
    // Another test may briefly take the freed ephemeral port; a leaked listener never frees it.
    let mut rebound = None;
    for _ in 0..50 {
        if let Ok(listener) = tokio::net::TcpListener::bind(addr).await {
            rebound = Some(listener);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(rebound.is_some(), "the port stays held after the deadline");
}

#[tokio::test]
async fn a_pasted_key_wins_while_the_browser_waits() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let flux = attempt(&mock, "d").await;
    let result = flux
        .finish(
            CancellationToken::new(),
            Duration::from_secs(20),
            async { "sk\x2dflux-pasted-key-000000000000".to_string() },
            |_| async { panic!("nothing is minted") },
        )
        .await;
    assert!(matches!(result, Ok(Finished::Pasted(k)) if k == "sk\x2dflux-pasted-key-000000000000"));
    assert!(mock.seen.lock().unwrap().posts.is_empty());
}

#[tokio::test]
async fn the_cli_race_saves_a_minted_key_to_auth_json() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let home = tempfile::tempdir().unwrap();
    let flux = attempt(&mock, "d").await;
    tokio::spawn(approve(flux.authorization_url().to_owned()));
    let result = flux
        .race_with_paste(
            home.path().to_path_buf(),
            CancellationToken::new(),
            std::future::pending(),
        )
        .await;
    assert!(matches!(result, Ok(Finished::Minted(_))));
    assert_eq!(
        crate::auth::read_api_key(home.path()).as_deref(),
        Some(MINTED)
    );
}

#[tokio::test]
async fn the_minted_key_is_saved_even_when_the_caller_gives_up_after_the_callback() {
    let mock = mock_flux(|| ok_body(MINTED)).await;
    let home = tempfile::tempdir().unwrap();
    let flux = attempt(&mock, "d").await;
    let url = flux.authorization_url().to_owned();
    let path = home.path().to_path_buf();
    let task = tokio::spawn(async move {
        flux.race_with_paste(path, CancellationToken::new(), std::future::pending())
            .await
    });
    approve(url).await;
    task.abort();
    for _ in 0..200 {
        if crate::auth::read_api_key(home.path()).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        crate::auth::read_api_key(home.path()).as_deref(),
        Some(MINTED)
    );
}

#[test]
fn the_gates_need_the_switch_the_flux_api_and_key_sign_in() {
    let mut policy = crate::auth::FuigoComConfig::default();
    assert!(
        !available_with(false, true, &policy),
        "the build switch is off"
    );
    assert!(!available_with(true, false, &policy), "not a Flux API base");
    assert!(available_with(true, true, &policy));
    policy.disable_api_key_auth = Some(true);
    assert!(!available_with(true, true, &policy));
    policy.disable_api_key_auth = None;
    policy.preferred_method = Some(crate::auth::PreferredAuthMethod::Oidc);
    assert!(!available_with(true, true, &policy));
    for (base, flux) in [
        ("https://api.fluxrouter.ai/v1", true),
        ("http://api.fluxrouter.ai/v1", false),
        ("https://gateway.example/v1", false),
        ("http://127.0.0.1:9/v1", false),
    ] {
        assert_eq!(
            fuigo_extra_ca::fluxrouter::is_fluxrouter_operated_url(base),
            flux,
            "{base}"
        );
    }
}

#[tokio::test]
async fn start_refuses_when_the_gates_fail() {
    const { assert!(!FLUX_BROWSER_SIGNIN, "ships off until the prod round trip") };
    if std::env::var_os("FUIGO_FLUX_BROWSER_SIGNIN").is_none() {
        let mut config = crate::agent::config::Config::default();
        config.endpoints.fuigo_api_base_url = "https://api.fluxrouter.ai/v1".into();
        assert!(matches!(
            FluxSignIn::start(&config).await,
            Err(FluxSignInError::Unavailable)
        ));
    }
}

#[test]
fn a_browser_opens_only_where_one_can_show() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| std::ffi::OsString::from(v))
        }
    };
    let desktop = cfg!(any(target_os = "macos", target_os = "windows"));
    assert_eq!(crate::auth::browser_can_open(env(&[]), false), desktop);
    assert_eq!(
        crate::auth::browser_can_open(env(&[("DISPLAY", "")]), false),
        desktop
    );
    assert!(crate::auth::browser_can_open(
        env(&[("DISPLAY", ":0")]),
        false
    ));
    assert!(crate::auth::browser_can_open(
        env(&[("WAYLAND_DISPLAY", "wayland-0")]),
        false
    ));
    assert!(crate::auth::browser_can_open(
        env(&[("BROWSER", "lynx")]),
        false
    ));
    // WSL opens the Windows browser with no display at all.
    assert!(crate::auth::browser_can_open(env(&[]), true));
}

#[test]
fn a_base_url_flag_decides_the_gate_over_the_configured_base() {
    let flux = "https://api.fluxrouter.ai/v1";
    let elsewhere = "https://proxy.example.com/v1";
    assert_eq!(effective_base(flux, None), flux);
    assert_eq!(effective_base(flux, Some(elsewhere)), elsewhere);
    assert!(!fuigo_extra_ca::fluxrouter::is_fluxrouter_operated_url(
        effective_base(flux, Some(elsewhere))
    ));
    assert!(fuigo_extra_ca::fluxrouter::is_fluxrouter_operated_url(
        effective_base(elsewhere, Some(flux))
    ));
}

thread_local! {
    /// Where every Flux client made on this thread sends its request (the path is kept).
    pub(super) static ENDPOINT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

type Reply = (u16, &'static [(&'static str, &'static str)], &'static str);
const REVOKED: Reply = (204, &[], "");
const INVALID_TOKEN: Reply = (401, &[], r#"{"error":"invalid_token"}"#);
const SLOW_DOWN: Reply = (429, &[("retry-after", "900")], r#"{"error":"slow_down"}"#);
const UNAVAILABLE: Reply = (
    503,
    &[("retry-after", "0")],
    r#"{"error":"temporarily_unavailable"}"#,
);

/// A local stand-in for the Flux revoke endpoint, installed as this thread's [`ENDPOINT`]. It answers with
/// `replies` in turn, repeating the last, and records every request as `METHOD path | authorization | body`.
struct MockRevoke {
    seen: Arc<Mutex<Vec<String>>>,
    /// Permits to answer; a test that wants to act while Flux is being asked takes them away.
    answer: Arc<tokio::sync::Semaphore>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for MockRevoke {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl MockRevoke {
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// Waits until Flux has been asked, and fails the test when it never is.
    async fn asked(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.seen().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("Flux was never asked to revoke the key");
    }
}

async fn mock_revoke(replies: &'static [Reply]) -> MockRevoke {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let answer = Arc::new(tokio::sync::Semaphore::new(100));
    let (log, gate) = (seen.clone(), answer.clone());
    let app = Router::new().fallback(move |request: axum::extract::Request| {
        let (log, gate) = (log.clone(), gate.clone());
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, 65536).await.unwrap();
            let auth = parts
                .headers
                .get("authorization")
                .map_or("", |v| v.to_str().unwrap());
            let n = {
                let mut log = log.lock().unwrap();
                log.push(format!(
                    "{} {} | {auth} | {}",
                    parts.method,
                    parts.uri,
                    String::from_utf8_lossy(&body)
                ));
                log.len()
            };
            gate.acquire().await.unwrap().forget();
            let (status, headers, body) = replies[n.min(replies.len()) - 1];
            let mut reply = axum::http::Response::builder().status(status);
            for (name, value) in headers {
                reply = reply.header(*name, *value);
            }
            reply.body(axum::body::Body::from(body)).unwrap()
        }
    });
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    ENDPOINT.with(|e| *e.borrow_mut() = Some(base));
    MockRevoke { seen, answer, task }
}

fn browser_home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    crate::auth::store_browser_api_key(home.path(), MINTED).unwrap();
    home
}

fn key_in(home: &tempfile::TempDir) -> Option<String> {
    crate::auth::read_api_key(home.path())
}

#[tokio::test]
async fn a_204_revokes_then_deletes_the_key_and_says_signed_out() {
    let mock = mock_revoke(&[REVOKED]).await;
    let home = browser_home();
    let outcome = sign_out(home.path()).await.unwrap().unwrap();
    assert_eq!(outcome, SignedOut::Revoked);
    assert_eq!(outcome.message(), "Signed out of Flux Router.");
    assert_eq!(key_in(&home), None);
    // One request, with the key as bearer and no body; nothing asks afterwards whether the key is dead.
    assert_eq!(
        mock.seen(),
        [format!("POST /api/desktop/revoke | Bearer {MINTED} | ")]
    );
}

#[tokio::test]
async fn a_401_deletes_the_key_without_claiming_it_was_revoked() {
    let mock = mock_revoke(&[INVALID_TOKEN]).await;
    let home = browser_home();
    let outcome = sign_out(home.path()).await.unwrap().unwrap();
    assert_eq!(key_in(&home), None);
    assert_eq!(mock.seen().len(), 1);
    let text = outcome.message();
    assert!(
        text.contains("Removed the Flux key from this computer"),
        "{text}"
    );
    assert!(text.contains("may still work"), "{text}");
    assert!(text.contains("fluxrouter.ai/home/keys"), "{text}");
    for wrong in ["revoked", "signed out"] {
        assert!(!text.to_lowercase().contains(wrong), "{text}");
    }
}

#[tokio::test]
async fn a_429_keeps_the_key_and_says_try_again_later_without_blame() {
    let mock = mock_revoke(&[SLOW_DOWN]).await;
    let home = browser_home();
    let started = std::time::Instant::now();
    let text = sign_out(home.path()).await.unwrap_err().to_string();
    assert!(started.elapsed() < Duration::from_secs(5), "waited it out");
    assert_eq!(key_in(&home).as_deref(), Some(MINTED));
    assert!(has_browser_key(home.path()), "a retry must still revoke it");
    assert_eq!(mock.seen().len(), 1, "a 429 is not retried");
    assert!(text.contains("Not signed out"), "{text}");
    assert!(text.contains("your key is kept"), "{text}");
    assert!(text.contains("Try again later"), "{text}");
    assert!(text.contains("fluxrouter.ai/home/keys"), "{text}");
    for blame in ["too many", "you ", "limit", "attempts"] {
        assert!(!text.to_lowercase().contains(blame), "{text}");
    }
}

/// The key is kept and still works: said plainly, with how to retry and where else to revoke it.
fn assert_incomplete(
    home: &tempfile::TempDir,
    result: std::result::Result<Option<SignedOut>, SignOutError>,
) {
    let text = result.unwrap_err().to_string();
    assert_eq!(key_in(home).as_deref(), Some(MINTED), "{text}");
    assert!(
        text.contains("didn't finish; the key still works"),
        "{text}"
    );
    assert!(text.contains("Sign out again"), "{text}");
    assert!(text.contains("fluxrouter.ai/home/keys"), "{text}");
}

#[tokio::test]
async fn a_503_is_retried_a_few_times_and_then_keeps_the_key() {
    let mock = mock_revoke(&[UNAVAILABLE]).await;
    let home = browser_home();
    assert_incomplete(&home, sign_out(home.path()).await);
    assert_eq!(mock.seen().len(), 3);

    let mock = mock_revoke(&[(503, &[("retry-after", "900")], "")]).await;
    let started = std::time::Instant::now();
    assert_incomplete(&home, sign_out(home.path()).await);
    assert_eq!(mock.seen().len(), 1);
    assert!(started.elapsed() < Duration::from_secs(5), "waited it out");
}

#[tokio::test]
async fn a_503_waits_the_retry_after_and_a_later_204_signs_out() {
    let mock = mock_revoke(&[(503, &[("retry-after", "5")], ""), REVOKED]).await;
    let home = browser_home();
    let started = std::time::Instant::now();
    assert_eq!(
        sign_out(home.path()).await.unwrap(),
        Some(SignedOut::Revoked)
    );
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert_eq!(mock.seen().len(), 2);
    assert_eq!(key_in(&home), None);
}

#[tokio::test]
async fn a_network_error_or_a_reply_outside_the_contract_keeps_the_key() {
    let home = browser_home();
    const REPLIES: [&[Reply]; 6] = [
        &[(200, &[], "{}")],
        &[(307, &[("location", "/elsewhere")], "")],
        &[(302, &[("location", "/elsewhere")], "")],
        &[(401, &[], "<html>a proxy</html>")],
        &[(404, &[], "")],
        &[(500, &[], "")],
    ];
    for replies in REPLIES {
        let mock = mock_revoke(replies).await;
        assert_incomplete(&home, sign_out(home.path()).await);
        // Neither repeated nor redirected.
        assert_eq!(mock.seen().len(), 1, "{:?}", mock.seen());
    }
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    ENDPOINT.with(|e| *e.borrow_mut() = Some(format!("http://{addr}")));
    assert_incomplete(&home, sign_out(home.path()).await);
}

#[tokio::test]
async fn a_pasted_key_is_never_sent() {
    let mock = mock_revoke(&[REVOKED]).await;
    let home = tempfile::tempdir().unwrap();
    // Even one that looks minted, or one pasted over a minted key.
    crate::auth::store_browser_api_key(home.path(), MINTED).unwrap();
    let pasted = "sk\x2dflux-pasted-key-000000000000";
    crate::auth::store_api_key(home.path(), pasted).unwrap();
    let saved = std::fs::read_to_string(home.path().join("auth.json")).unwrap();
    assert!(!saved.contains("client_id"), "{saved}");
    // `fuigo logout` keeps it, as it always has.
    assert_eq!(sign_out(home.path()).await.unwrap(), None);
    assert_eq!(key_in(&home).as_deref(), Some(pasted));
    // Removing the saved key removes it here only.
    assert_eq!(remove_saved_key(home.path()).await.unwrap(), None);
    assert_eq!(key_in(&home), None);
    assert!(mock.seen().is_empty(), "{:?}", mock.seen());
}

/// The browser sign-in saves the key, and the app then hands the same key to the agent, which saves it again.
#[tokio::test]
async fn where_a_key_came_from_survives_saving_the_same_key_again() {
    let home = tempfile::tempdir().unwrap();
    save(home.path().into(), MINTED.into()).await.unwrap();
    assert!(has_browser_key(home.path()));
    crate::auth::store_api_key_async(home.path(), MINTED)
        .await
        .unwrap();
    assert!(has_browser_key(home.path()));
    crate::auth::store_api_key_async(home.path(), "sk\x2dflux-pasted-key-000000000000")
        .await
        .unwrap();
    assert!(!has_browser_key(home.path()));
}

#[tokio::test]
async fn a_sign_in_during_a_sign_out_keeps_the_newer_key() {
    const CASES: [(&[Reply], bool); 4] = [
        (&[REVOKED], true),
        (&[REVOKED], false),
        (&[INVALID_TOKEN], true),
        (&[INVALID_TOKEN], false),
    ];
    for (replies, newer_is_minted) in CASES {
        let mock = mock_revoke(replies).await;
        mock.answer.forget_permits(100);
        let home = browser_home();
        let sign_in = async {
            mock.asked().await;
            // The lock is free while Flux is asked.
            if newer_is_minted {
                save(home.path().into(), NEWER.into()).await.unwrap();
            } else {
                crate::auth::store_api_key_async(home.path(), NEWER)
                    .await
                    .unwrap();
            }
            mock.answer.add_permits(1);
        };
        let (result, ()) = tokio::join!(sign_out(home.path()), sign_in);
        let text = result.unwrap().unwrap().message();
        assert!(text.contains("newer key"), "{text}");
        // Flux did not know the old key, so it may still work: a newer key does not make that go away.
        let may_still_work = replies[0].0 == 401;
        assert_eq!(text.contains("may still work"), may_still_work, "{text}");
        assert_eq!(text.contains(FLUX_KEYS_PAGE), may_still_work, "{text}");
        assert!(!text.to_lowercase().contains("signed out"), "{text}");
        assert_eq!(key_in(&home).as_deref(), Some(NEWER));
        assert_eq!(has_browser_key(home.path()), newer_is_minted);
        assert_eq!(
            mock.seen(),
            [format!("POST /api/desktop/revoke | Bearer {MINTED} | ")]
        );
    }
}

#[tokio::test]
async fn two_windows_signing_out_at_once_both_finish() {
    let mock = mock_revoke(&[REVOKED]).await;
    let home = browser_home();
    let (a, b) = tokio::join!(sign_out(home.path()), sign_out(home.path()));
    assert_eq!(a.unwrap(), Some(SignedOut::Revoked));
    assert_eq!(b.unwrap(), Some(SignedOut::Revoked));
    assert_eq!(key_in(&home), None);
    assert_eq!(mock.seen().len(), 2);
}

#[tokio::test]
async fn the_key_never_reaches_a_log_or_an_error() {
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let writer = sink.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    tracing::trace!("the capture works");
    let mut shown = String::new();
    for replies in [
        &[SLOW_DOWN][..],
        &[UNAVAILABLE],
        &[(500, &[], "")],
        &[INVALID_TOKEN],
        &[REVOKED],
    ] {
        let mock = mock_revoke(replies).await;
        let home = browser_home();
        match sign_out(home.path()).await {
            Ok(outcome) => shown.push_str(&format!("{outcome:?}")),
            Err(error) => shown.push_str(&format!("{error} {error:?}")),
        }
        assert!(mock.seen()[0].contains(MINTED), "the mock did get the key");
    }
    shown.push_str(&String::from_utf8_lossy(&sink.0.lock().unwrap()));
    assert!(shown.contains("the capture works"));
    assert!(!shown.contains(&MINTED["sk-flux-".len()..]), "{shown}");
}

/// The agent's two ways to sign out (`fuigo/auth/logout`, and `fuigo/setApiKey` with no key, which the provider
/// picker uses) and `fuigo logout` all go through the one sign-out.
#[tokio::test]
async fn every_way_to_sign_out_revokes_a_browser_key_and_no_other() {
    use crate::agent::auth_method::{read_fuigo_api_key_env, set_stored_api_key};
    use agent_client_protocol as acp;
    use fuigo_test_support::EnvGuard;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _a = EnvGuard::unset("FUIGO_API_KEY");
    let _b = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let _c = EnvGuard::unset("FLUX_API_KEY");
    let mut cfg = crate::agent::config::Config::default();
    cfg.endpoints.fuigo_api_base_url = "http://127.0.0.1:9/v1".into();
    cfg.endpoints.cli_chat_proxy_base_url = Some("http://127.0.0.1:9/v1".into());
    tokio::task::LocalSet::new()
        .run_until(async {
            let auth = Arc::new(crate::auth::AuthManager::new(
                home.path(),
                Default::default(),
            ));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = crate::agent::MvpAgent::new(
                fuigo_acp_lib::AcpAgentGatewaySender::new(tx),
                &cfg,
                auth,
                None,
            )
            .expect("valid test config");
            let call = async |method: &'static str, params: serde_json::Value| {
                let params = serde_json::value::to_raw_value(&params).unwrap();
                crate::extensions::auth::handle(
                    &agent,
                    &acp::ExtRequest::new(method, params.into()),
                )
                .await
                .map(|r| serde_json::from_str::<serde_json::Value>(r.0.get()).unwrap())
            };
            let sign_in = |minted: bool| {
                if minted {
                    crate::auth::store_browser_api_key(home.path(), MINTED).unwrap();
                } else {
                    crate::auth::clear_api_key(home.path()).unwrap();
                    crate::auth::store_api_key(home.path(), MINTED).unwrap();
                }
                set_stored_api_key(Some(MINTED.into()), true);
                agent.sampling_config.borrow_mut().api_key = Some(MINTED.into());
            };
            let logout = ("fuigo/auth/logout", serde_json::json!({}));
            let removals = [
                ("fuigo/setApiKey", serde_json::json!({ "key": "" })),
                ("fuigo/setApiKey", serde_json::json!({})),
            ];

            for (method, params) in removals.iter().chain([&logout]) {
                // Not confirmed: an error with its own text, and everything stays signed in.
                let mock = mock_revoke(&[SLOW_DOWN]).await;
                sign_in(true);
                let error = call(method, params.clone()).await.unwrap_err();
                assert_eq!(
                    crate::sampling::error::acp_error_text(&error),
                    SignOutError::TryLater.to_string()
                );
                assert_eq!(key_in(&home).as_deref(), Some(MINTED), "{method}");
                assert_eq!(read_fuigo_api_key_env().as_deref(), Ok(MINTED));
                assert_eq!(mock.seen().len(), 1);

                // Confirmed: gone from disk and from the running agent.
                let mock = mock_revoke(&[REVOKED]).await;
                let reply = call(method, params.clone()).await.unwrap();
                let reply = reply.get("result").unwrap_or(&reply);
                assert_eq!(reply[SignedOut::FIELD], "revoked", "{method}: {reply}");
                assert_eq!(key_in(&home), None, "{method}");
                assert!(read_fuigo_api_key_env().is_err(), "{method}");
                assert_eq!(agent.sampling_config.borrow().api_key, None, "{method}");
                assert_eq!(mock.seen().len(), 1);
            }

            let mock = mock_revoke(&[REVOKED]).await;
            // A pasted key: removed locally by the picker, kept by a logout, sent nowhere, and no new field.
            for (method, params) in &removals {
                sign_in(false);
                let reply = call(method, params.clone()).await.unwrap();
                assert_eq!(reply["result"], serde_json::json!({ "ok": true }));
                assert_eq!(key_in(&home), None);
            }
            sign_in(false);
            let reply = call(logout.0, logout.1.clone()).await.unwrap();
            assert!(reply.get(SignedOut::FIELD).is_none(), "{reply}");
            assert_eq!(key_in(&home).as_deref(), Some(MINTED));
            crate::auth::run_cli_logout(&cfg).await.unwrap();
            assert_eq!(key_in(&home).as_deref(), Some(MINTED));

            // An account switch or one named scope leaves the browser key alone too.
            sign_in(true);
            for params in [
                serde_json::json!({ "keepSavedKey": true }),
                serde_json::json!({ "scope": "another" }),
            ] {
                call(logout.0, params).await.unwrap();
                assert_eq!(key_in(&home).as_deref(), Some(MINTED));
            }
            assert!(mock.seen().is_empty(), "{:?}", mock.seen());

            // `fuigo logout`.
            let mock = mock_revoke(&[SLOW_DOWN, REVOKED]).await;
            let error = crate::auth::run_cli_logout(&cfg).await.unwrap_err();
            assert_eq!(error.to_string(), SignOutError::TryLater.to_string());
            assert_eq!(key_in(&home).as_deref(), Some(MINTED));
            crate::auth::run_cli_logout(&cfg).await.unwrap();
            assert_eq!(key_in(&home), None);
            assert_eq!(mock.seen().len(), 2);

            // A logout that names the saved key's own scope, without and with an account session.
            let scoped = [
                serde_json::json!({ "scope": "fuigo::api_key" }),
                serde_json::json!({ "scope": "fuigo::api_key", "keepSavedKey": true }),
            ];
            for session in [false, true] {
                if session {
                    agent
                        .auth_manager
                        .save_without_enrichment(crate::auth::FuigoAuth::test_default())
                        .await
                        .unwrap();
                }
                for params in &scoped {
                    let mock = mock_revoke(&[SLOW_DOWN, REVOKED]).await;
                    sign_in(true);
                    let refused = call(logout.0, params.clone()).await;
                    assert_eq!(mock.seen().len(), 1, "Flux is asked first: {refused:?}");
                    assert_eq!(
                        crate::sampling::error::acp_error_text(&refused.unwrap_err()),
                        SignOutError::TryLater.to_string()
                    );
                    assert_eq!(key_in(&home).as_deref(), Some(MINTED));
                    let reply = call(logout.0, params.clone()).await.unwrap();
                    assert_eq!(reply[SignedOut::FIELD], "revoked", "{reply}");
                    assert_eq!(reply["was_logged_in"], session, "{reply}");
                    assert_eq!(key_in(&home), None);
                    assert!(read_fuigo_api_key_env().is_err());
                    assert_eq!(mock.seen().len(), 2);
                }
                // A pasted key goes, as before, only when there is a session, and is sent nowhere.
                let mock = mock_revoke(&[REVOKED]).await;
                sign_in(false);
                let reply = call(logout.0, scoped[0].clone()).await.unwrap();
                assert!(reply.get(SignedOut::FIELD).is_none(), "{reply}");
                assert_eq!(key_in(&home).is_none(), session);
                assert!(mock.seen().is_empty(), "{:?}", mock.seen());
            }
            // The session is still there, so its logout must not delete a key saved while Flux was asked.
            for newer_is_minted in [true, false] {
                let mock = mock_revoke(&[REVOKED]).await;
                mock.answer.forget_permits(100);
                sign_in(true);
                let newer_sign_in = async {
                    mock.asked().await;
                    if newer_is_minted {
                        save(home.path().into(), NEWER.into()).await.unwrap();
                    } else {
                        crate::auth::store_api_key_async(home.path(), NEWER)
                            .await
                            .unwrap();
                    }
                    mock.answer.add_permits(1);
                };
                let (reply, ()) = tokio::join!(call(logout.0, scoped[0].clone()), newer_sign_in);
                let reply = reply.unwrap();
                assert_eq!(reply["was_logged_in"], true, "{reply}");
                assert_eq!(key_in(&home).as_deref(), Some(NEWER), "{reply}");
                assert_eq!(has_browser_key(home.path()), newer_is_minted);
                assert_eq!(reply[SignedOut::FIELD], "newerKeyKept", "{reply}");
                assert_eq!(read_fuigo_api_key_env().as_deref(), Ok(NEWER));
            }
        })
        .await;
}

/// Asking Flux can take a while, so `fuigo logout` says so first, and only when it is going to ask.
#[tokio::test]
async fn logout_says_it_is_asking_flux_only_when_it_is() {
    const CASE: &str = "FUIGO_TEST_LOGOUT_KEY";
    const LINE: &str = "Signing out of Flux Router\u{2026}";
    if let Ok(case) = std::env::var(CASE) {
        // The child: the refusal ends the logout, so anything it printed came before the answer.
        let mock = mock_revoke(&[SLOW_DOWN]).await;
        let result = crate::auth::run_cli_logout(&crate::agent::config::Config::default()).await;
        let asked = case == "minted";
        assert_eq!(result.is_err(), asked, "{result:?}");
        assert_eq!(mock.seen().len(), usize::from(asked));
        return;
    }
    let test = std::thread::current().name().unwrap().to_owned();
    for case in ["minted", "pasted"] {
        let home = tempfile::tempdir().unwrap();
        if case == "minted" {
            crate::auth::store_browser_api_key(home.path(), MINTED).unwrap();
        } else {
            crate::auth::store_api_key(home.path(), MINTED).unwrap();
        }
        let output = fuigo_test_support::env::child_command()
            .args(["--exact", &test, "--nocapture"])
            .env("FUIGO_HOME", home.path())
            .env(CASE, case)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{case}: {stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "{case}: {stdout}");
        assert_eq!(
            stderr.matches(LINE).count(),
            usize::from(case == "minted"),
            "{case}: {stderr}"
        );
        assert!(!stderr.contains(MINTED), "{case}");
    }
}
