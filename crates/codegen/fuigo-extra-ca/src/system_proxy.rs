//! The opt-in OS proxy (`[network] use_system_proxy`).
//!
//! reqwest's own `system-proxy` feature stays off: it is default-on for every client in the process, including ones Fuigo does not build, and it fills any scheme the environment leaves empty.
//! The OS settings apply only when the user opted in and no proxy variable is set. A declared Flux forwarder always connects directly.
//! PAC scripts and SOCKS-only settings are not supported; they produce one warning.

use std::ffi::OsString;
use std::net::IpAddr;
use std::sync::OnceLock;

use reqwest::Url;

/// The variables that name a proxy. Any of them being set, even to an empty value, keeps the OS proxy out.
const PROXY_VARIABLES: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

static OPTED_IN: OnceLock<bool> = OnceLock::new();

/// Records the user's choice. The first call wins; call it before the first client is built.
pub fn set_use_system_proxy(enabled: bool) {
    let _ = OPTED_IN.set(enabled);
}

/// The OS proxy every gated client uses, read once per process; `None` unless it applies.
pub fn active() -> Option<&'static SystemProxy> {
    static ACTIVE: OnceLock<Option<SystemProxy>> = OnceLock::new();
    // Not cached while the choice is unknown, so a client built too early cannot latch "off".
    if OPTED_IN.get() != Some(&true) {
        return None;
    }
    ACTIVE
        .get_or_init(|| resolve(true, &|name| std::env::var_os(name), read_os))
        .as_ref()
}

/// [`SystemProxy::proxy_for`] of the active proxy, for code that decides or dials without a gated client.
pub fn active_proxy_for(url: &Url) -> Option<Url> {
    active()?.proxy_for(url)
}

/// [`SystemProxy::hosts`] of the active proxy; empty when it does not apply.
pub fn active_hosts() -> Vec<String> {
    active().map_or_else(Vec::new, |proxy| proxy.hosts().map(str::to_owned).collect())
}

/// Shared pools still need the environment proxy for other origins.
#[doc(hidden)]
pub fn forwarder_proxy_policy() -> Option<impl Fn(&Url) -> Option<String>> {
    use hyper_util::client::proxy::matcher::Matcher;

    let origin = crate::fluxrouter::forwarder_origin()?;
    let env = |name: &str| {
        std::env::var(name)
            .or_else(|_| std::env::var(name.to_ascii_lowercase()))
            .unwrap_or_default()
    };
    let no = env("NO_PROXY");
    let cgi = std::env::var_os("REQUEST_METHOD").is_some();
    // Keep the original URL for proxy authentication. Intercept::uri strips credentials.
    let [http, https, all] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"].map(|name| {
        let value = env(name);
        let matcher = Matcher::builder().all(value.clone()).no(no.clone()).build();
        move |uri: &_| matcher.intercept(uri).map(|_| value.clone())
    });
    Some(move |url: &Url| {
        if cgi || url.origin() == origin {
            return None;
        }
        let uri = url.as_str().parse().ok()?;
        let proxy = if url.scheme() == "https" {
            &https
        } else {
            &http
        };
        proxy(&uri).or_else(|| all(&uri))
    })
}

/// Test seam: with `test-net-guard` armed, panics for a proxy variable that names a non-loopback IP literal. Nothing otherwise.
#[inline]
pub fn refuse_remote_env_proxy() {
    #[cfg(feature = "test-net-guard")]
    crate::test_net_guard::check_proxy_env();
}

