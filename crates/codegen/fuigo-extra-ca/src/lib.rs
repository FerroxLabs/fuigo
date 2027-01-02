//! TLS policy for the fuigo CLI: OS roots, Mozilla roots, and opt-in extra roots from `FUIGO_EXTRA_CA_BUNDLE` (fallbacks: `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`).
//! A bad bundle is logged and skipped, never failing client construction.
//!
//! Every client pins rustls: feature unification can otherwise select native-tls, whose untyped errors break the certificate classifier.

use std::io::Read;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::OnceLock;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use rustls::RootCertStore;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

pub mod dispatch;
pub mod egress;
pub mod fluxrouter;
pub mod ip;
pub mod public_download;
mod redirect;
pub mod service_trust;
pub mod system_proxy;
#[cfg(feature = "test-net-guard")]
pub mod test_net_guard;

pub const MAX_EXTRA_CA_BUNDLE_BYTES: u64 = 1024 * 1024;

pub const ENV_FUIGO_EXTRA_CA_BUNDLE: &str = "FUIGO_EXTRA_CA_BUNDLE";

pub const ENV_SSL_CERT_FILE: &str = "SSL_CERT_FILE";

pub const ENV_NODE_EXTRA_CA_CERTS: &str = "NODE_EXTRA_CA_CERTS";

/// ring on Windows ARM64: aws-lc-sys's jitterentropy is miscompiled for that target and overflows the stack on the first TLS handshake (upstream 1.0.32, xai-org/plugin-marketplace#426).
/// The single `cfg!` that selects the provider; `provider_for` takes it as a value so the choice is unit-tested on every host.
const IS_RING_TARGET: bool = cfg!(all(windows, target_arch = "aarch64"));

/// The provider this crate installs: ring where `ring_target`, aws-lc-rs everywhere else.
fn provider_for(ring_target: bool) -> rustls::crypto::CryptoProvider {
    if ring_target {
        rustls::crypto::ring::default_provider()
    } else {
        rustls::crypto::aws_lc_rs::default_provider()
    }
}

/// Installs aws-lc-rs, or ring where `IS_RING_TARGET`.
/// First install wins; without a default, `ClientConfig::builder()` panics when `ring` and `aws-lc-rs` are both compiled in.
pub fn ensure_default_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if provider_for(IS_RING_TARGET).install_default().is_err() {
            let supports_p521 = rustls::crypto::CryptoProvider::get_default().is_some_and(|p| {
                p.signature_verification_algorithms
                    .supported_schemes()
                    .contains(&rustls::SignatureScheme::ECDSA_NISTP521_SHA512)
            });
            if !supports_p521 {
                tracing::warn!(
                    "a rustls provider without ECDSA P-521 support was installed first; \
                     some enterprise proxy certificates will not verify"
                );
            }
        }
    });
}

/// Builds a reqwest client with the fuigo TLS policy: the shared roots (OS store, Mozilla bundle, and any extra roots).
/// The roots are read once per process instead of on each build.
/// For HTTP/1.1 only, add `http1_only()` in `configure`.
/// Redirects stay within the request's original origin by default. The trusted
/// configure callback may tighten this with `Policy::none()`; do not install an
/// unrestricted redirect policy on a client that can carry credentials/bodies.
#[allow(clippy::disallowed_methods)] // the approved async build path
pub fn build_reqwest_client(
    configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> reqwest::Result<reqwest::Client> {
    build_with_resolver(configure, egress::resolver())
}

/// [`build_reqwest_client`] whose resolver also runs `check` on every answer before it is dialled
/// (the caller's address policy then binds the connection, not just an earlier lookup).
#[allow(clippy::disallowed_methods)] // the approved async build path
pub fn build_reqwest_client_checked(
    configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    check: egress::AddressCheck,
) -> reqwest::Result<reqwest::Client> {
    build_with_resolver(configure, Arc::new(egress::CheckedEgressGuard::new(check)))
}

#[allow(clippy::disallowed_methods)] // the approved async build path
fn build_with_resolver<R: reqwest::dns::Resolve + 'static>(
    configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    resolver: Arc<R>,
) -> reqwest::Result<reqwest::Client> {
    ensure_default_crypto_provider();
    // The egress guard is installed AFTER `configure` so a caller cannot
    // replace it with its own resolver by accident.
    let mut builder =
        configure(proxy_gate!(reqwest::Client::builder()).redirect(redirect::credential_policy()))
            .use_rustls_tls()
            .tls_built_in_native_certs(false)
            .tls_built_in_webpki_certs(true)
            .dns_resolver(resolver);
    for cert in shared_reqwest_roots() {
        builder = builder.add_root_certificate(cert);
    }
    builder.build()
}

