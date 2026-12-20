use super::*;
use crate::remote::ModelSource;
use crate::remote::model_source::oai::{Fetched, OaiModelSource};

// ── Fetch ───────────────────────────────────────────────────────────────────

pub(crate) fn build_prefetched_map(
    models: Vec<config::ModelEntryConfig>,
    api_base_url_override: Option<String>,
) -> IndexMap<String, ModelEntry> {
    let mut map: IndexMap<String, ModelEntry> = IndexMap::with_capacity(models.len());
    for m in models {
        let key = m.id.clone().unwrap_or_else(|| m.model.clone());
        let info = config::ModelInfo::from_config(&m);
        let entry = ModelEntry {
            info,
            api_key: None,
            env_key: None,
            auth_provider: None,
            api_base_url: m.api_base_url.clone().or(api_base_url_override.clone()),
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
        };
        map.insert(key, entry);
    }
    map
}

/// Fetch remote models. Checks disk cache first; persists after fetch.
pub(crate) fn prefetch_models_blocking(
    endpoints: &config::EndpointsConfig,
    auth: Option<&FuigoAuth>,
    fetch_auth: ModelFetchAuth,
) -> Option<IndexMap<String, ModelEntry>> {
    prefetch_models_blocking_gated(
        endpoints,
        auth,
        fetch_auth,
        crate::util::config::resolve_remote_fetch_enabled(),
    )
}

/// [`prefetch_models_blocking`], but a 401 is told apart from other failures.
pub(crate) fn prefetch_models_outcome_blocking(
    endpoints: &config::EndpointsConfig,
    auth: Option<&FuigoAuth>,
    fetch_auth: ModelFetchAuth,
) -> ModelsFetchOutcome {
    models_outcome_blocking(endpoints, auth, fetch_auth, false)
}

/// [`prefetch_models_outcome_blocking`] for `revalidate`: the cached catalog, whatever its age, is checked with a
/// conditional GET; a 304 is `NotModified`.
pub(crate) fn revalidate_models_outcome_blocking(
    endpoints: &config::EndpointsConfig,
    auth: Option<&FuigoAuth>,
    fetch_auth: ModelFetchAuth,
) -> ModelsFetchOutcome {
    models_outcome_blocking(endpoints, auth, fetch_auth, true)
}

fn models_outcome_blocking(
    endpoints: &config::EndpointsConfig,
    auth: Option<&FuigoAuth>,
    fetch_auth: ModelFetchAuth,
    revalidate: bool,
) -> ModelsFetchOutcome {
    let prefetch = fetch_models_uncommitted(
        endpoints,
        auth,
        fetch_auth,
        crate::util::config::resolve_remote_fetch_enabled(),
        revalidate,
    );
    match prefetch {
        ModelsPrefetch::Rejected => ModelsFetchOutcome::AuthRejected,
        ModelsPrefetch::Cached(models) => ModelsFetchOutcome::Cached(models),
        ModelsPrefetch::NotModified(models) => ModelsFetchOutcome::NotModified(models),
        other => match other.commit() {
            Some(models) => ModelsFetchOutcome::Fetched(models),
            None => ModelsFetchOutcome::Unavailable,
        },
    }
}

/// Outcome of the startup settings request. `Skipped` (no session auth) is a healthy
/// no-auth boot, not a degraded start; only `Failed` counts as an attempted fetch that
/// yielded nothing.
pub(in crate::agent::models) enum SettingsPrefetch {
    Fetched(Box<crate::util::config::RemoteSettings>),
    Failed,
    Skipped,
}

/// Fetch models + settings without touching disk; the cache write is returned
/// for the caller to commit.
fn prefetch_uncommitted(
    endpoints: &config::EndpointsConfig,
    auth: Option<&FuigoAuth>,
    fetch_auth: ModelFetchAuth,
) -> (ModelsPrefetch, SettingsPrefetch, Option<SettingsCacheWrite>) {
    // Resolved once so both fetches see the same policy.
    let remote_fetch_enabled = crate::util::config::resolve_remote_fetch_enabled();
    let models = {
        let _timer = crate::instrumentation_timer!("startup.early_models_fetch");
        fetch_models_uncommitted(endpoints, auth, fetch_auth, remote_fetch_enabled, false)
    };
    let (settings, settings_write) = match auth {
        Some(auth) if remote_fetch_enabled => {
            let origin = endpoints.proxy_url();
            let alpha_test_key = endpoints.alpha_test_key.as_deref();
            let (settings, settings_write) =
                SettingsCacheManager::new().load_or_fetch(auth, &origin, alpha_test_key, || {
                    let _timer = crate::instrumentation_timer!("startup.early_settings_fetch");
                    crate::remote::fetch_settings_blocking(&origin, auth, alpha_test_key)
                        .into_option()
                });
            let settings = match settings {
                Some(settings) => SettingsPrefetch::Fetched(Box::new(settings)),
                None => SettingsPrefetch::Failed,
            };
            (settings, settings_write)
        }
        _ => (SettingsPrefetch::Skipped, None),
    };
    (models, settings, settings_write)
}

