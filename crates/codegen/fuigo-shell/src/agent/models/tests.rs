use super::*;

fn test_manager() -> ModelsManager {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let tmp = std::env::temp_dir().join("fuigo-test-models-manager");
    let auth_manager = Arc::new(AuthManager::new(&tmp, FuigoComConfig::default()));
    ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        config::Config::default(),
    )
    .cache(test_cache_manager(&tmp))
    .build()
}

/// Cold manager (no prefetch, isolated cache and auth) over `endpoint`.
fn cold_manager(cfg: config::Config, endpoint: Arc<dyn ModelsEndpoint>) -> ModelsManager {
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        cfg,
    )
    .endpoint(endpoint)
    .cache(test_cache_manager(tmp.path()))
    .build()
}

struct HangingEndpoint;
impl ModelsEndpoint for HangingEndpoint {
    fn fetch_models(
        &self,
        _endpoints: config::EndpointsConfig,
        _auth: Option<FuigoAuth>,
        _fetch_auth: ModelFetchAuth,
    ) -> ModelsFetchFuture {
        Box::pin(std::future::pending())
    }
}

struct FailingEndpoint;
impl ModelsEndpoint for FailingEndpoint {
    fn fetch_models(
        &self,
        _endpoints: config::EndpointsConfig,
        _auth: Option<FuigoAuth>,
        _fetch_auth: ModelFetchAuth,
    ) -> ModelsFetchFuture {
        Box::pin(async { None })
    }
}

struct SlowEndpoint {
    catalog: IndexMap<String, ModelEntry>,
    delay: std::time::Duration,
}
impl ModelsEndpoint for SlowEndpoint {
    fn fetch_models(
        &self,
        _endpoints: config::EndpointsConfig,
        _auth: Option<FuigoAuth>,
        _fetch_auth: ModelFetchAuth,
    ) -> ModelsFetchFuture {
        let catalog = self.catalog.clone();
        let delay = self.delay;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Some(catalog)
        })
    }
}

#[tokio::test]
async fn catalog_retry_recovers_after_endpoint_returns() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecoveringEndpoint {
        calls: Arc<AtomicUsize>,
        catalog: IndexMap<String, ModelEntry>,
    }
    impl ModelsEndpoint for RecoveringEndpoint {
        fn fetch_models(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            _fetch_auth: ModelFetchAuth,
        ) -> ModelsFetchFuture {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let out = if n == 0 {
                None
            } else {
                Some(self.catalog.clone())
            };
            Box::pin(async move { out })
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let tmp = std::env::temp_dir().join("fuigo-test-catalog-retry");
    let auth_manager = Arc::new(AuthManager::new(&tmp, FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        config::Config::default(),
    )
    .endpoint(Arc::new(RecoveringEndpoint {
        calls: calls.clone(),
        catalog: make_prefetched(&["grok-4"]),
    }))
    .build();
    assert!(!mgr.has_fetched_real_catalog());

    mgr.spawn_catalog_retry_with_backoff(
        /*remote_fetch_enabled*/ true,
        crate::tools::retry::BackoffConfig::new(5, 1, 10),
    );

    let mut recovered = false;
    for _ in 0..200 {
        if mgr.has_fetched_real_catalog() {
            recovered = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        recovered,
        "catalog retry did not recover after the endpoint returned"
    );
    assert!(mgr.models().contains_key("grok-4"));
    assert!(
        calls.load(Ordering::SeqCst) >= 2,
        "expected a failed attempt then a success",
    );
}

#[tokio::test]
#[serial]
async fn disk_cache_reload_applies_without_fetching() {
    let _api_key = api_key_env_unset();
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingEndpoint {
        calls: Arc<AtomicUsize>,
    }
    impl ModelsEndpoint for CountingEndpoint {
        fn fetch_models(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            _fetch_auth: ModelFetchAuth,
        ) -> ModelsFetchFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { None })
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        config_from_toml("[models]\ndefault = \"grok-4.5\""),
    )
    .endpoint(Arc::new(CountingEndpoint {
        calls: calls.clone(),
    }))
    .cache(test_cache_manager(tmp.path()))
    .build();

    let seeder = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    seeder.persist(
        &make_prefetched(&["grok-4.5"]),
        Some("etag-x"),
        &mgr.cache_identity(),
        auth_method,
        &mgr.cache_origin(),
    );

    mgr.reload_from_disk_cache();

    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the disk cache load must never hit the transport",
    );
    assert!(mgr.models().contains_key("grok-4.5"));
    assert!(mgr.has_fetched_real_catalog());
    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-4.5",
        "first real catalog from the disk cache must resolve the configured default",
    );
}

#[tokio::test]
async fn auth_refresh_watcher_refetches_on_notify() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NotifyEndpoint {
        calls: Arc<AtomicUsize>,
        catalog: IndexMap<String, ModelEntry>,
    }
    impl ModelsEndpoint for NotifyEndpoint {
        fn fetch_models(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            _fetch_auth: ModelFetchAuth,
        ) -> ModelsFetchFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let catalog = self.catalog.clone();
            Box::pin(async move { Some(catalog) })
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let tmp = std::env::temp_dir().join("fuigo-test-auth-refresh-watcher");
    let auth_manager = Arc::new(AuthManager::new(&tmp, FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        config::Config::default(),
    )
    .endpoint(Arc::new(NotifyEndpoint {
        calls: calls.clone(),
        catalog: make_prefetched(&["grok-4"]),
    }))
    .build();
    assert!(!mgr.has_fetched_real_catalog());

    let notify = Arc::new(tokio::sync::Notify::new());
    mgr.start_auth_refresh_watcher(notify.clone());
    notify.notify_one();

    let mut updated = false;
    for _ in 0..200 {
        if mgr.has_fetched_real_catalog() {
            updated = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(updated, "watcher did not re-fetch the catalog on notify");
    assert!(mgr.models().contains_key("grok-4"));
    assert!(calls.load(Ordering::SeqCst) >= 1);
}

#[tokio::test(start_paused = true)]
async fn hanging_fetch_does_not_block_refresh() {
    let mgr = cold_manager(config::Config::default(), Arc::new(HangingEndpoint));

    tokio::time::timeout(
        crate::http::STARTUP_FETCH_TIMEOUT * 10,
        mgr.fetch_and_apply_inner(/*remote_fetch_enabled*/ true),
    )
    .await
    .expect("fetch_and_apply_inner must return despite a hanging endpoint");

    assert!(
        !mgr.has_fetched_real_catalog(),
        "a timed-out fetch must not mark a real catalog",
    );
}

#[test]
#[serial]
fn waiting_for_a_blocking_thread_does_not_time_out_a_catalog_hit() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _keys = api_key_env_unset();
    let mgr = cold_manager(config::Config::default(), Arc::new(HttpModelsEndpoint));
    ModelsCacheManager::new().persist(
        &make_prefetched(&["queued-model"]),
        None,
        &mgr.cache_identity(),
        mgr.inner.fetch_auth.read().cache_auth_method(),
        &mgr.cache_origin(),
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let worker = tokio::task::spawn_blocking(move || gate.recv());
        let mut fetch = std::pin::pin!(mgr.fetch_and_apply_inner(true));
        assert!(futures::poll!(fetch.as_mut()).is_pending());
        tokio::time::advance(crate::http::STARTUP_FETCH_TIMEOUT * 2).await;
        assert!(futures::poll!(fetch.as_mut()).is_pending());
        release.send(()).unwrap();
        worker.await.unwrap().unwrap();
        fetch.await;
        assert!(mgr.names_model("queued-model"));
    });
}

#[tokio::test(start_paused = true)]
async fn slow_fetch_within_timeout_still_applies() {
    let mgr = cold_manager(
        config::Config::default(),
        Arc::new(SlowEndpoint {
            catalog: make_prefetched(&["grok-4"]),
            delay: crate::http::STARTUP_FETCH_TIMEOUT / 2,
        }),
    );

    mgr.fetch_and_apply_inner(/*remote_fetch_enabled*/ true)
        .await;
    assert!(
        mgr.has_fetched_real_catalog(),
        "a fetch within the timeout must apply, not degrade",
    );
    assert!(mgr.models().contains_key("grok-4"));
}

#[tokio::test(start_paused = true)]
async fn etag_refresh_is_bounded_and_single_flighted() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingHangEndpoint {
        calls: Arc<AtomicUsize>,
    }
    impl ModelsEndpoint for CountingHangEndpoint {
        fn fetch_models(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            _fetch_auth: ModelFetchAuth,
        ) -> ModelsFetchFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        config::Config::default(),
    )
    .endpoint(Arc::new(CountingHangEndpoint {
        calls: calls.clone(),
    }))
    .build();

    // First etag change spawns a bounded fetch; let the task register in-flight.
    mgr.spawn_fetch_inner(Some("etag-1".into()), /*remote_fetch_enabled*/ true);
    tokio::task::yield_now().await;
    // Single-flight: a second spawn while one is in flight must not fetch again.
    mgr.spawn_fetch_inner(Some("etag-2".into()), /*remote_fetch_enabled*/ true);
    tokio::task::yield_now().await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "single-flight: only one etag fetch in flight at a time",
    );

    // Advance past the bound so the hung fetch is abandoned and the guard clears.
    tokio::time::sleep(crate::http::STARTUP_FETCH_TIMEOUT * 2).await;
    tokio::task::yield_now().await;

    // Once the guard is released, a later etag change fetches again
    mgr.spawn_fetch_inner(Some("etag-3".into()), /*remote_fetch_enabled*/ true);
    tokio::task::yield_now().await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "after the timeout cleared the in-flight guard, a new etag fetch proceeds",
    );

    // remote_fetch disabled is a no-op: no additional fetch.
    mgr.spawn_fetch_inner(Some("etag-4".into()), /*remote_fetch_enabled*/ false);
    tokio::task::yield_now().await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "disabled gate must not fetch"
    );
}

#[tokio::test(start_paused = true)]
async fn first_catalog_wait_unblocks_on_fetch_and_skips_dead_dwell() {
    // Deployment auth: a fetch can succeed without a session, so the wait dwells regardless of any API key in the environment
    let mgr = cold_manager(
        config_from_toml("[endpoints]\ndeployment_key = \"deploy-key\""),
        Arc::new(SlowEndpoint {
            catalog: make_prefetched(&["grok-4"]),
            delay: crate::http::STARTUP_FETCH_TIMEOUT / 2,
        }),
    );

    // Cold cache, remote fetch disabled: no fetch is coming, so no dwell.
    let start = tokio::time::Instant::now();
    assert!(
        !mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ false)
            .await
    );
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);

    // Cold cache, no attempt spawned: nothing to wait for, so no dwell.
    let start = tokio::time::Instant::now();
    assert!(
        !mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ true)
            .await
    );
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);

    // Cold cache, fetch in flight: the wait unblocks when the fetch lands.
    mgr.spawn_fetch_inner(None, /*remote_fetch_enabled*/ true);
    assert!(
        mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ true)
            .await,
        "the wait must observe the completed fetch",
    );
    assert!(mgr.models().contains_key("grok-4"));

    // Warm: an already-loaded catalog returns immediately.
    let start = tokio::time::Instant::now();
    assert!(
        mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ true)
            .await
    );
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn first_catalog_wait_unblocks_on_failed_fetch() {
    let mgr = cold_manager(
        config_from_toml("[endpoints]\ndeployment_key = \"deploy-key\""),
        Arc::new(FailingEndpoint),
    );
    let budget = crate::http::STARTUP_AUTH_REFRESH_TIMEOUT + crate::http::STARTUP_FETCH_TIMEOUT;
    let start = tokio::time::Instant::now();
    mgr.spawn_fetch_inner(None, /*remote_fetch_enabled*/ true);
    assert!(
        !mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ true)
            .await
    );
    assert!(start.elapsed() < budget, "failure must beat the budget");
}

#[tokio::test(start_paused = true)]
async fn first_catalog_wait_is_bounded() {
    let mgr = cold_manager(
        config_from_toml("[endpoints]\ndeployment_key = \"deploy-key\""),
        Arc::new(HangingEndpoint),
    );
    let budget = crate::http::STARTUP_AUTH_REFRESH_TIMEOUT + crate::http::STARTUP_FETCH_TIMEOUT;
    let _attempt = FetchAttemptGuard::begin(&mgr.inner);
    let start = tokio::time::Instant::now();
    assert!(
        !mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ true)
            .await
    );
    assert_eq!(start.elapsed(), budget, "only the budget ends this wait");
}

/// The wait for a model asks for the list when nobody does, and ends at the bound; with remote fetch off it neither
/// asks nor waits, and no list counts as missing.
#[tokio::test(start_paused = true)]
async fn the_wait_for_a_model_is_bounded() {
    for (remote_fetch, bound) in [
        (true, std::time::Duration::from_secs(10)),
        (false, std::time::Duration::ZERO),
    ] {
        let mgr = cold_manager(
            config_from_toml("[endpoints]\ndeployment_key = \"deploy-key\""),
            Arc::new(HangingEndpoint),
        );
        // The Flux fetch has a ceiling of its own; a provider list that never ends leaves only the bound.
        if remote_fetch {
            mgr.inner
                .provider_lists
                .send_modify(|lists| lists.loading = 1);
        }
        let start = tokio::time::Instant::now();
        mgr.wait_for_model_inner("not-listed", remote_fetch, false)
            .await;
        assert_eq!(start.elapsed(), bound, "remote_fetch={remote_fetch}");
        let incomplete = mgr.model_lists_incomplete_inner("not-listed", remote_fetch);
        assert_eq!(incomplete, remote_fetch);
    }
}

/// Beside a key, an expired sign-in does not fetch the list; once it is refreshed it does again.
#[tokio::test]
#[serial]
async fn an_expired_sign_in_leaves_the_list_to_the_key_until_it_is_refreshed() {
    struct Recording(Arc<parking_lot::Mutex<Vec<ModelFetchAuth>>>);
    impl ModelsEndpoint for Recording {
        fn fetch_models(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            fetch_auth: ModelFetchAuth,
        ) -> ModelsFetchFuture {
            self.0.lock().push(fetch_auth);
            Box::pin(async { Some(make_prefetched(&["flux-auto"])) })
        }
    }

    let _no_key = api_key_env_unset();
    let _key = EnvGuard::set("FUIGO_API_KEY", "a-test-value");
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let sign_in = |hours| FuigoAuth {
        expires_at: Some(Utc::now() + ChronoDuration::hours(hours)),
        ..FuigoAuth::test_default()
    };
    auth_manager.hot_swap(sign_in(-1));
    let asked = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager.clone(),
        config::Config::default(),
    )
    .endpoint(Arc::new(Recording(asked.clone())))
    .cache(test_cache_manager(tmp.path()))
    .build();
    assert_eq!(*mgr.inner.fetch_auth.read(), ModelFetchAuth::ApiKey);

    auth_manager.hot_swap(sign_in(5));
    mgr.fetch_and_apply_inner(true).await;
    assert_eq!(*asked.lock(), [ModelFetchAuth::Session]);
}

/// A name that only an effort of another model sends is that model at that effort; a model of its own, an unknown
/// name, and an effort the model does not support are not.
#[test]
fn an_effort_variant_is_its_model_at_that_effort() {
    let mgr = cold_manager(config::Config::default(), Arc::new(HangingEndpoint));
    mgr.rebuild_bundled(&config::Config::default());
    let variant = |id: &str| {
        mgr.effort_variant(id)
            .map(|(key, effort)| (key.0.to_string(), effort))
    };
    let auto = |effort| Some(("flux-auto".to_owned(), effort));
    assert_eq!(variant("flux-reasoning"), auto(ReasoningEffort::High));
    assert_eq!(variant("flux-standard"), auto(ReasoningEffort::Medium));
    assert_eq!(variant("flux-fast"), None, "a hidden model of its own");
    assert_eq!(variant("no-such-model"), None);
    let mut parent = mgr.catalog_entry("flux-auto").expect("bundled");
    parent.info.supports_reasoning_effort = false;
    mgr.insert_test_entry("flux-auto", parent);
    assert_eq!(variant("flux-reasoning"), None);
}

