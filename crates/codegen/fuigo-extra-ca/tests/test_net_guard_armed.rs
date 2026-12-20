//! The armed test-net guard, through the real chokepoints: a client built by `build_reqwest_client` and `dispatch::execute`.
//! `arm()` is process-wide and a proxy variable is process-wide too, so every test here takes one lock and this binary runs
//! nothing that must reach a name.

#![allow(clippy::disallowed_methods)] // drives the raw send path on purpose, to prove the guard sits on it

use fuigo_extra_ca::test_net_guard::arm;

static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn armed() {
    arm();
}

fn panic_text(err: tokio::task::JoinError) -> String {
    let payload = err.try_into_panic().expect("the task must have panicked");
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

#[tokio::test]
async fn a_public_name_is_refused_by_the_resolver_with_a_panic() {
    let _lock = ONE_AT_A_TIME.lock().await;
    armed();
    let client = fuigo_extra_ca::build_reqwest_client(|b| b).unwrap();
    let err = tokio::spawn(async move { client.get("https://example.com/").send().await })
        .await
        .expect_err("the resolver must panic, not return an error a caller can swallow");
    let text = panic_text(err);
    assert!(
        text.contains("test net guard") && text.contains("example.com"),
        "{text}"
    );
}

#[tokio::test]
async fn execute_refuses_a_public_ip_literal_and_lets_loopback_through() {
    let _lock = ONE_AT_A_TIME.lock().await;
    armed();
    let client = fuigo_extra_ca::build_reqwest_client(|b| b).unwrap();
    let request = client.get("https://203.0.113.9/v1").build().unwrap();
    let c = client.clone();
    let err = tokio::spawn(async move { fuigo_extra_ca::dispatch::execute(&c, request).await })
        .await
        .expect_err("a public literal must panic");
    assert!(panic_text(err).contains("203.0.113.9"));
    // Control: loopback is not refused (nothing listens on port 1, so the send fails as a transport error).
    let request = client.get("http://127.0.0.1:1/v1").build().unwrap();
    let sent = fuigo_extra_ca::dispatch::execute(&client, request).await;
    assert!(sent.is_err());
}

#[test]
fn a_proxy_variable_naming_a_public_address_refuses_the_client_build() {
    let _lock = ONE_AT_A_TIME.blocking_lock();
    armed();
    let build = || std::panic::catch_unwind(|| fuigo_extra_ca::build_reqwest_client(|b| b));
    // SAFETY: every test of this binary holds ONE_AT_A_TIME while it touches the environment.
    unsafe { std::env::set_var("HTTPS_PROXY", "http://203.0.113.9:3128") };
    let refused = build();
    unsafe { std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:3128") };
    let loopback = build();
    unsafe { std::env::remove_var("HTTPS_PROXY") };
    let payload = refused.expect_err("a public proxy must panic");
    let text = payload
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        text.contains("203.0.113.9") && text.contains("HTTPS_PROXY"),
        "{text}"
    );
    assert!(loopback.expect("a loopback proxy must not panic").is_ok());
}

#[test]
fn a_proxy_variable_naming_a_public_host_refuses_the_client_build() {
    let _lock = ONE_AT_A_TIME.blocking_lock();
    armed();
    // SAFETY: every test of this binary holds ONE_AT_A_TIME while it touches the environment.
    unsafe { std::env::set_var("HTTPS_PROXY", "http://proxy.example:3128") };
    let refused = std::panic::catch_unwind(|| fuigo_extra_ca::build_reqwest_client(|b| b));
    unsafe { std::env::set_var("HTTPS_PROXY", "http://localhost:3128") };
    let local = std::panic::catch_unwind(|| fuigo_extra_ca::build_reqwest_client(|b| b));
    unsafe { std::env::remove_var("HTTPS_PROXY") };
    let text = refused
        .expect_err("a proxy given by name must panic")
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        text.contains("proxy.example") && text.contains("HTTPS_PROXY"),
        "{text}"
    );
    assert!(local.expect("a localhost proxy must not panic").is_ok());
}
