use super::*;
use axum::{
    Form, Json, Router,
    routing::{get, post},
};
use fuigo_test_support::EnvGuard;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

type Fields = HashMap<String, String>;

#[derive(Default)]
struct Fixture {
    query: Fields,
    id_token: String,
    grants: Vec<Fields>,
    revoked: Vec<Fields>,
    fault: &'static str,
    fail_save: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

async fn server() -> (TokenClient, Arc<Mutex<Fixture>>) {
    crate::auth::jwt::ensure_jwt_crypto_provider();
    let (pem, n, e) = crate::auth::oidc::test_helpers::generate_test_rsa_key();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(Fixture::default()));
    let grants = state.clone();
    let revoked = state.clone();
    let keys = json!({"keys":[{"kty":"RSA","alg":"RS256","kid":"fixture","n":n,"e":e}]});
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(|| async { Json(json!({
            "issuer":Plan.issuer(), "jwks_uri":"https://auth.openai.com/fixture-keys",
            "revocation_endpoint":"https://auth.openai.com/fixture-revoke"
        })) }))
        .route("/v1/models", get(|headers: axum::http::HeaderMap| async move {
            assert!(headers["authorization"] == "Bearer sampleAccessValue42");
            assert!(!headers.contains_key("chatgpt-account-id"));
            Json(json!({"models":[
                {"slug":"hidden","visibility":"hide"},
                {"slug":"example","visibility":"list","display_name":"Example Model"}
            ]}))
        }))
        .route("/fixture-keys", get(move || { let keys = keys.clone(); async move { Json(keys) } }))
        .route("/fixture-revoke", post(move |Form(form): Form<Fields>| {
            let state = revoked.clone();
            async move {
                let mut s = state.lock().unwrap();
                s.revoked.push(form);
                if s.fault == "revoke" { axum::http::StatusCode::SERVICE_UNAVAILABLE }
                else { axum::http::StatusCode::OK }
            }
        }))
        .route("/api/accounts/oauth/token", post(move |Form(form): Form<Fields>| {
            let state = grants.clone();
            let pem = pem.clone();
            async move {
                let mut s = state.lock().unwrap();
                let refresh = form["grant_type"] == "refresh_token";
                s.grants.push(form);
                if let Some(faults) = s.fail_save.take() {
                    faults.store(3, Ordering::SeqCst);
                }
                let fault = s.fault;
                if fault == "temporary" {
                    return (axum::http::StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"invalid_grant"})));
                }
                if fault == "expired_grant" {
                    return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error":{"code":"invalid_grant"}})));
                }
                let mut body = json!({
                    "token_type":"Bearer", "expires_in":3600,
                    "scope": if fault == "scope" { "openid chatgpt.tokens.use.directly" } else { Plan.scope() },
                    "access_token": if refresh { "renewed" } else { "sampleAccessValue42" },
                    "refresh_token": if refresh { "sampleRotationValue42" } else { "sampleRefreshValue42" }
                });
                if fault == "omit_scope" {
                    body.as_object_mut().unwrap().remove("scope");
                }
                if !refresh {
                    let audience = &s.grants.last().unwrap()["client_id"];
                    let mut claims = json!({
                        "sub":if audience == "second" { "another" } else { "account" },
                        "iss":Plan.issuer(), "aud":audience, "exp":now()+3600,
                        "nonce":s.query["nonce"]
                    });
                    match fault {
                        "expired" => claims["exp"] = (now()-1).into(),
                        "issuer" => claims["iss"] = "https://example.invalid".into(),
                        "subject" => claims["sub"] = "different".into(),
                        "audience" => claims["aud"] = "other".into(),
                        "nonce" => claims["nonce"] = "other".into(),
                        _ => {}
                    }
                    let mut header = Header::new(Algorithm::RS256);
                    header.kid = Some("fixture".into());
                    let key = EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
                    let mut jwt = jsonwebtoken::encode(&header, &claims, &key).unwrap();
                    if fault == "signature" {
                        let i = jwt.rfind('.').unwrap()+1;
                        let change = if jwt.as_bytes()[i] == b'A' { "B" } else { "A" };
                        jwt.replace_range(i..i+1, change);
                    }
                    s.id_token = jwt.clone();
                    body["id_token"] = jwt.into();
                }
                (axum::http::StatusCode::OK, Json(body))
            }
        }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (TokenClient::local(Plan, endpoint), state)
}