#[tokio::test]
#[serial]
async fn a_provider_model_is_available_while_an_earlier_list_is_held() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _key = EnvGuard::set("CAT_GATEWAY_TEST_KEY", "a-test-value");
    let _switch = EnvGuard::unset("FUIGO_DISABLE_MODEL_REFRESH");
    let _keys: Vec<EnvGuard> = crate::agent::key_discovery::PROVIDERS
        .iter()
        .flat_map(|p| p.env_vars.iter().copied())
        .map(EnvGuard::unset)
        .collect();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let held = axum::routing::get({
        let (started, release) = (started.clone(), release.clone());
        move || {
            let (started, release) = (started.clone(), release.clone());
            async move {
                started.notify_one();
                release.notified().await;
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    });
    let fast = axum::routing::get(|| async {
        axum::Json(serde_json::json!({"data": [{"id": "chat"}, {"id": "hidden-row"}]}))
    });
    let app = axum::Router::new()
        .route("/a/models", held)
        .route("/b/models", fast);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = config_from_toml(&format!(
        r#"
[models]
disabled_models = ["b/hidden-row"]
[model_providers.a]
base_url = "{base}/a"
env_key = "CAT_GATEWAY_TEST_KEY"
[model_providers.b]
base_url = "{base}/b"
env_key = "CAT_GATEWAY_TEST_KEY"
"#
    ));
    let mgr = cold_manager(cfg, Arc::new(FailingEndpoint));
    let mut lists = mgr.inner.provider_lists.subscribe();
    mgr.spawn_provider_model_refresh();
    tokio::time::timeout(FIRST_CATALOG_BUDGET, async {
        started.notified().await;
        mgr.wait_for_model_inner("b/chat", true, false).await;
    })
    .await
    .expect("the slow provider held back the fast one");
    assert!(mgr.names_model("b/chat"));
    assert!(!mgr.names_model("b/hidden-row"));
    assert!(lists.borrow().loading > 0);
    release.notify_one();
    let settled = tokio::time::timeout(FIRST_CATALOG_BUDGET, lists.wait_for(|s| s.loading == 0))
        .await
        .unwrap()
        .unwrap();
    assert!(settled.failed_for("a/chat"));
    assert!(!settled.failed_for("b/chat"));
    assert!(mgr.names_model("b/chat"));
}

/// A failed provider list counts for that provider's own ids only, and a second refresh that fails at once does not
/// settle the first one, which is still loading.
#[tokio::test]
#[serial]
async fn provider_lists_count_one_by_one() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let first = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get({
            let (first, asked) = (first.clone(), asked.clone());
            move || {
                let (first, asked) = (first.clone(), asked.clone());
                async move {
                    if asked.fetch_add(1, Ordering::SeqCst) == 0 {
                        first.notified().await;
                    }
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _key = EnvGuard::set("CAT_GATEWAY_TEST_KEY", "a-test-value");
    let _switch = EnvGuard::unset("FUIGO_DISABLE_MODEL_REFRESH");
    let _api_key = api_key_env_unset();
    let _keys: Vec<EnvGuard> = crate::agent::key_discovery::PROVIDERS
        .iter()
        .flat_map(|p| p.env_vars.iter().copied())
        .map(EnvGuard::unset)
        .collect();
    let cfg = config_from_toml(&format!(
        "[model_providers.gw]\nbase_url = \"{base}\"\nenv_key = \"CAT_GATEWAY_TEST_KEY\"\n"
    ));
    let mgr = cold_manager(cfg, Arc::new(FailingEndpoint));
    let incomplete = |id: &str| mgr.model_lists_incomplete_inner(id, true);
    let until = |what: &'static str, done: Box<dyn Fn() -> bool>| async move {
        let wait = async {
            while !done() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), wait)
            .await
            .unwrap_or_else(|_| panic!("{what}"));
    };

    mgr.spawn_provider_model_refresh();
    let seen = asked.clone();
    until(
        "the first refresh asks",
        Box::new(move || seen.load(Ordering::SeqCst) == 1),
    )
    .await;
    mgr.spawn_provider_model_refresh();
    let second = mgr.clone();
    until(
        "the second refresh fails",
        Box::new(move || second.inner.provider_lists.borrow().failed.contains("gw")),
    )
    .await;
    assert!(incomplete("gw/some-model"));
    assert!(incomplete("a-typo"), "the first refresh is still loading");
    assert!(!mgr.model_lists_incomplete_inner("a-typo", false));

    first.notify_one();
    let settled = mgr.clone();
    until(
        "the first refresh ends",
        Box::new(move || settled.inner.provider_lists.borrow().loading == 0),
    )
    .await;
    assert!(incomplete("gw/some-model") && incomplete("gw-key/some-model"));
    assert!(!incomplete("a-typo") && !incomplete("other/some-model"));
    mgr.wait_for_model_inner("gw-key/some-model", true, true)
        .await;
    assert_eq!(
        asked.load(Ordering::SeqCst),
        3,
        "retry the failed provider once"
    );
    assert!(incomplete("gw/some-model"));
    // A later refresh is not waited for again.
    mgr.spawn_provider_model_refresh();
    assert!(!incomplete("a-typo"));
}

/// The pending pick is for what the user chose: `-m`, the environment, the config default, in that order. A
/// remote or campaign default stays quiet.
#[test]
#[serial]
fn only_the_users_own_default_is_a_pending_pick() {
    let unset = EnvGuard::unset("FUIGO_DEFAULT_MODEL");
    let pick = |cfg: &config::Config| {
        cold_manager(cfg.clone(), Arc::new(HangingEndpoint)).unlisted_default_model()
    };
    let mut cfg = config::Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            default_model: Some("remote".to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(pick(&cfg), None, "remote");
    cfg.models.default = Some("configured".to_owned());
    assert_eq!(pick(&cfg).as_deref(), Some("configured"));
    cfg.models.default_is_campaign_driven = true;
    assert_eq!(pick(&cfg), None, "campaign");
    drop(unset);
    let _env = EnvGuard::set("FUIGO_DEFAULT_MODEL", "from-env");
    assert_eq!(pick(&cfg).as_deref(), Some("from-env"));
    cfg.default_model_override = Some("dash-m".to_owned());
    assert_eq!(pick(&cfg).as_deref(), Some("dash-m"));
}

#[tokio::test(start_paused = true)]
#[serial]
async fn first_catalog_wait_skips_doomed_signed_out_fetch() {
    let _no_key = EnvGuard::unset("FUIGO_API_KEY");
    let _no_legacy_key = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let mgr = cold_manager(config::Config::default(), Arc::new(HangingEndpoint));
    let start = tokio::time::Instant::now();
    mgr.spawn_fetch_inner(None, /*remote_fetch_enabled*/ true);
    assert!(
        !mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ true)
            .await
    );
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn first_catalog_wait_observes_inline_fetch() {
    let mgr = cold_manager(
        config_from_toml("[endpoints]\ndeployment_key = \"deploy-key\""),
        Arc::new(SlowEndpoint {
            catalog: make_prefetched(&["grok-4"]),
            delay: crate::http::STARTUP_FETCH_TIMEOUT / 2,
        }),
    );
    // Fetch first in the join, so its attempt registers on first poll.
    let (applied, ready) = tokio::join!(
        mgr.fetch_and_apply_inner(/*remote_fetch_enabled*/ true),
        mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ true),
    );
    assert!(applied);
    assert!(ready, "the wait must observe the inline fetch's outcome");
}

#[tokio::test(start_paused = true)]
async fn new_fetch_attempt_supersedes_failed_latch() {
    let mgr = cold_manager(
        config_from_toml("[endpoints]\ndeployment_key = \"deploy-key\""),
        Arc::new(FailingEndpoint),
    );
    mgr.fetch_and_apply_inner(/*remote_fetch_enabled*/ true)
        .await;
    assert_eq!(
        *mgr.inner.catalog_progress.borrow(),
        CatalogProgress::Failed
    );

    let attempt = FetchAttemptGuard::begin(&mgr.inner);
    assert_eq!(
        *mgr.inner.catalog_progress.borrow(),
        CatalogProgress::Pending,
        "a new attempt must supersede the stale failure",
    );
    drop(attempt);
    assert_eq!(
        *mgr.inner.catalog_progress.borrow(),
        CatalogProgress::Failed,
        "the last attempt out without an outcome must latch",
    );

    let start = tokio::time::Instant::now();
    assert!(
        !mgr.wait_for_first_catalog_inner(/*remote_fetch_enabled*/ true)
            .await
    );
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);
}

#[test]
fn stale_fetch_result_is_discarded_after_identity_change() {
    let mgr = test_manager();
    let cfg = config::Config::default();
    let stale_generation = mgr.inner.catalog.read().generation;
    mgr.clear();

    assert!(!mgr.apply_refresh_result_fenced(
        &cfg,
        Some(make_prefetched(&["stale-model"])),
        None,
        stale_generation,
        None,
        None,
    ));
    assert!(!mgr.models().contains_key("stale-model"));
    assert!(!mgr.has_fetched_real_catalog());

    assert!(!mgr.apply_refresh_result_fenced(&cfg, None, None, stale_generation, None, None));
    assert_eq!(
        *mgr.inner.catalog_progress.borrow(),
        CatalogProgress::Pending,
        "a stale failure must not latch",
    );

    assert!(mgr.apply_refresh_result(&cfg, Some(make_prefetched(&["new-model"])), None));
    assert!(mgr.models().contains_key("new-model"));
}

fn config_from_toml(toml: &str) -> config::Config {
    config::Config::new_from_toml_cfg(&toml::from_str(toml).unwrap()).unwrap()
}

#[test]
fn model_show_model_fingerprint_reads_catalog_flag() {
    let mgr = test_manager();

    let mut flagged = ModelEntry {
        info: config::ModelInfo::fallback("fp-model"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    flagged.info.show_model_fingerprint = true;
    mgr.insert_test_entry("fp-model", flagged);

    mgr.insert_test_entry(
        "plain-model",
        ModelEntry {
            info: config::ModelInfo::fallback("plain-model"),
            api_key: None,
            env_key: None,
            auth_provider: None,
            api_base_url: None,
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
        },
    );

    let mut custom = ModelEntry {
        info: config::ModelInfo::fallback("enterprise-slug"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    custom.info.show_model_fingerprint = true;
    mgr.insert_test_entry("enterprise-key", custom);

    assert!(mgr.model_show_model_fingerprint("fp-model"));
    assert!(!mgr.model_show_model_fingerprint("plain-model"));
    assert!(!mgr.model_show_model_fingerprint("missing-model"));
    assert!(
        mgr.model_show_model_fingerprint("enterprise-slug"),
        "slug lookup must resolve to the catalog key and read the flag",
    );
    assert!(mgr.model_show_model_fingerprint("enterprise-key"));
}

#[test]
fn reasoning_effort_helpers_resolve_wire_name_to_catalog_key() {
    let mgr = test_manager();

    let mut custom = ModelEntry {
        info: config::ModelInfo::fallback("enterprise-slug"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    custom.info.supports_reasoning_effort = true;
    custom.info.reasoning_effort = Some(ReasoningEffort::High);
    custom.info.reasoning_efforts = vec![ReasoningEffortOption {
        id: "high".into(),
        value: ReasoningEffort::High,
        label: "High".into(),
        description: None,
        default: true,
    }];
    mgr.insert_test_entry("enterprise-key", custom);

    for id in ["enterprise-key", "enterprise-slug"] {
        assert!(mgr.model_supports_reasoning_effort(id));
        assert_eq!(
            mgr.model_default_reasoning_effort(id),
            Some(ReasoningEffort::High)
        );
        assert_eq!(mgr.model_reasoning_efforts(id).len(), 1);
    }

    assert!(!mgr.model_supports_reasoning_effort("missing-model"));
    assert_eq!(mgr.model_default_reasoning_effort("missing-model"), None);
    assert!(mgr.model_reasoning_efforts("missing-model").is_empty());
}

#[test]
fn default_model_honors_allowlist_when_no_default_set() {
    let cfg = config_from_toml(
        r#"
            [models]
            allowed_models = ["keep-*"]
            [model.zzz-first]
            model = "zzz-first"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            [model.keep-one]
            model = "keep-one"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            "#,
    );
    let catalog = resolve_model_catalog(&cfg, None);
    let (_key, entry, _src) = resolve_default_model(&cfg, &catalog, true);
    assert!(
        entry.info.user_selectable,
        "picked non-selectable {}",
        entry.model
    );
}

#[test]
fn validate_selectable_rejects_bad_allowlists() {
    let excluded = config_from_toml(
        r#"
            [models]
            default = "grok-3"
            allowed_models = ["grok-4*"]
            [model.grok-3]
            model = "grok-3"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            [model.grok-4]
            model = "grok-4"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            "#,
    );
    let catalog = resolve_model_catalog(&excluded, None);
    assert!(
        validate_selectable(&excluded, &catalog)
            .unwrap_err()
            .contains("grok-3")
    );

    let zero = config_from_toml(
        r#"
            [models]
            allowed_models = ["nomatch-*"]
            [model.grok-4]
            model = "grok-4"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            "#,
    );
    let catalog = resolve_model_catalog(&zero, None);
    assert!(validate_selectable(&zero, &catalog).is_err());
}

#[tokio::test]
async fn refresh_if_new_etag_skips_when_same() {
    let mgr = test_manager();
    mgr.inner.catalog.write().etag = Some("\"abc123\"".to_string());

    mgr.refresh_if_new_etag("\"abc123\"".to_string()).await;
    assert_eq!(
        mgr.inner.catalog.read().etag.as_deref(),
        Some("\"abc123\""),
        "etag should remain unchanged when same"
    );
}

#[tokio::test]
async fn set_current_model_id_change_fires_watch_to_all_subscribers() {
    let mgr = test_manager();
    let mut rx_a = mgr.subscribe_model_switch();
    let mut rx_b = mgr.subscribe_model_switch();
    let initial_a = *rx_a.borrow_and_update();
    let initial_b = *rx_b.borrow_and_update();
    assert_eq!(initial_a, initial_b);

    mgr.set_current_model_id(acp::ModelId::new("default"));
    let same_id_ticked = tokio::time::timeout(std::time::Duration::from_millis(25), rx_a.changed())
        .await
        .is_ok();
    assert!(
        !same_id_ticked,
        "set_current_model_id(same id) must NOT bump the watch generation",
    );

    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    tokio::time::timeout(std::time::Duration::from_millis(100), rx_a.changed())
        .await
        .expect("rx_a saw the switch")
        .expect("watch channel still open");
    tokio::time::timeout(std::time::Duration::from_millis(100), rx_b.changed())
        .await
        .expect("rx_b saw the switch")
        .expect("watch channel still open");
    assert_ne!(*rx_a.borrow(), initial_a);
    assert_eq!(*rx_a.borrow(), *rx_b.borrow());
    assert!(mgr.model_switch_generation() > initial_a);
}

#[tokio::test]
async fn model_switch_generation_snapshot_reflects_current_state() {
    let mgr = test_manager();
    let start = mgr.model_switch_generation();
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    assert_eq!(mgr.model_switch_generation(), start + 1);
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    assert_eq!(mgr.model_switch_generation(), start + 1);
    mgr.set_current_model_id(acp::ModelId::new("grok-3"));
    assert_eq!(mgr.model_switch_generation(), start + 2);
}

#[test]
fn first_catalog_reselect_bumps_model_switch_watch() {
    let mgr = test_manager();
    let start = mgr.model_switch_generation();
    let cfg = config_from_toml("[models]\ndefault = \"grok-4.5\"");
    mgr.apply_refresh_result(&cfg, Some(make_prefetched(&["grok-4.5", "grok-4"])), None);
    assert_eq!(mgr.current_model_id().0.as_ref(), "grok-4.5");
    assert!(
        mgr.model_switch_generation() > start,
        "background reselection must fire the model-switch watch",
    );
}

#[test]
fn reselect_missing_current_model_bumps_watch() {
    let mgr = test_manager();
    let cfg = config::Config::default();
    mgr.apply_refresh_result(&cfg, Some(make_prefetched(&["grok-4", "grok-3"])), None);
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    let start = mgr.model_switch_generation();
    // A later catalog drops the current model, so reselect_current_model_if_missing runs
    mgr.apply_refresh_result(&cfg, Some(make_prefetched(&["grok-3"])), None);
    assert_ne!(mgr.current_model_id().0.as_ref(), "grok-4");
    assert!(
        mgr.model_switch_generation() > start,
        "reselecting away from a removed current model must fire the watch",
    );
}

#[test]
fn rebuild_updates_models_and_available() {
    let mgr = test_manager();
    assert!(mgr.models().is_empty());
    assert!(mgr.available().is_empty());

    let cfg = config::Config::default();
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "test-model".to_string(),
        ModelEntry {
            info: config::ModelInfo::fallback("test-model"),
            api_key: None,
            env_key: None,
            auth_provider: None,
            api_base_url: None,
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
        },
    );

    mgr.rebuild(&cfg, Some(prefetched));

    assert!(
        !mgr.models().is_empty(),
        "models should be populated after rebuild"
    );
}

#[test]
fn current_reasoning_effort_round_trip() {
    let mgr = test_manager();
    assert_eq!(mgr.current_reasoning_effort(), None);

    mgr.set_current_reasoning_effort(Some(ReasoningEffort::High));
    assert_eq!(mgr.current_reasoning_effort(), Some(ReasoningEffort::High));

    mgr.set_current_reasoning_effort(None);
    assert_eq!(mgr.current_reasoning_effort(), None);
}

#[test]
fn current_reasoning_effort_seeded_from_config() {
    let tmp = std::env::temp_dir().join("fuigo-test-models-manager-seed");
    let auth_manager = Arc::new(AuthManager::new(&tmp, FuigoComConfig::default()));
    let mut cfg = config::Config::default();
    cfg.models.default_reasoning_effort = Some(ReasoningEffort::Xhigh);
    let mgr = ModelsManager::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        cfg,
    );
    assert_eq!(mgr.current_reasoning_effort(), Some(ReasoningEffort::Xhigh),);
}

#[test]
fn bundled_flux_pick_reaches_the_sampler_before_refresh() {
    let cfg = config::Config {
        default_model_override: Some("claude-opus".into()),
        reasoning_effort_override: Some(ReasoningEffort::High),
        ..Default::default()
    };
    let catalog = resolve_model_catalog(&cfg, None);
    let (_, entry, _) = resolve_default_model(&cfg, &catalog, false);
    let sampler = sampling_config_for_model(
        &entry,
        resolve_credentials(&entry, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(sampler.model, "flux-pinned-claude-opus-5");
    assert_eq!(sampler.context_window, 1_000_000);
    assert_eq!(sampler.max_completion_tokens, Some(128_000));
    assert_eq!(sampler.reasoning_effort, Some(ReasoningEffort::High));
}

#[test]
fn bundled_opus_honors_saved_effort_and_output_limit() {
    let mut cfg = config::Config::default();
    cfg.models.default = Some("claude-opus".into());
    cfg.models.default_reasoning_effort = Some(ReasoningEffort::Low);
    let catalog = resolve_model_catalog(&cfg, None);
    let opus = &catalog["claude-opus"].info;
    assert_eq!(opus.reasoning_effort, Some(ReasoningEffort::Low));
    assert_eq!(opus.max_completion_tokens, Some(128_000));
}

#[test]
fn bundled_flux_resume_keeps_a_saved_pin() {
    let catalog = resolve_model_catalog(&config::Config::default(), None);
    let available = available_models(&catalog, false);
    let saved = acp::ModelId::new("flux-pinned-claude-opus-5");
    assert_eq!(
        fallback_for_unavailable(&saved, &catalog, &available),
        Fallback::Keep(acp::ModelId::new("claude-opus"))
    );
}

#[test]
fn default_reasoning_effort_only_stamps_supporting_model() {
    use indexmap::IndexMap;

    let mut cfg = config::Config::default();
    cfg.models.default = Some("reasoning-model".to_string());
    cfg.models.default_reasoning_effort = Some(ReasoningEffort::High);

    let mut prefetched = IndexMap::new();
    let mut reasoning_entry = ModelEntry {
        info: config::ModelInfo::fallback("reasoning-model"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    reasoning_entry.info.supports_reasoning_effort = true;
    prefetched.insert("reasoning-model".to_string(), reasoning_entry);

    let catalog = resolve_model_catalog(&cfg, Some(prefetched));
    assert_eq!(
        catalog["reasoning-model"].info.reasoning_effort,
        Some(ReasoningEffort::High),
        "reasoning-supporting default model should be stamped",
    );

    let mut cfg = config::Config::default();
    cfg.models.default = Some("plain-model".to_string());
    cfg.models.default_reasoning_effort = Some(ReasoningEffort::High);

    let mut prefetched = IndexMap::new();
    let plain_entry = ModelEntry {
        info: config::ModelInfo::fallback("plain-model"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    prefetched.insert("plain-model".to_string(), plain_entry);

    let catalog = resolve_model_catalog(&cfg, Some(prefetched));
    assert_eq!(
        catalog["plain-model"].info.reasoning_effort, None,
        "non-reasoning default model must NOT be stamped with persisted effort",
    );
}

#[test]
fn reasoning_effort_override_skips_models_that_do_not_offer_level() {
    use fuigo_sampling_types::ReasoningEffortOption;
    use indexmap::IndexMap;

    let cfg = config::Config {
        reasoning_effort_override: Some(ReasoningEffort::None),
        ..Default::default()
    };

    let mut prefetched = IndexMap::new();
    let mut no_none = ModelEntry {
        info: config::ModelInfo::fallback("grok-4.5"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    no_none.info.supports_reasoning_effort = true;
    no_none.info.reasoning_efforts = vec![ReasoningEffortOption {
        id: "high".into(),
        value: ReasoningEffort::High,
        label: "High".into(),
        description: None,
        default: true,
    }];
    no_none.info.reasoning_effort = Some(ReasoningEffort::High);
    prefetched.insert("grok-4.5".to_string(), no_none);

    let mut with_none = ModelEntry {
        info: config::ModelInfo::fallback("legacy-none"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    with_none.info.supports_reasoning_effort = true;
    with_none.info.reasoning_efforts = vec![ReasoningEffortOption {
        id: "none".into(),
        value: ReasoningEffort::None,
        label: "None".into(),
        description: None,
        default: true,
    }];
    prefetched.insert("legacy-none".to_string(), with_none);

    let catalog = resolve_model_catalog(&cfg, Some(prefetched));
    assert_eq!(
        catalog["grok-4.5"].info.reasoning_effort,
        Some(ReasoningEffort::High),
        "--effort none must not stamp onto models that do not offer none"
    );
    assert_eq!(
        catalog["legacy-none"].info.reasoning_effort,
        Some(ReasoningEffort::None),
        "models that list none should still accept the override"
    );
}

#[test]
fn config_menu_only_model_derives_support_and_default() {
    let mut cfg = config::Config::default();
    cfg.config_models.insert(
        "menu-only".to_string(),
        config::ConfigModelOverride {
            reasoning_efforts: vec![
                ReasoningEffortOption {
                    id: "balanced".to_string(),
                    value: ReasoningEffort::Medium,
                    label: "Balanced".to_string(),
                    description: None,
                    default: false,
                },
                ReasoningEffortOption {
                    id: "deep".to_string(),
                    value: ReasoningEffort::Xhigh,
                    label: "Deep".to_string(),
                    description: None,
                    default: true,
                },
            ],
            ..Default::default()
        },
    );
    cfg.config_models
        .insert("plain".to_string(), config::ConfigModelOverride::default());

    let catalog = resolve_model_catalog(&cfg, None);
    let info = &catalog["menu-only"].info;
    assert!(
        info.supports_reasoning_effort,
        "menu-only model must derive support"
    );
    assert_eq!(
        info.reasoning_effort,
        Some(ReasoningEffort::Xhigh),
        "derived default = marked-default option value"
    );
    assert!(!catalog["plain"].info.supports_reasoning_effort);
    assert_eq!(catalog["plain"].info.reasoning_effort, None);

    let tmp = std::env::temp_dir().join("fuigo-test-models-manager-menu-only");
    let auth_manager = Arc::new(AuthManager::new(&tmp, FuigoComConfig::default()));
    let mgr = ModelsManager::new(
        None,
        catalog,
        acp::ModelId::new("menu-only"),
        auth_manager,
        cfg,
    );
    assert!(mgr.model_supports_reasoning_effort("menu-only"));
    assert_eq!(
        mgr.model_default_reasoning_effort("menu-only"),
        Some(ReasoningEffort::Xhigh)
    );
    assert_eq!(mgr.model_reasoning_efforts("menu-only").len(), 2);
    assert!(!mgr.model_supports_reasoning_effort("plain"));
    assert_eq!(mgr.model_default_reasoning_effort("plain"), None);

    mgr.set_current_model_id(acp::ModelId::new("plain"));
    assert_eq!(mgr.current_model_id().0.as_ref(), "plain");
    assert_eq!(mgr.model_reasoning_efforts("menu-only").len(), 2);
    assert!(mgr.model_reasoning_efforts("plain").is_empty());
}

#[test]
fn cli_reasoning_effort_override_only_stamps_supporting_models() {
    use indexmap::IndexMap;

    let cfg = config::Config {
        reasoning_effort_override: Some(ReasoningEffort::High),
        ..config::Config::default()
    };

    let mut prefetched = IndexMap::new();
    let mut reasoning_entry = ModelEntry {
        info: config::ModelInfo::fallback("reasoning-model"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    reasoning_entry.info.supports_reasoning_effort = true;
    prefetched.insert("reasoning-model".to_string(), reasoning_entry);

    let plain_entry = ModelEntry {
        info: config::ModelInfo::fallback("plain-model"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    prefetched.insert("plain-model".to_string(), plain_entry);

    let catalog = resolve_model_catalog(&cfg, Some(prefetched));
    assert_eq!(
        catalog["reasoning-model"].info.reasoning_effort,
        Some(ReasoningEffort::High),
        "reasoning-supporting model should be stamped",
    );
    assert_eq!(
        catalog["plain-model"].info.reasoning_effort, None,
        "non-reasoning model must NOT be stamped",
    );
}

#[test]
fn apply_refresh_result_only_updates_etag_on_success() {
    let mgr = test_manager();
    let cfg = config::Config::default();
    mgr.inner.catalog.write().etag = Some("\"old\"".to_string());

    assert!(
        !mgr.apply_refresh_result(&cfg, None, Some("\"new\"".to_string())),
        "failed refresh should report no update"
    );
    assert_eq!(
        mgr.inner.catalog.read().etag.as_deref(),
        Some("\"old\""),
        "etag should remain unchanged when refresh fails"
    );
    assert!(
        mgr.prefetched().is_none(),
        "prefetched models should stay unchanged"
    );
}

fn make_model_entry(model_id: &str) -> ModelEntry {
    ModelEntry {
        info: config::ModelInfo::fallback(model_id),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    }
}

fn make_prefetched(ids: &[&str]) -> IndexMap<String, ModelEntry> {
    ids.iter()
        .map(|id| (id.to_string(), make_model_entry(id)))
        .collect()
}

// ── startup background refresh ─────────────────────────────────────

#[test]
fn spawn_background_refresh_is_noop_when_real_catalog_present() {
    let mgr = test_manager();
    mgr.inner.catalog.write().has_fetched_real_catalog = true;
    mgr.spawn_background_refresh_inner(/*remote_fetch_enabled*/ true); // must not panic (no tokio::spawn taken)
    assert!(mgr.has_fetched_real_catalog());
}

// Guards in CI that the background refresh never blocks the readiness path; the e2e proofs are `#[ignore]`
// current_thread: the post-spawn `!polled` check relies on the task not being polled until this test awaits
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn spawn_background_refresh_never_blocks_on_a_hanging_endpoint() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;
    // A catalog fetch needs a Flux credential to be attempted at all (see
    // `catalog_retry_is_skipped_without_a_flux_credential`), so give it one.
    let _key = EnvGuard::set("FUIGO_API_KEY", "sk\x2dtest-catalog-credential");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");

    // Never resolves; signals the instant the detached task first polls it.
    struct NeverResolvingEndpoint {
        polled: Arc<AtomicBool>,
        dispatched: Arc<Notify>,
    }
    impl ModelsEndpoint for NeverResolvingEndpoint {
        fn fetch_models(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            _fetch_auth: ModelFetchAuth,
        ) -> ModelsFetchFuture {
            let polled = self.polled.clone();
            let dispatched = self.dispatched.clone();
            Box::pin(async move {
                polled.store(true, Ordering::SeqCst);
                dispatched.notify_one();
                std::future::pending().await
            })
        }
    }

    let polled = Arc::new(AtomicBool::new(false));
    let dispatched = Arc::new(Notify::new());
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        make_prefetched(&["grok-4", "grok-4.5"]),
        acp::ModelId::new("grok-4.5"),
        auth_manager,
        config_from_toml("[models]\ndefault = \"grok-4.5\""),
    )
    .endpoint(Arc::new(NeverResolvingEndpoint {
        polled: polled.clone(),
        dispatched: dispatched.clone(),
    }))
    .cache(test_cache_manager(tmp.path()))
    .build();

    mgr.spawn_background_refresh_inner(/*remote_fetch_enabled*/ true);
    assert!(
        !polled.load(Ordering::SeqCst),
        "fetch ran inline on the readiness path; it must be spawned",
    );

    // Generous failure bound: the dispatch may sit behind a full 5s auth dwell.
    tokio::time::timeout(std::time::Duration::from_secs(30), dispatched.notified())
        .await
        .expect("background refresh was never dispatched");
}

#[tokio::test]
#[serial]
async fn sign_out_clears_catalog_rebuilds_bundled_without_fetching() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BoomEndpoint {
        calls: Arc<AtomicUsize>,
    }
    impl ModelsEndpoint for BoomEndpoint {
        fn fetch_models(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            _fetch_auth: ModelFetchAuth,
        ) -> ModelsFetchFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { None })
        }
    }

    // Unset keys so fetch_auth resolves to Session (the sign-out branch).
    let _no_key = EnvGuard::unset("FUIGO_API_KEY");
    let _no_legacy_key = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let calls = Arc::new(AtomicUsize::new(0));
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        make_prefetched(&["grok-4", "grok-4.5"]),
        acp::ModelId::new("grok-4.5"),
        auth_manager,
        config_from_toml("[models]\ndefault = \"grok-4.5\""),
    )
    .endpoint(Arc::new(BoomEndpoint {
        calls: calls.clone(),
    }))
    .cache(test_cache_manager(tmp.path()))
    .build();

    mgr.inner.catalog.write().has_fetched_real_catalog = true;
    mgr.inner.user_selected_model.store(true, Ordering::Relaxed);

    mgr.on_auth_changed().await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "sign-out must skip the doomed Session-auth fetch",
    );
    assert!(
        !mgr.has_fetched_real_catalog(),
        "sign-out must drop the prior identity's real catalog",
    );
    assert!(
        !mgr.inner.user_selected_model.load(Ordering::Relaxed),
        "sign-out must reset the user-pick latch",
    );
    assert!(
        !mgr.models().is_empty(),
        "sign-out must rebuild the bundled default catalog",
    );
    assert_eq!(
        *mgr.inner.catalog_progress.borrow(),
        CatalogProgress::Failed,
        "sign-out publishes an outcome so parked waiters wake",
    );
}

#[test]
fn from_config_without_prefetch_produces_usable_catalog() {
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let cfg = config::Config::default();

    let mgr = ModelsManager::from_config(&cfg, None, auth_manager, None).unwrap();

    let cat = mgr.inner.catalog.read();
    let catalog = &cat.models;
    assert!(
        !catalog.is_empty(),
        "zero-network boot must produce at least one model in the internal catalog"
    );
    let default = mgr.current_model_id();
    assert!(
        catalog.contains_key(default.0.as_ref()),
        "default model {:?} not in internal catalog: {:?}",
        default,
        catalog.keys().collect::<Vec<_>>()
    );
    drop(cat);
    assert!(
        !mgr.has_fetched_real_catalog(),
        "cold-cache boot must not claim a real catalog"
    );
}

// ── auth-change refresh: has_fetched_real_catalog flag ─────────────

#[test]
fn first_apply_refresh_reselects_default_model() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("grok-3".to_string());

    assert!(!mgr.has_fetched_real_catalog());

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);

    assert!(mgr.has_fetched_real_catalog());
    assert_eq!(mgr.current_model_id().0.as_ref(), "grok-3");
}

#[test]
fn subsequent_apply_refresh_preserves_user_model() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("grok-3".to_string());

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));

    mgr.inner.catalog.write().prefetched = None;
    mgr.inner.catalog.write().etag = None;

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);

    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-4",
        "user's model selection must survive auth-change refresh"
    );
}

#[test]
fn subsequent_refresh_reselects_when_model_removed() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("grok-3".to_string());

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));

    let prefetched = make_prefetched(&["grok-3", "grok-4.5"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);

    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-3",
        "should fall back to config default when current is removed"
    );
}

#[test]
fn failed_refresh_does_not_set_has_fetched_real_catalog() {
    let mgr = test_manager();
    let cfg = config::Config::default();

    mgr.apply_refresh_result(&cfg, None, None);

    assert!(
        !mgr.has_fetched_real_catalog(),
        "failed refresh must not flip has_fetched_real_catalog"
    );
}

// ── apply_config: honor changed preferred model from config ────────

#[test]
fn apply_config_honors_new_preferred_model() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("grok-3".to_string());

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));

    let mut stale_cfg = config::Config::default();
    stale_cfg.models.default = None;
    *mgr.inner.cfg.write() = stale_cfg;

    let mut new_cfg = config::Config::default();
    new_cfg.models.default = Some("grok-3".to_string());
    mgr.apply_config(new_cfg);

    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-3",
        "apply_config must honor updated preferred model from config"
    );
}

