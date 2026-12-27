//! Test helpers shared by `oidc::protocol::tests` and `oidc::login::tests`: a mock IdP server and JWT signing primitives.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use super::protocol::{Discovery, discover};

/// Bind a mock issuer's listener on `addr` and return it with the issuer URL.
/// The kernel hands out loopback ports again once a test's server is gone, while the process-wide discovery cache
/// still holds the finished issuer's document under the same URL for an hour; holding the port, forget that entry
/// so this issuer is discovered from its own server. Every mock issuer in this crate binds through here.
pub(crate) async fn bind_mock_issuer(addr: &str) -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    super::protocol::forget_cached_discovery(&issuer);
    (listener, issuer)
}
pub(super) const TEST_KID: &str = "test-kid";
pub(super) fn test_nonce() -> String {
    format!("tn-{:x}", std::process::id())
}
pub(super) const TEST_CLIENT_ID: &str = "test-client-id";
pub(super) fn ensure_crypto_provider() {
    fuigo_extra_ca::ensure_default_crypto_provider();
    let _ = jsonwebtoken::crypto::rust_crypto::DEFAULT_PROVIDER.install_default();
}
pub(in crate::auth) fn generate_test_rsa_key() -> (String, String, String) {
    use rsa::pkcs8::EncodePrivateKey;
    use rsa::traits::PublicKeyParts;
    let private_key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    let pem = private_key
        .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
        .unwrap()
        .to_string();
    let jwk_n = URL_SAFE_NO_PAD.encode(private_key.n().to_bytes_be());
    let jwk_e = URL_SAFE_NO_PAD.encode(private_key.e().to_bytes_be());
    (pem, jwk_n, jwk_e)
}
pub(super) async fn mock_idp_token() -> (String, String, Discovery, tokio::task::JoinHandle<()>) {
    let (issuer, handle) = start_mock_idp().await;
    let discovery = discover(&issuer).await.unwrap();
    #[allow(
        clippy::disallowed_methods,
        reason = "request to the in-process mock IdP on localhost; no destination policy applies to a test fixture"
    )]
    let resp: serde_json::Value = crate::http::shared_client()
        .post(&discovery.token_endpoint)
        .form(&[("grant_type", "authorization_code")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id_token = resp["id_token"]
        .as_str()
        .expect("mock missing id_token")
        .to_string();
    (issuer, id_token, discovery, handle)
}
pub(super) async fn start_mock_idp() -> (String, tokio::task::JoinHandle<()>) {
    start_mock_idp_with_nonce(std::sync::Arc::new(parking_lot::Mutex::new(test_nonce()))).await
}
pub(super) async fn start_mock_idp_with_nonce(
    nonce: std::sync::Arc<parking_lot::Mutex<String>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let (listener, issuer) = bind_mock_issuer("127.0.0.1:0").await;
    let issuer_for_discovery = issuer.clone();
    let (rsa_pem, jwk_n, jwk_e) = generate_test_rsa_key();

    #[derive(serde::Serialize)]
    struct Claims {
        sub: &'static str,
        email: &'static str,
        iss: String,
        aud: &'static str,
        nonce: String,
        exp: usize,
    }

    let issuer_for_token = issuer.clone();
    let id_token = move || {
        let mut hdr = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        hdr.kid = Some(TEST_KID.to_owned());
        crate::auth::jwt::ensure_jwt_crypto_provider();
        jsonwebtoken::encode(
            &hdr,
            &Claims {
                sub: "user-42",
                email: "test@corp.com",
                iss: issuer_for_token.clone(),
                aud: TEST_CLIENT_ID,
                nonce: nonce.lock().clone(),
                exp: (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp() as usize,
            },
            &jsonwebtoken::EncodingKey::from_rsa_pem(rsa_pem.as_bytes()).unwrap(),
        )
        .unwrap()
    };

    let app = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum::routing::get(move || {
                let iss = issuer_for_discovery.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "authorization_endpoint": format!("{iss}/authorize"),
                        "token_endpoint": format!("{iss}/token"),
                        "jwks_uri": format!("{iss}/jwks"),
                        "id_token_signing_alg_values_supported": ["RS256"],
                    }))
                }
            }),
        )
        .route(
            "/jwks",
            axum::routing::get(move || {
                let n = jwk_n.clone();
                let e = jwk_e.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "keys": [{
                            "kty": "RSA", "alg": "RS256", "kid": TEST_KID,
                            "n": n, "e": e,
                        }]
                    }))
                }
            }),
        )
        .route(
            "/token",
            axum::routing::post(move || {
                let tok = id_token();
                async move {
                    axum::Json(serde_json::json!({
                        "access_token": "mock-access-token",
                        "refresh_token": "mock-refresh-token",
                        "id_token": tok,
                        "expires_in": 3600,
                    }))
                }
            }),
        );

    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (issuer, handle)
}