async fn sign_in(
    store: &SubscriptionStore,
    client: &TokenClient,
    state: &Mutex<Fixture>,
    fault: &'static str,
    issued: &'static str,
) -> Result<()> {
    sign_in_at(store, client, state, None, fault, issued).await
}

async fn sign_in_at(
    store: &SubscriptionStore,
    client: &TokenClient,
    state: &Mutex<Fixture>,
    account: Option<usize>,
    fault: &'static str,
    issued: &'static str,
) -> Result<()> {
    login_with(store.clone(), client.clone(), account, |url| {
        let url = url::Url::parse(url).unwrap();
        assert!(
            url.as_str()
                .starts_with("https://auth.openai.com/api/accounts/authorize?")
        );
        let query: Fields = url.query_pairs().into_owned().collect();
        assert!(query["scope"] == Plan.scope() && query["resource"] == RESOURCE);
        assert!(query["code_challenge_method"] == "S256");
        assert!(!query.contains_key("force_reconsent"));
        assert!(!query.contains_key("id_token_hint"));
        let redirect = url::Url::parse(&query["redirect_uri"]).unwrap();
        assert!(redirect.host_str() == Some("127.0.0.1") && redirect.path() == "/auth/callback");
        let address = (std::net::Ipv4Addr::LOCALHOST, redirect.port().unwrap()).into();
        let target = if fault == "declined" {
            format!(
                "/auth/callback?state={}&error=access_denied",
                query["state"]
            )
        } else {
            format!(
                "/auth/callback?state={}&code=callback{issued}",
                query["state"]
            )
        };
        let mut s = state.lock().unwrap();
        s.fault = fault;
        s.query = query;
        tokio::spawn(async move {
            use crate::auth::subscription::tests::callback_request;
            callback_request(address, "/auth/callback?state=wrong&error=access_denied").await;
            callback_request(address, &target).await;
        });
        Ok(())
    })
    .await
}