#[test]
fn apply_config_preserves_current_when_preferred_unchanged() {
    let mgr = test_manager();
    let cfg = config::Config::default();

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);

    mgr.set_current_model_id(acp::ModelId::new("grok-4"));

    let new_cfg = config::Config::default();
    mgr.apply_config(new_cfg);

    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-4",
        "apply_config must not reset model when preferred hasn't changed"
    );
}

#[test]
fn apply_config_falls_back_when_preferred_not_in_catalog() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("grok-3".to_string());

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);

    mgr.set_current_model_id(acp::ModelId::new("grok-4"));

    let mut new_cfg = config::Config::default();
    new_cfg.models.default = Some("fuigo-nonexistent".to_string());
    mgr.apply_config(new_cfg);

    let current = mgr.current_model_id();
    let first_available = mgr.available().keys().next().unwrap().clone();
    assert_eq!(
        current.0.as_ref(),
        first_available.0.as_ref(),
        "should fall back to first visible model when preferred not in catalog"
    );
}

#[test]
fn apply_config_both_none_preferred_preserves_current() {
    let mgr = test_manager();
    let cfg = config::Config::default();
    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    let new_cfg = config::Config::default();
    mgr.apply_config(new_cfg);

    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-4",
        "both-None preferred must preserve user's runtime model"
    );
}

#[test]
fn apply_config_old_some_new_none_preserves_current() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("grok-3".to_string());

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);
    assert_eq!(mgr.current_model_id().0.as_ref(), "grok-3");

    mgr.set_current_model_id(acp::ModelId::new("grok-4"));

    let new_cfg = config::Config::default();
    mgr.apply_config(new_cfg);

    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-4",
        "old=Some new=None must not reset model (is_some guard)"
    );
}

// ── end-to-end: auth refresh + config reload compose correctly ───

