// Test, bench or example code: its prints reach a harness or a developer, never a user, so the
// workspace print deny (R077) is waived here.
#![allow(clippy::print_stdout, clippy::print_stderr)]
use fuigo_shell::sampling::{ApiBackend, Client, SamplerConfig};

pub mod session_front;

#[cfg(unix)]
pub mod leader {
    use std::future::Future;
    use std::io;
    use std::pin::Pin;

    use fuigo_test_support::leader::{LeaderFixture, LeaderStdioClient};
    use futures::FutureExt as _;

    #[allow(dead_code)]
    pub type TestBody<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

    type PanicPayload = Box<dyn std::any::Any + Send>;

    fn finish_body(body_result: Result<(), PanicPayload>, cleanup_error: Option<io::Error>) {
        match body_result {
            Ok(()) => {
                if let Some(error) = cleanup_error {
                    panic!("leader integration cleanup failed: {error}");
                }
            }
            Err(payload) => {
                if let Some(error) = cleanup_error {
                    eprintln!("leader integration cleanup after panic failed: {error}");
                }
                std::panic::resume_unwind(payload);
            }
        }
    }

    trait CleanupClient {
        async fn graceful_close(&mut self) -> io::Result<()>;
        async fn hard_close(&mut self) -> io::Result<()>;
        fn contain_failed_cleanup_for_unwind(&mut self);
    }

    impl CleanupClient for LeaderStdioClient {
        async fn graceful_close(&mut self) -> io::Result<()> {
            self.close().await.map(|_| ())
        }

        async fn hard_close(&mut self) -> io::Result<()> {
            self.kill_and_close().await.map(|_| ())
        }

        fn contain_failed_cleanup_for_unwind(&mut self) {
            LeaderStdioClient::contain_failed_cleanup_for_unwind(self);
        }
    }

    trait CleanupFixture {
        async fn close_fixture(&self) -> io::Result<()>;
        fn contain_failed_cleanup_for_unwind(&self);
    }

    impl CleanupFixture for LeaderFixture {
        async fn close_fixture(&self) -> io::Result<()> {
            self.close().await
        }

        fn contain_failed_cleanup_for_unwind(&self) {
            LeaderFixture::contain_failed_cleanup_for_unwind(self);
        }
    }

    struct ClientCleanupOutcome {
        all_closed: bool,
        error: Option<io::Error>,
    }

    async fn close_clients<C: CleanupClient>(clients: &mut Vec<C>) -> ClientCleanupOutcome {
        let pending = std::mem::take(clients).into_iter();
        let mut retained = Vec::new();
        let mut first_error = None;
        for mut client in pending {
            match client.graceful_close().await {
                Ok(()) => {}
                Err(close_error) => match client.hard_close().await {
                    Ok(()) => {}
                    Err(kill_error) => {
                        if first_error.is_none() {
                            first_error = Some(io::Error::new(
                                close_error.kind(),
                                format!(
                                    "leader client close failed: {close_error}; bounded hard cleanup also failed: {kill_error}"
                                ),
                            ));
                        }
                        retained.push(client);
                    }
                },
            }
        }
        *clients = retained;
        ClientCleanupOutcome {
            all_closed: clients.is_empty(),
            error: first_error,
        }
    }

    async fn cleanup_owned_processes<C, F>(fixture: &F, clients: &mut Vec<C>) -> Option<io::Error>
    where
        C: CleanupClient,
        F: CleanupFixture,
    {
        let cleanup = close_clients(clients).await;
        let mut cleanup_error = cleanup.error;
        if !cleanup.all_closed {
            // This error-only path requests hard kills, then intentionally leaks concrete owners so panic unwind cannot run blocking Drop
            // The leak is bounded by the lifetime of the test process.
            for client in clients.iter_mut() {
                client.contain_failed_cleanup_for_unwind();
            }
            let retained = std::mem::take(clients);
            std::mem::forget(retained);
            fixture.contain_failed_cleanup_for_unwind();
            return cleanup_error;
        }
        if let Err(error) = fixture.close_fixture().await {
            cleanup_error = Some(match cleanup_error {
                Some(client_error) => io::Error::new(
                    client_error.kind(),
                    format!("{client_error}; fixture cleanup also failed: {error}"),
                ),
                None => error,
            });
        }
        cleanup_error
    }