/// [`build_reqwest_client`] for the blocking client type.
#[allow(clippy::disallowed_methods)] // the approved blocking build path
pub fn build_blocking_reqwest_client(
    configure: impl Fn(reqwest::blocking::ClientBuilder) -> reqwest::blocking::ClientBuilder,
) -> reqwest::Result<reqwest::blocking::Client> {
    ensure_default_crypto_provider();
    let mut builder = configure(
        proxy_gate!(reqwest::blocking::Client::builder()).redirect(redirect::credential_policy()),
    )
    .use_rustls_tls()
    .tls_built_in_native_certs(false)
    .tls_built_in_webpki_certs(true)
    .dns_resolver(egress::resolver());
    for cert in shared_reqwest_roots() {
        builder = builder.add_root_certificate(cert);
    }
    builder.build()
}

#[cfg(test)]
static NATIVE_ROOT_LOADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static NATIVE_STORE_TIMED_OUT: LazyLock<tokio::sync::watch::Sender<Option<bool>>> =
    LazyLock::new(|| tokio::sync::watch::Sender::new(None));

/// Waits for the first native store read to finish or reach its deadline without starting a read.
pub async fn native_store_timed_out() -> bool {
    let mut status = NATIVE_STORE_TIMED_OUT.subscribe();
    let result = status.wait_for(Option::is_some).await;
    result.is_ok_and(|value| *value == Some(true))
}

/// The OS store and extra roots as reqwest certificates, parsed once per process.
/// Mozilla roots come from reqwest's built-in webpki bundle.
fn shared_reqwest_roots() -> impl Iterator<Item = reqwest::Certificate> {
    static ROOTS: OnceLock<Vec<reqwest::Certificate>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            native_root_ders()
                .iter()
                .map(|der| &der[..])
                .chain(extra_root_ders().iter().map(|der| &der[..]))
                .filter_map(|der| {
                    reqwest::Certificate::from_der(der)
                        .inspect_err(|error| {
                            tracing::warn!(error = %error, "root rejected by reqwest; skipping")
                        })
                        .ok()
                })
                .collect()
        })
        .iter()
        .cloned()
}

/// Validated OS trust store certificates, read once per process with a deadline.
pub fn native_root_ders() -> &'static [CertificateDer<'static>] {
    static CERTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();
    CERTS.get_or_init(|| {
        #[cfg(test)]
        NATIVE_ROOT_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let native = read_native_store(
            Duration::from_secs(8),
            rustls_native_certs::load_native_certs,
        );
        NATIVE_STORE_TIMED_OUT
            .send_replace(Some(matches!(&native, Err(RecvTimeoutError::Timeout))));
        let native = match native {
            Ok(native) => native,
            Err(error) => {
                tracing::warn!(%error, "system certificate read did not complete");
                return Vec::new();
            }
        };
        if !native.errors.is_empty() {
            tracing::warn!(
                native_root_error_count = native.errors.len(),
                "skipping unreadable native root certificates"
            );
        }
        // Keep only certificates rustls accepts, so one unparsable OS root cannot fail every client build
        native
            .certs
            .into_iter()
            .filter(|der| {
                let mut probe = RootCertStore::empty();
                probe.add(der.clone()).is_ok()
            })
            .collect()
    })
}

fn read_native_store(
    limit: Duration,
    load: impl FnOnce() -> rustls_native_certs::CertificateResult + Send + 'static,
) -> Result<rustls_native_certs::CertificateResult, RecvTimeoutError> {
    let (send, receive) = std::sync::mpsc::channel();
    let deadline = std::time::Instant::now() + limit;
    std::thread::Builder::new()
        .name("native-certificates".into())
        .spawn(move || {
            let _ = send.send(load());
        })
        .map_err(|_| RecvTimeoutError::Disconnected)?;
    // Dropping the handle lets a stuck system call outlive the wait without holding up exit.
    receive.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
}