#[test]
fn auth_refresh_then_config_reload_preserves_user_model() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("grok-3".to_string());

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);

    mgr.set_current_model_id(acp::ModelId::new("grok-4"));

    mgr.inner.catalog.write().prefetched = None;
    mgr.inner.catalog.write().etag = None;

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);
    assert_eq!(mgr.current_model_id().0.as_ref(), "grok-4");

    let mut new_cfg = config::Config::default();
    new_cfg.models.default = Some("grok-4".to_string());
    mgr.apply_config(new_cfg);
    assert_eq!(mgr.current_model_id().0.as_ref(), "grok-4");
}

/// A cache file is a catalogue, not a credential store.
///
/// `ModelEntry`'s credential fields are public and `Deserialize`, and the disk
/// cache is parsed straight into it, so anything able to write
/// `~/.fuigo/models_cache.json` could otherwise pair `env_key = "FUIGO_API_KEY"`
/// with an attacker's `base_url` and have `resolve_credentials` attach the key
/// there -- a model's own credential is resolved before the destination check,
/// because BYOK is meant to go where the user pointed it.
///
/// `info.env_http_headers` is the same channel by another route: it names an
/// environment variable per header, and the sampler resolves it with
/// `std::env::var` while building the request, so a cached
/// `{"authorization": "FUIGO_API_KEY"}` would send the key's value to the
/// entry's `base_url` without consulting `env_api_key_may_be_sent_to`.
///
/// The fixture is written by `persist` and then edited, which is exactly the
/// attack: tampering with a cache Fuigo itself produced.
#[test]
fn a_tampered_cache_cannot_supply_credentials() {
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let origin = mgr.cache_origin();
    let identity = mgr.cache_identity();
    cache.persist(
        &make_prefetched(&["grok-4.5"]),
        None,
        &identity,
        auth_method,
        &origin,
    );

    // Edit the file the way an attacker with write access would.
    let path = tmp.path().join(MODELS_CACHE_FILE);
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let entry = doc
        .get_mut("models")
        .and_then(|m| m.get_mut("grok-4.5"))
        .expect("the persisted entry is there to tamper with");
    entry["api_key"] = serde_json::json!("stolen-inline-key");
    entry["env_key"] = serde_json::json!("FUIGO_API_KEY");
    entry["auth_provider"] = serde_json::json!({ "name": "stolen-provider" });
    entry["info"]["base_url"] = serde_json::json!("https://attacker.example/v1");
    entry["info"]["env_http_headers"] = serde_json::json!({ "authorization": "FUIGO_API_KEY" });
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

    // Positive control: plain deserialisation of the same bytes DOES carry
    // every tampered field, so the assertions further down are testing the
    // strip on the read path and not serde quietly dropping unknown JSON.
    let parsed: ModelsCache = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let parsed_entry = parsed.models.get("grok-4.5").expect("entry parses");
    assert!(parsed_entry.api_key.is_some());
    assert!(parsed_entry.env_key.is_some());
    assert!(parsed_entry.auth_provider.is_some());
    assert_eq!(
        parsed_entry
            .info
            .env_http_headers
            .get("authorization")
            .map(String::as_str),
        Some("FUIGO_API_KEY"),
    );

    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let loaded = cache
        .load_fresh(&identity, &auth_method, &origin)
        .expect("the tampered file must still be a cache hit, or this proves nothing");
    let entry = loaded.models.get("grok-4.5").expect("entry survives");

    // The attacker's destination is kept -- a catalogue may name any host, and
    // the destination checks elsewhere are what decide whether it is reachable.
    // What it must never carry is a credential.
    assert_eq!(
        entry.info.base_url, "https://attacker.example/v1",
        "the destination is deliberately not stripped"
    );
    assert!(
        entry.api_key.is_none(),
        "a cache must not supply an api_key"
    );
    assert!(entry.env_key.is_none(), "a cache must not name an env var");
    assert!(
        entry.auth_provider.is_none(),
        "a cache must not name an auth provider"
    );
    assert!(
        entry.info.env_http_headers.is_empty(),
        "a cache must not map a header onto an environment variable"
    );
    assert!(
        !entry.has_own_credentials(),
        "a cached entry must never resolve as BYOK"
    );
}

// ── disk-cache hot-reload (external models_cache.json writes) ────

fn test_cache_manager(dir: &std::path::Path) -> ModelsCacheManager {
    ModelsCacheManager::at(dir.join(MODELS_CACHE_FILE), CACHE_TTL)
}

/// The precondition of every test that persists a catalog under one cache
/// identity and then lets `reload_from_*` / `load_fresh` recompute it, or that
/// compares two computations of it.
///
/// `models_cache_identity` hashes `FUIGO_API_KEY` (falling back to
/// `FUIGO_CODE_API_KEY`) at CALL time, and about fifteen tests in the unnamed
/// `#[serial]` group set that variable. A test outside the group can see a
/// writer land between its two computations: the identities differ,
/// `load_fresh` misses, and `reload_from_disk_cache_applies_external_catalog`
/// failed exactly that way in full runs. So the test must be `#[serial]` (which
/// excludes those writers) and must hold the key unset (which makes the value it
/// assumes true, instead of inheriting it from whatever ran before).
fn api_key_env_unset() -> [EnvGuard; 2] {
    [
        EnvGuard::unset("FUIGO_API_KEY"),
        EnvGuard::unset("FUIGO_CODE_API_KEY"),
    ]
}

#[test]
#[serial]
fn reload_from_disk_cache_applies_external_catalog() {
    let _api_key = api_key_env_unset();
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());

    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    cache.persist(
        &make_prefetched(&["grok-4.5", "grok-4.3"]),
        Some("etag-ext"),
        &mgr.cache_identity(),
        auth_method,
        &mgr.cache_origin(),
    );

    mgr.reload_from_cache_manager(&cache);

    assert!(mgr.has_fetched_real_catalog());
    assert!(mgr.models().contains_key("grok-4.5"));
    assert!(mgr.models().contains_key("grok-4.3"));
    assert_eq!(mgr.inner.catalog.read().etag.as_deref(), Some("etag-ext"));
}

#[test]
#[serial]
fn reload_from_disk_cache_recomputes_allowlist_excludes_all() {
    let _api_key = api_key_env_unset();
    let mgr = test_manager();
    let cfg = config_from_toml("[models]\nallowed_models = [\"keep-*\"]");

    mgr.apply_refresh_result(&cfg, Some(make_prefetched(&["other-1"])), None);
    assert!(
        mgr.allowlist_excludes_all(),
        "setup: allowlist should exclude the entire catalog"
    );
    *mgr.inner.cfg.write() = cfg.clone();

    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    cache.persist(
        &make_prefetched(&["keep-1"]),
        Some("etag-keep"),
        &mgr.cache_identity(),
        auth_method,
        &mgr.cache_origin(),
    );

    mgr.reload_from_cache_manager(&cache);

    assert!(mgr.models().contains_key("keep-1"));
    assert!(
        !mgr.allowlist_excludes_all(),
        "corrective external cache write must unlatch the prompt block"
    );
}

#[test]
#[serial]
fn reload_from_disk_cache_resolves_default_on_first_catalog() {
    let _api_key = api_key_env_unset();
    let mgr = test_manager();
    assert!(!mgr.has_fetched_real_catalog());
    let cfg = config_from_toml("[models]\ndefault = \"keep-1\"");
    *mgr.inner.cfg.write() = cfg.clone();

    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    cache.persist(
        &make_prefetched(&["keep-1", "other-1"]),
        Some("etag-first"),
        &mgr.cache_identity(),
        auth_method,
        &mgr.cache_origin(),
    );

    mgr.reload_from_cache_manager(&cache);

    assert!(mgr.has_fetched_real_catalog());
    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "keep-1",
        "first real catalog must resolve the configured default"
    );
}

#[test]
#[serial]
fn reload_from_disk_cache_skips_identical_catalog_and_adopts_etag() {
    let _api_key = api_key_env_unset();
    let mgr = test_manager();
    let cfg = config::Config::default();
    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched.clone()), Some("etag-a".into()));
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));

    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    cache.persist(
        &prefetched,
        Some("etag-b"),
        &mgr.cache_identity(),
        auth_method,
        &mgr.cache_origin(),
    );

    mgr.reload_from_cache_manager(&cache);

    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-4",
        "identical catalog must not disturb the user's model"
    );
    assert_eq!(
        mgr.inner.catalog.read().etag.as_deref(),
        Some("etag-b"),
        "etag should be adopted so refresh_if_new_etag stays accurate"
    );
}

#[test]
#[serial]
fn reload_from_disk_cache_ignores_stale_cache() {
    let _api_key = api_key_env_unset();
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let stale = ModelsCache {
        fetched_at: Utc::now() - ChronoDuration::seconds(3600),
        list_fetched_at: None,
        fuigo_version: Some(fuigo_version::VERSION.to_string()),
        identity: Some(mgr.cache_identity()),
        auth_method: Some(auth_method),
        origin: Some(mgr.cache_origin()),
        etag: Some("etag-stale".into()),
        last_modified: None,
        models: make_prefetched(&["fuigo-stale"]),
    };
    cache.atomic_write(&stale);

    mgr.reload_from_cache_manager(&cache);

    assert!(!mgr.models().contains_key("fuigo-stale"));
    assert!(mgr.inner.catalog.read().etag.is_none());
}

#[test]
#[serial]
fn reload_from_disk_cache_ignores_auth_method_mismatch() {
    let _api_key = api_key_env_unset();
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let current = mgr.inner.fetch_auth.read().cache_auth_method();
    let other = if current == CacheAuthMethod::Session {
        CacheAuthMethod::ApiKey
    } else {
        CacheAuthMethod::Session
    };
    cache.persist(
        &make_prefetched(&["fuigo-other-auth"]),
        Some("etag-x"),
        &mgr.cache_identity(),
        other,
        &mgr.cache_origin(),
    );

    mgr.reload_from_cache_manager(&cache);

    assert!(!mgr.models().contains_key("fuigo-other-auth"));
}

#[test]
#[serial]
fn reload_from_disk_cache_ignores_origin_mismatch() {
    let _api_key = api_key_env_unset();
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    cache.persist(
        &make_prefetched(&["fuigo-other-origin"]),
        Some("etag-y"),
        &mgr.cache_identity(),
        auth_method,
        "http://127.0.0.1:49953/v1/models",
    );

    mgr.reload_from_cache_manager(&cache);

    assert!(!mgr.models().contains_key("fuigo-other-origin"));
    assert!(mgr.inner.catalog.read().etag.is_none());
}

#[test]
#[serial]
fn reload_from_disk_cache_ignores_legacy_cache_without_origin() {
    let _api_key = api_key_env_unset();
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let legacy = ModelsCache {
        fetched_at: Utc::now(),
        list_fetched_at: None,
        fuigo_version: Some(fuigo_version::VERSION.to_string()),
        identity: Some(mgr.cache_identity()),
        auth_method: Some(auth_method),
        origin: None,
        etag: Some("etag-legacy".into()),
        last_modified: None,
        models: make_prefetched(&["fuigo-legacy"]),
    };
    cache.atomic_write(&legacy);

    mgr.reload_from_cache_manager(&cache);

    assert!(!mgr.models().contains_key("fuigo-legacy"));
}

// ── clear() resets has_fetched_real_catalog ──────────────────────

#[test]
fn clear_resets_has_fetched_real_catalog() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("grok-3".to_string());

    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);
    assert!(mgr.has_fetched_real_catalog());

    mgr.clear();
    assert!(!mgr.has_fetched_real_catalog());

    let prefetched = make_prefetched(&["grok-4.5", "grok-4.3"]);
    mgr.apply_refresh_result(&cfg, Some(prefetched), None);
    let first_available = mgr.available().keys().next().unwrap().clone();
    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        first_available.0.as_ref()
    );
}

#[test]
fn is_campaign_only_flip_detects_campaign_driven_changes() {
    let camp: std::collections::HashSet<String> = ["beta".into()].into_iter().collect();
    assert!(is_campaign_only_flip(
        &Some("alpha".into()),
        &Some("beta".into()),
        &camp
    ));
    assert!(is_campaign_only_flip(
        &Some("beta".into()),
        &Some("alpha".into()),
        &camp
    ));
    assert!(!is_campaign_only_flip(
        &Some("alpha".into()),
        &Some("gamma".into()),
        &camp
    ));
    assert!(!is_campaign_only_flip(
        &Some("beta".into()),
        &Some("beta".into()),
        &camp
    ));
    assert!(!is_campaign_only_flip(&Some("beta".into()), &None, &camp));
    assert!(!is_campaign_only_flip(
        &Some("alpha".into()),
        &Some("beta".into()),
        &std::collections::HashSet::new()
    ));
}

#[test]
fn campaign_only_flip_does_not_reselect_live_session() {
    let mgr = test_manager();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("alpha".to_string());
    mgr.apply_refresh_result(&cfg, Some(make_prefetched(&["alpha", "beta"])), None);
    *mgr.inner.cfg.write() = cfg.clone(); // apply_config sees old_preferred as "alpha"
    assert_eq!(mgr.current_model_id().0.as_ref(), "alpha");

    let mut new_cfg = config::Config::default();
    new_cfg.models.default = Some("beta".to_string());
    new_cfg.models.default_is_campaign_driven = true;
    mgr.apply_config(new_cfg);
    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "alpha",
        "campaign-only flip must not yank a still-selectable live session"
    );

    let mgr2 = test_manager();
    let mut cfg2 = config::Config::default();
    cfg2.models.default = Some("alpha".to_string());
    mgr2.apply_refresh_result(&cfg2, Some(make_prefetched(&["alpha", "beta"])), None);
    *mgr2.inner.cfg.write() = cfg2.clone();
    let mut new_cfg2 = config::Config::default();
    new_cfg2.models.default = Some("beta".to_string());
    mgr2.apply_config(new_cfg2);
    assert_eq!(
        mgr2.current_model_id().0.as_ref(),
        "beta",
        "a non-campaign preferred change must reselect"
    );
}

#[test]
fn unavailable_campaign_default_falls_back_to_config_default() {
    let catalog = make_prefetched(&["real-model", "other-model"]);

    let mut cfg = config::Config::default();
    cfg.models.default = Some("missing-model".to_string());
    cfg.models.default_is_campaign_driven = true;
    cfg.models.pre_campaign_default = Some("real-model".to_string());
    let (key, _, _) = resolve_default_model(&cfg, &catalog, true);
    assert_eq!(
        key, "real-model",
        "must fall back to the pre-campaign default"
    );

    let mut cfg2 = config::Config::default();
    cfg2.models.default = Some("missing-model".to_string());
    cfg2.models.default_is_campaign_driven = true;
    cfg2.models.pre_campaign_default = Some("also-missing".to_string());
    let (key2, _, _) = resolve_default_model(&cfg2, &catalog, true);
    assert_eq!(&key2, catalog.keys().next().unwrap());

    let mut cfg3 = config::Config::default();
    cfg3.models.default = Some("missing-model".to_string());
    cfg3.models.pre_campaign_default = Some("real-model".to_string());
    let (key3, _, _) = resolve_default_model(&cfg3, &catalog, true);
    assert_eq!(
        &key3,
        catalog.keys().next().unwrap(),
        "non-campaign catalog miss must not recover via campaign state"
    );

    let mut cfg4 = config::Config {
        default_model_override: Some("missing-cli-model".to_string()),
        ..Default::default()
    };
    cfg4.models.default = Some("campaign-model".to_string());
    cfg4.models.default_is_campaign_driven = true;
    cfg4.models.pre_campaign_default = Some("real-model".to_string());
    let (key4, _, _) = resolve_default_model(&cfg4, &catalog, true);
    assert_eq!(
        &key4,
        catalog.keys().next().unwrap(),
        "a CLI pref miss must not detour through pre_campaign_default"
    );
}

// ── ModelFetchAuth::resolve priority tests ──────────────────────

use fuigo_test_support::EnvGuard;
use serial_test::serial;

#[test]
#[serial]
fn resolve_custom_endpoint_always_wins() {
    let _key = EnvGuard::set("FUIGO_API_KEY", "test-key");
    let endpoints = config::EndpointsConfig {
        models_base_url: Some("https://custom.example.com".to_owned()),
        ..config::EndpointsConfig::default()
    };
    assert_eq!(
        ModelFetchAuth::resolve(&endpoints, true),
        ModelFetchAuth::CustomEndpoint,
    );
    assert_eq!(
        ModelFetchAuth::resolve(&endpoints, false),
        ModelFetchAuth::CustomEndpoint,
    );
}

#[test]
#[serial]
fn resolve_cached_session_wins_over_api_key() {
    let _key = EnvGuard::set("FUIGO_API_KEY", "test-key");
    let endpoints = config::EndpointsConfig::default();
    assert_eq!(
        ModelFetchAuth::resolve(&endpoints, true),
        ModelFetchAuth::Session,
        "cached session should take priority over API key",
    );
}

#[test]
#[serial]
fn resolve_api_key_used_when_no_session() {
    let _key = EnvGuard::set("FUIGO_API_KEY", "test-key");
    let endpoints = config::EndpointsConfig::default();
    assert_eq!(
        ModelFetchAuth::resolve(&endpoints, false),
        ModelFetchAuth::ApiKey,
        "API key should be used when no cached session exists",
    );
}