    /// Run a leader test body, then close only directly-owned stdio clients and the concrete initial fixture leader.
    /// Detached replacement leaders are intentionally outside cleanup ownership.
    /// Tests that create one remain ignored/manual until OS containment or a test-only leader binary exists.
    #[allow(dead_code)]
    pub async fn run_with_cleanup<F>(
        fixture: &LeaderFixture,
        clients: &mut Vec<LeaderStdioClient>,
        body: F,
    ) where
        F: for<'a> FnOnce(&'a LeaderFixture, &'a mut Vec<LeaderStdioClient>) -> TestBody<'a>,
    {
        let body_result = std::panic::AssertUnwindSafe(body(fixture, clients))
            .catch_unwind()
            .await;
        let cleanup_error = cleanup_owned_processes(fixture, clients).await;
        finish_body(body_result, cleanup_error);
    }

    #[cfg(test)]
    mod tests {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::*;

        struct FakeClient {
            graceful_fails: bool,
            hard_fails: bool,
            graceful_calls: Arc<AtomicUsize>,
            hard_calls: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
            containment_calls: Arc<AtomicUsize>,
        }

        impl CleanupClient for FakeClient {
            async fn graceful_close(&mut self) -> io::Result<()> {
                self.graceful_calls.fetch_add(1, Ordering::SeqCst);
                if self.graceful_fails {
                    Err(io::Error::other("injected graceful failure"))
                } else {
                    Ok(())
                }
            }

            async fn hard_close(&mut self) -> io::Result<()> {
                self.hard_calls.fetch_add(1, Ordering::SeqCst);
                if self.hard_fails {
                    Err(io::Error::other("injected hard failure"))
                } else {
                    Ok(())
                }
            }