#[tokio::test]
async fn registration_verification_consent_reauthorization_and_logout() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", temp.path());
    let _switch = EnvGuard::unset("FUIGO_CHATGPT_PLAN");
    let store = SubscriptionStore::new(temp.path());
    let (client, fixture) = server().await;
    let status =
        || crate::auth::provider_status::ProviderStatus::collect(temp.path(), |_| None, false);
    assert!(!plan_enabled());
    assert!(!status().picker_text().contains("Continue with ChatGPT"));
    assert!(sign_in(&store, &client, &fixture, "", "").await.is_err());
    assert!(store.access_with(Plan, None, client.clone()).await.is_err());
    assert!(!temp.path().join("subscriptions").exists());
    std::fs::write(
        temp.path().join("config.toml"),
        "[features]\nchatgpt_plan = true\n",
    )
    .unwrap();
    assert!(status().picker_text().contains("Continue with ChatGPT"));
    let declined = sign_in(&store, &client, &fixture, "declined", "")
        .await
        .unwrap_err();
    assert!(declined.to_string().contains("not enabled"));
    assert!(sign_in(&store, &client, &fixture, "", "").await.is_err());
    assert!(
        sign_in(
            &store,
            &client,
            &fixture,
            "",
            "&client_id=dynamic_agent_client"
        )
        .await
        .is_err()
    );
    assert!(fixture.lock().unwrap().grants.is_empty());
    let first = store.registrations().unwrap().ext_agent_host_id;
    for fault in ["nonce", "issuer", "signature", "expired", "audience"] {
        let err = sign_in(&store, &client, &fixture, fault, "&client_id=issued")
            .await
            .unwrap_err();
        assert!(matches!(err, InvalidCredentials));
        assert!(store.registrations().unwrap().registrations.is_empty());
        assert!(!format!("{err:?} {err}").contains("sampleAccess"));
    }
    assert!(matches!(
        sign_in(&store, &client, &fixture, "scope", "&client_id=issued").await,
        Err(SubscriptionError::Plan(_))
    ));
    assert!(!take_plan_notice());
    assert!(store.plan_access(None, client.clone()).await.is_err());
    assert!(catalog::signed_in(temp.path()).is_empty());
    let initial = fixture.lock().unwrap().query.clone();
    assert!(
        initial["client_id"] == "dynamic_agent_client" && initial["agent_name_hint"] == "Fuigo"
    );
    assert!(initial["ext_agent_host_id"] == first && first.starts_with("urn:uuid:"));
    let count = fixture.lock().unwrap().grants.len();
    assert!(
        sign_in(&store, &client, &fixture, "", "&client_id=other")
            .await
            .is_err()
    );
    assert_eq!(fixture.lock().unwrap().grants.len(), count);
    assert!(
        sign_in(&store, &client, &fixture, "subject", "")
            .await
            .is_err()
    );
    sign_in(&store, &client, &fixture, "", "").await.unwrap();
    assert!(take_plan_notice());
    {
        let s = fixture.lock().unwrap();
        let q = &s.query;
        assert!(q["client_id"] == "issued" && !q.contains_key("agent_name_hint"));
        assert!(q["prompt"] == "consent");
        assert!(q["ext_agent_host_id"] == first);
        for key in ["state", "nonce", "code_challenge"] {
            assert!(q[key] != initial[key]);
        }
        let form = s.grants.last().unwrap();
        assert!(form["client_id"] == "issued" && form["resource"] == RESOURCE);
        assert!(form["redirect_uri"] == q["redirect_uri"]);
        assert!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()))
                == q["code_challenge"]
        );
    }
    let access = store.plan_access(None, client.clone()).await.unwrap();
    let output = format!(
        "{access:?} {:?} {}",
        status(),
        serde_json::to_string(&store.status(Plan).await.unwrap()).unwrap()
    );
    let data = store.registrations().unwrap();
    let t = data.registrations[0].tokens.as_ref().unwrap();
    let id_token = fixture.lock().unwrap().id_token.clone();
    let file = std::fs::read_to_string(store.plan_path()).unwrap();
    assert!(!file.contains("id_token") && !file.contains(&id_token));
    for secret in [
        &t.access_token,
        t.refresh_token.as_ref().unwrap(),
        &id_token,
    ] {
        assert!(!output.contains(secret.as_str()));
        assert!(!fuigo_secrets::sent_credentials::scrub(secret).contains(secret.as_str()));
        assert!(fuigo_secrets::at_rest::contains_any(secret.as_bytes()));
    }
    assert!(!temp.path().join("subscriptions/credentials.json").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(store.plan_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    check_model_binding(temp.path(), &client, &access).await;
    store.plan_logout(None, Ok(client.clone())).await.unwrap();
    {
        let s = fixture.lock().unwrap();
        assert_eq!(s.revoked.len(), 1);
        assert!(
            s.revoked[0]["token_type_hint"] == "refresh_token"
                && s.revoked[0]["client_id"] == "issued"
        );
        assert!(s.revoked[0]["token"] == *t.refresh_token.as_ref().unwrap());
    }
    assert!(
        store.registrations().unwrap().registrations[0]
            .tokens
            .is_none()
    );
    sign_in(&store, &client, &fixture, "", "").await.unwrap();
    assert!(!take_plan_notice());
    {
        let mut s = fixture.lock().unwrap();
        assert!(!s.query.contains_key("id_token_hint") && s.query["client_id"] == "issued");
        s.fault = "revoke";
    }
    assert!(matches!(
        store.plan_logout(None, Ok(client)).await,
        Err(SubscriptionError::Revocation)
    ));
    assert_eq!(fixture.lock().unwrap().revoked.len(), 3);
    assert!(
        store.registrations().unwrap().registrations[0]
            .tokens
            .is_none()
    );
    std::fs::write(store.plan_path(), b"{").unwrap();
    assert!(store.plan_logout(None, Err(Storage)).await.is_err());
    assert!(std::fs::read(store.plan_path()).unwrap() == b"{");
    #[cfg(unix)]
    {
        let linked = SubscriptionStore::new(&temp.path().join("linked"));
        std::fs::create_dir_all(linked.plan_path().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(store.plan_path(), linked.plan_path()).unwrap();
        assert!(matches!(linked.plan_status(), Err(Storage)));
        assert!(matches!(
            linked.write_file(&linked.plan_path(), &data),
            Err(Storage)
        ));
        assert!(std::fs::read(store.plan_path()).unwrap() == b"{");
    }
}

async fn check_model_binding(home: &Path, client: &TokenClient, access: &SubscriptionAccess) {
    use crate::agent::config::{
        Config, resolve_credentials, resolve_model_list, sampling_config_for_model,
    };
    let recipient = fuigo_extra_ca::subscription::Recipient::PlanInference;
    let transport = flow::subscription_client(recipient).unwrap();
    let request = inference::model_request(&transport, Plan, access).unwrap();
    assert!(
        request.method() == Method::GET
            && request.url().as_str() == "https://api.openai.com/v1/models"
    );
    let response = client.send_local(request).await.unwrap();
    let body = flow::read_response(response).await.unwrap();
    let mut listed = inference::parse_models(Plan, &body).unwrap();
    assert_eq!(listed.len(), 1);
    listed[0].plan_account = Some("1".into());
    catalog::write_cached_model_ids(home, Plan, &listed).unwrap();
    let raw = toml::from_str(
        r#"[model.own]
model = "example"
base_url = "https://api.openai.com/v1"
api_key = "private-fixture"
"#,
    )
    .unwrap();
    let rows = resolve_model_list(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    let sample = |key: &str| {
        let m = &rows[key];
        sampling_config_for_model(m, resolve_credentials(m, None), None, None, None, None)
    };
    let own = sample("own");
    assert!(own.api_key.as_deref() == Some("private-fixture") && own.subscription.is_none());
    assert!(inference::from_models(&rows, "example", RESOURCE).is_none());
    let plan = sample("chatgpt-plan/example");
    assert!(plan.api_key.is_none() && plan.subscription == Some(Plan.sampling_kind()));
    assert!(inference::from_models(&rows, &plan.model, RESOURCE).is_some());
}

#[test]
fn only_renewal_with_omitted_scope_inherits_permission() {
    let mut body = json!({
        "token_type":"Bearer", "expires_in":3600, "access_token":"initial",
        "refresh_token":"next", "id_token":"identity"
    });
    assert!(!Tokens::parse(&body, None).unwrap().permitted());
    body["scope"] = Plan.scope().into();
    let previous = Tokens::parse(&body, None).unwrap();
    body.as_object_mut().unwrap().remove("scope");
    assert!(Tokens::parse(&body, Some(&previous)).unwrap().permitted());
    for scope in ["", "openid"] {
        body["scope"] = scope.into();
        let next = Tokens::parse(&body, Some(&previous)).unwrap();
        assert!(!next.permitted() && next.scope == scope);
    }
}

#[tokio::test]
async fn denied_registration_preserves_the_usable_selection_and_models() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", temp.path());
    let _switch = EnvGuard::set("FUIGO_CHATGPT_PLAN", "1");
    let store = default_store().unwrap();
    let (client, fixture) = server().await;
    sign_in(&store, &client, &fixture, "", "&client_id=issued")
        .await
        .unwrap();
    let access = store.plan_access(None, client.clone()).await.unwrap();
    check_model_binding(temp.path(), &client, &access).await;
    let error = sign_in_at(
        &store,
        &client,
        &fixture,
        Some(0),
        "scope",
        "&client_id=second",
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), NO_PERMISSION.to_string());
    let status = store.plan_status().unwrap();
    assert!(status[0].selected && !status[0].login_required);
    assert!(!status[1].selected && status[1].login_required);
    assert!(!catalog::cached_model_ids(temp.path(), Plan).is_empty());
    assert!(store.plan_access(Some("1"), client).await.is_ok());
}

#[test]
fn refresh_rejections_are_distinct_from_client_and_temporary_faults() {
    for code in [
        "invalid_grant",
        "invalid_refresh_token",
        "token_expired",
        "refresh_token_expired",
        "refresh_token_invalidated",
        "refresh_token_reused",
    ] {
        assert!(matches!(
            grant_error(&json!({"error":code}), 400),
            SubscriptionError::ExpiredGrant
        ));
    }
    assert!(matches!(
        grant_error(&json!({"error":"invalid_client"}), 400),
        SubscriptionError::Plan(_)
    ));
    assert!(matches!(
        grant_error(&json!({"error":"other"}), 400),
        SubscriptionError::Http(400)
    ));
}

#[tokio::test]
async fn renewal_worker() {
    let Ok(endpoint) = std::env::var("FUIGO_PLAN_TEST_ENDPOINT") else {
        return;
    };
    default_store()
        .unwrap()
        .access_with(Plan, None, TokenClient::local(Plan, endpoint))
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_rotation_and_refresh_faults() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", temp.path());
    let _switch = EnvGuard::set("FUIGO_CHATGPT_PLAN", "1");
    let store = default_store().unwrap();
    let (client, fixture) = server().await;
    sign_in(&store, &client, &fixture, "", "&client_id=issued")
        .await
        .unwrap();
    let expire = || {
        let mut data = store.registrations().unwrap();
        data.registrations[0].tokens.as_mut().unwrap().expires_at = now();
        store.write_file(&store.plan_path(), &data).unwrap();
    };
    expire();
    fixture.lock().unwrap().fault = "temporary";
    assert!(store.plan_access(None, client.clone()).await.is_err());
    assert!(
        !store.registrations().unwrap().registrations[0]
            .tokens
            .as_ref()
            .unwrap()
            .refresh_pending
    );
    fixture.lock().unwrap().fault = "omit_scope";
    let spawn = || {
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "auth::subscription::plan::tests::renewal_worker"])
            .env(
                "FUIGO_PLAN_TEST_ENDPOINT",
                client.endpoint.as_ref().unwrap(),
            )
            .spawn()
            .unwrap()
    };
    let (mut a, mut b) = (spawn(), spawn());
    let (a, b) = tokio::join!(a.wait(), b.wait());
    assert!(a.unwrap().success() && b.unwrap().success());
    {
        let s = fixture.lock().unwrap();
        assert_eq!(s.grants.len(), 3);
        let form = s.grants.last().unwrap();
        assert!(
            form["resource"] == RESOURCE
                && form["client_id"] == "issued"
                && !form.contains_key("scope")
        );
    }
    let saved = store.registrations().unwrap();
    assert!(
        saved.registrations[0]
            .tokens
            .as_ref()
            .unwrap()
            .refresh_token
            .as_deref()
            == Some("sampleRotationValue42")
    );
    expire();
    fixture.lock().unwrap().fault = "expired_grant";
    assert!(matches!(
        store.plan_access(None, client.clone()).await,
        Err(SubscriptionError::ExpiredGrant)
    ));
    assert!(
        store.registrations().unwrap().registrations[0]
            .tokens
            .is_none()
    );

    sign_in(&store, &client, &fixture, "", "").await.unwrap();
    expire();
    fixture.lock().unwrap().fail_save = Some(store.write_faults.clone());
    let access = store.plan_access(None, client.clone()).await.unwrap();
    assert!(access.is_unpersisted() && access.bearer().unwrap() == "renewed");
    assert!(
        store.registrations().unwrap().registrations[0]
            .tokens
            .as_ref()
            .unwrap()
            .refresh_pending
    );
    let count = fixture.lock().unwrap().grants.len();
    assert!(!store.plan_status().unwrap()[0].login_required);
    store.write_faults.store(3, Ordering::SeqCst);
    assert!(
        store
            .plan_access(None, client.clone())
            .await
            .unwrap()
            .is_unpersisted()
    );
    let saved = default_store()
        .unwrap()
        .access_with(Plan, None, client.clone())
        .await
        .unwrap();
    assert!(!saved.is_unpersisted() && saved.bearer().unwrap() == "renewed");
    let data = store.registrations().unwrap();
    let tokens = data.registrations[0].tokens.as_ref().unwrap();
    assert!(
        !tokens.refresh_pending && tokens.refresh_token.as_deref() == Some("sampleRotationValue42")
    );
    assert_eq!(fixture.lock().unwrap().grants.len(), count);

    expire();
    fixture.lock().unwrap().fail_save = Some(store.fsync_faults.clone());
    assert!(
        store
            .plan_access(None, client.clone())
            .await
            .unwrap()
            .is_unpersisted()
    );
    store.write_faults.store(3, Ordering::SeqCst);
    assert!(
        store
            .plan_access(None, client.clone())
            .await
            .unwrap()
            .is_unpersisted()
    );
    assert!(
        !store
            .plan_access(None, client.clone())
            .await
            .unwrap()
            .is_unpersisted()
    );
    assert_eq!(fixture.lock().unwrap().grants.len(), count + 1);

    for action in ["switch", "replace", "login", "logout"] {
        expire();
        fixture.lock().unwrap().fail_save = Some(store.write_faults.clone());
        assert!(
            store
                .plan_access(None, client.clone())
                .await
                .unwrap()
                .is_unpersisted()
        );
        match action {
            "switch" => {
                let mut disk = store.registrations().unwrap();
                let mut second = data.registrations[0].clone();
                second.client_id = "second".into();
                second.tokens.as_mut().unwrap().access_token = "other".into();
                disk.registrations.push(second);
                disk.selected = Some(1);
                store.write_file(&store.plan_path(), &disk).unwrap();
                assert!(
                    store
                        .plan_access(None, client.clone())
                        .await
                        .unwrap()
                        .bearer()
                        .unwrap()
                        == "other"
                );
                let first = store.registrations().unwrap().registrations[0]
                    .tokens
                    .clone()
                    .unwrap();
                assert!(!first.refresh_pending && first.access_token == "renewed");
                store.write_file(&store.plan_path(), &data).unwrap();
            }
            "replace" => {
                let mut disk = store.registrations().unwrap();
                disk.registrations[0].subject = "different".into();
                store.write_file(&store.plan_path(), &disk).unwrap();
                assert!(matches!(
                    store.plan_access(None, client.clone()).await,
                    Err(LoginRequired)
                ));
                store.write_file(&store.plan_path(), &data).unwrap();
            }
            "login" => {
                sign_in(&store, &client, &fixture, "", "").await.unwrap();
                assert!(!renewals().contains_key(&store.plan_path()));
                let fresh = store.plan_access(None, client.clone()).await.unwrap();
                assert!(fresh.bearer().unwrap() == "sampleAccessValue42");
            }
            _ => {
                store.plan_logout(None, Ok(client.clone())).await.unwrap();
                assert!(fixture.lock().unwrap().revoked[0]["token"] == "sampleRotationValue42");
                assert!(matches!(
                    store.plan_access(None, client.clone()).await,
                    Err(LoginRequired)
                ));
            }
        }
        assert!(!renewals().contains_key(&store.plan_path()));
    }
}