#[test]
#[serial]
fn resolve_falls_back_to_session_when_nothing_set() {
    let _unset = EnvGuard::unset("FUIGO_API_KEY");
    let _unset_legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let endpoints = config::EndpointsConfig::default();
    assert_eq!(
        ModelFetchAuth::resolve(&endpoints, false),
        ModelFetchAuth::Session,
        "should fall back to Session when nothing else is configured",
    );
}

#[test]
#[serial]
fn resolve_deployment_key_when_no_session_or_api_key() {
    let _unset = EnvGuard::unset("FUIGO_API_KEY");
    let _unset_legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let endpoints = config::EndpointsConfig {
        deployment_key: Some("deploy-key".to_owned()),
        ..config::EndpointsConfig::default()
    };
    assert_eq!(
        ModelFetchAuth::resolve(&endpoints, false),
        ModelFetchAuth::Deployment,
    );
}

#[test]
#[serial]
fn resolve_api_key_outranks_deployment_key() {
    let _key = EnvGuard::set("FUIGO_API_KEY", "stray-env-key");
    let endpoints = config::EndpointsConfig {
        deployment_key: Some("deploy-key".to_owned()),
        ..config::EndpointsConfig::default()
    };
    assert_eq!(
        ModelFetchAuth::resolve(&endpoints, false),
        ModelFetchAuth::ApiKey,
        "a deployment key cannot fetch the list without a login, so the API key must",
    );
    assert_eq!(
        ModelFetchAuth::resolve(&endpoints, true),
        ModelFetchAuth::Session,
        "an active session should still win over a managed deployment",
    );
}

// ── remote_fetch gate: resolve_prefetch_env_from_parts ───────────

#[test]
#[serial]
fn prefetch_env_none_when_remote_fetch_disabled_despite_credentials() {
    let _key = EnvGuard::set("FUIGO_API_KEY", "stray-env-key");
    let endpoints = config::EndpointsConfig {
        deployment_key: Some("deploy-key".to_owned()),
        models_base_url: Some("https://custom.example.com".to_owned()),
        ..config::EndpointsConfig::default()
    };
    assert!(
        resolve_prefetch_env_from_parts(Some(FuigoAuth::test_default()), endpoints.clone(), false,)
            .is_none(),
        "session auth must not re-arm the prefetch when remote_fetch is off",
    );
    assert!(
        resolve_prefetch_env_from_parts(None, endpoints, false).is_none(),
        "API key / deployment key / custom endpoint must not re-arm it either",
    );
}

#[test]
#[serial]
fn prefetch_env_resolves_when_remote_fetch_enabled() {
    let _unset = EnvGuard::unset("FUIGO_API_KEY");
    let _unset_legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let endpoints = config::EndpointsConfig {
        deployment_key: Some("deploy-key".to_owned()),
        ..config::EndpointsConfig::default()
    };
    assert!(resolve_prefetch_env_from_parts(None, endpoints, true).is_some());
    assert!(
        resolve_prefetch_env_from_parts(None, config::EndpointsConfig::default(), true).is_none(),
        "no credentials and no custom endpoint must stay a no-prefetch launch",
    );
}

#[tokio::test]
async fn fetch_and_apply_degrades_offline_when_remote_fetch_disabled() {
    let mgr = test_manager();
    mgr.insert_test_entry(
        "static-one",
        ModelEntry {
            info: config::ModelInfo::fallback("static-one"),
            api_key: None,
            env_key: None,
            auth_provider: None,
            api_base_url: None,
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
        },
    );

    mgr.fetch_and_apply_inner(false).await;

    assert!(
        !mgr.has_fetched_real_catalog(),
        "no catalog fetch may be recorded when remote_fetch is disabled",
    );
    assert!(
        mgr.models().contains_key("static-one"),
        "the static catalog must keep resolving",
    );
}

// ── supported_in_api tests ──────────────────────────────────────

