//! Test seam (feature `test-net-guard`, dev-dependencies only): once armed, nothing built on this crate's dispatch or resolver
//! reaches a non-loopback address. A test that needs a remote service is wrong; a mock on 127.0.0.1 stands in for it.
//!
//! Three places catch it, and each panics naming the address. [`check_url`] runs before a request is sent and refuses a URL whose host
//! is a non-loopback IP literal (a literal is never resolved, so the resolver would not see it). The egress resolver calls
//! [`refuse_name`] for every name it is asked to resolve. [`check_proxy_env`] runs when a client is built and refuses a proxy
//! variable (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`) that names a non-loopback IP literal or a name other than `localhost`, which
//! reqwest would dial directly. A name reached through a loopback proxy (`SessionFront`) is not resolved here, so it still passes.
//!
//! NOT covered: WebSocket connects (`relay.rs`, its proxy path included), raw TCP (`SessionFront`'s backend), a client that is built
//! without `proxy_gate!` or sent without `dispatch::execute` (the MCP anonymous probe), an OS proxy read by `system_proxy::active`,
//! the integration tests under `tests/*.rs` (they compile the library without `cfg(test)`, so nothing arms them), and every crate
//! other than the `fuigo-shell` library tests.

use std::sync::atomic::{AtomicBool, Ordering};

static ARMED: AtomicBool = AtomicBool::new(false);

/// Arm the guard for this process. Call it before any test thread exists.
pub fn arm() {
    ARMED.store(true, Ordering::SeqCst);
}

fn armed() -> bool {
    ARMED.load(Ordering::SeqCst)
}

fn is_local_name(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name == "localhost" || name.ends_with(".localhost")
}

fn name_refusal(host: &str) -> Option<String> {
    (!is_local_name(host)).then(|| {
        format!(
            "test net guard: a unit test tried to resolve `{host}`; a test may only reach 127.0.0.1, ::1 or localhost (use MockInferenceServer or refused_loopback_url)"
        )
    })
}

fn url_refusal(url: &reqwest::Url) -> Option<String> {
    let local = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        // Names are judged by the resolver, so a loopback proxy can still carry one.
        Some(url::Host::Domain(_)) | None => true,
    };
    (!local).then(|| {
        format!(
            "test net guard: a unit test tried to send a request to `{}`; a test may only reach 127.0.0.1, ::1 or localhost",
            url.host_str().unwrap_or("?")
        )
    })
}

/// Panics when armed and `host` is a name other than `localhost`.
pub(crate) fn refuse_name(host: &str) {
    if let Some(message) = name_refusal(host).filter(|_| armed()) {
        panic!("{message}");
    }
}

/// Panics when armed and `url` names a non-loopback IP address.
pub(crate) fn check_url(url: &reqwest::Url) {
    if let Some(message) = url_refusal(url).filter(|_| armed()) {
        panic!("{message}");
    }
}

fn proxy_refusal(variable: &str, value: &str) -> Option<String> {
    let value = value.trim();
    let with_scheme = if value.contains("://") {
        value.to_owned()
    } else {
        format!("http://{value}")
    };
    let url = reqwest::Url::parse(&with_scheme).ok()?;
    let refusal = match url.host() {
        // A proxy given by name is dialed by name by reqwest, not through our resolver: only `localhost` passes.
        Some(url::Host::Domain(name)) => name_refusal(name),
        _ => url_refusal(&url),
    };
    refusal.map(|refusal| format!("{refusal} (through the proxy named by {variable})"))
}

/// Panics when armed and a proxy variable names a non-loopback IP literal or a name other than `localhost`.
pub(crate) fn check_proxy_env() {
    if !armed() {
        return;
    }
    for variable in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        if let Some(message) = std::env::var(variable)
            .ok()
            .and_then(|value| proxy_refusal(variable, &value))
        {
            panic!("{message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_names_pass_and_others_are_named() {
        assert!(name_refusal("localhost").is_none());
        assert!(name_refusal("a.localhost.").is_none());
        let refusal = name_refusal("api.fluxrouter.ai").unwrap();
        assert!(refusal.contains("api.fluxrouter.ai"), "{refusal}");
    }

    #[test]
    fn a_public_ip_literal_is_refused_naming_it_and_loopback_literals_pass() {
        let refusal = url_refusal(&reqwest::Url::parse("https://203.0.113.9/v1").unwrap()).unwrap();
        assert!(refusal.contains("203.0.113.9"), "{refusal}");
        assert!(url_refusal(&reqwest::Url::parse("http://127.0.0.1:1/v1").unwrap()).is_none());
        assert!(url_refusal(&reqwest::Url::parse("http://[::1]:1/v1").unwrap()).is_none());
    }

    #[test]
    fn a_public_ip_literal_proxy_is_refused_and_loopback_or_a_name_passes() {
        assert!(proxy_refusal("HTTPS_PROXY", "http://203.0.113.9:3128").is_some());
        assert!(proxy_refusal("HTTPS_PROXY", "user:pw@203.0.113.9:3128").is_some());
        assert!(proxy_refusal("HTTPS_PROXY", "127.0.0.1:3128").is_none());
        assert!(proxy_refusal("HTTPS_PROXY", "http://[::1]:3128").is_none());
        assert!(proxy_refusal("HTTPS_PROXY", "http://localhost:3128").is_none());
        let refusal = proxy_refusal("HTTPS_PROXY", "http://proxy.example:3128").unwrap();
        assert!(
            refusal.contains("proxy.example") && refusal.contains("HTTPS_PROXY"),
            "{refusal}"
        );
    }

    #[test]
    fn disarmed_it_refuses_nothing() {
        // No test in this binary arms it.
        refuse_name("api.fluxrouter.ai");
        check_proxy_env();
        check_url(&reqwest::Url::parse("https://203.0.113.9/v1").unwrap());
    }
}
