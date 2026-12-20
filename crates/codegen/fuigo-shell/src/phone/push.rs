//! Web Push to a paired phone (W-REMOTE 3.5, `W-REMOTE-WIRE.md`): RFC 8291 `aes128gcm` message encryption and an
//! RFC 8292 VAPID header, sent straight from this machine to the phone's push service. The push service sees
//! ciphertext only; Murage is not on this path. Only the four push services the phone page accepts are ever contacted,
//! with no redirects, checked again at every send.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use super::devices::PushSub;

/// RFC 8188 record size: one record always holds a notification.
const RECORD_SIZE: u32 = 4096;
/// How long a push service keeps an undelivered notification, in seconds.
const TTL: u32 = 86_400;
/// The VAPID contact (RFC 8292 `sub`): the product page, never a person's address.
const SUBJECT: &str = "https://murage.ai/contact";
const HOSTS: [&str; 3] = [
    "web.push.apple.com",
    "fcm.googleapis.com",
    "updates.push.services.mozilla.com",
];

/// What one send came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// A 2xx: the push service took the message.
    Delivered,
    /// 404 or 410: the subscription is gone for good.
    Gone,
    /// Anything else, a 3xx included: may be tried again.
    Failed,
}

/// The push service URL if it is one the phone page accepts: `https`, one of the four hosts, default port, no
/// credentials or fragment.
pub fn endpoint(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    let host = url.host_str()?;
    let allowed = HOSTS.contains(&host)
        || host
            .strip_suffix(".notify.windows.com")
            .is_some_and(|name| !name.is_empty() && !name.contains(':'));
    (url.scheme() == "https"
        && allowed
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

/// A registration's keys as the phone sent them (base64url, no padding): `p256dh` a valid uncompressed P-256 point,
/// `auth` 16 bytes, `vapid_private` a valid P-256 scalar.
pub fn keys_valid(p256dh: &str, auth: &str, vapid_private: &str) -> bool {
    let point = decode(p256dh).filter(|point| point.len() == 65 && point[0] == 4);
    point.is_some_and(|point| p256::PublicKey::from_sec1_bytes(&point).is_ok())
        && decode(auth).is_some_and(|auth| auth.len() == 16)
        && decode(vapid_private)
            .filter(|scalar| scalar.len() == 32)
            .is_some_and(|scalar| p256::SecretKey::from_slice(&scalar).is_ok())
}

fn decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// The RFC 8291 body for `plaintext`: salt, record size, the sender's public key, then one AES-128-GCM record.
pub fn encrypt(
    ua_public: &[u8],
    auth: &[u8],
    plaintext: &[u8],
    as_private: &p256::SecretKey,
    salt: [u8; 16],
) -> Option<Vec<u8>> {
    use ring::{aead, hkdf};
    let ua = p256::PublicKey::from_sec1_bytes(ua_public).ok()?;
    let as_public = uncompressed(&as_private.public_key());
    let shared = p256::ecdh::diffie_hellman(as_private.to_nonzero_scalar(), ua.as_affine());
    let expand = |prk: &hkdf::Prk, info: &[&[u8]], out: &mut [u8]| {
        prk.expand(info, Len(out.len()))
            .and_then(|okm| okm.fill(out))
    };
    let mut ikm = [0; 32];
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(shared.raw_secret_bytes());
    expand(
        &prk_key,
        &[b"WebPush: info\0", ua_public, &as_public],
        &mut ikm,
    )
    .ok()?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(&ikm);
    let (mut cek, mut nonce) = ([0; 16], [0; 12]);
    expand(&prk, &[b"Content-Encoding: aes128gcm\0"], &mut cek).ok()?;
    expand(&prk, &[b"Content-Encoding: nonce\0"], &mut nonce).ok()?;
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).ok()?);
    let mut record = [plaintext, &[2]].concat();
    if record.len() + 16 > RECORD_SIZE as usize {
        return None;
    }
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::empty(),
        &mut record,
    )
    .ok()?;
    let mut body = salt.to_vec();
    body.extend(RECORD_SIZE.to_be_bytes());
    body.push(as_public.len() as u8);
    body.extend(as_public);
    body.extend(record);
    Some(body)
}

struct Len(usize);

impl ring::hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn uncompressed(key: &p256::PublicKey) -> Vec<u8> {
    use p256::elliptic_curve::sec1::ToSec1Point as _;
    key.to_sec1_point(false).as_bytes().to_vec()
}

/// The RFC 8292 `Authorization` value for a send to `endpoint`, signed with the phone's VAPID key; valid 12 hours.
pub fn vapid(endpoint: &url::Url, vapid_private: &[u8], now: u64) -> Option<String> {
    use p256::ecdsa::signature::Signer as _;
    let key = p256::ecdsa::SigningKey::from_slice(vapid_private).ok()?;
    let claims = serde_json::json!({
        "aud": endpoint.origin().ascii_serialization(),
        "exp": now + 12 * 3600,
        "sub": SUBJECT,
    });
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    let public = uncompressed(&p256::PublicKey::from(key.verifying_key()));
    Some(format!(
        "vapid t={signed}.{}, k={}",
        URL_SAFE_NO_PAD.encode(signature.to_bytes()),
        URL_SAFE_NO_PAD.encode(public)
    ))
}

/// The push client: HTTPS only, no redirects (a 3xx is a failure), through the shared proxy gate.
pub fn client() -> Option<reqwest::Client> {
    build(|builder| builder)
}

pub(crate) fn build(
    extra: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Option<reqwest::Client> {
    fuigo_extra_ca::build_reqwest_client(|builder| {
        extra(
            builder
                .https_only(true)
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none()),
        )
    })
    .ok()
}

/// Encrypt `payload` to `push` and post it. The endpoint is checked again here, so a registration that no longer
/// passes is never contacted.
pub async fn send(client: &reqwest::Client, push: &PushSub, payload: &[u8]) -> Sent {
    let Some((url, authorization, body)) = request(push, payload) else {
        return Sent::Failed;
    };
    let request = client
        .post(url)
        .header("TTL", TTL.to_string())
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("Authorization", authorization)
        .body(body);
    let response = fuigo_extra_ca::dispatch::send(request).await;
    match response.map(|response| response.status().as_u16()) {
        Ok(200..=299) => Sent::Delivered,
        Ok(404 | 410) => Sent::Gone,
        _ => Sent::Failed,
    }
}

fn request(push: &PushSub, payload: &[u8]) -> Option<(url::Url, String, Vec<u8>)> {
    use ring::rand::SecureRandom as _;
    let url = endpoint(&push.endpoint)?;
    let rng = ring::rand::SystemRandom::new();
    let mut salt = [0; 16];
    rng.fill(&mut salt).ok()?;
    let as_private = loop {
        let mut bytes = zeroize::Zeroizing::new([0; 32]);
        rng.fill(bytes.as_mut()).ok()?;
        if let Ok(key) = p256::SecretKey::from_slice(bytes.as_ref()) {
            break key;
        }
    };
    let vapid_private = zeroize::Zeroizing::new(decode(&push.vapid_private_key)?);
    let body = encrypt(
        &decode(&push.p256dh)?,
        &decode(&push.auth)?,
        payload,
        &as_private,
        salt,
    )?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((url.clone(), vapid(&url, &vapid_private, now)?, body))
}

#[cfg(test)]
#[path = "tests/push.rs"]
mod tests;