            fn contain_failed_cleanup_for_unwind(&mut self) {
                self.containment_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        impl Drop for FakeClient {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        #[derive(Default)]
        struct FakeFixture {
            close_calls: AtomicUsize,
            containment_calls: AtomicUsize,
        }

        impl CleanupFixture for FakeFixture {
            async fn close_fixture(&self) -> io::Result<()> {
                self.close_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }

            fn contain_failed_cleanup_for_unwind(&self) {
                self.containment_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        #[tokio::test]
        async fn double_failed_client_transfers_to_unwind_containment() {
            let graceful_calls = Arc::new(AtomicUsize::new(0));
            let hard_calls = Arc::new(AtomicUsize::new(0));
            let drops = Arc::new(AtomicUsize::new(0));
            let containment_calls = Arc::new(AtomicUsize::new(0));
            let mut clients = vec![FakeClient {
                graceful_fails: true,
                hard_fails: true,
                graceful_calls: graceful_calls.clone(),
                hard_calls: hard_calls.clone(),
                drops: drops.clone(),
                containment_calls: containment_calls.clone(),
            }];
            let fixture = FakeFixture::default();

            let error = cleanup_owned_processes(&fixture, &mut clients)
                .await
                .expect("double failure must be reported");

            assert!(error.to_string().contains("injected graceful failure"));
            assert!(error.to_string().contains("injected hard failure"));
            assert!(
                clients.is_empty(),
                "retained owner must transfer to leaked containment"
            );
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            assert_eq!(graceful_calls.load(Ordering::SeqCst), 1);
            assert_eq!(hard_calls.load(Ordering::SeqCst), 1);
            assert_eq!(containment_calls.load(Ordering::SeqCst), 1);
            assert_eq!(fixture.close_calls.load(Ordering::SeqCst), 0);
            assert_eq!(fixture.containment_calls.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn successful_owners_drop_before_fixture_close() {
            let graceful_calls = Arc::new(AtomicUsize::new(0));
            let hard_calls = Arc::new(AtomicUsize::new(0));
            let drops = Arc::new(AtomicUsize::new(0));
            let containment_calls = Arc::new(AtomicUsize::new(0));
            let mut clients = vec![
                FakeClient {
                    graceful_fails: false,
                    hard_fails: false,
                    graceful_calls: graceful_calls.clone(),
                    hard_calls: hard_calls.clone(),
                    drops: drops.clone(),
                    containment_calls: containment_calls.clone(),
                },
                FakeClient {
                    graceful_fails: true,
                    hard_fails: false,
                    graceful_calls: graceful_calls.clone(),
                    hard_calls: hard_calls.clone(),
                    drops: drops.clone(),
                    containment_calls: containment_calls.clone(),
                },
            ];
            let fixture = FakeFixture::default();

            let error = cleanup_owned_processes(&fixture, &mut clients).await;

            assert!(
                error.is_none(),
                "successful bounded hard cleanup must recover the graceful failure"
            );
            assert!(clients.is_empty());
            assert_eq!(drops.load(Ordering::SeqCst), 2);
            assert_eq!(graceful_calls.load(Ordering::SeqCst), 2);
            assert_eq!(hard_calls.load(Ordering::SeqCst), 1);
            assert_eq!(containment_calls.load(Ordering::SeqCst), 0);
            assert_eq!(fixture.close_calls.load(Ordering::SeqCst), 1);
            assert_eq!(fixture.containment_calls.load(Ordering::SeqCst), 0);
        }
    }
}

#[allow(dead_code)]
pub fn isolated_home() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("fuigo home tempdir");
    // SAFETY: single-test binary; no other thread reads or writes the environment.
    unsafe { fuigo_test_support::isolate_fuigo_env(home.path()) };
    home
}

#[allow(dead_code)]
pub fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build runtime")
        .block_on(fut)
}

/// The front that keeps a seeded mock reachable as a configured origin; lives for the (single-test) process.
#[allow(dead_code)]
static SEEDED_MOCK_FRONT: std::sync::OnceLock<session_front::SessionFront> =
    std::sync::OnceLock::new();

/// A personal session-auth home whose `[endpoints]` reach a fresh `MockInferenceServer`.
///
/// P42/P65: the session token goes only to a configured `https` origin, never to the mock's loopback
/// `http://` URL, so the endpoints name the configured origin and [`session_front`] forwards it to the mock.
/// The trust set is installed the way a real boot installs it — by loading the config the home now holds —
/// before anything can begin a fetch. Call it once per binary, first in the test, before anything builds an
/// HTTP client or loads TLS roots (both latch the proxy/CA variables the front sets).
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[allow(dead_code)]
pub async fn start_seeded_mock(home: &std::path::Path) -> fuigo_test_support::MockInferenceServer {
    let server = fuigo_test_support::MockInferenceServer::start()
        .await
        .expect("start mock server");
    // One front per process, routed to this mock for good: a second seeded mock would be unreachable.
    assert!(
        SEEDED_MOCK_FRONT
            .set(session_front::SessionFront::start(&server.url()))
            .is_ok(),
        "start_seeded_mock runs once per test binary"
    );
    let front = SEEDED_MOCK_FRONT.get().expect("front just set");
    std::fs::write(home.join("agent_id"), "test-agent-id").expect("seed agent_id");
    let scope = fuigo_shell::auth::FuigoComConfig::default().auth_scope();
    let auth = serde_json::json!({
        scope: {
            "key": "test-session-token",
            "auth_mode": "oidc",
            "oidc_issuer": fuigo_shell::auth::fuigo_oauth2_issuer(),
            "create_time": "2026-01-01T00:00:00Z",
            "expires_at": "2099-01-01T00:00:00Z",
            "user_id": "test-user",
        }
    });
    std::fs::write(home.join("auth.json"), auth.to_string()).expect("write auth.json");
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[endpoints]\ncli_chat_proxy_base_url = \"{}\"\n",
            front.configured_url()
        ),
    )
    .expect("write config.toml");
    let effective = fuigo_shell::config::load_effective_config().expect("load the seeded config");
    fuigo_shell::agent::config::Config::new_from_toml_cfg(&effective)
        .expect("parse the seeded config");
    assert!(
        fuigo_shell::util::is_fuigo_api_bearer_url(&format!("{}/models", front.configured_url())),
        "the seeded config must make the fronted origin a session destination"
    );
    assert!(
        !fuigo_shell::util::is_fuigo_api_bearer_url(&format!("{}/models", server.url())),
        "the mock's own loopback URL must stay refused (P42)"
    );
    server
}

#[allow(dead_code)]
pub async fn run_bootstrap() -> Result<fuigo_shell::agent::config::Config, String> {
    tokio::task::spawn_blocking(|| {
        let cfg = fuigo_shell::agent::config::Config::default();
        let auth_manager = std::sync::Arc::new(cfg.create_auth_manager());
        fuigo_shell::agent::init::bootstrap(&cfg, &auth_manager, None)
            .map(|(resolved, _models_manager)| resolved)
            .map_err(|e| e.to_string())
    })
    .await
    .expect("bootstrap worker")
}

/// Shared by the integration tests so the ~30-field `SamplerConfig` literal lives in one place (`SamplerConfig` has no `Default`).
#[allow(dead_code)]
pub fn create_test_client(base_url: &str, api_backend: ApiBackend) -> Client {
    create_test_client_with_extra_headers(base_url, api_backend, &[])
}

/// Like [`create_test_client`] but seeds `SamplerConfig::extra_headers`, so a test can assert that session-injected headers reach the wire.
#[allow(dead_code)]
pub fn create_test_client_with_extra_headers(
    base_url: &str,
    api_backend: ApiBackend,
    extra_headers: &[(&str, &str)],
) -> Client {
    Client::new(test_sampler_config(base_url, api_backend, extra_headers)).unwrap()
}

/// The shared mock-server `SamplerConfig`.
/// Tests needing a non-default field (e.g. `doom_loop_recovery`) mutate the returned value before building the client themselves.
#[allow(dead_code)]
pub fn test_sampler_config(
    base_url: &str,
    api_backend: ApiBackend,
    extra_headers: &[(&str, &str)],
) -> SamplerConfig {
    // Shell `Client` is `fuigo_sampler::SamplingClient`, which takes a `SamplerConfig` directly
    SamplerConfig {
        api_key: Some("test-api-key".to_string()),
        base_url: base_url.to_string(),
        flux_base_url: None,
        model: "test-model".to_string(),
        max_completion_tokens: Some(1000),
        temperature: Some(0.7),
        top_p: None,
        api_backend,
        auth_scheme: Default::default(),
        extra_headers: extra_headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        extra_response_includes: Vec::new(),
        query_params: Default::default(),
        env_http_headers: Default::default(),
        context_window: 256_000,
        max_request_bytes: None,
        client_version: None,
        force_http1: false,
        max_retries: None,
        stream_tool_calls: false,
        idle_timeout_secs: None,
        client_identifier: None,
        reasoning_effort: None,
        deployment_id: None,
        user_id: None,
        origin_client: None,
        attribution_callback: None,
        bearer_resolver: None,
        supports_backend_search: false,
        programmatic_tool_calling: false,
        compactions_remaining: None,
        compaction_at_tokens: None,
        doom_loop_recovery: None,
        subscription: None,
        subscription_resolver: None,
        header_injector: None,
        stated_wait_cap: None,
        dispatch_gate: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
        rate_limit_retry_threshold: None,
        reasoning_summary: None,
    }
}