/// Adds the applicable proxy policy to a fresh reqwest builder (0.12 or 0.13, async or blocking).
/// Call it before any other proxy setting: a later `.no_proxy()` drops the OS proxy, and a client with its own proxy needs `.no_proxy().proxy(..)`, because reqwest uses the first proxy that matches.
#[macro_export]
macro_rules! proxy_gate {
    ($builder:expr) => {
        $crate::proxy_gate!($builder, $crate::system_proxy::active())
    };
    ($builder:expr, $system:expr) => {{
        let builder = $builder;
        $crate::system_proxy::refuse_remote_env_proxy();
        match $system {
            Some(system) => builder.proxy(reqwest::Proxy::custom(move |url| system.proxy_for(url))),
            None => match $crate::system_proxy::forwarder_proxy_policy() {
                Some(policy) => builder.no_proxy().proxy(reqwest::Proxy::custom(policy)),
                None => builder,
            },
        }
    }};
}

/// Parsed OS proxy settings plus the hosts that skip them.
#[derive(Debug)]
pub struct SystemProxy {
    http: Option<Url>,
    https: Option<Url>,
    bypass: Vec<String>,
    bypass_simple_names: bool,
}

impl SystemProxy {
    /// The proxy for a request to `url`, or `None` for a direct connection.
    pub fn proxy_for(&self, url: &Url) -> Option<Url> {
        let proxy = match url.scheme() {
            "http" => self.http.as_ref(),
            "https" => self.https.as_ref(),
            _ => None,
        }?;
        (!self.bypasses(url.host_str()?)).then(|| proxy.clone())
    }

    /// The proxies' own host names, for a caller that judges the addresses it dials.
    fn hosts(&self) -> impl Iterator<Item = &str> {
        [&self.http, &self.https]
            .into_iter()
            .flatten()
            .filter_map(Url::host_str)
    }

    fn bypasses(&self, host: &str) -> bool {
        let host = host
            .trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let ip = host.parse::<IpAddr>().ok().map(|ip| ip.to_canonical());
        match ip {
            Some(ip) if ip.is_loopback() => return true,
            None if host == "localhost" || host.ends_with(".localhost") => return true,
            None if self.bypass_simple_names && !host.contains('.') => return true,
            _ => {}
        }
        self.bypass
            .iter()
            .any(|entry| bypass_matches(entry, &host, ip))
    }
}

/// One bypass entry: a CIDR (macOS shortens it, `169.254/16`), a glob over the whole host (`*-api.corp`, `192.168.*`; `*.corp` also covers `corp`), or a name that also covers its subdomains.
fn bypass_matches(entry: &str, host: &str, ip: Option<IpAddr>) -> bool {
    if let Some((base, bits)) = entry.split_once('/') {
        return ip.is_some_and(|ip| in_network(ip, base, bits));
    }
    if entry.contains('*') {
        return glob_matches(entry, host)
            || entry
                .strip_prefix("*.")
                .is_some_and(|name| glob_matches(name, host));
    }
    let name = entry.strip_prefix('.').unwrap_or(entry);
    if name.is_empty() {
        return false;
    }
    match ip {
        Some(ip) => name.parse::<IpAddr>().is_ok_and(|entry| entry == ip),
        None => host
            .strip_suffix(name)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.')),
    }
}

/// `*` stands for any run of characters, dots included; everything else is literal.
fn glob_matches(pattern: &str, host: &str) -> bool {
    let Some((first, rest)) = pattern.split_once('*') else {
        return pattern == host;
    };
    let (middle, last) = rest.rsplit_once('*').unwrap_or(("", rest));
    let Some(mut host) = host
        .strip_prefix(first)
        .and_then(|host| host.strip_suffix(last))
    else {
        return false;
    };
    middle.split('*').all(|part| match host.split_once(part) {
        // An empty part (`**`) consumes nothing.
        _ if part.is_empty() => true,
        Some((_, after)) => {
            host = after;
            true
        }
        None => false,
    })
}

