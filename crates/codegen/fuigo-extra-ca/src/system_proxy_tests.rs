use super::*;
use std::io::{Read, Write};

fn env<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
    move |name| {
        set.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| OsString::from(value))
    }
}

fn os(http: &str, https: &str, bypass: &[&str]) -> OsSettings {
    OsSettings {
        http: Some(http.to_owned()),
        https: Some(https.to_owned()),
        bypass: bypass.iter().map(|entry| (*entry).to_owned()).collect(),
        ..Default::default()
    }
}

fn proxy_for(proxy: &SystemProxy, url: &str) -> Option<String> {
    let url = proxy.proxy_for(&Url::parse(url).unwrap())?;
    Some(url.to_string())
}

#[test]
fn not_opted_in_never_reads_the_os() {
    for set in [&[][..], &[("HTTPS_PROXY", "http://env:1")]] {
        let resolved = resolve(false, &env(set), || panic!("the OS was read"));
        assert!(resolved.is_none());
    }
    // The process never called the setter, so every gated builder in this test binary is untouched.
    assert!(active().is_none());
}

#[test]
fn any_proxy_variable_keeps_the_os_proxy_out_even_when_empty() {
    for name in PROXY_VARIABLES {
        for value in ["http://env:1", ""] {
            let set = [(name, value)];
            let resolved = resolve(true, &env(&set), || panic!("the OS was read"));
            assert!(resolved.is_none(), "{name}={value:?}");
        }
    }
}

#[test]
fn opted_in_uses_the_os_proxy_per_scheme() {
    let proxy = resolve(true, &env(&[]), || os("web:80", "tls:8443", &[])).unwrap();
    assert_eq!(
        proxy_for(&proxy, "http://example.com/a").as_deref(),
        Some("http://web/")
    );
    assert_eq!(
        proxy_for(&proxy, "https://example.com/a").as_deref(),
        Some("http://tls:8443/")
    );
    assert_eq!(proxy_for(&proxy, "ftp://example.com/a"), None);
    assert_eq!(proxy.hosts().collect::<Vec<_>>(), ["web", "tls"]);
}

#[test]
fn malformed_settings_are_ignored_without_failing() {
    for bad in [
        "",
        " ",
        "http://",
        "host:notaport",
        "socks5://host:1",
        "http://user:secret@host:1",
        "\u{0}",
    ] {
        assert!(
            resolve(true, &env(&[]), || os(bad, bad, &[])).is_none(),
            "{bad:?}"
        );
        // One bad entry does not take the good one with it.
        let proxy = resolve(true, &env(&[]), || os(bad, "ok:1", &[])).unwrap();
        assert_eq!(proxy_for(&proxy, "http://example.com"), None);
        assert!(proxy_for(&proxy, "https://example.com").is_some());
    }
    let junk = [
        "/",
        "/99",
        "1.2.3/x",
        "*",
        "**",
        "1.2.3.4/33",
        "::/129",
        "..",
        "<-loopback>",
        "é*",
    ];
    for entry in junk {
        let proxy = resolve(true, &env(&[]), || os("p:1", "p:1", &[entry])).unwrap();
        for url in [
            "https://example.com",
            "https://1.2.3.4",
            "https://[2001:db8::1]",
        ] {
            assert_eq!(
                proxy_for(&proxy, url).is_none(),
                entry.starts_with('*'),
                "{entry} {url}"
            );
        }
    }
}