/// A rustls config over the process-wide roots: OS store, Mozilla bundle, extra.
fn client_config_with_shared_roots() -> rustls::ClientConfig {
    ensure_default_crypto_provider();
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(native_root_ders().iter().cloned());
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots.add_parsable_certificates(extra_root_ders().iter().cloned().map(CertificateDer::from));
    // Must stay on builder(): naming a provider here would bypass the per-target choice in ensure_default_crypto_provider.
    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Shared rustls config for TLS outside reqwest (WebSocket, HTTP/1.1 upgrade), using the process default provider.
pub fn rustls_client_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut config = client_config_with_shared_roots();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Arc::new(config)
        })
        .clone()
}

/// The configured extra roots as validated DER, loaded once per process.
pub fn extra_root_ders() -> &'static [Vec<u8>] {
    bundle_snapshot().ders.as_slice()
}

/// The variable that fed the loaded roots, if any.
pub fn configured_bundle_env() -> Option<&'static str> {
    bundle_snapshot().source
}

/// Source and roots, computed together so they cannot diverge.
struct BundleSnapshot {
    source: Option<&'static str>,
    ders: Vec<Vec<u8>>,
}

fn bundle_snapshot() -> &'static BundleSnapshot {
    static SNAPSHOT: OnceLock<BundleSnapshot> = OnceLock::new();
    SNAPSHOT.get_or_init(|| match configured_ca_bundle() {
        Some((source, path)) => BundleSnapshot {
            source: Some(source),
            ders: load_extra_root_ders(source, &path),
        },
        None => BundleSnapshot {
            source: None,
            ders: Vec::new(),
        },
    })
}

/// `FUIGO_EXTRA_CA_BUNDLE`, then `SSL_CERT_FILE`, then `NODE_EXTRA_CA_CERTS`: one file is loaded.
/// An empty `FUIGO_EXTRA_CA_BUNDLE` disables all three, since `SSL_CERT_FILE` is often set process-wide (Nix, conda).
fn configured_ca_bundle() -> Option<(&'static str, std::path::PathBuf)> {
    select_bundle(
        std::env::var_os(ENV_FUIGO_EXTRA_CA_BUNDLE),
        std::env::var_os(ENV_SSL_CERT_FILE),
        std::env::var_os(ENV_NODE_EXTRA_CA_CERTS),
    )
}

/// `FUIGO_EXTRA_CA_BUNDLE`, then `SSL_CERT_FILE`, then `NODE_EXTRA_CA_CERTS`: one file is loaded.
/// An empty `FUIGO_EXTRA_CA_BUNDLE` disables all three, since `SSL_CERT_FILE` is often set process-wide (Nix, conda).
/// Pure so precedence is unit-tested without touching the process environment.
fn select_bundle(
    bundle: Option<std::ffi::OsString>,
    ssl: Option<std::ffi::OsString>,
    node: Option<std::ffi::OsString>,
) -> Option<(&'static str, std::path::PathBuf)> {
    match bundle {
        Some(p) if !p.is_empty() => Some((ENV_FUIGO_EXTRA_CA_BUNDLE, p.into())),
        Some(_) => None,
        None => [(ENV_SSL_CERT_FILE, ssl), (ENV_NODE_EXTRA_CA_CERTS, node)]
            .into_iter()
            .find_map(|(source, path)| path.filter(|p| !p.is_empty()).map(|p| (source, p.into()))),
    }
}