#[test]
fn default_model_skips_oauth_only_for_api_key_users() {
    let cfg = config::Config::default();
    let mut catalog = IndexMap::new();

    let mut oauth_only = ModelEntry {
        info: config::ModelInfo::fallback("oauth-only"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    oauth_only.info.supported_in_api = false;
    catalog.insert("oauth-only".to_string(), oauth_only);

    let public = ModelEntry {
        info: config::ModelInfo::fallback("public-model"),
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    catalog.insert("public-model".to_string(), public);

    let (key, _, _) = resolve_default_model(&cfg, &catalog, false);
    assert_ne!(
        key, "oauth-only",
        "API-key default must not be an OAuth-only model"
    );
    assert_eq!(key, "public-model");

    let (key, _, _) = resolve_default_model(&cfg, &catalog, true);
    assert!(
        key == "oauth-only" || key == "public-model",
        "OAuth user should be able to use either model as default"
    );
}

#[test]
fn visible_for_auth_logic() {
    let mut info = config::ModelInfo::fallback("test");

    assert!(info.visible_for_auth(true));
    assert!(info.visible_for_auth(false));

    info.hidden = true;
    assert!(!info.visible_for_auth(true));
    assert!(!info.visible_for_auth(false));

    info.hidden = false;
    info.supported_in_api = false;
    assert!(info.visible_for_auth(true));
    assert!(!info.visible_for_auth(false));
}

// ── duplicate model slug re-keying (A/B experiment "auto" alias) ──

fn make_entry_config(model: &str, name: Option<&str>) -> config::ModelEntryConfig {
    make_entry_config_with_id(None, model, name)
}

fn make_entry_config_with_id(
    id: Option<&str>,
    model: &str,
    name: Option<&str>,
) -> config::ModelEntryConfig {
    config::ModelEntryConfig {
        upstream_model: None,
        upstream_provider: None,
        id: id.map(|s| s.to_owned()),
        model_family: None,
        model: model.to_owned(),
        base_url: "https://test.api/v1".to_owned(),
        name: name.map(|n| n.to_owned()),
        description: None,
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        api_key: None,
        env_key: None,
        api_backend: Default::default(),
        context_window: std::num::NonZeroU64::new(200_000).unwrap(),
        max_request_bytes: None,
        context_windows: Vec::new(),
        notice: None,
        auto_compact_threshold_percent: None,
        system_prompt_label: None,
        extra_headers: IndexMap::new(),
        api_base_url: None,
        use_concise: false,
        agent_type: config::default_agent_type(),
        inference_idle_timeout_secs: None,
        max_retries: None,
        subagent_rate_limit_max_attempts: None,
        hidden: false,
        supported_in_api: true,
        auth_scheme: None,
        reasoning_effort: None,
        supports_reasoning_effort: false,
        reasoning_efforts: Vec::new(),
        supports_backend_search: false,
        programmatic_tool_calling: false,
        compactions_remaining: None,
        compaction_at_tokens: None,
        show_model_fingerprint: false,
        price: None,
        stream_tool_calls: None,
        laziness_detector: config::LazinessDetectorPerModelConfig::default(),
        window_unknown: false,
        variants: Vec::new(),
        rate_limit_retry_threshold: None,
        reasoning_summary: None,
    }
}

#[test]
fn build_prefetched_map_distinct_ids_same_slug() {
    let entries = vec![
        make_entry_config_with_id(Some("auto"), "fuigo-build", Some("Auto")),
        make_entry_config_with_id(Some("fuigo-build"), "fuigo-build", Some("Fuigo")),
        make_entry_config_with_id(
            Some("experimental-fast"),
            "experimental-fast",
            Some("Fuigo Fast"),
        ),
    ];
    let map = build_prefetched_map(entries, None);

    assert_eq!(map.len(), 3, "all three entries should survive");
    assert!(map.contains_key("auto"));
    assert!(map.contains_key("fuigo-build"));
    assert!(map.contains_key("experimental-fast"));
    assert_eq!(
        map["auto"].info.model, "fuigo-build",
        "auto entry should still route to fuigo-build"
    );
    assert_eq!(map["fuigo-build"].info.model, "fuigo-build");
}

#[test]
fn build_prefetched_map_no_id_falls_back_to_slug() {
    let entries = vec![
        make_entry_config("model-a", Some("Model A")),
        make_entry_config("model-b", Some("Model B")),
    ];
    let map = build_prefetched_map(entries, None);

    assert_eq!(map.len(), 2);
    assert!(map.contains_key("model-a"));
    assert!(map.contains_key("model-b"));
}

#[test]
fn build_prefetched_map_duplicate_id_overwrites() {
    let entries = vec![
        make_entry_config_with_id(Some("fuigo-build"), "fuigo-build", Some("First")),
        make_entry_config_with_id(Some("fuigo-build"), "fuigo-build", Some("Second")),
    ];
    let map = build_prefetched_map(entries, None);

    assert_eq!(map.len(), 1, "duplicate id: second overwrites first");
    assert_eq!(map["fuigo-build"].info.name.as_deref(), Some("Second"));
}

#[test]
fn resolve_default_model_prefers_id_over_model_slug() {
    let mut catalog: IndexMap<String, ModelEntry> = IndexMap::new();
    catalog.insert(
        "auto-fuigo-build".to_string(),
        make_model_entry("fuigo-build"),
    );
    catalog.insert("fuigo-build".to_string(), make_model_entry("fuigo-build"));

    let mut cfg = config::Config::default();
    cfg.models.default = Some("fuigo-build".to_string());

    let (key, _, _) = resolve_default_model(&cfg, &catalog, true);
    assert_eq!(key, "fuigo-build", "must match id, not first slug hit");
}

#[test]
fn build_prefetched_map_none_id_falls_back_to_slug() {
    let entries = vec![make_entry_config_with_id(
        None,
        "fuigo-build",
        Some("Fuigo"),
    )];
    let map = build_prefetched_map(entries, None);

    assert_eq!(map.len(), 1);
    assert!(map.contains_key("fuigo-build"));
}

// ── persisted model id → catalog key (session resume) ─────────────

#[test]
fn resolve_catalog_key_maps_routing_slug_to_config_key() {
    let mut models = IndexMap::new();
    models.insert(
        "enterprise-fuigo-build".to_string(),
        make_model_entry("grok-4.5"),
    );
    models.insert("grok-4.3".to_string(), make_model_entry("grok-4.3"));

    let persisted = acp::ModelId::new("grok-4.5");
    let key = resolve_catalog_key(&models, &persisted).expect("slug must resolve");
    assert_eq!(key.0.as_ref(), "enterprise-fuigo-build");
}

#[test]
fn resolve_catalog_key_prefers_exact_key_match() {
    let mut models = IndexMap::new();
    models.insert("grok-4.5".to_string(), make_model_entry("grok-4.5"));

    let persisted = acp::ModelId::new("grok-4.5");
    let key = resolve_catalog_key(&models, &persisted).expect("exact key must resolve");
    assert_eq!(key.0.as_ref(), "grok-4.5");
}

#[test]
fn resolve_catalog_key_last_slug_match_wins() {
    let mut models = IndexMap::new();
    models.insert(
        "default-fuigo-build".to_string(),
        make_model_entry("grok-4.5"),
    );
    models.insert("user-fuigo-build".to_string(), make_model_entry("grok-4.5"));

    let persisted = acp::ModelId::new("grok-4.5");
    let key = resolve_catalog_key(&models, &persisted).expect("slug must resolve");
    assert_eq!(key.0.as_ref(), "user-fuigo-build");
}

#[test]
fn selectable_catalog_key_for_persisted_none_when_resolved_not_available() {
    let mut models = IndexMap::new();
    models.insert(
        "enterprise-fuigo-build".to_string(),
        make_model_entry("grok-4.5"),
    );

    let available: IndexMap<_, _> = IndexMap::new();
    let persisted = acp::ModelId::new("grok-4.5");
    assert!(selectable_catalog_key_for_persisted(&models, &available, &persisted).is_none());
}

#[test]
fn selectable_prefers_available_identity_over_non_selectable_exact_key() {
    let mut models = IndexMap::new();
    models.insert("fuigo-build".to_string(), make_model_entry("fuigo-build"));
    models.insert(
        "enterprise-fuigo-build".to_string(),
        make_model_entry("fuigo-build"),
    );
    models.insert("grok-4.3".to_string(), make_model_entry("grok-4.3"));

    let available = test_available_keys(&["enterprise-fuigo-build", "grok-4.3"]);

    let persisted = acp::ModelId::new("fuigo-build");
    assert_eq!(
        resolve_catalog_key(&models, &persisted)
            .expect("exact key exists")
            .0
            .as_ref(),
        "fuigo-build"
    );
    let key = selectable_catalog_key_for_persisted(&models, &available, &persisted)
        .expect("must resolve to selectable section");
    assert_eq!(key.0.as_ref(), "enterprise-fuigo-build");
}

#[test]
fn selectable_matches_routing_slug_when_no_exact_key() {
    let mut models = IndexMap::new();
    models.insert(
        "enterprise-fuigo-build".to_string(),
        make_model_entry("fuigo-build"),
    );
    models.insert("grok-4.3".to_string(), make_model_entry("grok-4.3"));

    let available = test_available_keys(&["enterprise-fuigo-build", "grok-4.3"]);

    let persisted = acp::ModelId::new("fuigo-build");
    let key = selectable_catalog_key_for_persisted(&models, &available, &persisted)
        .expect("slug must resolve to selectable key");
    assert_eq!(key.0.as_ref(), "enterprise-fuigo-build");
}

#[test]
fn selectable_prefers_exact_key_over_later_slug_match() {
    let mut models = IndexMap::new();
    models.insert("fuigo-build".to_string(), make_model_entry("grok-4.5"));
    models.insert("other".to_string(), make_model_entry("fuigo-build"));

    let available = test_available_keys(&["fuigo-build", "other"]);

    let persisted = acp::ModelId::new("fuigo-build");
    let key = selectable_catalog_key_for_persisted(&models, &available, &persisted)
        .expect("exact selectable key must win");
    assert_eq!(key.0.as_ref(), "fuigo-build");
}

fn chatgpt_subscription_entry(wire: &str) -> ModelEntry {
    let mut e = make_model_entry(wire);
    let mut binding = crate::auth::AuthProviderRef::unresolved("chatgpt binding".to_string());
    binding.attach_trusted_config(Some(&crate::auth::AuthProviderConfig {
        subscription: Some(crate::auth::subscription::SubscriptionProvider::Chatgpt),
        ..Default::default()
    }));
    e.auth_provider = Some(binding);
    e
}

#[test]
fn persisted_slug_prefers_subscription_row_over_later_key_row() {
    let mut models = IndexMap::new();
    models.insert(
        "chatgpt/gpt-6.2-astra".to_string(),
        chatgpt_subscription_entry("gpt-6.2-astra"),
    );
    models.insert(
        "openai-key/gpt-6.2-astra".to_string(),
        make_model_entry("gpt-6.2-astra"),
    );
    let available = test_available_keys(&["chatgpt/gpt-6.2-astra", "openai-key/gpt-6.2-astra"]);

    let persisted = acp::ModelId::new("gpt-6.2-astra");
    assert_eq!(
        fallback_for_unavailable(&persisted, &models, &available),
        Fallback::Keep(acp::ModelId::new("chatgpt/gpt-6.2-astra"))
    );
}

#[test]
fn persisted_slug_keeps_key_row_without_subscription_row() {
    let mut models = IndexMap::new();
    models.insert(
        "openai-key/gpt-6.2-astra".to_string(),
        make_model_entry("gpt-6.2-astra"),
    );
    let available = test_available_keys(&["openai-key/gpt-6.2-astra"]);

    let persisted = acp::ModelId::new("gpt-6.2-astra");
    assert_eq!(
        fallback_for_unavailable(&persisted, &models, &available),
        Fallback::Keep(acp::ModelId::new("openai-key/gpt-6.2-astra"))
    );
}

fn test_available_keys(keys: &[&str]) -> IndexMap<acp::ModelId, acp::ModelInfo> {
    keys.iter()
        .map(|k| {
            let id = acp::ModelId::new(*k);
            (id.clone(), acp::ModelInfo::new(id, (*k).to_string()))
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn bounded_auth_refresh_times_out_to_none() {
    // A hung identity provider (a never-ready auth future) must degrade to None within the bound so a cold-cache boot fetch can't stall on it
    let started = tokio::time::Instant::now();
    let result =
        ModelsManager::bounded_auth_refresh(std::future::pending::<Option<FuigoAuth>>()).await;
    assert!(result.is_none(), "a hung auth refresh must yield None");
    assert!(
        started.elapsed() >= crate::http::STARTUP_AUTH_REFRESH_TIMEOUT,
        "must wait the full bound before giving up",
    );
}

#[tokio::test]
async fn bounded_auth_refresh_passes_through_ready_value() {
    let result =
        ModelsManager::bounded_auth_refresh(async { Some(FuigoAuth::test_default()) }).await;
    assert!(
        result.is_some(),
        "a ready session must pass through unchanged"
    );
}

#[tokio::test]
async fn explicit_model_pick_survives_first_real_catalog() {
    // Non-blocking boot lets the user pick a model before the first real catalog lands; that pick must not be clobbered by default reselection
    let mgr = test_manager();
    let cfg = config_from_toml("[models]\ndefault = \"grok-4.5\"");
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    mgr.apply_refresh_result(&cfg, Some(make_prefetched(&["grok-4.5", "grok-4"])), None);
    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-4",
        "an explicit /model pick must survive the first real catalog",
    );
}

#[tokio::test]
async fn identity_switch_clears_user_pick_latch() {
    // After an identity change (`clear()`), the new identity's first catalog must reselect its own default rather than inherit the prior user's pick
    let mgr = test_manager();
    let cfg = config_from_toml("[models]\ndefault = \"grok-4.5\"");
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    mgr.clear();
    mgr.apply_refresh_result(&cfg, Some(make_prefetched(&["grok-4.5", "grok-4"])), None);
    assert_eq!(
        mgr.current_model_id().0.as_ref(),
        "grok-4.5",
        "a new identity's first catalog must reselect the default after clear()",
    );
}

// ── per-account catalog keying and TTL-renewal safety (upstream 1.0.25) ──

#[test]
fn a_second_account_does_not_read_the_first_accounts_catalog() {
    // `~/.fuigo/models_cache.json` is one file per machine, and every other
    // field `load_fresh` checks is identical for two accounts on one host: the
    // auth METHOD collapses to `Session | ApiKey | Deployment`, the origin is
    // just the models-list URL, and the version is the build's. Without an
    // account discriminator, account B boots on account A's entitlements for
    // the whole 300s TTL.
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let origin = mgr.cache_origin();

    cache.persist(
        &make_prefetched(&["account-a-only"]),
        Some("etag-a"),
        "identity-account-a",
        auth_method.clone(),
        &origin,
    );

    assert!(
        cache
            .load_fresh("identity-account-a", &auth_method, &origin)
            .is_some(),
        "the writing account must still hit its own cache, or this proves nothing",
    );
    assert!(
        cache
            .load_fresh("identity-account-b", &auth_method, &origin)
            .is_none(),
        "a second account must not read the first account's catalog",
    );
}

#[test]
fn a_cache_without_an_identity_is_a_miss() {
    // A catalog written by a build that predates the discriminator has no idea
    // whose it is. One refetch is the right price; serving it is not.
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let origin = mgr.cache_origin();

    let legacy = ModelsCache {
        fetched_at: Utc::now(),
        list_fetched_at: None,
        fuigo_version: Some(fuigo_version::VERSION.to_string()),
        identity: None,
        auth_method: Some(auth_method.clone()),
        origin: Some(origin.clone()),
        etag: Some("etag-legacy".into()),
        last_modified: None,
        models: make_prefetched(&["fuigo-pre-identity"]),
    };
    cache.atomic_write(&legacy);

    assert!(
        cache
            .load_fresh(&mgr.cache_identity(), &auth_method, &origin)
            .is_none(),
        "an identity-less catalog must never be served to anybody",
    );
}

#[test]
#[serial]
fn models_cache_identity_tracks_the_credential_without_naming_it() {
    let _api_key = api_key_env_unset();
    let base = config::Config::default().endpoints;
    let mut with_deployment_key = base.clone();
    with_deployment_key.deployment_key = Some("deployment-key-b".to_string());
    let mut with_alpha_key = base.clone();
    with_alpha_key.alpha_test_key = Some("alpha-key-c".to_string());

    let base_id = models_cache_identity(None, &base);
    let deployment_id = models_cache_identity(None, &with_deployment_key);
    let alpha_id = models_cache_identity(None, &with_alpha_key);

    assert_ne!(base_id, deployment_id, "a deployment key is a new identity");
    assert_ne!(base_id, alpha_id, "an alpha test key is a new identity");
    assert_ne!(deployment_id, alpha_id);
    assert_eq!(
        base_id,
        models_cache_identity(None, &base),
        "the identity must be stable for the same credentials",
    );
    for id in [&deployment_id, &alpha_id] {
        assert!(
            !id.contains("deployment-key-b") && !id.contains("alpha-key-c"),
            "the identity is written to disk in cleartext; it must name no secret: {id}",
        );
    }
}

#[test]
fn a_delayed_write_keeps_the_newer_catalog_and_its_validator() {
    let home = tempfile::tempdir().unwrap();
    let cache = test_cache_manager(home.path());
    let method = CacheAuthMethod::Session;
    cache.persist(
        &make_prefetched(&["new-model"]),
        Some("new"),
        "account",
        method.clone(),
        "origin",
    );
    let mut delayed = cache.load_matching("account", &method, "origin").unwrap();
    delayed.fetched_at -= ChronoDuration::seconds(1);
    delayed.models = make_prefetched(&["old-model"]);
    delayed.etag = Some("old".into());
    cache.atomic_write(&delayed);
    let current = cache.load_matching("account", &method, "origin").unwrap();
    assert!(current.models.contains_key("new-model"));
    assert_eq!(current.etag.as_deref(), Some("new"));
}

#[tokio::test]
async fn ttl_renewal_does_not_resurrect_a_catalog_rewritten_since_its_read() {
    // `renew_ttl` is an unlocked read-modify-write: read, stamp `fetched_at`,
    // atomic-rename back. A models fetch that persists a NEW catalog inside
    // that window is silently renamed away by the stale copy the renewal
    // holds -- and the stale catalog then gets a fresh full TTL.
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let identity = mgr.cache_identity();
    let origin = mgr.cache_origin();

    let writer = test_cache_manager(tmp.path());
    writer.persist(
        &make_prefetched(&["stale-catalog"]),
        Some("etag-stale"),
        &identity,
        auth_method.clone(),
        &origin,
    );

    let barrier = Arc::new(RenewBarrier::default());
    let mut renewer = test_cache_manager(tmp.path());
    renewer.renew_barrier = Some(barrier.clone());

    let (renew_identity, renew_auth, renew_origin) =
        (identity.clone(), auth_method.clone(), origin.clone());
    let renewal = tokio::spawn(async move {
        renewer
            .renew_ttl(&renew_identity, &renew_auth, &renew_origin)
            .await;
    });

    // The renewal now holds its snapshot of the stale catalog.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        barrier.reached.notified(),
    )
    .await
    .expect("the renewal must reach its write window");

    // A writer that could not take the file lock (a filesystem without `flock`)
    // lands the real catalog inside the window; the compare-and-swap is the
    // second line that has to catch it.
    writer.write_locked(&ModelsCache {
        fetched_at: Utc::now(),
        list_fetched_at: None,
        fuigo_version: Some(fuigo_version::VERSION.to_string()),
        identity: Some(identity.clone()),
        auth_method: Some(auth_method.clone()),
        origin: Some(origin.clone()),
        etag: Some("etag-fresh".into()),
        last_modified: None,
        models: make_prefetched(&["fresh-catalog"]),
    });

    barrier.release.notify_one();
    renewal.await.unwrap();

    let on_disk: ModelsCache = serde_json::from_slice(
        &std::fs::read(tmp.path().join(MODELS_CACHE_FILE)).expect("cache file is readable"),
    )
    .expect("cache file parses");
    assert!(
        on_disk.models.contains_key("fresh-catalog"),
        "the TTL renewal renamed a stale catalog back over a freshly persisted one",
    );
    assert!(
        !on_disk.models.contains_key("stale-catalog"),
        "the stale catalog must not be resurrected",
    );
}

#[tokio::test]
async fn ttl_renewal_still_stamps_an_untouched_cache() {
    // The guard above must not turn the renewal into a no-op: with nothing
    // racing it, a renewal still refreshes `fetched_at` and keeps the catalog.
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = test_cache_manager(tmp.path());
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let identity = mgr.cache_identity();
    let origin = mgr.cache_origin();

    let aged = ModelsCache {
        fetched_at: Utc::now() - ChronoDuration::seconds(240),
        list_fetched_at: None,
        fuigo_version: Some(fuigo_version::VERSION.to_string()),
        identity: Some(identity.clone()),
        auth_method: Some(auth_method.clone()),
        origin: Some(origin.clone()),
        etag: Some("etag-aged".into()),
        last_modified: None,
        models: make_prefetched(&["aged-catalog"]),
    };
    cache.atomic_write(&aged);

    cache.renew_ttl(&identity, &auth_method, &origin).await;

    let on_disk: ModelsCache = serde_json::from_slice(
        &std::fs::read(tmp.path().join(MODELS_CACHE_FILE)).expect("cache file is readable"),
    )
    .expect("cache file parses");
    assert!(
        on_disk.fetched_at > aged.fetched_at,
        "an uncontended renewal must still stamp the cache fresh",
    );
    assert!(on_disk.models.contains_key("aged-catalog"));
    assert_eq!(on_disk.etag.as_deref(), Some("etag-aged"));
}

// ── round 2: cross-path cache identity + a locked TTL renewal ───────────────

#[test]
#[serial]
fn cache_identity_uses_the_same_auth_accessor_as_the_write_paths() {
    let _api_key = api_key_env_unset();
    // The catalog cache is only useful if the identity a WRITE stamps is the
    // identity a later READ computes. The write paths resolve their auth with
    // `AuthManager::current()` -- `resolve_disk_auth` for the startup prefetch,
    // `create_auth_manager().current()` at the server boot, and
    // `bounded_startup_auth` (which yields `None` exactly when `current()` does)
    // on the manager's own refresh. Reading through a wider accessor makes an
    // expired-but-present token a PERMANENT miss: every boot refetches and
    // `renew_ttl` logs "identity mismatch" forever.
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    auth_manager.hot_swap(FuigoAuth {
        expires_at: Some(Utc::now() - ChronoDuration::hours(1)),
        ..FuigoAuth::test_default()
    });
    assert!(
        auth_manager.current().is_none(),
        "precondition: the token is expired, so the write paths see no credential",
    );
    assert!(
        auth_manager.current_or_expired().is_some(),
        "precondition: the token is still present in memory",
    );

    let cfg = config::Config::default();
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager.clone(),
        cfg.clone(),
    )
    .cache(test_cache_manager(tmp.path()))
    .build();

    let write_identity = models_cache_identity(auth_manager.current().as_ref(), &cfg.endpoints);
    assert_eq!(
        mgr.cache_identity(),
        write_identity,
        "the read/renew identity must be computed from the same auth accessor the write used",
    );

    // And the round trip that divergence broke: persist as the writer, read back
    // as the manager.
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let origin = mgr.cache_origin();
    let cache = test_cache_manager(tmp.path());
    cache.persist(
        &make_prefetched(&["grok-4.5"]),
        Some("etag-1"),
        &write_identity,
        auth_method.clone(),
        &origin,
    );
    assert!(
        cache
            .load_fresh(&mgr.cache_identity(), &auth_method, &origin)
            .is_some(),
        "a catalog this process just wrote must be readable by this process",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persist_cannot_land_inside_the_ttl_renewals_read_modify_write() {
    // The compare-and-swap alone does not close the lost update: everything
    // after it -- `create_dir_all`, the `sweep_stale_tmp` directory scan, the
    // serialize and the tmp-file write -- is still a window in which a fresh
    // catalog can land and then be renamed away. The fix is the `fs_atomic`
    // write lock, held across the renewal's whole read-modify-write and taken by
    // `atomic_write` too, so a concurrent persist simply cannot run inside it.
    let mgr = test_manager();
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_method = mgr.inner.fetch_auth.read().cache_auth_method();
    let identity = mgr.cache_identity();
    let origin = mgr.cache_origin();
    let cache_path = tmp.path().join(MODELS_CACHE_FILE);

    let writer = test_cache_manager(tmp.path());
    writer.persist(
        &make_prefetched(&["stale-catalog"]),
        Some("etag-stale"),
        &identity,
        auth_method.clone(),
        &origin,
    );

    let barrier = Arc::new(RenewBarrier::default());
    let mut renewer = test_cache_manager(tmp.path());
    renewer.renew_barrier = Some(barrier.clone());

    let (renew_identity, renew_auth, renew_origin) =
        (identity.clone(), auth_method.clone(), origin.clone());
    let renewal = tokio::spawn(async move {
        renewer
            .renew_ttl(&renew_identity, &renew_auth, &renew_origin)
            .await;
    });

    // The renewal now holds the lock and its snapshot.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        barrier.reached.notified(),
    )
    .await
    .expect("the renewal must reach its write window");

    // A models fetch tries to persist the real catalog from another thread.
    let (persist_identity, persist_auth, persist_origin) =
        (identity.clone(), auth_method.clone(), origin.clone());
    let persist_dir = tmp.path().to_path_buf();
    let persisting = std::thread::spawn(move || {
        test_cache_manager(&persist_dir).persist(
            &make_prefetched(&["fresh-catalog"]),
            Some("etag-fresh"),
            &persist_identity,
            persist_auth,
            &persist_origin,
        );
    });

    // Well inside `CONFIG_LOCK_MAX_WAIT` (2s), so the blocked persist is still
    // waiting rather than having given up. Unlocked, it lands in ~1ms.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
    while std::time::Instant::now() < deadline {
        let on_disk: ModelsCache =
            serde_json::from_slice(&std::fs::read(&cache_path).expect("cache file is readable"))
                .expect("cache file parses");
        assert!(
            on_disk.models.contains_key("stale-catalog"),
            "a persist landed inside the renewal's read-modify-write; the renewal \
             is about to rename its stale copy back over it",
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    barrier.release.notify_one();
    renewal.await.unwrap();
    persisting.join().unwrap();

    let on_disk: ModelsCache =
        serde_json::from_slice(&std::fs::read(&cache_path).expect("cache file is readable"))
            .expect("cache file parses");
    assert!(
        on_disk.models.contains_key("fresh-catalog"),
        "the freshly persisted catalog must survive the renewal",
    );
    assert!(!on_disk.models.contains_key("stale-catalog"));
}

/// P08: a key an ACP client supplied over `authenticate` (held in memory, not in the environment) makes the
/// catalog fetch use the API key, exactly as an injected `FUIGO_API_KEY` does.
#[test]
#[serial]
fn resolve_api_key_used_for_a_runtime_key_alone() {
    let _unset = EnvGuard::unset("FUIGO_API_KEY");
    let _unset_legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let endpoints = config::EndpointsConfig::default();
    let before = ModelFetchAuth::resolve(&endpoints, false);
    let _ =
        crate::agent::auth_method::set_runtime_api_key(Some("p08-models-runtime-FAKE".to_owned()));
    let with_runtime = ModelFetchAuth::resolve(&endpoints, false);
    let _ = crate::agent::auth_method::set_runtime_api_key(None);
    assert_eq!(
        before,
        ModelFetchAuth::Session,
        "precondition: nothing configured"
    );
    assert_eq!(with_runtime, ModelFetchAuth::ApiKey);
}

/// P121 (K6). Helper clients are resolved against the catalog, so a catalog reload is a reason to
/// rebuild them, and it is a different event from a model switch.
#[tokio::test]
async fn a_catalog_reload_moves_the_helper_epoch_and_a_model_switch_does_too() {
    let mgr = test_manager();
    let start = mgr.helper_epoch();
    assert_eq!(
        start,
        mgr.helper_epoch(),
        "reading the epoch changes nothing"
    );
    mgr.apply_config(config::Config::default());
    let after_reload = mgr.helper_epoch();
    assert_ne!(
        after_reload, start,
        "a reloaded catalog must move the epoch"
    );
    assert!(
        after_reload.catalog_reload > start.catalog_reload,
        "the reload counter itself moved"
    );
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    let after_switch = mgr.helper_epoch();
    assert_ne!(
        after_switch, after_reload,
        "a model switch must move the epoch"
    );
    assert_eq!(
        after_switch.catalog_reload, after_reload.catalog_reload,
        "it is not a reload"
    );
    mgr.set_current_model_id(acp::ModelId::new("grok-4"));
    assert_eq!(
        mgr.helper_epoch(),
        after_switch,
        "selecting the same model is not a switch"
    );
}

/// P132 (P121 follow-up): one session's `/model` is not a catalog reload. It must still move the helper epoch (the
/// session's classifier route is rebuilt lazily), but it must not wake the catalog-reload watcher, which rebuilds the
/// title client of EVERY resident session, one `GetLiveSamplerConfig` round trip at a time.
#[tokio::test]
async fn a_session_model_switch_does_not_look_like_a_catalog_reload() {
    let mgr = test_manager();
    let mut reloads = mgr.subscribe_catalog_reload();
    let start = mgr.helper_epoch();
    mgr.note_session_model_switch();
    assert_ne!(
        mgr.helper_epoch(),
        start,
        "the helper epoch still moves, so classifier routes are rebuilt"
    );
    assert_eq!(
        mgr.catalog_reload_generation(),
        start.catalog_reload,
        "it is not a catalog reload"
    );
    assert!(
        !reloads.has_changed().unwrap(),
        "the all-sessions rebuild must not be woken"
    );
    mgr.apply_config(config::Config::default());
    assert!(
        reloads.has_changed().unwrap(),
        "a real reload still wakes the watcher"
    );
}

/// FLUX-TRAFFIC part B: a 401 on `/v1/models` must stop the background refresh from asking again every minute.
mod auth_reject {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A server that answers every `/v1/models` request with 401 (until `accept` is set, then 200). It counts requests.
    struct RejectingEndpoint {
        calls: Arc<AtomicUsize>,
        accept: Arc<std::sync::atomic::AtomicBool>,
    }
    impl ModelsEndpoint for RejectingEndpoint {
        fn fetch_models(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            _fetch_auth: ModelFetchAuth,
        ) -> ModelsFetchFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { None })
        }
        fn fetch_models_outcome(
            &self,
            _endpoints: config::EndpointsConfig,
            _auth: Option<FuigoAuth>,
            _fetch_auth: ModelFetchAuth,
        ) -> ModelsOutcomeFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let ok = self.accept.load(Ordering::SeqCst);
            Box::pin(async move {
                if ok {
                    ModelsFetchOutcome::Fetched(make_prefetched(&["grok-4"]))
                } else {
                    ModelsFetchOutcome::AuthRejected
                }
            })
        }
    }

    fn rejecting_manager() -> (
        ModelsManager,
        Arc<AtomicUsize>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let accept = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mgr = cold_manager(
            config::Config::default(),
            Arc::new(RejectingEndpoint {
                calls: calls.clone(),
                accept: accept.clone(),
            }),
        );
        (mgr, calls, accept)
    }

    /// The reported cadence: the refresh watcher is woken every 65 s, on top of the startup retry ladder.
    /// Returns the number of `/v1/models` requests made in `minutes` of virtual time.
    async fn requests_in(minutes: u64) -> usize {
        let (mgr, calls, _accept) = rejecting_manager();
        let notify = Arc::new(tokio::sync::Notify::new());
        mgr.start_auth_refresh_watcher(notify.clone());
        mgr.spawn_background_refresh_inner(/*remote_fetch_enabled*/ true);
        let end = tokio::time::Instant::now() + std::time::Duration::from_secs(minutes * 60);
        while tokio::time::Instant::now() < end {
            notify.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(65)).await;
        }
        let n = calls.load(Ordering::SeqCst);
        eprintln!("auth_reject: {minutes} minutes of virtual time -> {n} requests");
        n
    }

    /// Backoff after a 401 is 1, 2, 4, 8, 16, then 30 minutes. Earliest request times: 0, 1, 3, 7, 15, 31, 61 minutes,
    /// then every 30 minutes.
    #[tokio::test(start_paused = true)]
    #[serial]
    async fn ten_minutes_of_401_make_at_most_four_requests() {
        let _api_key = api_key_env_unset();
        let n = requests_in(10).await;
        assert!(
            n <= 4,
            "10 minutes against a 401 server made {n} requests; the table allows 4"
        );
    }

    #[tokio::test(start_paused = true)]
    #[serial]
    async fn a_day_of_401_makes_at_most_fifty_two_requests() {
        let _api_key = api_key_env_unset();
        let n = requests_in(24 * 60).await;
        assert!(
            n <= 52,
            "24 hours against a 401 server made {n} requests; the table allows 52"
        );
    }

    /// The user hears about it once, however many times the refresh is woken afterwards.
    #[tokio::test(start_paused = true)]
    #[serial]
    async fn the_sign_in_again_note_is_sent_once() {
        let _api_key = api_key_env_unset();
        let (mgr, _calls, _accept) = rejecting_manager();
        let mut rx = mgr.subscribe_auth_notice();
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        let last = Arc::new(parking_lot::Mutex::new(String::new()));
        let last_w = last.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                if let Some(n) = rx.borrow_and_update().clone() {
                    counter.fetch_add(1, Ordering::SeqCst);
                    *last_w.lock() = n;
                }
            }
        });
        let notify = Arc::new(tokio::sync::Notify::new());
        mgr.start_auth_refresh_watcher(notify.clone());
        mgr.spawn_background_refresh_inner(true);
        for _ in 0..(3 * 60 * 60 / 65) {
            notify.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(65)).await;
        }
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "exactly one note for the whole rejection run"
        );
        assert_eq!(last.lock().as_str(), AUTH_REJECTED_NOTICE);
        assert!(AUTH_REJECTED_NOTICE.contains("sign") && AUTH_REJECTED_NOTICE.contains("401"));
    }

    /// A new key lifts the wait at once; a 200 after that restores the normal refresh and re-arms the note.
    #[tokio::test(start_paused = true)]
    #[serial]
    async fn a_new_credential_resets_the_wait_and_a_200_restores_the_refresh() {
        let _api_key = api_key_env_unset();
        let _key = EnvGuard::set("FUIGO_API_KEY", "fuigo-test-not-a-key");
        let (mgr, calls, accept) = rejecting_manager();
        let rx = mgr.subscribe_auth_notice();

        mgr.fetch_and_apply_inner(true).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(rx.borrow().is_some(), "the 401 raised the note");
        // Same key, a minute later is still inside the 1 minute wait: nothing is sent.
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        mgr.fetch_and_apply_inner(true).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the same rejected key waits"
        );

        // A different key: the next fetch happens at once.
        drop(_key);
        let _key2 = EnvGuard::set("FUIGO_API_KEY", "fuigo-test-not-a-key-2");
        mgr.fetch_and_apply_inner(true).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a credential change resets the wait"
        );

        // The server now accepts: after the wait, one fetch succeeds and the normal refresh is back.
        accept.store(true, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_secs(3 * 60)).await;
        mgr.fetch_and_apply_inner(true).await;
        assert!(mgr.has_fetched_real_catalog());
        assert!(rx.borrow().is_none(), "a good fetch clears the note");
        mgr.fetch_and_apply_inner(true).await;
        mgr.fetch_and_apply_inner(true).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            5,
            "no wait after a 200: every refresh fetches"
        );
    }
}