#[test]
fn loopback_and_bypass_entries_connect_directly() {
    let list = [
        "*.corp.example",
        "169.254/16",
        "10.*",
        "192.168.7.0/24",
        "Exact.example",
        "2001:db8::/32",
        "*plain.example",
        "10.9.9.9",
    ];
    let proxy = resolve(
        true,
        &env(&[("NO_PROXY", " .env.example , 172.16.0.0/12")]),
        || os("p:1", "p:1", &list),
    )
    .unwrap();
    for host in [
        "localhost",
        "LOCALHOST.",
        "app.localhost",
        "127.0.0.1",
        "127.9.9.9",
        "[::1]",
        "[::ffff:127.0.0.1]",
        "a.corp.example",
        "corp.example",
        "169.254.169.254",
        "10.1.2.3",
        "192.168.7.200",
        "exact.example",
        "sub.exact.example",
        "[2001:db8:1::5]",
        "plain.example",
        "env.example",
        "x.env.example",
        "172.31.0.1",
    ] {
        assert_eq!(
            proxy_for(&proxy, &format!("https://{host}/")),
            None,
            "{host}"
        );
    }
    for host in [
        "example.com",
        "notcorp.example",
        "169.253.0.1",
        "11.1.2.3",
        "192.168.8.1",
        "notexact.example",
        "[2001:db9::1]",
        "172.32.0.1",
        "intranet",
        "localhost.example",
    ] {
        assert!(
            proxy_for(&proxy, &format!("https://{host}/")).is_some(),
            "{host}"
        );
    }
}

/// R-194: an entry with `*` is a glob over the whole host; `*.corp` also covers `corp`.
#[test]
fn star_entries_are_globs_over_the_whole_host() {
    for (entry, host, direct) in [
        ("*api.corp.example", "team-api.corp.example", true),
        ("*api.corp.example", "api.corp.example", true),
        ("*api.corp.example", "x.api.corp.example", true),
        (
            "*api.corp.example",
            "team-api.corp.example.evil.test",
            false,
        ),
        ("*.corp.example", "corp.example", true),
        ("*.corp.example", "a.b.corp.example", true),
        ("*.corp.example", "notcorp.example", false),
        ("build*.corp.*", "build7.corp.example", true),
        ("build*.corp.*", "a.build7.corp.example", false),
        ("*-int*.corp*", "db-int-3.eu.corp.example", true),
        ("*a*b*c", "1a2b3c", true),
        ("*a*b*c", "1b2a3c", false),
        // Every part needs its own characters.
        ("ab*ba", "aba", false),
        ("*ab*ba", "aba", false),
        ("10.*.5", "10.1.2.5", true),
        ("10.*.5", "11.1.2.5", false),
        // A port or scheme is not part of the host, so such an entry matches nothing.
        ("*.corp.example:443", "a.corp.example", false),
        // Without a star the old rule stands.
        ("api.corp.example", "x.api.corp.example", true),
        ("api.corp.example", "team-api.corp.example", false),
    ] {
        let proxy = resolve(true, &env(&[]), || os("p:1", "p:1", &[entry])).unwrap();
        let url = format!("https://{host}/");
        assert_eq!(proxy_for(&proxy, &url).is_none(), direct, "{entry} {host}");
    }
}

#[test]
fn windows_forms() {
    let plain = windows_settings(
        true,
        Some("proxy:8080"),
        Some("*.corp;<local>; 10.*"),
        false,
    );
    assert_eq!(plain.http.as_deref(), Some("proxy:8080"));
    assert_eq!(plain.https.as_deref(), Some("proxy:8080"));
    assert!(plain.bypass_simple_names);
    let proxy = resolve(true, &env(&[]), || plain).unwrap();
    for host in ["intranet", "a.corp", "10.0.0.1"] {
        assert_eq!(
            proxy_for(&proxy, &format!("http://{host}/")),
            None,
            "{host}"
        );
    }
    assert!(proxy_for(&proxy, "http://example.com/").is_some());

    let split = windows_settings(true, Some("http=a:1;https=b:2;ftp=c:3"), None, false);
    assert_eq!(split.http.as_deref(), Some("a:1"));
    assert_eq!(split.https.as_deref(), Some("b:2"));
    assert!(!split.unsupported);

    // Only one scheme set: the other one connects directly.
    let one = windows_settings(true, Some("https=b:2"), None, false);
    assert_eq!(
        (one.http.as_deref(), one.https.as_deref()),
        (None, Some("b:2"))
    );

    // The switch is off, or only an unsupported kind is set.
    assert_eq!(
        windows_settings(false, Some("proxy:8080"), None, false),
        OsSettings::default()
    );
    let pac = windows_settings(false, None, None, true);
    assert!(pac.unsupported && resolve(true, &env(&[]), || pac).is_none());
    let socks = windows_settings(true, Some("socks=s:1080"), None, false);
    assert!(socks.unsupported && resolve(true, &env(&[]), || socks).is_none());
}

