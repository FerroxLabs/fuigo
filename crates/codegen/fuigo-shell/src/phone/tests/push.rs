use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use axum::http;

use super::*;

fn b64(text: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD
        .decode(text.split_whitespace().collect::<String>())
        .unwrap()
}

/// RFC 8291 Appendix A: the same inputs give the same message, byte for byte.
#[test]
fn rfc8291_appendix_a_vector() {
    let as_private =
        p256::SecretKey::from_slice(&b64("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")).unwrap();
    let body = encrypt(
        &b64("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"),
        &b64("BTBZMqHH6r4Tts7J_aSIgg"),
        &b64("V2hlbiBJIGdyb3cgdXAsIEkgd2FudCB0byBiZSBhIHdhdGVybWVsb24"),
        &as_private,
        b64("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap(),
    )
    .unwrap();
    let expected = [
        b64("DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z 9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml mlMoZIIgDll6e3vCYLocInmYWAmS6Tlz AC8wEqKK6PBru3jl7A8"),
        b64("8pfeW0KbunFT06SuDKoJH9Ql87S1QUrd irN6GcG7sFz1y1sqLgVi1VhjVkHsUoEs bI_0LpXMuGvnzQ"),
    ]
    .concat();
    assert_eq!(body, expected);
}

const VAPID_PRIVATE: [u8; 32] = [7; 32];

/// The header carries a JWT that verifies under the key in `k`, for the endpoint's origin, with a non-personal contact.
#[test]
fn vapid_jwt_verifies() {
    use p256::ecdsa::signature::Verifier as _;
    let url = endpoint("https://fcm.googleapis.com/fcm/send/abc").unwrap();
    let header = vapid(&url, &VAPID_PRIVATE, 1_000).unwrap();
    let (token, key) = header
        .strip_prefix("vapid t=")
        .and_then(|rest| rest.split_once(", k="))
        .unwrap();
    let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(&b64(key)).unwrap();
    let expected = p256::SecretKey::from_slice(&VAPID_PRIVATE)
        .unwrap()
        .public_key();
    assert_eq!(key, p256::ecdsa::VerifyingKey::from(&expected));
    let (signed, signature) = token.rsplit_once('.').unwrap();
    let signature = p256::ecdsa::Signature::from_slice(&b64(signature)).unwrap();
    key.verify(signed.as_bytes(), &signature).unwrap();
    let (head, claims) = signed.split_once('.').unwrap();
    let head: serde_json::Value = serde_json::from_slice(&b64(head)).unwrap();
    assert_eq!(head["alg"], "ES256");
    let claims: serde_json::Value = serde_json::from_slice(&b64(claims)).unwrap();
    assert_eq!(
        claims,
        serde_json::json!({ "aud": "https://fcm.googleapis.com", "exp": 1_000 + 12 * 3600, "sub": "https://murage.ai/contact" })
    );
}

#[test]
fn only_the_four_push_services_are_accepted() {
    for good in [
        "https://web.push.apple.com/QGx",
        "https://fcm.googleapis.com/fcm/send/abc",
        "https://updates.push.services.mozilla.com/wpush/v2/abc",
        "https://wns2-par02p.notify.windows.com/w/?token=abc",
    ] {
        assert!(endpoint(good).is_some(), "{good}");
    }
    for bad in [
        "http://fcm.googleapis.com/fcm/send/abc",
        "https://fcm.googleapis.com:8443/fcm/send/abc",
        "https://user:pw@fcm.googleapis.com/fcm/send/abc",
        "https://fcm.googleapis.com/fcm/send/abc#frag",
        "https://evilfcm.googleapis.com/x",
        "https://fcm.googleapis.com.evil.example/x",
        "https://notify.windows.com/x",
        "https://notify.windows.com.evil.example/x",
        "https://relay.murage.ai/x",
        "https://127.0.0.1/x",
        "not a url",
    ] {
        assert!(endpoint(bad).is_none(), "{bad}");
    }
}

#[test]
fn registration_keys_are_checked() {
    let p256dh =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    let auth = "BTBZMqHH6r4Tts7J_aSIgg";
    let private = URL_SAFE_NO_PAD.encode(VAPID_PRIVATE);
    assert!(keys_valid(p256dh, auth, &private));
    let mut off_curve = b64(p256dh);
    off_curve[64] ^= 1;
    assert!(!keys_valid(
        &URL_SAFE_NO_PAD.encode(off_curve),
        auth,
        &private
    ));
    assert!(!keys_valid(p256dh, "BTBZMqHH6r4Tts7J", &private));
    assert!(!keys_valid(p256dh, auth, &URL_SAFE_NO_PAD.encode([0; 32])));
    assert!(!keys_valid(p256dh, auth, &URL_SAFE_NO_PAD.encode([7; 31])));
}

/// One scripted reply per request; the requests as received.
#[derive(Default)]
struct Service {
    replies: Mutex<Vec<u16>>,
    seen: Mutex<Vec<(String, http::HeaderMap, Vec<u8>)>>,
}

/// A local TLS push service answering for `fcm.googleapis.com` and `web.push.apple.com`; the client resolves both
/// names to it, so nothing leaves the machine.
async fn local_service(service: Arc<Service>) -> reqwest::Client {
    use axum::response::IntoResponse as _;
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut config = CertificateParams::new(Vec::<String>::new()).unwrap();
    config.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = config.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let names = vec![
        "fcm.googleapis.com".to_owned(),
        "web.push.apple.com".to_owned(),
    ];
    let cert = CertificateParams::new(names)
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
    let front = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front_addr: SocketAddr = front.local_addr().unwrap();
    let handler = move |request: axum::extract::Request| {
        let service = service.clone();
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, 1 << 20).await.unwrap().to_vec();
            service
                .seen
                .lock()
                .unwrap()
                .push((parts.uri.to_string(), parts.headers, body));
            let status = service.replies.lock().unwrap().remove(0);
            let mut response = http::StatusCode::from_u16(status).unwrap().into_response();
            if (300..400).contains(&status) {
                response.headers_mut().insert(
                    "location",
                    http::HeaderValue::from_static("https://web.push.apple.com/elsewhere"),
                );
            }
            response
        }
    };
    let app = axum::Router::new().fallback(handler);
    tokio::spawn(async move { axum::serve(backend, app).await.unwrap() });
    tokio::spawn(async move {
        while let Ok((socket, _)) = front.accept().await {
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
    let root = reqwest::Certificate::from_pem(ca.pem().as_bytes()).unwrap();
    build(|builder| {
        builder
            .no_proxy()
            .resolve("fcm.googleapis.com", front_addr)
            .resolve("web.push.apple.com", front_addr)
            .add_root_certificate(root.clone())
    })
    .unwrap()
}

fn subscription(endpoint: &str) -> PushSub {
    PushSub {
        endpoint: endpoint.to_owned(),
        p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
            .to_owned(),
        auth: "BTBZMqHH6r4Tts7J_aSIgg".to_owned(),
        vapid_private_key: URL_SAFE_NO_PAD.encode(VAPID_PRIVATE),
        sub: uuid::Uuid::from_u128(1),
        session_hash: URL_SAFE_NO_PAD.encode([3; 32]),
        registration_id: URL_SAFE_NO_PAD.encode([4; 16]),
        login_generation: 1,
    }
}

/// A 2xx is delivered; 404 and 410 say the subscription is gone; a 3xx is a failure and is never followed; other
/// answers fail. The phone's private key decrypts what was sent.
#[tokio::test]
async fn sends_are_encrypted_and_answers_are_read_without_redirects() {
    let service = Arc::new(Service::default());
    *service.replies.lock().unwrap() = vec![201, 410, 404, 302, 500];
    let client = local_service(service.clone()).await;
    let push = subscription("https://fcm.googleapis.com/fcm/send/abc");
    let mut outcomes = Vec::new();
    for _ in 0..5 {
        outcomes.push(send(&client, &push, br#"{"kind":"ApprovalRequired"}"#).await);
    }
    assert_eq!(
        outcomes,
        [
            Sent::Delivered,
            Sent::Gone,
            Sent::Gone,
            Sent::Failed,
            Sent::Failed
        ]
    );
    let seen = service.seen.lock().unwrap();
    // Five requests, all to the registered path: the 302 was not followed.
    assert_eq!(seen.len(), 5);
    assert!(seen.iter().all(|(uri, _, _)| uri == "/fcm/send/abc"));
    let (_, headers, body) = &seen[0];
    assert_eq!(headers["content-encoding"], "aes128gcm");
    assert_eq!(headers["ttl"], "86400");
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("vapid t=")
    );
    let plain = decrypt(
        &b64("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94"),
        &b64("BTBZMqHH6r4Tts7J_aSIgg"),
        body,
    );
    assert_eq!(plain, br#"{"kind":"ApprovalRequired"}"#);
}

/// A registration that no longer passes the boundary is never contacted.
#[tokio::test]
async fn a_send_to_another_host_is_refused_before_any_request() {
    let service = Arc::new(Service::default());
    *service.replies.lock().unwrap() = vec![201];
    let client = local_service(service.clone()).await;
    for endpoint in [
        "https://push.example.com/abc",
        "http://fcm.googleapis.com/fcm/send/abc",
    ] {
        assert_eq!(
            send(&client, &subscription(endpoint), b"{}").await,
            Sent::Failed
        );
    }
    assert!(service.seen.lock().unwrap().is_empty());
}

/// The phone's side of RFC 8291, to read back what was sent.
fn decrypt(ua_private: &[u8], auth: &[u8], body: &[u8]) -> Vec<u8> {
    use ring::{aead, hkdf};
    let ua = p256::SecretKey::from_slice(ua_private).unwrap();
    let ua_public = uncompressed(&ua.public_key());
    let (salt, rest) = body.split_at(16);
    let id_len = rest[4] as usize;
    let (as_public, record) = rest[5..].split_at(id_len);
    let shared = p256::ecdh::diffie_hellman(
        ua.to_nonzero_scalar(),
        p256::PublicKey::from_sec1_bytes(as_public)
            .unwrap()
            .as_affine(),
    );
    let expand = |prk: &hkdf::Prk, info: &[&[u8]], out: &mut [u8]| {
        prk.expand(info, Len(out.len())).unwrap().fill(out).unwrap()
    };
    let mut ikm = [0; 32];
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(shared.raw_secret_bytes());
    expand(
        &prk_key,
        &[b"WebPush: info\0", &ua_public, as_public],
        &mut ikm,
    );
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let (mut cek, mut nonce) = ([0; 16], [0; 12]);
    expand(&prk, &[b"Content-Encoding: aes128gcm\0"], &mut cek);
    expand(&prk, &[b"Content-Encoding: nonce\0"], &mut nonce);
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).unwrap());
    let mut record = record.to_vec();
    let plain = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::empty(),
            &mut record,
        )
        .unwrap();
    assert_eq!(plain.last(), Some(&2));
    plain[..plain.len() - 1].to_vec()
}