fn in_network(ip: IpAddr, base: &str, bits: &str) -> bool {
    let Ok(bits) = bits.parse::<u32>() else {
        return false;
    };
    match ip {
        IpAddr::V4(ip) => {
            let missing = 3usize.saturating_sub(base.matches('.').count());
            let base = format!("{base}{}", ".0".repeat(missing));
            base.parse::<std::net::Ipv4Addr>().is_ok_and(|base| {
                let shift = 32u32.checked_sub(bits);
                shift.is_some_and(|s| {
                    (u64::from(ip.to_bits()) >> s) == (u64::from(base.to_bits()) >> s)
                })
            })
        }
        IpAddr::V6(ip) => base.parse::<std::net::Ipv6Addr>().is_ok_and(|base| {
            let shift = 128u32.checked_sub(bits);
            shift.is_some_and(|s| {
                ip.to_bits().checked_shr(s).unwrap_or(0)
                    == base.to_bits().checked_shr(s).unwrap_or(0)
            })
        }),
    }
}

/// What the OS holds, as plain strings, before any parsing.
#[derive(Debug, Default, PartialEq)]
struct OsSettings {
    http: Option<String>,
    https: Option<String>,
    bypass: Vec<String>,
    bypass_simple_names: bool,
    /// A PAC script or a SOCKS proxy is configured.
    unsupported: bool,
}

/// The whole decision, pure so it is tested on every host.
fn resolve(
    opted_in: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
    read_os: impl FnOnce() -> OsSettings,
) -> Option<SystemProxy> {
    if !opted_in || PROXY_VARIABLES.iter().any(|name| env(name).is_some()) {
        return None;
    }
    let os = read_os();
    if os.http.is_none() && os.https.is_none() {
        if os.unsupported {
            tracing::warn!(
                "use_system_proxy is on, but the system proxy is a PAC script or SOCKS proxy, which Fuigo does not \
                 read; connecting directly (set HTTPS_PROXY instead)"
            );
        }
        return None;
    }
    let http = os.http.as_deref().and_then(parse_endpoint);
    let https = os.https.as_deref().and_then(parse_endpoint);
    if http.is_none() && https.is_none() {
        return None;
    }
    let no_proxy = ["NO_PROXY", "no_proxy"]
        .iter()
        .find_map(|name| env(name)?.into_string().ok())
        .unwrap_or_default();
    Some(SystemProxy {
        http,
        https,
        bypass: no_proxy
            .split(',')
            .chain(os.bypass.iter().map(String::as_str))
            .map(|entry| entry.trim().to_ascii_lowercase())
            .filter(|entry| !entry.is_empty())
            .collect(),
        bypass_simple_names: os.bypass_simple_names,
    })
}

/// `host:port` or an `http(s)://` URL. Anything else is ignored with a warning that does not print the value.
fn parse_endpoint(value: &str) -> Option<Url> {
    let value = value.trim();
    let url = if value.contains("://") {
        Url::parse(value)
    } else {
        Url::parse(&format!("http://{value}"))
    };
    let url = url.ok().filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
    });
    if url.is_none() {
        tracing::warn!("ignoring a system proxy setting that is not a host and port");
    }
    url
}

/// Windows `Internet Settings`: `ProxyServer` is `host:port`, or per scheme `http=a:1;https=b:2`.
#[cfg(any(windows, test))]
fn windows_settings(
    enabled: bool,
    server: Option<&str>,
    bypass: Option<&str>,
    has_pac: bool,
) -> OsSettings {
    let mut os = OsSettings {
        unsupported: has_pac,
        ..Default::default()
    };
    if !enabled {
        return os;
    }
    for part in server.unwrap_or_default().split([';', ' ']) {
        match part.trim().split_once('=') {
            Some((scheme, value)) => match scheme.trim().to_ascii_lowercase().as_str() {
                "http" => os.http = Some(value.to_owned()),
                "https" => os.https = Some(value.to_owned()),
                "socks" => os.unsupported = true,
                _ => {}
            },
            None if part.trim().is_empty() => {}
            None => {
                os.http = Some(part.trim().to_owned());
                os.https = os.http.clone();
            }
        }
    }
    for entry in bypass.unwrap_or_default().split([';', ' ']) {
        match entry.trim() {
            "<local>" => os.bypass_simple_names = true,
            entry => os.bypass.push(entry.to_owned()),
        }
    }
    os
}