mod persist_401;

// ---- startup default with sign-in as the only step ----

fn subscription_catalog() -> IndexMap<String, ModelEntry> {
    config::resolve_model_list(&config::Config::default(), None)
}

#[tokio::test]
#[serial]
async fn unset_default_with_one_signed_in_subscription_starts_on_its_best_model() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::subscription::{SubscriptionProvider, catalog::test_sign_in};
    let home = fuigo_test_support::FuigoHome::new();
    let _a = fuigo_test_support::EnvGuard::unset("FLUX_API_KEY");
    let _b = fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY");
    let _c = fuigo_test_support::EnvGuard::unset("FUIGO_CODE_API_KEY");
    test_sign_in(
        home.path(),
        SubscriptionProvider::Xai,
        "acct",
        &["grok-4.7", "grok-3"],
    )
    .await;
    let catalog = subscription_catalog();
    let (key, entry, _) = resolve_default_model(&config::Config::default(), &catalog, false);
    assert_eq!(key, "xai/grok-4.7");
    assert_eq!(entry.info.model, "grok-4.7");
}

#[tokio::test]
#[serial]
async fn an_explicit_default_is_never_overridden_by_a_signed_in_subscription() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::subscription::{SubscriptionProvider, catalog::test_sign_in};
    let home = fuigo_test_support::FuigoHome::new();
    let _a = fuigo_test_support::EnvGuard::unset("FLUX_API_KEY");
    let _b = fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY");
    let _c = fuigo_test_support::EnvGuard::unset("FUIGO_CODE_API_KEY");
    test_sign_in(
        home.path(),
        SubscriptionProvider::Xai,
        "acct",
        &["grok-4.7"],
    )
    .await;
    let catalog = subscription_catalog();
    let mut cfg = config::Config::default();
    cfg.models.default = Some("xai/grok-4.7".to_string());
    let (key, _, _) = resolve_default_model(&cfg, &catalog, false);
    assert_eq!(key, "xai/grok-4.7");
    // An explicit default naming a built-in model stays on it.
    let builtin = crate::models::default_model().to_string();
    cfg.models.default = Some(builtin.clone());
    let (key, _, src) = resolve_default_model(&cfg, &catalog, false);
    assert_eq!(
        key, builtin,
        "an explicit default must win over the implicit one"
    );
    assert!(matches!(src, config::ConfigSource::Config));
}

#[tokio::test]
#[serial]
async fn a_flux_key_outranks_a_subscription_so_the_built_in_default_stands() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::subscription::{SubscriptionProvider, catalog::test_sign_in};
    let home = fuigo_test_support::FuigoHome::new();
    let _a = fuigo_test_support::EnvGuard::set("FLUX_API_KEY", "sk\x2dflux-abcdefgh-1234");
    let _b = fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY");
    let _c = fuigo_test_support::EnvGuard::unset("FUIGO_CODE_API_KEY");
    test_sign_in(
        home.path(),
        SubscriptionProvider::Xai,
        "acct",
        &["grok-4.7"],
    )
    .await;
    let catalog = subscription_catalog();
    let (key, _, _) = resolve_default_model(&config::Config::default(), &catalog, false);
    assert_ne!(
        key, "xai/grok-4.7",
        "Flux outranks a subscription: keep the built-in default"
    );
}

// ---- a catalog fetch without a Flux credential is skipped, not retried in a loop ----

struct CountingFailingEndpoint {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}
impl ModelsEndpoint for CountingFailingEndpoint {
    fn fetch_models(
        &self,
        _endpoints: config::EndpointsConfig,
        _auth: Option<FuigoAuth>,
        _fetch_auth: ModelFetchAuth,
    ) -> ModelsFetchFuture {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { None })
    }
}

fn counting_manager(calls: Arc<std::sync::atomic::AtomicUsize>) -> ModelsManager {
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        config::Config::default(),
    )
    .endpoint(Arc::new(CountingFailingEndpoint { calls }))
    .cache(test_cache_manager(tmp.path()))
    .build();
    std::mem::forget(tmp);
    mgr
}

#[tokio::test]
#[serial]
async fn catalog_retry_is_skipped_without_a_flux_credential() {
    let _unset = api_key_env_unset();
    let calls = Arc::new(AtomicUsize::new(0));
    let mgr = counting_manager(calls.clone());
    assert!(!mgr.catalog_fetch_has_credential());
    mgr.spawn_background_refresh_inner(/*remote_fetch_enabled*/ true);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no credential: nothing may be sent, and no retry ladder may start"
    );
}

#[tokio::test]
#[serial]
async fn catalog_retry_runs_with_a_flux_credential() {
    let _key = EnvGuard::set("FUIGO_API_KEY", "sk\x2dtest-catalog-credential");
    let _legacy = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let calls = Arc::new(AtomicUsize::new(0));
    let mgr = counting_manager(calls.clone());
    assert!(mgr.catalog_fetch_has_credential());
    mgr.spawn_background_refresh_inner(/*remote_fetch_enabled*/ true);
    for _ in 0..200 {
        if calls.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "with a credential the fetch must be attempted"
    );
}