fn prefetch_models_blocking_gated(
    endpoints: &config::EndpointsConfig,
    auth: Option<&FuigoAuth>,
    fetch_auth: ModelFetchAuth,
    remote_fetch_enabled: bool,
) -> Option<IndexMap<String, ModelEntry>> {
    fetch_models_uncommitted(endpoints, auth, fetch_auth, remote_fetch_enabled, false).commit()
}

/// A models fetch not yet written to the disk cache; the commit point decides
/// whether any state lands.
pub(in crate::agent::models) enum ModelsPrefetch {
    Cached(IndexMap<String, ModelEntry>),
    /// A conditional GET answered 304: the cached catalog still holds.
    NotModified(IndexMap<String, ModelEntry>),
    Fetched(ModelsCacheWrite),
    /// The server answered 401.
    Rejected,
    Unavailable,
}

impl ModelsPrefetch {
    fn commit(self) -> Option<IndexMap<String, ModelEntry>> {
        match self {
            Self::Cached(models) | Self::NotModified(models) => Some(models),
            Self::Fetched(write) => Some(write.commit()),
            Self::Unavailable | Self::Rejected => None,
        }
    }

    pub(in crate::agent::models) fn into_deferred_write(self) -> Option<ModelsCacheWrite> {
        match self {
            Self::Fetched(write) => Some(write),
            Self::Cached(_) | Self::NotModified(_) | Self::Unavailable | Self::Rejected => None,
        }
    }
}

pub(in crate::agent::models) struct ModelsCacheWrite {
    models: IndexMap<String, ModelEntry>,
    etag: Option<String>,
    last_modified: Option<String>,
    identity: String,
    auth_method: CacheAuthMethod,
    origin: String,
}

impl ModelsCacheWrite {
    pub(in crate::agent::models) fn commit(self) -> IndexMap<String, ModelEntry> {
        ModelsCacheManager::new().persist_validated(
            &self.models,
            (self.etag.as_deref(), self.last_modified.as_deref()),
            &self.identity,
            self.auth_method,
            &self.origin,
        );
        self.models
    }
}

fn fetch_models_uncommitted(
    endpoints: &config::EndpointsConfig,
    auth: Option<&FuigoAuth>,
    fetch_auth: ModelFetchAuth,
    remote_fetch_enabled: bool,
    revalidate: bool,
) -> ModelsPrefetch {
    let cache_auth = fetch_auth.cache_auth_method();
    let source = OaiModelSource::new(endpoints, fetch_auth);
    let cache_origin = source.cache_origin();
    let identity = models_cache_identity(auth, endpoints);

    let cache = ModelsCacheManager::new();
    // `revalidate` asks the server whether the cached catalog, fresh or not, still holds (W-CLI-26).
    let revalidating = if revalidate {
        cache.load_matching(&identity, &cache_auth, &cache_origin)
    } else {
        if let Some(cached) = cache.load_fresh(&identity, &cache_auth, &cache_origin) {
            return ModelsPrefetch::Cached(cached.models);
        }
        None
    };
    let source = match &revalidating {
        Some(cached) => source.with_validators(cached.etag.clone(), cached.last_modified.clone()),
        None => source,
    };

    if !remote_fetch_enabled {
        tracing::info!("models fetch skipped: remote_fetch disabled");
        return ModelsPrefetch::Unavailable;
    }

    let _timer = crate::instrumentation_timer!("startup.fetch_models_blocking");
    // The one gate for every `GET /v1/models` (startup prefetch, catalog ladder, refresh watcher, etag refresh, login):
    // serialised in this process so two racing paths cannot both send before the first 401 is recorded, and shared with
    // every other process through the on-disk memory.
    static ONE_FETCH_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE_FETCH_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let memory = crate::auth::api_key_route_memory::RouteMemory::models_location();
    let env_key = crate::agent::auth_method::read_fuigo_api_key_env().ok();
    let credential: Vec<&str> = env_key
        .as_deref()
        .into_iter()
        .chain(auth.map(|a| a.key.as_str()))
        .collect();
    let url = source.cache_origin();
    if let Some(m) = &memory
        && let Some(wait) = m.models_wait(
            &url,
            &credential,
            crate::auth::api_key_route_memory::unix_now(),
        )
    {
        tracing::debug!(
            wait_secs = wait,
            "models fetch skipped: this credential was rejected recently"
        );
        return ModelsPrefetch::Rejected;
    }
    let fetched = source.fetch_conditional(auth);
    if let Some(m) = &memory {
        let now = crate::auth::api_key_route_memory::unix_now();
        match &fetched {
            Ok(_) => m.clear_models_401(&url, &credential, now),
            Err(crate::remote::client::BackendError::RequestFailed { status: 401, .. }) => {
                m.note_models_401(&url, &credential, now)
            }
            Err(_) => {}
        }
    }
    match fetched {
        Ok(Fetched::NotModified) => match revalidating {
            Some(cached) => ModelsPrefetch::NotModified(cached.models),
            None => {
                tracing::warn!("Models endpoint answered 304 to an unconditional request");
                ModelsPrefetch::Unavailable
            }
        },
        Ok(Fetched::Models {
            result: FetchModelsResult { models, etag },
            last_modified,
        }) if !models.is_empty() => {
            let api_base_url_override = match fetch_auth {
                ModelFetchAuth::ApiKey => Some(endpoints.fuigo_api_base_url.clone()),
                _ => None,
            };
            let map = build_prefetched_map(models, api_base_url_override);

            tracing::info!(count = map.len(), etag = ?etag, "Prefetched models");
            ModelsPrefetch::Fetched(ModelsCacheWrite {
                models: map,
                etag,
                last_modified,
                identity,
                auth_method: cache_auth,
                origin: cache_origin,
            })
        }
        Ok(Fetched::Models { .. }) => {
            tracing::warn!("Models endpoint returned empty list");
            ModelsPrefetch::Unavailable
        }
        Err(crate::remote::client::BackendError::RequestFailed { status: 401, .. }) => {
            tracing::warn!("Failed to fetch models: the credential was rejected (401)");
            ModelsPrefetch::Rejected
        }
        Err(e) => {
            tracing::warn!("Failed to fetch models: {:?}", e);
            ModelsPrefetch::Unavailable
        }
    }
}