#[cfg(windows)]
fn read_os() -> OsSettings {
    let Ok(key) = windows_registry::CURRENT_USER
        .open("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings")
    else {
        return OsSettings::default();
    };
    windows_settings(
        key.get_u32("ProxyEnable").unwrap_or(0) != 0,
        key.get_string("ProxyServer").ok().as_deref(),
        key.get_string("ProxyOverride").ok().as_deref(),
        key.get_string("AutoConfigURL")
            .is_ok_and(|url| !url.trim().is_empty()),
    )
}

/// One macOS proxy entry: used only when its switch is on.
#[cfg(any(target_os = "macos", test))]
fn mac_endpoint(enabled: Option<i32>, host: Option<String>, port: Option<i32>) -> Option<String> {
    let host = host.filter(|host| enabled == Some(1) && !host.is_empty())?;
    // Port 0 means no usable proxy.
    if port == Some(0) {
        return None;
    }
    // A trailing slash would put the port after it (`http://proxy/:3128`).
    let host = match port {
        Some(_) => host.trim_end_matches('/').to_owned(),
        None => host,
    };
    // A bare IPv6 address needs brackets to carry a port.
    let host = if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host
    };
    Some(match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

#[cfg(target_os = "macos")]
fn read_os() -> OsSettings {
    use system_configuration::core_foundation::array::CFArray;
    use system_configuration::core_foundation::base::{CFType, TCFType};
    use system_configuration::core_foundation::dictionary::CFDictionary;
    use system_configuration::core_foundation::number::CFNumber;
    use system_configuration::core_foundation::string::{CFString, CFStringRef};
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;
    use system_configuration::sys::schema_definitions as keys;

    type Proxies = CFDictionary<CFString, CFType>;
    fn number(map: &Proxies, key: CFStringRef) -> Option<i32> {
        map.find(key)?.downcast::<CFNumber>()?.to_i32()
    }
    fn string(map: &Proxies, key: CFStringRef) -> Option<String> {
        Some(map.find(key)?.downcast::<CFString>()?.to_string())
    }

    let Some(map) = SCDynamicStoreBuilder::new("fuigo")
        .build()
        .and_then(|store| store.get_proxies())
    else {
        return OsSettings::default();
    };
    // SAFETY: these statics are constant CFString keys exported by SystemConfiguration.
    unsafe {
        OsSettings {
            http: mac_endpoint(
                number(&map, keys::kSCPropNetProxiesHTTPEnable),
                string(&map, keys::kSCPropNetProxiesHTTPProxy),
                number(&map, keys::kSCPropNetProxiesHTTPPort),
            ),
            https: mac_endpoint(
                number(&map, keys::kSCPropNetProxiesHTTPSEnable),
                string(&map, keys::kSCPropNetProxiesHTTPSProxy),
                number(&map, keys::kSCPropNetProxiesHTTPSPort),
            ),
            bypass: map
                .find(keys::kSCPropNetProxiesExceptionsList)
                .and_then(|list| list.downcast::<CFArray>())
                .map(|list| {
                    list.iter()
                        .filter_map(|item| {
                            CFType::wrap_under_get_rule(*item)
                                .downcast::<CFString>()
                                .map(|entry| entry.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default(),
            bypass_simple_names: number(&map, keys::kSCPropNetProxiesExcludeSimpleHostnames)
                == Some(1),
            unsupported: [
                keys::kSCPropNetProxiesProxyAutoConfigEnable,
                keys::kSCPropNetProxiesProxyAutoDiscoveryEnable,
                keys::kSCPropNetProxiesSOCKSEnable,
            ]
            .into_iter()
            .any(|key| number(&map, key) == Some(1)),
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn read_os() -> OsSettings {
    OsSettings::default()
}

#[cfg(test)]
#[path = "system_proxy_tests.rs"]
mod tests;