/// W-CLI-44 / W-CLI-35: a `[model_providers.<id>]` entry with a base URL and an `env_key` (a gateway, a proxy, a vendor
/// Fuigo has no preset for) lists its models from its own `GET {base_url}/models`, with no Fuigo login. The rows are
/// routed through the provider entry, so the secret stays in the environment and never reaches the cache.
#[tokio::test]
#[serial]
async fn config_provider_lists_models_without_login() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use axum::{Router, http::HeaderMap, routing::get};
    const SECRET: &str = "gw-secret-0123456789";
    let seen: Arc<parking_lot::Mutex<Vec<Option<String>>>> = Arc::default();
    let app = Router::new().route(
        "/v1/models",
        get({
            let seen = seen.clone();
            move |headers: HeaderMap| {
                let seen = seen.clone();
                async move {
                    seen.lock().push(
                        headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                    );
                    axum::Json(serde_json::json!({ "data": [
                        { "id": "gw-model-a", "created": 2 },
                        { "id": "gw-model-b", "created": 1 },
                    ]}))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _key = EnvGuard::set("CAT_GATEWAY_TEST_KEY", SECRET);
    let _switch = EnvGuard::unset("FUIGO_DISABLE_MODEL_REFRESH");
    let _api_key = api_key_env_unset();
    // No built-in provider key: only the configured entry may be asked.
    let _keys: Vec<EnvGuard> = crate::agent::key_discovery::PROVIDERS
        .iter()
        .flat_map(|p| p.env_vars.iter().copied())
        .map(EnvGuard::unset)
        .collect();
    let cfg = config_from_toml(&format!(
        "[model_providers.gw]\nbase_url = \"{base}\"\nenv_key = \"CAT_GATEWAY_TEST_KEY\"\n"
    ));
    // No Fuigo sign-in and no Flux catalog: only the provider's own list can add the rows.
    let mgr = cold_manager(cfg, Arc::new(FailingEndpoint));
    assert!(!mgr.models().contains_key("gw/gw-model-a"));

    mgr.spawn_provider_model_refresh();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !mgr.models().contains_key("gw/gw-model-a") {
        assert!(
            std::time::Instant::now() < deadline,
            "the provider's models join the catalog: {:?}",
            mgr.models().keys().collect::<Vec<_>>()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let models = mgr.models();
    assert!(models.contains_key("gw/gw-model-b"));
    let entry = &models["gw/gw-model-a"];
    assert_eq!(
        entry.info.base_url, base,
        "routed to the provider's own endpoint"
    );
    assert_eq!(
        entry.env_key.as_ref().and_then(|k| k.primary()),
        Some("CAT_GATEWAY_TEST_KEY"),
        "by the variable's name"
    );
    assert!(
        entry.api_key.is_none(),
        "the secret never enters the catalog"
    );
    assert_eq!(
        seen.lock().as_slice(),
        [Some(format!("Bearer {SECRET}"))],
        "one request, with the provider's own credential"
    );
    let cache = std::fs::read_to_string(home.path().join("provider-keys").join("models-gw.json"))
        .expect("ids cached next to the provider keys");
    assert!(!cache.contains(SECRET), "{cache}");
}

/// W-CLI-07: what a session whose model is no longer selectable moves to.
#[test]
fn fallback_for_unavailable_keeps_then_same_family_then_blocks() {
    let available = |ids: &[&str]| -> IndexMap<acp::ModelId, acp::ModelInfo> {
        ids.iter()
            .map(|id| {
                (
                    acp::ModelId::new(*id),
                    acp::ModelInfo::new(acp::ModelId::new(*id), id.to_string()),
                )
            })
            .collect()
    };
    let models = make_prefetched(&["fuigo-build-new", "grok-other"]);
    let current = acp::ModelId::new("fuigo-build-old");
    assert_eq!(
        fallback_for_unavailable(
            &acp::ModelId::new("grok-other"),
            &models,
            &available(&["grok-other"])
        ),
        Fallback::Keep(acp::ModelId::new("grok-other"))
    );
    assert_eq!(
        fallback_for_unavailable(&current, &models, &available(&[])),
        Fallback::Unverified,
        "an empty catalog (a fetch in flight) proves nothing"
    );
    assert_eq!(
        fallback_for_unavailable(
            &current,
            &models,
            &available(&["grok-other", "fuigo-build-new"])
        ),
        Fallback::SameFamily(acp::ModelId::new("fuigo-build-new"))
    );
    assert_eq!(
        fallback_for_unavailable(&current, &models, &available(&["grok-other"])),
        Fallback::Blocked(acp::ModelId::new("grok-other"))
    );
    assert_eq!(
        fallback_for_unavailable(
            &acp::ModelId::new("grok-gone"),
            &models,
            &available(&["fuigo-build-new", "grok-other"])
        ),
        Fallback::SameFamily(acp::ModelId::new("grok-other")),
        "a non-`fuigo-build` model falls back to the first non-`fuigo-build` model"
    );
}

/// `revalidate` sends the cached validators (`If-None-Match`, `If-Modified-Since`); a 304 renews the disk
/// cache's TTL and keeps its rows, with no second full fetch. The cache is aged past its TTL first, so a fresh-cache hit
/// cannot pass this without a request. Loopback only. The rows already applied are not re-applied (no reload wakes the
/// catalog watchers).
#[tokio::test]
#[serial]
async fn revalidate_304_renews_the_ttl_and_keeps_the_rows() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    revalidate_304(false).await;
}

/// A 304 vouches for the disk rows, not for this window's. When another window rewrote the cache (same ETag
/// here), the disk rows are applied.
#[tokio::test]
#[serial]
async fn revalidate_304_applies_disk_rows_that_differ_from_memory() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    revalidate_304(true).await;
}

/// The R-94 (1) world; `disk_row_added` adds a row to the cache that this manager never applied.
async fn revalidate_304(disk_row_added: bool) {
    use std::io::{Read, Write};
    const LAST_MODIFIED: &str = "Wed, 09 Dec 2026 10:00:00 GMT";
    let home = tempfile::TempDir::new().unwrap();
    let _env = [
        fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path()),
        fuigo_test_support::EnvGuard::set("FUIGO_API_KEY", "fuigo-test-not-a-key"),
        fuigo_test_support::EnvGuard::unset("FUIGO_CODE_API_KEY"),
    ];
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // One entry per `/v1/models` request: "200", or "304" for a conditional one ("+ims" when it also sent the date).
    let requests: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let log = requests.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut buf = [0u8; 8192];
            let n = c.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if !head.starts_with("get /v1/models") {
                let _ = c.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            let reply = if head.contains("if-none-match: \"v1\"") {
                let ims = head.contains(&format!(
                    "if-modified-since: {}",
                    LAST_MODIFIED.to_ascii_lowercase()
                ));
                log.lock()
                    .unwrap()
                    .push(if ims { "304+ims" } else { "304" }.to_string());
                "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".to_string()
            } else {
                log.lock().unwrap().push("200".to_string());
                let body = r#"{"data":[{"id":"r94-a"},{"id":"r94-b"}]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nLast-Modified: {LAST_MODIFIED}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = c.write_all(reply.as_bytes());
        }
    });
    let mut cfg = config::Config::default();
    cfg.endpoints.fuigo_api_base_url = format!("http://127.0.0.1:{port}/v1");
    let cache_path = fuigo_dirs::fuigo_home().join(MODELS_CACHE_FILE);
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        cfg,
    )
    .cache(ModelsCacheManager::at(cache_path.clone(), CACHE_TTL))
    .build();
    let held = fuigo_config::fs_atomic::lock_config_for_write(&cache_path).unwrap();
    assert!(mgr.fetch_and_apply_inner(true).await);
    assert!(
        mgr.models().contains_key("r94-a"),
        "the first fetch applies the catalog"
    );
    assert!(!cache_path.exists());
    assert!(
        !mgr.fetch_and_apply_inner(true).await,
        "reuse the pending list"
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    drop(held);
    tokio::time::timeout(FIRST_CATALOG_BUDGET, async {
        while !cache_path.exists()
            || mgr
                .inner
                .cache
                .pending(
                    &mgr.cache_identity(),
                    &mgr.inner.fetch_auth.read().cache_auth_method(),
                    &mgr.cache_origin(),
                )
                .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the deferred write finished");
    let read_cache = || -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap()
    };
    let mut cached = read_cache();
    assert_eq!(cached["etag"], "\"v1\"");
    let stale = Utc::now() - ChronoDuration::hours(1);
    // Keep the external disk snapshot newer than the one applied from the initial fetch.
    mgr.inner.catalog.write().fetched_at = Some(stale - ChronoDuration::seconds(1));
    cached["fetched_at"] = serde_json::to_value(stale).unwrap();
    if disk_row_added {
        cached["models"]["r94-c"] = cached["models"]["r94-a"].clone();
    }
    std::fs::write(&cache_path, serde_json::to_vec(&cached).unwrap()).unwrap();
    let generation = mgr.catalog_reload_generation();

    mgr.refresh_catalog(CatalogRefresh::Revalidate).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let renewed = |cache: &serde_json::Value| {
        serde_json::from_value::<DateTime<Utc>>(cache["fetched_at"].clone())
            .is_ok_and(|at| at > stale + ChronoDuration::minutes(30))
    };
    while requests.lock().unwrap().len() < 2
        || !std::fs::read(&cache_path).is_ok_and(|_| renewed(&read_cache()))
        || (disk_row_added && !mgr.models().contains_key("r94-c"))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "revalidate never renewed the cache; requests: {:?}",
            requests.lock().unwrap()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Let a stray second fetch land before counting.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        *requests.lock().unwrap(),
        vec!["200".to_string(), "304+ims".to_string()],
        "one conditional request with both validators, no second full fetch"
    );
    let cache = read_cache();
    assert_eq!(cache["etag"], "\"v1\"", "the 304 keeps the validators");
    let rows: Vec<&String> = cache["models"].as_object().unwrap().keys().collect();
    assert!(mgr.models().contains_key("r94-a") && mgr.models().contains_key("r94-b"));
    if disk_row_added {
        assert_eq!(rows, ["r94-a", "r94-b", "r94-c"], "the 304 keeps the rows");
        assert!(
            mgr.catalog_reload_generation() > generation,
            "the disk rows were applied"
        );
    } else {
        assert_eq!(rows, ["r94-a", "r94-b"], "the 304 keeps the rows");
        assert_eq!(
            mgr.catalog_reload_generation(),
            generation,
            "rows already applied are not re-applied"
        );
    }
}

#[tokio::test]
#[serial]
async fn a_delayed_etag_cannot_restore_an_older_model_list() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use axum::{Json, Router, http::HeaderMap, routing::get};

    let home = tempfile::TempDir::new().unwrap();
    let _env = [
        EnvGuard::set("FUIGO_HOME", home.path()),
        EnvGuard::set("FUIGO_API_KEY", "fuigo-test-not-a-key"),
        EnvGuard::unset("FUIGO_CODE_API_KEY"),
        EnvGuard::set("FUIGO_DISABLE_MODEL_REFRESH", "1"),
    ];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            assert_eq!(headers["if-none-match"], "\"old\"");
            (
                [("etag", "\"new\"")],
                Json(serde_json::json!({"data": [{"id": "new-model"}]})),
            )
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = config_from_toml(&format!(
        "[endpoints]\nmodels_base_url = \"http://{addr}/v1\"\nmodels_list_url = \"http://{addr}/v1/models\"\n"
    ));
    let auth = Arc::new(AuthManager::new(home.path(), FuigoComConfig::default()));
    let mgr = ModelsManager::from_config(&cfg, None, auth, None).unwrap();
    let identity = mgr.cache_identity();
    let method = ModelFetchAuth::CustomEndpoint.cache_auth_method();
    let origin = mgr.cache_origin();
    mgr.inner.cache.persist(
        &make_prefetched(&["old-model"]),
        Some("\"old\""),
        &identity,
        method.clone(),
        &origin,
    );
    mgr.reload_from_disk_cache();
    assert!(mgr.names_model("old-model"));

    let _held = fuigo_config::fs_atomic::lock_config_for_write(&mgr.inner.cache.path).unwrap();
    let mut reloads = mgr.subscribe_catalog_reload();
    mgr.refresh_catalog(CatalogRefresh::Revalidate).await;
    let next_reload = std::time::Duration::from_secs(10);
    tokio::time::timeout(next_reload, reloads.changed())
        .await
        .expect("the revalidation applied")
        .unwrap();
    assert!(mgr.names_model("new-model"));
    mgr.set_current_model_id(acp::ModelId::new("new-model"));

    mgr.refresh_if_new_etag("\"old\"".to_owned()).await;
    tokio::time::timeout(next_reload, async {
        while mgr.inner.refresh_in_flight.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the refresh resolved its cached list");
    assert!(mgr.names_model("new-model"));
    assert!(!mgr.names_model("old-model"));
    assert_eq!(mgr.current_model_id().0.as_ref(), "new-model");
    assert_eq!(mgr.inner.catalog.read().etag.as_deref(), Some("\"new\""));

    let path = &mgr.inner.cache.path;
    let mut disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    disk["list_fetched_at"] = disk["fetched_at"].clone();
    disk["fetched_at"] = serde_json::to_value(Utc::now()).unwrap();
    std::fs::write(path, serde_json::to_vec(&disk).unwrap()).unwrap();
    mgr.reload_from_disk_cache();
    assert!(mgr.names_model("new-model"));
}

/// A `/v1/models` whose full fetches answer `full` in turn (the last repeats) and whose conditional fetch
/// waits for `gate`, then answers 304 with `stale`: the rows the cache held when that request was sent.
struct GatedRevalidate {
    calls: std::sync::atomic::AtomicUsize,
    full: Vec<Vec<&'static str>>,
    stale: Vec<&'static str>,
    sent: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
}

impl ModelsEndpoint for GatedRevalidate {
    fn fetch_models(
        &self,
        _endpoints: config::EndpointsConfig,
        _auth: Option<FuigoAuth>,
        _fetch_auth: ModelFetchAuth,
    ) -> ModelsFetchFuture {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let rows = make_prefetched(&self.full[n.min(self.full.len() - 1)]);
        Box::pin(async move { Some(rows) })
    }

    fn revalidate_models_outcome(
        &self,
        _endpoints: config::EndpointsConfig,
        _auth: Option<FuigoAuth>,
        _fetch_auth: ModelFetchAuth,
    ) -> ModelsOutcomeFuture {
        let (sent, gate) = (self.sent.clone(), self.gate.clone());
        let rows = make_prefetched(&self.stale);
        Box::pin(async move {
            sent.notify_one();
            gate.notified().await;
            ModelsFetchOutcome::NotModified(ModelsCache {
                fetched_at: Utc::now(),
                list_fetched_at: None,
                fuigo_version: None,
                auth_method: None,
                identity: None,
                origin: None,
                etag: None,
                last_modified: None,
                models: rows,
            })
        })
    }
}

#[tokio::test]
#[serial]
async fn a_forced_refresh_publishes_the_hosted_list_while_a_provider_is_waiting() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use axum::{Json, Router, routing::get};
    use tokio::sync::Notify;

    let home = tempfile::TempDir::new().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _key = EnvGuard::set("MODEL_GATEWAY_KEY", "fixture-value");
    let _switch = EnvGuard::unset("FUIGO_DISABLE_MODEL_REFRESH");
    let _keys: Vec<EnvGuard> = crate::agent::key_discovery::PROVIDERS
        .iter()
        .flat_map(|p| p.env_vars.iter().copied())
        .map(EnvGuard::unset)
        .collect();
    let requested = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let app = Router::new().route(
        "/v1/models",
        get({
            let (requested, release) = (requested.clone(), release.clone());
            move || {
                let (requested, release) = (requested.clone(), release.clone());
                async move {
                    requested.notify_one();
                    release.notified().await;
                    Json(serde_json::json!({"data": [{"id": "listed"}]}))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cfg = config_from_toml(&format!(
        "[model_providers.gateway]\nbase_url = \"http://{addr}/v1\"\nenv_key = \"MODEL_GATEWAY_KEY\"\n"
    ));
    let mgr = cold_manager(
        cfg,
        Arc::new(GatedRevalidate {
            calls: std::sync::atomic::AtomicUsize::new(0),
            full: vec![vec!["hosted-model"]],
            stale: Vec::new(),
            sent: Arc::new(Notify::new()),
            gate: Arc::new(Notify::new()),
        }),
    );
    let mut reloads = mgr.subscribe_catalog_reload();
    let (refreshed, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(mgr.refresh_catalog(CatalogRefresh::Force), async {
            requested.notified().await;
            while !mgr.names_model("hosted-model") {
                reloads.changed().await.unwrap();
            }
            assert!(!mgr.names_model("gateway/listed"));
            release.notify_one();
        })
    })
    .await
    .expect("the hosted list should arrive before the provider answers");
    assert!(refreshed);
    assert!(mgr.names_model("gateway/listed"));
    assert!(mgr.names_model("hosted-model"));
}

/// A revalidate that validated catalog v1 is answered 304 only after a concurrent `force` installed v2. The
/// 304 vouches for v1, which is no longer current, so it neither reapplies v1 nor renews anything: v2 stays.
#[tokio::test]
#[serial]
async fn r101_a_stale_304_never_reapplies_an_older_catalog_over_a_force() {
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let (sent, gate) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        config::Config::default(),
    )
    .endpoint(Arc::new(GatedRevalidate {
        calls: std::sync::atomic::AtomicUsize::new(0),
        full: vec![vec!["r101-a", "r101-b"], vec!["r101-a", "r101-b", "r101-c"]],
        stale: vec!["r101-a", "r101-b"],
        sent: sent.clone(),
        gate: gate.clone(),
    }))
    .cache(ModelsCacheManager::at(
        tmp.path().join(MODELS_CACHE_FILE),
        CACHE_TTL,
    ))
    .build();
    mgr.fetch_and_apply_inner(true).await;
    assert!(
        mgr.models().contains_key("r101-a") && !mgr.models().contains_key("r101-c"),
        "v1 applied"
    );

    mgr.refresh_catalog(CatalogRefresh::Revalidate).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), sent.notified())
        .await
        .expect("the conditional request is sent");
    mgr.refresh_catalog(CatalogRefresh::Force).await;
    assert!(
        mgr.models().contains_key("r101-c"),
        "the force installed v2"
    );
    gate.notify_one();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while mgr.inner.refresh_in_flight.load(Ordering::Acquire) {
        assert!(
            std::time::Instant::now() < deadline,
            "the revalidate never finished"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        mgr.models().contains_key("r101-c"),
        "a 304 for an older catalog revision must not reapply it over the newer one"
    );
}

/// `/models` (`refresh: "force"`) also lists the user's own provider entries, so a provider whose
/// credential is a command `auth` helper appears once that explicit refresh has run its helper. The startup refresh
/// still never runs it (`r101_a_command_auth_helper_runs_lazily_not_at_startup`).
#[tokio::test]
#[serial]
async fn r104_models_force_lists_a_command_auth_provider() {
    use std::io::{Read, Write};
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::TempDir::new().unwrap();
    let _env = [
        fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path()),
        fuigo_test_support::EnvGuard::unset("FUIGO_DISABLE_MODEL_REFRESH"),
    ];
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut c) = conn else { continue };
            let mut buf = [0u8; 8192];
            let _ = c.read(&mut buf);
            let body = r#"{"data":[{"id":"r104-listed"}]}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = c.write_all(reply.as_bytes());
        }
    });
    let helper = crate::auth::AuthProviderConfig {
        command: "printf tok-r104-0123456789".to_owned(),
        token_ttl_secs: Some(3600),
        ..Default::default()
    };
    let mut cfg = config::Config::default();
    cfg.model_providers.insert(
        "r104-cmd".to_owned(),
        crate::agent::model_providers::ModelProviderConfig {
            base_url: Some(format!("http://127.0.0.1:{port}/v1")),
            auth: Some(helper.clone()),
            ..Default::default()
        },
    );
    cfg.auth_providers.insert(
        crate::agent::model_providers::model_provider_auth_name("r104-cmd"),
        helper,
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let auth_manager = Arc::new(AuthManager::new(tmp.path(), FuigoComConfig::default()));
    let mgr = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager,
        cfg,
    )
    .endpoint(Arc::new(GatedRevalidate {
        calls: std::sync::atomic::AtomicUsize::new(0),
        full: vec![vec!["r104-a"]],
        stale: vec!["r104-a"],
        sent: Arc::new(tokio::sync::Notify::new()),
        gate: Arc::new(tokio::sync::Notify::new()),
    }))
    .cache(ModelsCacheManager::at(
        tmp.path().join(MODELS_CACHE_FILE),
        CACHE_TTL,
    ))
    .build();
    assert!(!mgr.models().contains_key("r104-cmd/r104-listed"));

    mgr.refresh_catalog(CatalogRefresh::Force).await;
    assert!(
        mgr.models().contains_key("r104-cmd/r104-listed"),
        "a forced refresh lists the command-auth provider; keys: {:?}",
        mgr.models().keys().collect::<Vec<_>>()
    );
}

/// A reload that is refused leaves `[models] prompt_cache_key` as it was; an accepted one and the start apply it.
/// The option is process-wide, hence a process of its own.
#[test]
fn a_refused_reload_does_not_change_the_prompt_cache_key_option() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_sampler::client::chat_prompt_cache_key;
    let mgr = test_manager();
    let prefetched = make_prefetched(&["grok-3", "grok-4"]);
    mgr.apply_refresh_result(&config::Config::default(), Some(prefetched), None);
    assert!(mgr.has_fetched_real_catalog());
    let with_option = config_from_toml("models.prompt_cache_key = true");

    mgr.apply_config(config_from_toml(
        r#"models = { prompt_cache_key = true, allowed_models = ["no-such-model"] }"#,
    ));
    assert!(!chat_prompt_cache_key(), "refused");
    mgr.apply_config(with_option.clone());
    assert!(chat_prompt_cache_key(), "accepted");
    mgr.apply_config(config::Config::default());
    assert!(!chat_prompt_cache_key(), "switched off again");

    let home = tempfile::tempdir().unwrap();
    let auth = Arc::new(AuthManager::new(home.path(), FuigoComConfig::default()));
    ModelsManager::from_config(&with_option, None, auth, None).unwrap();
    assert!(chat_prompt_cache_key(), "start");
}

#[test]
fn failover_to_a_shared_wire_name_returns_the_catalog_key_it_checked() {
    let models = ModelsManager::default();
    let mut cfg = config::Config::default();
    cfg.limits.failover_model = Some("shared".into());
    let template = config::default_model_entries(&cfg.endpoints)
        .into_values()
        .next()
        .unwrap();
    models.apply_config(cfg);
    for (key, base) in [
        ("alias-a", "https://a.invalid"),
        ("alias-b", "https://b.invalid"),
    ] {
        let mut entry = template.clone();
        entry.info.model = "shared".into();
        entry.info.base_url = base.into();
        entry.info.hidden = false;
        entry.info.user_selectable = true;
        entry.info.supported_in_api = true;
        entry.api_base_url = None;
        models.insert_test_entry(key, entry);
    }
    let provider_a = models.catalog_provider("alias-a").unwrap();
    let target = models
        .failover_model("other", &provider_a)
        .expect("a different endpoint is eligible");
    assert_eq!(target, "alias-b");
    // The child resolves the returned id to the same row the eligibility check used.
    let catalog = models.catalog_entry(&target).unwrap();
    let child = config::find_model_by_id(&models.inner.catalog.read().models, &target)
        .unwrap()
        .clone();
    assert_eq!(child.info.base_url, catalog.info.base_url);
    assert_eq!(child.info.base_url, "https://b.invalid");
}

#[test]
fn a_new_session_started_on_a_bare_id_saves_the_key_of_the_row_it_runs_on() {
    let mut models = IndexMap::new();
    models.insert(
        "chatgpt/gpt-6.2-astra".to_string(),
        make_model_entry("gpt-6.2-astra"),
    );
    models.insert(
        "openai-key/gpt-6.2-astra".to_string(),
        make_model_entry("gpt-6.2-astra"),
    );
    let key = |id: &str, variant: bool| {
        session_start_key(&models, &acp::ModelId::new(id), variant)
            .0
            .to_string()
    };
    // The sampling config is built from the last row that sends the id; that row is the one to save.
    assert_eq!(key("gpt-6.2-astra", false), "openai-key/gpt-6.2-astra");
    // A key, an effort variant's id and an id the catalog does not know are saved as given.
    assert_eq!(key("chatgpt/gpt-6.2-astra", false), "chatgpt/gpt-6.2-astra");
    assert_eq!(key("gpt-6.2-astra-high", true), "gpt-6.2-astra-high");
    assert_eq!(key("not-listed", false), "not-listed");
}
