//! W-CLI-06: `fuigo/models/list` takes an optional `{"refresh": "force" | "revalidate"}`.
use super::*;
use crate::agent::config::{self, EndpointsConfig, ModelEntry};
use crate::agent::models::{
    CACHE_TTL, CacheAuthMethod, MODELS_CACHE_FILE, ModelFetchAuth, ModelsCacheManager,
    ModelsEndpoint, ModelsFetchFuture, ModelsManagerBuilder,
};
use crate::auth::{AuthManager, FuigoAuth, FuigoComConfig};
use indexmap::IndexMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A `/v1/models` that counts its calls and lists one model the bundled catalog lacks.
struct CountingEndpoint(Arc<AtomicUsize>);

impl ModelsEndpoint for CountingEndpoint {
    fn fetch_models(
        &self,
        _endpoints: config::EndpointsConfig,
        _auth: Option<FuigoAuth>,
        _fetch_auth: ModelFetchAuth,
    ) -> ModelsFetchFuture {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            let mut entry = ModelEntry::fallback("fresh-model", &EndpointsConfig::default());
            entry.info.user_selectable = true;
            Some(IndexMap::from([("fresh-model".to_string(), entry)]))
        })
    }
}

/// An agent over [`CountingEndpoint`] whose disk cache holds a catalog fetched just now (well inside the TTL).
fn agent_with_fresh_cache(
    dir: &std::path::Path,
) -> (
    crate::agent::mvp_agent::MvpAgentHandle,
    Arc<AtomicUsize>,
    std::path::PathBuf,
) {
    let calls = Arc::new(AtomicUsize::new(0));
    let cache_path = dir.join(MODELS_CACHE_FILE);
    ModelsCacheManager::at(cache_path.clone(), CACHE_TTL).persist(
        &IndexMap::new(),
        Some("etag-1"),
        "identity",
        CacheAuthMethod::Session,
        "origin",
    );
    assert!(cache_path.exists());
    let auth_manager = Arc::new(AuthManager::new(dir, FuigoComConfig::default()));
    let cfg = config::Config::default();
    let manager = ModelsManagerBuilder::new(
        None,
        IndexMap::new(),
        acp::ModelId::new("default"),
        auth_manager.clone(),
        cfg.clone(),
    )
    .endpoint(Arc::new(CountingEndpoint(calls.clone())))
    .cache(ModelsCacheManager::at(cache_path.clone(), CACHE_TTL))
    .build();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = fuigo_acp_lib::AcpAgentGatewaySender::new(tx);
    let agent = MvpAgent::with_models(gateway, &cfg, auth_manager, manager);
    (agent, calls, cache_path)
}

fn list_request(params: serde_json::Value) -> acp::ExtRequest {
    acp::ExtRequest::new(
        "fuigo/models/list",
        serde_json::value::to_raw_value(&params).unwrap().into(),
    )
}

#[tokio::test]
async fn models_list_refresh_force_bypasses_ttl() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, calls, cache_path) = agent_with_fresh_cache(dir.path());
    handle(
        &agent,
        &list_request(serde_json::json!({ "refresh": "force" })),
    )
    .await
    .expect("the list answers");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "`force` fetches although the cached catalog is still fresh"
    );
    assert!(
        !cache_path.exists(),
        "`force` drops the fresh disk catalog, so the real fetch cannot be answered from it"
    );
    assert!(
        agent.models_manager.models().contains_key("fresh-model"),
        "the answer carries the fetched catalog"
    );
}

#[tokio::test]
async fn models_list_without_args_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, calls, cache_path) = agent_with_fresh_cache(dir.path());
    for params in [
        serde_json::json!({}),
        serde_json::Value::Null,
        serde_json::json!({ "refresh": "sometimes" }),
    ] {
        handle(&agent, &list_request(params))
            .await
            .expect("the list answers");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no `refresh`: the list is served as before, with no fetch"
    );
    assert!(cache_path.exists(), "and the disk catalog is kept");
}

#[tokio::test]
async fn models_list_refresh_revalidate_fetches_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let (agent, calls, _cache_path) = agent_with_fresh_cache(dir.path());
    handle(
        &agent,
        &list_request(serde_json::json!({ "refresh": "revalidate" })),
    )
    .await
    .expect("the list answers at once");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !agent.models_manager.models().contains_key("fresh-model") {
        assert!(
            std::time::Instant::now() < deadline,
            "`revalidate` refetches in the background and applies the result"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// R-221 (3): a forced refresh that names a provider runs that provider's credential helper, once, and no other's, and
/// leaves the Flux catalog alone.
#[tokio::test]
async fn a_forced_refresh_runs_only_the_named_providers_helper() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let _env = [
        fuigo_test_support::EnvGuard::set("FUIGO_HOME", dir.path()),
        fuigo_test_support::EnvGuard::unset("FUIGO_DISABLE_MODEL_REFRESH"),
    ];
    let (agent, calls, _cache_path) = agent_with_fresh_cache(dir.path());
    let mut cfg = agent.cfg.borrow().clone();
    for id in ["named", "other"] {
        let helper = crate::auth::AuthProviderConfig {
            command: format!(
                "printf x >> '{}'; printf tok-r221-0123456789",
                dir.path().join(id).display()
            ),
            token_ttl_secs: Some(3600),
            ..Default::default()
        };
        cfg.model_providers.insert(
            id.to_owned(),
            crate::agent::model_providers::ModelProviderConfig {
                // Nothing listens here: what is counted is the helper's run.
                base_url: Some("http://127.0.0.1:9/v1".to_owned()),
                auth: Some(helper.clone()),
                ..Default::default()
            },
        );
        cfg.auth_providers.insert(
            crate::agent::model_providers::model_provider_auth_name(id),
            helper,
        );
    }
    *agent.cfg.borrow_mut() = cfg.clone();
    agent.models_manager.apply_config(cfg);
    handle(
        &agent,
        &list_request(serde_json::json!({ "refresh": "force", "provider": "named" })),
    )
    .await
    .expect("the list answers");
    let runs = |id: &str| std::fs::read_to_string(dir.path().join(id)).unwrap_or_default();
    assert_eq!(runs("named"), "x", "the named provider's helper ran once");
    assert_eq!(runs("other"), "", "no other helper ran");
    handle(
        &agent,
        &list_request(serde_json::json!({ "refresh": "force", "provider": "nobody" })),
    )
    .await
    .expect("the list answers");
    assert_eq!(runs("named"), "x", "an unknown provider forces nothing");
    assert_eq!(runs("other"), "", "an unknown provider forces nothing");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the Flux catalog was not refetched"
    );
}

#[allow(
    clippy::disallowed_methods,
    reason = "test-owned config in a temporary FUIGO_HOME"
)]
#[tokio::test]
async fn r340_offline_force_reports_failure_with_current_list() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let _home = fuigo_test_support::EnvGuard::set("FUIGO_HOME", dir.path());
    std::fs::write(
        dir.path().join("config.toml"),
        "[features]\nremote_fetch = false\n",
    )
    .unwrap();
    let (agent, calls, _) = agent_with_fresh_cache(dir.path());
    let response = handle(
        &agent,
        &list_request(serde_json::json!({"refresh":"force"})),
    )
    .await
    .unwrap();
    let reply: ExtMethodResult<acp::SessionModelState> =
        serde_json::from_str(response.0.get()).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(reply.result.is_some());
    assert!(reply.error.is_some(), "a cached answer is not a refresh");
}