pub(crate) struct PrefetchEnv {
    pub(crate) auth: Option<FuigoAuth>,
    pub(crate) endpoints: config::EndpointsConfig,
    pub(crate) model_fetch_auth: ModelFetchAuth,
}

/// Resolves startup endpoints from the effective config rather than env vars alone, so the prefetch cannot leak the bearer to api.x.ai.
pub(in crate::agent::models) fn resolve_startup_endpoints() -> config::EndpointsConfig {
    let mut endpoints = config::EndpointsConfig::from_effective_config();
    if endpoints.deployment_key.is_none() {
        endpoints.deployment_key = crate::managed_config::resolve_deployment_key();
    }
    endpoints
}

/// Decides whether the startup prefetch runs; takes auth and endpoints as parameters so tests skip the config loading.
pub(crate) fn resolve_prefetch_env_from_parts(
    auth: Option<FuigoAuth>,
    endpoints: config::EndpointsConfig,
    remote_fetch_enabled: bool,
) -> Option<PrefetchEnv> {
    if !remote_fetch_enabled {
        tracing::info!("startup model/settings prefetch skipped: remote_fetch disabled");
        return None;
    }

    let model_fetch_auth = ModelFetchAuth::resolve(&endpoints, auth.is_some());

    if auth.is_none()
        && !endpoints.has_custom_endpoint()
        && model_fetch_auth == ModelFetchAuth::Session
    {
        return None;
    }

    Some(PrefetchEnv {
        auth,
        endpoints,
        model_fetch_auth,
    })
}

/// Never touches managed config: the refresh supervisor owns syncing, so a
/// live server cannot heal a tampered policy ahead of the fail-closed gate.
pub(in crate::agent::models) fn prefetch_env(auth: Option<FuigoAuth>) -> Option<PrefetchEnv> {
    let _timer = crate::instrumentation_timer!("startup.early_prefetch_launch");
    resolve_prefetch_env_from_parts(
        auth,
        resolve_startup_endpoints(),
        crate::util::config::resolve_remote_fetch_enabled(),
    )
}

pub(in crate::agent::models) fn resolve_disk_auth(
    fuigo_com_config: Option<FuigoComConfig>,
) -> Option<FuigoAuth> {
    let fuigo_home = crate::util::fuigo_home::fuigo_home();
    AuthManager::new(&fuigo_home, fuigo_com_config.unwrap_or_default()).current()
}

pub(in crate::agent::models) fn run_prefetch(
    env: PrefetchEnv,
) -> (ModelsPrefetch, SettingsPrefetch, Option<SettingsCacheWrite>) {
    let mut timer = crate::instrumentation_timer!("startup.early_prefetch");
    let proxy_endpoint = env.endpoints.proxy_url();
    timer.with_field("endpoint", proxy_endpoint.as_str());
    prefetch_uncommitted(&env.endpoints, env.auth.as_ref(), env.model_fetch_auth)
}

/// Why a boot proceeded without remote settings at gate time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::AsRefStr, strum::IntoStaticStr)]
pub(crate) enum DegradedStartCause {
    #[strum(serialize = "settings fetch failed")]
    FetchFailed,
    #[strum(serialize = "deadline missed")]
    DeadlineMissed,
    #[strum(serialize = "prefetch thread died")]
    ThreadDied,
}

/// A personal offline or slow-network boot is an expected path, so this is a debug-level
/// trace rather than a warning.
pub(crate) fn record_degraded_start(
    cause: DegradedStartCause,
    deadline: std::time::Duration,
    wait: std::time::Duration,
) {
    tracing::debug!(
        cause = cause.as_ref(),
        deadline_ms = deadline.as_millis() as u64,
        wait_ms = wait.as_millis() as u64,
        outcome = "settings unavailable at gate time",
        "startup proceeding without remote settings"
    );
}