#[test]
fn mac_endpoints() {
    let host = || Some("proxy.corp".to_owned());
    assert_eq!(
        mac_endpoint(Some(1), host(), Some(3128)).as_deref(),
        Some("proxy.corp:3128")
    );
    assert_eq!(
        mac_endpoint(Some(1), host(), None).as_deref(),
        Some("proxy.corp")
    );
    assert_eq!(mac_endpoint(Some(0), host(), Some(1)), None);
    assert_eq!(mac_endpoint(None, host(), Some(1)), None);
    assert_eq!(mac_endpoint(Some(1), Some(String::new()), Some(1)), None);
    assert_eq!(mac_endpoint(Some(1), None, Some(1)), None);
    // macOS stores an IPv6 address without brackets.
    for stored in ["2001:db8::1", "[2001:db8::1]"] {
        let v6 = mac_endpoint(Some(1), Some(stored.to_owned()), Some(8080)).unwrap();
        let proxy = resolve(true, &env(&[]), || os(&v6, &v6, &[])).unwrap();
        assert_eq!(
            proxy_for(&proxy, "https://example.com/").as_deref(),
            Some("http://[2001:db8::1]:8080/")
        );
    }
    // An out-of-range port is malformed, not a panic.
    let bad = mac_endpoint(Some(1), host(), Some(-1)).unwrap();
    assert!(resolve(true, &env(&[]), || os(&bad, &bad, &[])).is_none());
}

/// Answers one request with its own name, so a test sees which proxy carried it.
fn named_proxy(name: &'static str) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let length = name.len();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{name}"
            );
        }
    });
    address
}

#[allow(clippy::disallowed_methods)] // local proxies only
async fn carried_by(
    system: Option<&'static SystemProxy>,
    configure: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Option<String> {
    crate::ensure_default_crypto_provider();
    let builder = configure(crate::proxy_gate!(reqwest::Client::builder(), system));
    let client = builder
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let response = client.get("http://name.invalid/").send().await.ok()?;
    response.text().await.ok()
}

#[tokio::test]
async fn the_gate_orders_os_explicit_and_no_proxy() {
    let address = named_proxy("os");
    let system = resolve(true, &env(&[]), || os(&address, &address, &[])).unwrap();
    let system: Option<&'static SystemProxy> = Some(Box::leak(Box::new(system)));
    let own = reqwest::Proxy::all(format!("http://{}", named_proxy("own"))).unwrap();

    assert_eq!(carried_by(system, |b| b).await.as_deref(), Some("os"));
    assert_eq!(carried_by(system, |b| b.no_proxy()).await, None);
    let explicit = own.clone();
    assert_eq!(
        carried_by(system, |b| b.no_proxy().proxy(explicit))
            .await
            .as_deref(),
        Some("own")
    );
    // Why the rule above exists: reqwest takes the first proxy that matches.
    assert_eq!(
        carried_by(system, |b| b.proxy(own)).await.as_deref(),
        Some("os")
    );
}

#[test]
fn mac_endpoint_rejects_port_zero_and_brackets_only_ipv6() {
    let host = |h: &str, port| mac_endpoint(Some(1), Some(h.to_owned()), port);
    assert_eq!(host("proxy.example", Some(0)), None);
    assert_eq!(
        host("proxy.example", Some(8080)).as_deref(),
        Some("proxy.example:8080")
    );
    assert_eq!(host("::1", Some(8080)).as_deref(), Some("[::1]:8080"));
    assert_eq!(
        host("http://proxy", Some(80)).as_deref(),
        Some("http://proxy:80")
    );
    assert_eq!(
        host("http://proxy/", Some(3128)).as_deref(),
        Some("http://proxy:3128")
    );
}