fn load_extra_root_ders(source: &'static str, path: &std::path::Path) -> Vec<Vec<u8>> {
    let bytes = match read_bundle_capped(path) {
        Ok(b) => b,
        Err(BundleReadError::Io(e)) => {
            tracing::warn!(
                source,
                path = %path.display(),
                error = %e,
                "extra CA bundle unreadable; continuing without extra roots"
            );
            return Vec::new();
        }
        Err(BundleReadError::TooLarge) => {
            tracing::warn!(
                source,
                path = %path.display(),
                max_bytes = MAX_EXTRA_CA_BUNDLE_BYTES,
                "extra CA bundle exceeds size cap; continuing without extra roots"
            );
            return Vec::new();
        }
    };

    let outcome = parse_and_validate_pem(&bytes);
    if outcome.no_pem_blocks {
        tracing::warn!(
            source,
            path = %path.display(),
            "extra CA bundle contains no PEM certificate blocks; continuing without extra roots"
        );
        return outcome.accepted;
    }
    if outcome.rejected > 0 {
        tracing::warn!(
            source,
            path = %path.display(),
            accepted = outcome.accepted.len(),
            rejected = outcome.rejected,
            "extra CA bundle: dropped unusable certificate block(s)"
        );
    }
    if outcome.accepted.is_empty() {
        tracing::warn!(
            source,
            path = %path.display(),
            "extra CA bundle produced zero usable certificates; continuing without extra roots"
        );
    } else {
        tracing::info!(
            source,
            path = %path.display(),
            accepted = outcome.accepted.len(),
            "extra CA bundle: loaded extra root certificate(s)"
        );
    }
    outcome.accepted
}

#[derive(Debug)]
enum BundleReadError {
    Io(std::io::Error),
    TooLarge,
}

fn read_bundle_capped(path: &std::path::Path) -> Result<Vec<u8>, BundleReadError> {
    let file = std::fs::File::open(path).map_err(BundleReadError::Io)?;
    let mut buf = Vec::new();
    let n = file
        .take(MAX_EXTRA_CA_BUNDLE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(BundleReadError::Io)?;
    if (n as u64) > MAX_EXTRA_CA_BUNDLE_BYTES {
        return Err(BundleReadError::TooLarge);
    }
    Ok(buf)
}

#[derive(Debug, Default)]
pub(crate) struct ParseOutcome {
    pub(crate) accepted: Vec<Vec<u8>>,
    /// PEM blocks that failed decode or rustls X.509 validation.
    pub(crate) rejected: usize,
    /// Input (non-empty) contained no PEM certificate blocks at all.
    pub(crate) no_pem_blocks: bool,
}

/// Parses PEM into validated DER, with no environment or cache involved.
pub(crate) fn parse_and_validate_pem(pem: &[u8]) -> ParseOutcome {
    let mut accepted = Vec::new();
    let mut rejected = 0usize;
    let mut saw_block = false;

    let pem = normalize_trusted_certificate_labels(pem);
    // `add` validates each certificate as X.509; the store itself is discarded.
    let mut store = RootCertStore::empty();
    for item in CertificateDer::pem_slice_iter(&pem) {
        saw_block = true;
        match item {
            Ok(der) => {
                let bytes = der.as_ref();
                let cert = first_der_item(bytes).unwrap_or(bytes);
                match store.add(CertificateDer::from(cert.to_vec())) {
                    Ok(()) => accepted.push(cert.to_vec()),
                    Err(_) => rejected += 1,
                }
            }
            Err(_) => rejected += 1,
        }
    }

    ParseOutcome {
        accepted,
        rejected,
        no_pem_blocks: !saw_block,
    }
}

/// Relabel OpenSSL `TRUSTED CERTIFICATE` blocks the PEM parser skips (rustls/pemfile#52).
fn normalize_trusted_certificate_labels(pem: &[u8]) -> Vec<u8> {
    String::from_utf8_lossy(pem)
        .replace("BEGIN TRUSTED CERTIFICATE", "BEGIN CERTIFICATE")
        .replace("END TRUSTED CERTIFICATE", "END CERTIFICATE")
        .into_bytes()
}

/// The first DER object as a prefix of `der` (drops trailing bytes), or `None` if the header is malformed, over-long, or an unsupported length form.
fn first_der_item(der: &[u8]) -> Option<&[u8]> {
    if der.first() != Some(&0x30) {
        return None;
    }
    let (len, header) = match *der.get(1)? {
        n @ 0x00..=0x7f => (usize::from(n), 2usize),
        n @ 0x81..=0x84 => {
            let octets = usize::from(n - 0x80);
            let mut len = 0usize;
            for i in 0..octets {
                len = (len << 8) | usize::from(*der.get(2 + i)?);
            }
            (len, 2 + octets)
        }
        _ => return None,
    };
    der.get(..header.checked_add(len)?)
}

#[allow(clippy::disallowed_methods)] // tests call the crate's build functions directly
#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;

/// Explicit subscription-only transport; does not relax general egress policy.
pub mod subscription;