#[tokio::test]
async fn logout_sweeps_only_writer_temps_in_the_local_plan_store_with_an_override() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", temp.path());
    let _switch = EnvGuard::set("FUIGO_CHATGPT_PLAN", "1");
    let shared = temp.path().join("shared");
    let _override = EnvGuard::set("FUIGO_SUBSCRIPTIONS_PATH", &shared);
    let store = default_store().unwrap();
    let local = store.local_store();
    let (client, fixture) = server().await;
    sign_in(&local, &client, &fixture, "", "&client_id=issued")
        .await
        .unwrap();
    let root = temp.path().join("subscriptions");
    let temp_file = tempfile::NamedTempFile::new_in(&root).unwrap();
    let orphan = temp_file.path().to_owned();
    drop(temp_file);
    std::fs::write(&orphan, b"orphan").unwrap();
    std::fs::write(root.join(".tmp-notes"), b"keep").unwrap();
    std::fs::write(root.join(".tmpKeep"), b"keep").unwrap();
    std::fs::create_dir(root.join(".tmpFolder")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join(".tmp-notes"), root.join(".tmpLinked")).unwrap();
    local.plan_logout(None, Ok(client)).await.unwrap();
    assert!(!orphan.exists() && !shared.exists());
    assert!(root.join(".tmp-notes").exists() && root.join(".tmpKeep").exists());
    assert!(root.join(".tmpFolder").is_dir());
    #[cfg(unix)]
    assert!(root.join(".tmpLinked").is_symlink());
    std::fs::write(&orphan, b"orphan").unwrap();
    store.logout_all().await.unwrap();
    assert!(!orphan.exists());
}
