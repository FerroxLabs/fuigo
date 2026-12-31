use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::RwLock;

use agent_client_protocol as acp;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use indexmap::IndexMap;

use crate::agent::config::{self, ModelEntry, resolve_credentials, sampling_config_for_model};
use crate::auth::{AuthManager, FuigoAuth, FuigoComConfig};
use crate::remote::{FetchModelsResult, ModelSource, active_model_source};
use crate::sampling::SamplerConfig as SamplingConfig;
use fuigo_sampling_types::{ReasoningEffort, ReasoningEffortOption};
use globset::{Glob, GlobSet, GlobSetBuilder};

// ── Refresh requested by a client ───────────────────────────────────────────

/// How `fuigo/models/list` refreshes the catalog before it answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CatalogRefresh {
    /// `/models`: refetch now, whatever the cache's age, and answer with the result (W-CLI-06).
    Force,
    /// `/model` opening: refetch in the background and push the result as the usual models update (W-CLI-26).
    Revalidate,
}

impl CatalogRefresh {
    /// The request's optional `refresh`. Absent or unknown is `None`: the list is served as before.
    pub(crate) fn from_params(params: &serde_json::value::RawValue) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Params {
            refresh: Option<String>,
        }
        match serde_json::from_str::<Params>(params.get())
            .ok()?
            .refresh
            .as_deref()?
        {
            "force" => Some(Self::Force),
            "revalidate" => Some(Self::Revalidate),
            _ => None,
        }
    }
}

// ── Auth method for model fetching ──────────────────────────────────────────

/// Credential for `/v1/models` fetching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelFetchAuth {
    Session,
    ApiKey,
    Deployment,
    CustomEndpoint,
}

impl ModelFetchAuth {
    /// Precedence: custom_endpoint, then session, then API key, then deployment.
    /// The API key goes before the deployment key: the list fetch for a deployment authenticates with a login only, so
    /// without one it sends nothing and the key's list would never load.
    pub(crate) fn resolve(endpoints: &config::EndpointsConfig, has_cached_session: bool) -> Self {
        if endpoints.has_custom_endpoint() {
            Self::CustomEndpoint
        } else if crate::auth::launch_credential().is_some_and(|launch| launch.api_key.is_some()) {
            Self::ApiKey
        } else if has_cached_session {
            Self::Session
        } else if crate::agent::auth_method::has_fuigo_api_key_env() {
            Self::ApiKey
        } else if endpoints.deployment_key.is_some() {
            Self::Deployment
        } else {
            Self::Session
        }
    }

    fn cache_auth_method(&self) -> CacheAuthMethod {
        match self {
            Self::CustomEndpoint | Self::ApiKey => CacheAuthMethod::ApiKey,
            Self::Session => CacheAuthMethod::Session,
            Self::Deployment => CacheAuthMethod::Deployment,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CacheAuthMethod {
    Session,
    ApiKey,
    Deployment,
}

pub(crate) fn task_model_error_for_catalog(
    requested: &str,
    available: &IndexMap<String, ModelEntry>,
    is_session_auth: bool,
) -> Option<String> {
    let is_available = |entry: &ModelEntry| {
        entry.info.user_selectable && entry.info.visible_for_auth(is_session_auth)
    };
    if config::find_model_by_id(available, requested).is_some_and(&is_available) {
        return None;
    }

    let mut slugs = available
        .iter()
        .filter(|(_, entry)| is_available(entry))
        .map(|(slug, _)| slug.as_str())
        .collect::<Vec<_>>();
    slugs.sort_unstable();
    let guidance = if slugs.is_empty() {
        "No valid model slugs are currently available. Omit `model` to inherit the parent model."
            .to_string()
    } else {
        format!(
            "Valid model slugs: {}. Omit `model` to inherit the parent model.",
            slugs.join(", ")
        )
    };
    Some(format!("Unknown Task.model slug '{requested}'. {guidance}"))
}

#[derive(Clone)]
pub struct ModelsManager {
    inner: Arc<Inner>,
}

/// Longest wait for the first model lists: one auth refresh plus one fetch, the startup loader's own ceilings.
const FIRST_CATALOG_BUDGET: std::time::Duration =
    crate::http::STARTUP_AUTH_REFRESH_TIMEOUT.saturating_add(crate::http::STARTUP_FETCH_TIMEOUT);

/// The providers' own model lists ([`ModelsManager::spawn_provider_model_refresh`]).
#[derive(Default)]
struct ProviderLists {
    /// Initial loads and retries of a failed provider list that prompts wait for.
    loading: usize,
    loaded: bool,
    /// The providers whose last answer was a failure.
    failed: std::collections::HashSet<String>,
}

impl ProviderLists {
    fn failed_for(&self, id: &str) -> bool {
        id.split_once('/').is_some_and(|(provider, _)| {
            self.failed.contains(provider)
                || provider
                    .strip_suffix("-key")
                    .is_some_and(|p| self.failed.contains(p))
        })
    }
}

/// Progress of the first real-catalog load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatalogProgress {
    Pending,
    Failed,
    TimedOut,
    Ready,
}

/// Catalog fields written together under one lock, so readers never see a torn mix.
#[derive(Default)]
struct CatalogState {
    prefetched: Option<IndexMap<String, ModelEntry>>,
    models: IndexMap<String, ModelEntry>,
    etag: Option<String>,
    // A disk snapshot can outlive the newer rows already visible in this process.
    fetched_at: Option<DateTime<Utc>>,
    /// Gates whether the apply path reselects the default (first real catalog)
    has_fetched_real_catalog: bool,
    /// `allowed_models` matched nothing; the prompt path blocks instead.
    allowlist_excludes_all: bool,
    /// Bumped on identity change; a fetch captured before it must not apply.
    generation: u64,
    /// Bumped by every catalog apply. A revalidation vouches for the revision it validated only.
    revision: u64,
}

/// Minutes to wait before the next background `/v1/models` fetch, after the 1st, 2nd, ... consecutive 401 for the same
/// credential; the last entry repeats.
const AUTH_REJECT_BACKOFF_MINUTES: [u64; 6] = [1, 2, 4, 8, 16, 30];

/// The one note shown when the model list is refused with a 401. Fixed text: no outside value goes into it.
pub(crate) const AUTH_REJECTED_NOTICE: &str = "Fuigo could not load the model list: the API key or sign-in was rejected (401). Sign in again or check your API key. Fuigo will retry less often until then.";

/// What the last 401 on `/v1/models` taught us. Cleared by a 200 or by a different credential.
#[derive(Default)]
struct AuthRejectGate {
    /// Fingerprint (in memory only, never logged) of the credential the server rejected.
    credential: Option<u64>,
    rejections: u32,
    blocked_until: Option<tokio::time::Instant>,
}

/// Whether two catalogs hold the same rows. `ModelEntry` has no `PartialEq`; its serialized form is exact.
fn same_rows(a: &IndexMap<String, ModelEntry>, b: &IndexMap<String, ModelEntry>) -> bool {
    a.len() == b.len()
        && matches!((serde_json::to_value(a), serde_json::to_value(b)), (Ok(x), Ok(y)) if x == y)
}

/// In-memory fingerprint of the credential a fetch would use: the env key and the session token, if any.
fn credential_fingerprint(auth: Option<&FuigoAuth>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    crate::agent::auth_method::read_fuigo_api_key_env()
        .ok()
        .hash(&mut h);
    auth.map(|a| a.key.as_str()).hash(&mut h);
    h.finish()
}

struct Inner {
    catalog: RwLock<CatalogState>,
    current_model_id: RwLock<acp::ModelId>,
    current_reasoning_effort: RwLock<Option<ReasoningEffort>>,
    // ── Owned context for self-contained refresh ────────────────
    auth_manager: Arc<AuthManager>,
    cfg: RwLock<config::Config>,
    fetch_auth: RwLock<ModelFetchAuth>,
    gateway: RwLock<Option<fuigo_acp_lib::AcpAgentGatewaySender>>,
    cache: ModelsCacheManager,
    endpoint: Arc<dyn ModelsEndpoint>,
    /// Throttle for background `/v1/models` fetches after the server answered 401 ([`AuthRejectGate`]).
    auth_gate: parking_lot::Mutex<AuthRejectGate>,
    /// Fingerprint of the credential as of the last `on_auth_changed` (or construction): tells a real change of
    /// credential from an unrelated rewrite of `auth.json`. In memory only.
    credential_seen: parking_lot::Mutex<Option<u64>>,
    /// The one "sign in again" note, set when the first 401 of a rejection run lands; sessions subscribe to it.
    auth_notice: tokio::sync::watch::Sender<Option<String>>,
    /// Guard to prevent overlapping retry loops.
    retry_in_flight: AtomicBool,
    /// Single-flight for the etag-triggered background refresh (`spawn_fetch`).
    refresh_in_flight: AtomicBool,
    fetches_in_flight: AtomicUsize,
    /// Model-switch signal: a generation counter bumped when the current model id changes.
    model_switch_watch: tokio::sync::watch::Sender<u64>,
    /// P121 (K6): bumped every time the catalog's model list is replaced (a fetch applied, a config
    /// reload, a reset to the bundled catalog), so helper clients resolved against the old list are
    /// rebuilt. Not a model-id change: [`Self::model_switch_watch`] covers that.
    catalog_reload_watch: tokio::sync::watch::Sender<u64>,
    /// P132: how many times a session switched its own model. Moves the helper epoch (that session's classifier
    /// route is rebuilt lazily) without waking the catalog-reload watcher, which rebuilds EVERY session's title client.
    session_switches: std::sync::atomic::AtomicU64,
    /// Progress of the first real-catalog load, watched by bounded waits.
    catalog_progress: tokio::sync::watch::Sender<CatalogProgress>,
    provider_lists: tokio::sync::watch::Sender<ProviderLists>,
    /// Set once the user explicitly picks a model (`/model`); guards the first-catalog reselect from clobbering that choice.
    user_selected_model: AtomicBool,
}

/// Clears an in-flight flag on drop so a panicking task can't wedge future refreshes.
struct RetryInFlightGuard(Arc<Inner>);
impl Drop for RetryInFlightGuard {
    fn drop(&mut self) {
        self.0.retry_in_flight.store(false, Ordering::Release);
    }
}
struct RefreshInFlightGuard(Arc<Inner>);
impl Drop for RefreshInFlightGuard {
    fn drop(&mut self) {
        self.0.refresh_in_flight.store(false, Ordering::Release);
    }
}

/// One fetch attempt (or retry sequence), counted for bounded waiters.
/// Begin before spawning the task; beginning supersedes an earlier `Failed`.
struct FetchAttemptGuard {
    inner: Arc<Inner>,
    generation: u64,
}
impl FetchAttemptGuard {
    fn begin(inner: &Arc<Inner>) -> Self {
        // Count first: a waiter that sees `Pending` must also see the attempt.
        inner.fetches_in_flight.fetch_add(1, Ordering::AcqRel);
        inner.catalog_progress.send_if_modified(|p| {
            let supersede = matches!(*p, CatalogProgress::Failed | CatalogProgress::TimedOut);
            if supersede {
                *p = CatalogProgress::Pending;
            }
            supersede
        });
        let generation = inner.catalog.read().generation;
        Self {
            inner: inner.clone(),
            generation,
        }
    }
}
impl Drop for FetchAttemptGuard {
    fn drop(&mut self) {
        if self.inner.fetches_in_flight.fetch_sub(1, Ordering::AcqRel) > 1 {
            return;
        }
        // Last attempt out with no outcome: latch so waiters return
        // The lock makes the generation check atomic against `clear()`
        let cat = self.inner.catalog.read();
        if cat.generation != self.generation
            || self.inner.fetches_in_flight.load(Ordering::Acquire) > 0
        {
            return;
        }
        self.inner.catalog_progress.send_if_modified(|p| {
            let unresolved = *p == CatalogProgress::Pending;
            if unresolved {
                *p = CatalogProgress::Failed;
            }
            unresolved
        });
    }
}

impl Default for ModelsManager {
    fn default() -> Self {
        let fuigo_home = crate::util::fuigo_home::fuigo_home();
        let auth_manager = Arc::new(AuthManager::new(&fuigo_home, FuigoComConfig::default()));
        Self::new(
            None,
            IndexMap::new(),
            acp::ModelId::new("default"),
            auth_manager,
            config::Config::default(),
        )
    }
}

/// Builder for [`ModelsManager`]; transport and disk cache default to production (tests override them).
pub(crate) struct ModelsManagerBuilder {
    prefetched: Option<IndexMap<String, ModelEntry>>,
    models: IndexMap<String, ModelEntry>,
    current_model_id: acp::ModelId,
    auth_manager: Arc<AuthManager>,
    cfg: config::Config,
    endpoint: Arc<dyn ModelsEndpoint>,
    cache: ModelsCacheManager,
}

impl ModelsManagerBuilder {
    pub(crate) fn new(
        prefetched: Option<IndexMap<String, ModelEntry>>,
        models: IndexMap<String, ModelEntry>,
        current_model_id: acp::ModelId,
        auth_manager: Arc<AuthManager>,
        cfg: config::Config,
    ) -> Self {
        Self {
            prefetched,
            models,
            current_model_id,
            auth_manager,
            cfg,
            endpoint: Arc::new(HttpModelsEndpoint),
            cache: ModelsCacheManager::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn endpoint(mut self, endpoint: Arc<dyn ModelsEndpoint>) -> Self {
        self.endpoint = endpoint;
        self
    }

    #[cfg(test)]
    pub(crate) fn cache(mut self, cache: ModelsCacheManager) -> Self {
        self.cache = cache;
        self
    }

    pub(crate) fn build(self) -> ModelsManager {
        let fetch_auth =
            ModelFetchAuth::resolve(&self.cfg.endpoints, self.auth_manager.current().is_some());
        let current_reasoning_effort = self.cfg.models.default_reasoning_effort;
        let credential_seen =
            credential_fingerprint(self.auth_manager.current_or_expired().as_ref());
        ModelsManager {
            inner: Arc::new(Inner {
                catalog: RwLock::new(CatalogState {
                    prefetched: self.prefetched,
                    models: self.models,
                    ..Default::default()
                }),
                current_model_id: RwLock::new(self.current_model_id),
                current_reasoning_effort: RwLock::new(current_reasoning_effort),
                auth_manager: self.auth_manager,
                cfg: RwLock::new(self.cfg),
                fetch_auth: RwLock::new(fetch_auth),
                gateway: RwLock::new(None),
                cache: self.cache,
                endpoint: self.endpoint,
                auth_gate: parking_lot::Mutex::new(AuthRejectGate::default()),
                credential_seen: parking_lot::Mutex::new(Some(credential_seen)),
                auth_notice: tokio::sync::watch::channel(None).0,
                retry_in_flight: AtomicBool::new(false),
                refresh_in_flight: AtomicBool::new(false),
                fetches_in_flight: AtomicUsize::new(0),
                model_switch_watch: tokio::sync::watch::channel(0u64).0,
                catalog_reload_watch: tokio::sync::watch::channel(0u64).0,
                session_switches: std::sync::atomic::AtomicU64::new(0),
                catalog_progress: tokio::sync::watch::channel(CatalogProgress::Pending).0,
                provider_lists: tokio::sync::watch::channel(ProviderLists::default()).0,
                user_selected_model: AtomicBool::new(false),
            }),
        }
    }
}

impl ModelsManager {
    pub(crate) fn new(
        prefetched: Option<IndexMap<String, ModelEntry>>,
        models: IndexMap<String, ModelEntry>,
        current_model_id: acp::ModelId,
        auth_manager: Arc<AuthManager>,
        cfg: config::Config,
    ) -> Self {
        ModelsManagerBuilder::new(prefetched, models, current_model_id, auth_manager, cfg).build()
    }

    pub(crate) fn subscribe_model_switch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.model_switch_watch.subscribe()
    }

    /// P121 (K6): signal bumped whenever the catalog's model list is replaced.
    pub(crate) fn subscribe_catalog_reload(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.catalog_reload_watch.subscribe()
    }

    /// How many tasks watch catalog reloads (tests count the agent's watchers with it).
    #[cfg(test)]
    pub(crate) fn catalog_reload_subscribers(&self) -> usize {
        self.inner.catalog_reload_watch.receiver_count()
    }

    /// P121 (K6): how many times the catalog's model list has been replaced.
    pub(crate) fn catalog_reload_generation(&self) -> u64 {
        *self.inner.catalog_reload_watch.borrow()
    }

    /// P121 (K6): what a helper client resolved now is resolved against.
    pub(crate) fn helper_epoch(&self) -> crate::agent::helper_epoch::HelperEpoch {
        crate::agent::helper_epoch::HelperEpoch {
            model_switch: self.model_switch_generation(),
            catalog_reload: self.catalog_reload_generation(),
            session_switches: self
                .inner
                .session_switches
                .load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// P121 (K6): a session switched model. Leader mode leaves the process-wide current model alone
    /// (`model_switch_watch` does not move), so helper clients resolved lazily from the epoch are told through their
    /// own counter. It is NOT a catalog reload (P132): the caller rebuilds the switching session's title client
    /// directly, and the all-sessions rebuild stays with real reloads.
    pub(crate) fn note_session_model_switch(&self) {
        self.inner
            .session_switches
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn note_catalog_reload(&self) {
        self.inner
            .catalog_reload_watch
            .send_modify(|generation| *generation += 1);
    }

    /// Cheap snapshot of the current model-switch generation, for the laziness-check poll loop.
    pub(crate) fn model_switch_generation(&self) -> u64 {
        *self.inner.model_switch_watch.borrow()
    }

    /// Falls back to bundled default if no models available.
    pub(crate) fn from_config(
        cfg: &config::Config,
        prefetched_models: Option<IndexMap<String, ModelEntry>>,
        auth_manager: Arc<AuthManager>,
        startup: Option<Arc<ModelsCacheWrite>>,
    ) -> Result<Self, String> {
        let is_session_auth = auth_manager
            .current_or_expired()
            .is_some_and(|a| a.is_session_auth());
        let fetch_auth = ModelFetchAuth::resolve(&cfg.endpoints, auth_manager.current().is_some());
        let mut cached_etag = None;
        let mut fetched_at = None;
        let mut deferred = None;
        let prefetched_models = prefetched_models.or_else(|| {
            let identity = models_cache_identity(auth_manager.current().as_ref(), &cfg.endpoints);
            let method = fetch_auth.cache_auth_method();
            let origin = active_model_source(&cfg.endpoints, fetch_auth).cache_origin();
            let cached = if let Some(write) = startup
                && write.matches(&identity, &method, &origin)
                && crate::util::config::resolve_remote_fetch_enabled()
            {
                let rows = write.rows();
                deferred = Some(write);
                rows
            } else {
                ModelsCacheManager::new().load_fresh(&identity, &method, &origin)?
            };
            fetched_at = Some(cached.list_fetched_at());
            cached_etag = cached.etag;
            Some(cached.models)
        });
        let has_prefetched = prefetched_models.is_some();
        let catalog = resolve_model_catalog(cfg, prefetched_models.clone());

        if has_prefetched {
            validate_selectable(cfg, &catalog)?;
        } else {
            validate_fleet_pin_pre_catalog(cfg, &catalog)?;
        }

        let (current_model_key, current_model, model_source) =
            resolve_default_model(cfg, &catalog, is_session_auth);

        tracing::info!(
            model_id = %current_model.model,
            source = %model_source,
            "default model resolved"
        );

        let current_model_id = acp::ModelId::new(Arc::from(current_model_key));

        let mgr = Self::new(
            prefetched_models,
            catalog,
            current_model_id,
            auth_manager,
            cfg.clone(),
        );
        // P169: under a fleet pin the bundled catalog's verdict blocks prompts until a real catalog says otherwise.
        if effective_allowlist(cfg).is_fleet() {
            let excludes_all = allowlist_matches_nothing(cfg, &mgr.inner.catalog.read().models);
            mgr.inner.catalog.write().allowlist_excludes_all = excludes_all;
        }
        if has_prefetched {
            let mut cat = mgr.inner.catalog.write();
            cat.has_fetched_real_catalog = true;
            // With the etag, the first check renews instead of refetching.
            cat.etag = cached_etag;
            cat.fetched_at = fetched_at;
            mgr.inner
                .catalog_progress
                .send_replace(CatalogProgress::Ready);
        }
        fuigo_sampler::client::set_chat_prompt_cache_key(cfg.models.prompt_cache_key == Some(true));
        if let Some(write) = deferred {
            write.publish();
        }
        Ok(mgr)
    }

    pub(crate) fn set_gateway(&self, gateway: fuigo_acp_lib::AcpAgentGatewaySender) {
        *self.inner.gateway.write() = Some(gateway);
    }

    /// Swap config, rebuild catalog, and reselect the model.
    pub(crate) fn apply_config(&self, new_config: config::Config) {
        if let Err(e) = new_config.validate_model_filters() {
            tracing::error!(error = %e, "ignoring config reload: invalid model filters");
            return;
        }
        let prefetched = self.inner.catalog.read().prefetched.clone();
        let new_catalog = resolve_model_catalog(&new_config, prefetched);
        let has_real_catalog = self.inner.catalog.read().has_fetched_real_catalog;
        if has_real_catalog && let Err(e) = validate_selectable(&new_config, &new_catalog) {
            tracing::error!(error = %e, "ignoring config reload: allowed_models excludes all models");
            return;
        }

        let (old_preferred, old_default_is_campaign) = {
            let cfg = self.inner.cfg.read();
            (
                cfg.models.default.clone(),
                cfg.models.default_is_campaign_driven,
            )
        };
        let new_preferred = new_config.models.default.clone();
        self.choose_fetch_auth(&new_config.endpoints);
        // Only now: a refused reload must not change what requests carry
        fuigo_sampler::client::set_chat_prompt_cache_key(
            new_config.models.prompt_cache_key == Some(true),
        );
        *self.inner.cfg.write() = new_config.clone();
        {
            let mut cat = self.inner.catalog.write();
            if has_real_catalog || effective_allowlist(&new_config).is_fleet() {
                cat.allowlist_excludes_all = allowlist_matches_nothing(&new_config, &new_catalog);
            }
            cat.models = new_catalog;
        }
        self.note_catalog_reload();

        let preferred_changed = new_preferred != old_preferred && new_preferred.is_some();
        let mut campaign_defaults = std::collections::HashSet::new();
        if new_config.models.default_is_campaign_driven
            && let Some(d) = &new_preferred
        {
            campaign_defaults.insert(d.clone());
        }
        if old_default_is_campaign && let Some(d) = &old_preferred {
            campaign_defaults.insert(d.clone());
        }
        let campaign_only_flip =
            is_campaign_only_flip(&old_preferred, &new_preferred, &campaign_defaults);
        let current_still_ok = {
            let cat = self.inner.catalog.read();
            let models = &cat.models;
            let cur = self.inner.current_model_id.read();
            models
                .get(cur.0.as_ref())
                .is_some_and(|e| e.info.user_selectable)
        };
        if preferred_changed && !(campaign_only_flip && current_still_ok) {
            self.reselect_default_model(&new_config);
        } else {
            self.reselect_current_model_if_missing(&new_config);
        }

        self.notify_models_updated();
    }

    /// [`Self::apply_config`] plus an unconditional default re-resolve, for remote-settings arrival while no session exists.
    pub(crate) fn apply_config_reselecting_default(&self, new_config: config::Config) {
        self.apply_config(new_config.clone());
        self.reselect_default_model(&new_config);
        self.notify_models_updated();
    }

    // ── Accessors ───────────────────────────────────────────────────

    pub fn models(&self) -> IndexMap<String, ModelEntry> {
        self.inner.catalog.read().models.clone()
    }

    pub(crate) fn catalog_key(&self, id: &acp::ModelId) -> Option<acp::ModelId> {
        resolve_catalog_key(&self.inner.catalog.read().models, id)
    }

    /// One name without cloning the catalog, for callers on a hot path.
    pub fn display_name(&self, id: &str) -> Option<String> {
        self.inner
            .catalog
            .read()
            .models
            .get(id)
            .and_then(|entry| entry.info.name.clone())
    }

    /// Whether Flux cuts requests of `wire`: over 85% of the model's window it drops older messages and does not say so.
    /// `Some(true)` when the user set the auto-compact threshold for it.
    ///
    /// Decided from the name on the wire. `flux-auto` is not cut, and Flux's own tiers have a far larger window there than
    /// the floor we hold them at, so they count only when the user put `window` above it. `None` also where the
    /// window is a guess, because then there is no number to stay under.
    pub(crate) fn flux_trims(&self, base_url: &str, wire: &str, window: u64) -> Option<bool> {
        self.flux_trims_for_threshold(base_url, wire, window, None)
    }

    pub(crate) fn flux_trims_for_threshold(
        &self,
        base_url: &str,
        wire: &str,
        window: u64,
        user_percent: Option<bool>,
    ) -> Option<bool> {
        let at_floor = config::ROUTER_FLOORS
            .get(wire)
            .is_some_and(|floor| window <= floor.get());
        if wire == "flux-auto"
            || at_floor
            || !fuigo_extra_ca::fluxrouter::is_fluxrouter_url(base_url)
        {
            return None;
        }
        let cfg = user_percent
            .is_none()
            .then(|| self.inner.cfg.read().clone());
        let models = &self.inner.catalog.read().models;
        models.values().find(|e| {
            e.info.has_model_id(wire)
                && !e.info.window_unknown
                && config::pair_endpoint(&e.info.base_url) == config::pair_endpoint(base_url)
        })?;
        let Some(cfg) = cfg else {
            return user_percent;
        };
        let own_table = cfg.config_models.iter().any(|(key, table)| {
            let names_wire = || models.get(key).is_some_and(|e| e.info.has_model_id(wire));
            table.auto_compact_threshold_percent.is_some() && (key == wire || names_wire())
        });
        let for_all = cfg.session.auto_compact_threshold_percent.is_some()
            || std::env::var_os(crate::util::config::ENV_AUTO_COMPACT_THRESHOLD_PERCENT).is_some();
        Some(own_table || for_all)
    }

    pub fn endpoints(&self) -> config::EndpointsConfig {
        self.inner.cfg.read().endpoints.clone()
    }

    /// Does the current credential grant access to OAuth-only models?
    fn is_session_auth(&self) -> bool {
        self.inner
            .auth_manager
            .current_or_expired()
            .is_some_and(|a| a.is_session_auth())
    }

    /// ACP-visible (non-hidden) projection of the catalog.
    pub fn available(&self) -> IndexMap<acp::ModelId, acp::ModelInfo> {
        let snapshot = {
            let cat = self.inner.catalog.read();
            let models = &cat.models;
            models.clone()
        };

        let selectable: IndexMap<_, _> = snapshot
            .into_iter()
            .filter(|(_, e)| e.info.user_selectable)
            .collect();

        available_models(&selectable, self.is_session_auth())
    }

    pub(crate) fn task_model_error(&self, requested: &str) -> Option<String> {
        let is_session_auth = self.is_session_auth();
        let cat = self.inner.catalog.read();
        let models = &cat.models;
        task_model_error_for_catalog(requested, models, is_session_auth)
    }

    pub(crate) fn limits(&self) -> config::LimitsConfig {
        self.inner.cfg.read().limits.clone()
    }

    pub(crate) fn limit_provider(&self, model: &str, base_url: &str) -> String {
        if let Some(provider) = self
            .inner
            .cfg
            .read()
            .config_models
            .get(model)
            .and_then(|entry| entry.model_provider.clone())
        {
            return provider;
        }
        // Catalog entries without a named provider use the host, never URL credentials, path or query.
        if fuigo_extra_ca::fluxrouter::is_fluxrouter_url(base_url) {
            return "flux".into();
        }
        url::Url::parse(base_url)
            .ok()
            .and_then(|url| {
                url.host_str()
                    .map(|host| host.trim_end_matches('.').to_owned())
            })
            .unwrap_or_default()
    }

    pub(crate) fn catalog_provider(&self, model: &str) -> Option<String> {
        let entry = self.catalog_entry(model)?;
        let endpoint = if self.is_session_auth() {
            &entry.info.base_url
        } else {
            entry.api_base_url.as_ref().unwrap_or(&entry.info.base_url)
        };
        let provider = self.limit_provider(model, endpoint);
        (!provider.is_empty()).then_some(provider)
    }

    pub(crate) fn failover_model(&self, model: &str, provider: &str) -> Option<String> {
        let target = self.limits().failover_model?;
        if provider.is_empty() || target == model || self.task_model_error(&target).is_some() {
            return None;
        }
        // Two catalog rows can send the same wire name: hand back the one catalog key whose
        // endpoint was checked, so the switch cannot land on a different row.
        let key = self.catalog_key(&acp::ModelId::new(target))?.0.to_string();
        (self.catalog_provider(&key)? != provider).then_some(key)
    }

    pub fn current_model_id(&self) -> acp::ModelId {
        self.inner.current_model_id.read().clone()
    }

    /// [`ModelEntry::keeps_own_key`] of the catalog's `model` (an id or the name it is sent under).
    pub(crate) fn keeps_own_key(&self, model: &str) -> bool {
        crate::agent::config::find_model_by_id(&self.models(), model)
            .is_some_and(ModelEntry::keeps_own_key)
    }

    pub(crate) fn set_current_model_id(&self, id: acp::ModelId) {
        self.inner
            .user_selected_model
            .store(true, Ordering::Relaxed);
        self.set_current_model_id_internal(id);
    }

    fn set_current_model_id_internal(&self, id: acp::ModelId) {
        let changed = {
            let mut cur = self.inner.current_model_id.write();
            let changed = *cur != id;
            *cur = id;
            changed
        };
        if changed {
            self.inner
                .model_switch_watch
                .send_modify(|generation| *generation += 1);
        }
    }

    /// Per-model Layer-3 LazinessDetector config for `model_id` (disabled default when absent).
    pub(crate) fn laziness_detector_for(
        &self,
        model_id: &str,
    ) -> config::LazinessDetectorPerModelConfig {
        self.inner
            .catalog
            .read()
            .models
            .get(model_id)
            .map(|e| e.info().laziness_detector.clone())
            .unwrap_or_default()
    }

    /// The wire model and detector config the laziness classifier uses for the session's selected catalog key
    /// `None` when a fleet pin does not admit it.
    pub(crate) fn laziness_target(
        &self,
        catalog_key: &str,
    ) -> Option<(String, config::LazinessDetectorPerModelConfig)> {
        self.with_helper_catalog(|allowlist, models| {
            let wire = selected_wire_model(allowlist, models, catalog_key)?;
            let cfg = config::find_model_by_id(models, catalog_key)
                .map(|entry| entry.info().laziness_detector.clone())
                .unwrap_or_default();
            Some((wire, cfg))
        })
    }

    /// The wire model of the session's selected catalog key under the allowlist in force (see [`selected_wire_model`]).
    pub(crate) fn selected_wire_model(&self, catalog_key: &str) -> Option<String> {
        self.with_helper_catalog(|allowlist, models| {
            selected_wire_model(allowlist, models, catalog_key)
        })
    }

    #[cfg(test)]
    pub(crate) fn insert_test_entry(&self, id: impl Into<String>, entry: ModelEntry) {
        self.inner.catalog.write().models.insert(id.into(), entry);
    }

    pub(crate) fn current_reasoning_effort(&self) -> Option<ReasoningEffort> {
        *self.inner.current_reasoning_effort.read()
    }

    pub(crate) fn set_current_reasoning_effort(&self, effort: Option<ReasoningEffort>) {
        *self.inner.current_reasoning_effort.write() = effort;
    }

    /// The [`ModelEntry`] for `model_id` (catalog key or wire name), as `model_in_catalog` resolves it.
    pub(crate) fn catalog_entry(&self, model_id: &str) -> Option<ModelEntry> {
        self.with_catalog_entry(model_id, ModelEntry::clone)
    }

    /// Run `f` on the [`ModelEntry`] for `model_id` (catalog key or wire name); `None` if absent.
    fn with_catalog_entry<T>(&self, model_id: &str, f: impl FnOnce(&ModelEntry) -> T) -> Option<T> {
        let cat = self.inner.catalog.read();
        let models = &cat.models;
        let key = resolve_catalog_key(models, &acp::ModelId::new(model_id))?;
        models.get(key.0.as_ref()).map(f)
    }

    pub(crate) fn model_supports_reasoning_effort(&self, model_id: &str) -> bool {
        self.with_catalog_entry(model_id, |e| e.info().supports_reasoning_effort)
            .unwrap_or(false)
    }

    /// Looks `model_id` up in the catalog, then returns the id that model sends at this effort.
    pub(crate) fn model_for_effort(
        &self,
        model_id: &str,
        effort: ReasoningEffort,
    ) -> Option<String> {
        self.with_catalog_entry(model_id, |e| e.info().model_at(effort).to_string())
    }

    /// The window a session on `model_id` uses at `effort` when the row sends a different model per effort: that
    /// model's own window where its variant names one (capped like any pair), else the row's. `None` for a row without
    /// per-effort models or whose window the user set; `declared_only` also answers `None` for a variant without one.
    pub(crate) fn window_for_effort(
        &self,
        model_id: &str,
        effort: ReasoningEffort,
        declared_only: bool,
    ) -> Option<std::num::NonZeroU64> {
        self.with_catalog_entry(model_id, |e| {
            let info = e.info();
            if info.variants.is_empty() || info.window_user {
                return None;
            }
            match info.variants.iter().find(|v| v.effort == effort) {
                Some(v) if v.context_window.is_some() => {
                    Some(config::window_for_pair(&v.model_id, &info.base_url, v.context_window).0)
                }
                _ if declared_only => None,
                _ => Some(info.context_window),
            }
        })
        .flatten()
    }

    pub(crate) fn model_default_reasoning_effort(&self, model_id: &str) -> Option<ReasoningEffort> {
        self.with_catalog_entry(model_id, |e| e.info().reasoning_effort)
            .flatten()
    }

    /// The raw catalog `reasoning_efforts` list for `model_id` with no fallback.
    pub(crate) fn model_reasoning_efforts(&self, model_id: &str) -> Vec<ReasoningEffortOption> {
        self.with_catalog_entry(model_id, |e| e.info().reasoning_efforts.clone())
            .unwrap_or_default()
    }

    pub(crate) fn model_supports_reasoning_effort_value(
        &self,
        model_id: &str,
        effort: ReasoningEffort,
    ) -> bool {
        let options = self.model_reasoning_efforts(model_id);
        if options.is_empty() {
            return self.model_supports_reasoning_effort(model_id)
                && matches!(
                    effort,
                    ReasoningEffort::Low
                        | ReasoningEffort::Medium
                        | ReasoningEffort::High
                        | ReasoningEffort::Xhigh
                );
        }
        options.iter().any(|option| option.value == effort)
    }

    pub(crate) fn model_supports_backend_search(&self, model_id: &str) -> bool {
        self.inner
            .catalog
            .read()
            .models
            .get(model_id)
            .map(|e| e.info().supports_backend_search)
            .unwrap_or(false)
    }

    /// Resolved programmatic-tool-calling opt-in for a catalog model (entry flag or env override, gated on backend and family).
    pub(crate) fn model_programmatic_tool_calling(&self, model_id: &str) -> bool {
        self.inner
            .catalog
            .read()
            .models
            .get(model_id)
            .map(|e| crate::agent::programmatic_tools::enabled_for(e.info()))
            .unwrap_or(false)
    }

    pub(crate) fn model_compactions_remaining(
        &self,
        model_id: &str,
    ) -> Option<fuigo_sampling_types::CompactionsRemaining> {
        self.inner
            .catalog
            .read()
            .models
            .get(model_id)
            .and_then(|e| e.info().compactions_remaining)
    }

    pub(crate) fn model_compaction_at_tokens(
        &self,
        model_id: &str,
    ) -> Option<fuigo_sampling_types::CompactionAtTokens> {
        self.inner
            .catalog
            .read()
            .models
            .get(model_id)
            .and_then(|e| e.info().compaction_at_tokens)
    }

    /// Catalog opt-in to display the served-checkpoint fingerprint for this model.
    pub(crate) fn model_show_model_fingerprint(&self, model_id: &str) -> bool {
        self.with_catalog_entry(model_id, |e| e.info().show_model_fingerprint)
            .unwrap_or(false)
    }

    pub(crate) fn prompt_suggest_model_pin(&self) -> crate::config::PromptSuggestModelPin {
        self.inner.cfg.read().prompt_suggest_model_pin.clone()
    }

    /// Publishes a re-resolved config's helper-model fields (P90 F6). A settings refresh
    /// re-resolves the agent config AFTER the manager received its snapshot, and image
    /// description reads its helper from here, so the refreshed choice must reach it.
    pub(crate) fn publish_helper_models(&self, resolved: &config::Config) {
        let mut cfg = self.inner.cfg.write();
        cfg.image_description_model = resolved.image_description_model.clone();
        cfg.explicit_helper_models = resolved.explicit_helper_models.clone();
    }

    /// The image-description helper slug and how it was chosen, from one config snapshot
    /// (P90 F6). `None` when the config carries no helper slug.
    pub(crate) fn image_description_helper(
        &self,
    ) -> Option<(String, crate::agent::config::HelperModelChoice)> {
        let cfg = self.inner.cfg.read();
        let slug = cfg.image_description_model.clone()?;
        let choice = cfg.explicit_helper_models.image_description_choice(&slug);
        Some((slug, choice))
    }

    /// Run `f` on the allowlist in force for this manager's config (P169: a fleet pin binds helper sampling too).
    pub(crate) fn with_allowlist<T>(&self, f: impl FnOnce(&EffectiveAllowlist<'_>) -> T) -> T {
        let cfg = self.inner.cfg.read();
        f(&effective_allowlist(&cfg))
    }

    /// Whether a side call (title, image description, classifier, prompt suggestion) may sample `slug`:
    /// always without a fleet pin; under one, only a catalog entry the pin admits.
    pub(crate) fn helper_model_admitted(&self, slug: &str) -> bool {
        let cat = self.inner.catalog.read();
        self.with_allowlist(|allowlist| helper_model_admitted(allowlist, &cat.models, slug))
    }

    /// Run `f` on the allowlist in force and the live catalog (P169: how a side call picks its wire model).
    pub(crate) fn with_helper_catalog<T>(
        &self,
        f: impl FnOnce(&EffectiveAllowlist<'_>, &IndexMap<String, ModelEntry>) -> T,
    ) -> T {
        let cat = self.inner.catalog.read();
        self.with_allowlist(|allowlist| f(allowlist, &cat.models))
    }

    /// Whether `model_id` resolves in the current catalog, as a config key or a routing slug.
    pub(crate) fn model_in_catalog(&self, model_id: &str) -> bool {
        let cat = self.inner.catalog.read();
        let models = &cat.models;
        resolve_catalog_key(models, &acp::ModelId::new(model_id)).is_some()
    }

    /// The test's rows stand for a fetched list.
    #[cfg(test)]
    pub(crate) fn mark_real_catalog(&self) {
        self.inner.catalog.write().has_fetched_real_catalog = true;
        self.inner
            .catalog_progress
            .send_replace(CatalogProgress::Ready);
    }

    #[cfg(test)]
    fn prefetched(&self) -> Option<IndexMap<String, ModelEntry>> {
        self.inner.catalog.read().prefetched.clone()
    }

    /// Whether the catalog came from a real fetch or a fresh disk copy, not the bundled defaults (a sign-out resets it).
    pub(crate) fn has_fetched_real_catalog(&self) -> bool {
        self.inner.catalog.read().has_fetched_real_catalog
    }

    /// Wait, bounded by one auth refresh plus one fetch, for the first fetch outcome; never triggers a fetch.
    pub(crate) async fn wait_for_first_catalog(&self) -> bool {
        self.wait_for_first_catalog_inner(crate::util::config::resolve_remote_fetch_enabled())
            .await
    }

    async fn wait_for_first_catalog_inner(&self, remote_fetch_enabled: bool) -> bool {
        let mut progress = self.inner.catalog_progress.subscribe();
        match *progress.borrow() {
            CatalogProgress::Ready => return true,
            CatalogProgress::Failed | CatalogProgress::TimedOut => return false,
            CatalogProgress::Pending => {}
        }
        if !remote_fetch_enabled {
            return false;
        }
        // Signed out with a session-only endpoint: no fetch is coming.
        if *self.inner.fetch_auth.read() == ModelFetchAuth::Session
            && self.inner.auth_manager.current_or_expired().is_none()
        {
            return false;
        }
        // Attempts latch `Failed` on exit, so pending plus idle means none started.
        if self.inner.fetches_in_flight.load(Ordering::Acquire) == 0 {
            return *progress.borrow() == CatalogProgress::Ready;
        }
        matches!(
            tokio::time::timeout(
                FIRST_CATALOG_BUDGET,
                progress.wait_for(|p| *p != CatalogProgress::Pending)
            )
            .await,
            Ok(Ok(p)) if *p == CatalogProgress::Ready
        )
    }

    /// Wait until the catalog names `model_id`, or the model lists now loading (the Flux one and the provider ones)
    /// have all loaded or failed; at most [`FIRST_CATALOG_BUDGET`]. Asks for the Flux list when it never loaded and
    /// nobody is asking.
    pub(crate) async fn wait_for_model(&self, model_id: &str) {
        self.wait_for_model_inner(
            model_id,
            crate::util::config::resolve_remote_fetch_enabled(),
            false,
        )
        .await
    }

    async fn wait_for_model_inner(&self, model_id: &str, remote_fetch_enabled: bool, retry: bool) {
        let mut reloads = self.subscribe_catalog_reload();
        let mut providers = self.inner.provider_lists.subscribe();
        let retry_provider = retry && remote_fetch_enabled && {
            let lists = providers.borrow();
            lists.loading == 0 && lists.failed_for(model_id)
        };
        if retry_provider {
            self.refresh_provider_lists(true);
        }
        if !self.has_fetched_real_catalog()
            && (self.inner.fetches_in_flight.load(Ordering::Acquire) == 0
                || (retry && *self.inner.catalog_progress.borrow() != CatalogProgress::Pending))
            && self.catalog_fetch_has_credential()
        {
            self.spawn_fetch_inner(None, remote_fetch_enabled);
        }
        let listed =
            async { while !self.names_model(model_id) && reloads.changed().await.is_ok() {} };
        let settled = async {
            self.wait_for_first_catalog_inner(remote_fetch_enabled)
                .await;
            if remote_fetch_enabled {
                let _ = providers.wait_for(|lists| lists.loading == 0).await;
            }
        };
        tokio::select! {
            _ = listed => {}
            _ = tokio::time::timeout(FIRST_CATALOG_BUDGET, settled) => {}
        }
    }

    /// Whether the catalog has `id` as a model of its own, by key or by the id it sends. Another model's effort variant of
    /// that name is not it: the bundled `flux-auto` has `flux-reasoning`, which the Flux list names as a model.
    pub(crate) fn names_model(&self, id: &str) -> bool {
        catalog_names_model(&self.inner.catalog.read().models, id)
    }

    /// The model that sends `id` only at one of its efforts, and that effort. `None` when the catalog has a model of that
    /// name, or when the effort cannot be sent.
    pub(crate) fn effort_variant(&self, id: &str) -> Option<(acp::ModelId, ReasoningEffort)> {
        if self.names_model(id) || !self.effort_route_allowed(id) {
            return None;
        }
        let cat = self.inner.catalog.read();
        let key = resolve_catalog_key(&cat.models, &acp::ModelId::new(id))?;
        let info = &cat.models.get(key.0.as_ref())?.info;
        let effort = info.variants.iter().find(|v| v.model_id == id)?.effort;
        (info.supports_reasoning_effort && info.model_at(effort) == id).then_some((key, effort))
    }

    /// Whether a list that may name `id` failed to load or is still loading. A list nobody asks for (signed out, remote
    /// fetch off) does not count, and a failed provider list only for that provider's own ids.
    pub(crate) fn model_lists_incomplete(&self, id: &str) -> bool {
        self.model_lists_incomplete_inner(id, crate::util::config::resolve_remote_fetch_enabled())
    }

    fn model_lists_incomplete_inner(&self, id: &str, remote_fetch_enabled: bool) -> bool {
        if !remote_fetch_enabled {
            return false;
        }
        let flux = *self.inner.catalog_progress.borrow() != CatalogProgress::Ready;
        let lists = self.inner.provider_lists.borrow();
        (flux && self.catalog_fetch_has_credential()) || lists.loading > 0 || lists.failed_for(id)
    }

    pub(crate) fn list_timed_out(&self) -> bool {
        let progress = *self.inner.catalog_progress.borrow();
        self.inner.provider_lists.borrow().loading > 0
            || progress == CatalogProgress::TimedOut
            || (progress == CatalogProgress::Pending
                && self.inner.fetches_in_flight.load(Ordering::Acquire) > 0)
    }

    pub(crate) async fn retry_model_list(&self, id: &str) {
        self.wait_for_model_inner(
            id,
            crate::util::config::resolve_remote_fetch_enabled(),
            true,
        )
        .await;
    }

    /// The list cached for this account, however old, stands in until the next one arrives when it names `id`: nothing
    /// waits for that one. The next list is still asked for.
    pub(crate) fn adopt_cached_list(&self, id: &str) -> bool {
        if self.has_fetched_real_catalog() {
            return false;
        }
        let cfg = self.inner.cfg.read().clone();
        let cache_auth = self.inner.fetch_auth.read().cache_auth_method();
        let Some(cached) = self.inner.cache.load_matching(
            &self.cache_identity(),
            &cache_auth,
            &self.cache_origin(),
        ) else {
            return false;
        };
        let models = resolve_model_catalog(&cfg, Some(cached.models.clone()));
        if !catalog_names_model(&models, id) {
            return false;
        }
        {
            let mut cat = self.inner.catalog.write();
            if cat.has_fetched_real_catalog || cat.fetched_at > Some(cached.list_fetched_at()) {
                return false;
            }
            cat.fetched_at = Some(cached.list_fetched_at());
            cat.prefetched = Some(cached.models);
            cat.models = models;
        }
        self.note_catalog_reload();
        if !self.inner.user_selected_model.load(Ordering::Relaxed) {
            self.reselect_default_model(&cfg);
        }
        true
    }

    /// Whether `resolve_default_model` passed over this model because the login is not offered it. `-m` is an order, not a
    /// default. A hidden model is offered: only the menu leaves it out.
    pub(crate) fn default_not_offered(&self, model: &ModelEntry) -> bool {
        !model.info.supported_in_api
            && !self.is_session_auth()
            && self.inner.cfg.read().default_model_override.is_none()
    }

    // ── Mutations ───────────────────────────────────────────────────

    fn rebuild(&self, cfg: &config::Config, prefetched: Option<IndexMap<String, ModelEntry>>) {
        self.inner.catalog.write().models = resolve_model_catalog(cfg, prefetched);
        self.note_catalog_reload();
    }

    /// Reset to this identity's bundled catalog and reselect a valid default.
    fn rebuild_bundled(&self, cfg: &config::Config) {
        self.rebuild(cfg, None);
        self.reselect_current_model_if_missing(cfg);
    }

    /// `fuigo/models/list` with a `refresh` (W-CLI-06, W-CLI-26). `force` drops the disk catalog first, since a fetch
    /// is otherwise answered from it for the whole TTL, which is the staleness a refresh exists to skip. `revalidate`
    /// keeps it and sends its validators in the background: a 304 renews its TTL and keeps its rows. With
    /// `remote_fetch` off the catalog is not fetched and the cache is kept. The 401 throttle and the identity fence still apply.
    /// Both also refresh the user's own `[model_providers.*]` lists, as at startup: `force` lists them now and
    /// may run a command `auth` helper, `revalidate` uses only a token one already minted.
    /// Returns whether any forced list was refreshed, or a background refresh was requested.
    pub(crate) async fn refresh_catalog(&self, refresh: CatalogRefresh) -> bool {
        let remote = crate::util::config::resolve_remote_fetch_enabled();
        match refresh {
            CatalogRefresh::Force => {
                if remote {
                    self.inner.cache.invalidate();
                }
                let (fetched, providers_refreshed) = tokio::join!(
                    async {
                        let fetched = remote && self.fetch_and_apply().await;
                        self.notify_models_updated();
                        fetched
                    },
                    self.load_provider_lists(true),
                );
                fetched || providers_refreshed
            }
            CatalogRefresh::Revalidate => {
                self.spawn_provider_model_refresh();
                if remote {
                    self.spawn_refresh(None, true, true);
                }
                true
            }
        }
    }

    pub(crate) async fn refresh_if_new_etag(&self, etag: String) {
        let same_etag = {
            let cat = self.inner.catalog.read();
            cat.etag.as_deref() == Some(etag.as_str())
        };
        if same_etag {
            self.spawn_cache_renewal();
            return;
        }
        tracing::info!(etag = %etag, "models etag changed, refreshing");
        self.spawn_fetch(Some(etag));
    }

    /// An interactive sign-in (or an installed runtime key) just succeeded: forget every remembered model-list
    /// rejection, in memory and on disk, so the next fetch happens at once. (An auth command merely returning a
    /// string is not a sign-in and does not call this.)
    pub(crate) fn note_successful_sign_in(&self) {
        *self.inner.auth_gate.lock() = AuthRejectGate::default();
        if let Some(m) = crate::auth::api_key_route_memory::RouteMemory::models_location() {
            m.clear_all_models_401(crate::auth::api_key_route_memory::unix_now());
        }
    }

    /// Choose and remember how the list is fetched now. An expired sign-in counts only once it is refreshed: until then
    /// a key beside it is what works. With no key the answer is the sign-in either way.
    fn choose_fetch_auth(&self, endpoints: &config::EndpointsConfig) -> ModelFetchAuth {
        let session = self.inner.auth_manager.current().is_some();
        let fetch_auth = ModelFetchAuth::resolve(endpoints, session);
        *self.inner.fetch_auth.write() = fetch_auth;
        fetch_auth
    }

    /// Whether the credential held now would fetch the catalogue a different way than the fetch in place.
    ///
    /// The fetch kind is chosen when the manager is built (bootstrap). A key that is saved or given after that is not in
    /// it: without this the process stays on the bundled models. Anything that brings the key in later asks this.
    pub(crate) fn fetch_credential_changed(&self) -> bool {
        let session = self.inner.auth_manager.current().is_some();
        ModelFetchAuth::resolve(&self.inner.cfg.read().endpoints, session)
            != *self.inner.fetch_auth.read()
    }

    /// [`Self::on_auth_changed`] when [`Self::fetch_credential_changed`]: a no-op for a start whose credential
    /// was already in place.
    pub(crate) async fn refresh_if_fetch_credential_changed(&self) {
        if self.fetch_credential_changed() {
            self.on_auth_changed().await;
        }
    }

    /// The default the user chose ([`explicit_default_model`]) when the process default is another model: the catalog
    /// does not offer it, or hides it. The bundled catalog hides `flux-fast`, and [`resolve_default_model`] then takes
    /// `flux-auto`, whose low effort has that id.
    pub(crate) fn unlisted_default_model(&self) -> Option<String> {
        if self.inner.user_selected_model.load(Ordering::Relaxed) {
            return None;
        }
        let asked = explicit_default_model(&self.inner.cfg.read())?;
        if !self.names_model(&asked) && self.model_lists_incomplete(&asked) {
            self.adopt_cached_list(&asked);
        }
        let current = self.current_model_id();
        let in_effect = current.0.as_ref() == asked
            || self
                .catalog_entry(&current.0)
                .is_some_and(|entry| entry.info.model == asked);
        (!in_effect).then_some(asked)
    }

    /// Auth identity changed: invalidate the disk cache and refresh the catalog.
    ///
    /// A different credential now present (a `fuigo login` in another window picked up by the auth watcher, a
    /// re-issued token after a subscription unblock) is a sign-in: the remembered model-list rejections are cleared
    /// so the next fetch happens at once. The condition is exactly: a session is present AND the credential
    /// fingerprint (env key plus session token) differs from the one seen at the previous call. The same credential
    /// (an unrelated rewrite of `auth.json`) and a sign-out clear nothing, so a flapping writer cannot bring the
    /// fast loop back.
    pub(crate) async fn on_auth_changed(&self) {
        let session = self.inner.auth_manager.current_or_expired();
        let fingerprint = credential_fingerprint(session.as_ref());
        let before = self.inner.credential_seen.lock().replace(fingerprint);
        if session.is_some() && before.is_some_and(|b| b != fingerprint) {
            self.note_successful_sign_in();
        }
        let config = self.inner.cfg.read().clone();
        crate::agent::init::update_telemetry_config(&config, &self.inner.auth_manager);
        self.inner.cache.invalidate();
        // Fetches and the etag from the previous identity are stale now.
        {
            let mut cat = self.inner.catalog.write();
            cat.generation += 1;
            cat.etag = None;
            cat.fetched_at = None;
        }
        let has_session = self.inner.auth_manager.current_or_expired().is_some();
        let fetch_auth = self.choose_fetch_auth(&config.endpoints);
        // No session but the endpoint needs one: a fetch would 401, so skip it and reset to this identity's bundled catalog
        if !has_session && fetch_auth == ModelFetchAuth::Session {
            self.clear();
            self.rebuild_bundled(&config);
            // No fetch is coming; wake parked waiters. Lock and gate like every other outcome publish.
            {
                let _cat = self.inner.catalog.read();
                self.inner.catalog_progress.send_if_modified(|p| {
                    let pending = *p == CatalogProgress::Pending;
                    if pending {
                        *p = CatalogProgress::Failed;
                    }
                    pending
                });
            }
            self.notify_models_updated();
            return;
        }

        let remote_fetch_enabled = crate::util::config::resolve_remote_fetch_enabled();
        self.fetch_and_apply_inner(remote_fetch_enabled).await;

        let needs_bundled_fallback = {
            let cat = self.inner.catalog.read();
            !cat.has_fetched_real_catalog && cat.prefetched.is_none()
        };
        if needs_bundled_fallback {
            if remote_fetch_enabled {
                fuigo_telemetry::unified_log::warn(
                    "model catalog: falling back to bundled defaults only",
                    None,
                    Some(serde_json::json!({
                        "trigger": "on_auth_changed",
                        "had_real_catalog": false,
                    })),
                );
            } else {
                tracing::debug!("model catalog: bundled defaults in use (remote_fetch disabled)");
            }
            self.rebuild_bundled(&config);

            if remote_fetch_enabled {
                self.spawn_catalog_retry(remote_fetch_enabled);
            }
        }

        self.notify_models_updated();
    }

    /// True while a background fetch with this credential must wait because the server rejected it. A different
    /// credential (new key, new token after a refresh) lifts the block at once.
    fn auth_gate_blocks(&self, credential: u64) -> bool {
        let mut gate = self.inner.auth_gate.lock();
        if gate.credential.is_some_and(|c| c != credential) {
            *gate = AuthRejectGate::default();
            return false;
        }
        match gate.blocked_until {
            Some(until) if gate.credential == Some(credential) => {
                tokio::time::Instant::now() < until
            }
            _ => false,
        }
    }

    /// Record a 401: lengthen the wait (1, 2, 4, 8, 16, then 30 minutes) and raise the note once per rejection run.
    fn note_auth_rejected(&self, credential: u64) {
        let first = {
            let mut gate = self.inner.auth_gate.lock();
            let first = gate.credential != Some(credential) || gate.rejections == 0;
            gate.rejections = if gate.credential == Some(credential) {
                gate.rejections + 1
            } else {
                1
            };
            gate.credential = Some(credential);
            let idx = (gate.rejections as usize - 1).min(AUTH_REJECT_BACKOFF_MINUTES.len() - 1);
            let wait = std::time::Duration::from_secs(AUTH_REJECT_BACKOFF_MINUTES[idx] * 60);
            gate.blocked_until = Some(tokio::time::Instant::now() + wait);
            first
        };
        tracing::warn!(
            "model catalog: the API key or sign-in was rejected (401); background refresh backs off"
        );
        if first {
            self.inner
                .auth_notice
                .send_replace(Some(AUTH_REJECTED_NOTICE.to_owned()));
        }
    }

    /// A good fetch: back to the normal refresh, and a later rejection is worth a new note.
    fn note_fetch_succeeded(&self) {
        *self.inner.auth_gate.lock() = AuthRejectGate::default();
        self.inner.auth_notice.send_replace(None);
    }

    /// The pending "sign in again" note, if any. Sessions send it to their user (once each).
    pub(crate) fn subscribe_auth_notice(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.inner.auth_notice.subscribe()
    }

    /// A successful apply reports whether the server answered, even if invalidation failed.
    async fn fetch_throttled(
        &self,
        cfg: &config::Config,
        auth: Option<FuigoAuth>,
        fetch_auth: ModelFetchAuth,
        revalidate: Option<u64>,
        generation: u64,
        mut new_etag: Option<String>,
    ) -> Option<bool> {
        let credential = credential_fingerprint(auth.as_ref());
        if self.auth_gate_blocks(credential) {
            tracing::debug!("model catalog: fetch skipped, the credential was rejected recently");
            return None;
        }
        let endpoint = &self.inner.endpoint;
        let endpoints = cfg.endpoints.clone();
        let request = if revalidate.is_some() {
            endpoint.revalidate_models_outcome(endpoints, auth, fetch_auth)
        } else {
            endpoint.fetch_models_outcome(endpoints, auth, fetch_auth)
        };
        let outcome = request.await;
        let cached = matches!(outcome, ModelsFetchOutcome::Cached(_));
        let renew = matches!(outcome, ModelsFetchOutcome::NotModified(_));
        let mut deferred = None;
        let mut fetched_at = None;
        let models = match outcome {
            ModelsFetchOutcome::Deferred(write) => {
                if !write.matches(
                    &self.cache_identity(),
                    &fetch_auth.cache_auth_method(),
                    &self.cache_origin(),
                ) || !crate::util::config::resolve_remote_fetch_enabled()
                {
                    return None;
                }
                self.note_fetch_succeeded();
                let models = write.data.models.clone();
                new_etag = write.data.etag.clone().or(new_etag);
                fetched_at = Some(write.data.list_fetched_at());
                deferred = Some(write);
                Some(models)
            }
            ModelsFetchOutcome::Fetched(models) => {
                self.note_fetch_succeeded();
                Some(models)
            }
            // A 304: the disk catalog holds for another TTL. Its rows are applied unless they are the ones already
            // applied (another window may have rewritten it); a re-apply of the same rows would wake every
            // catalog-reload watcher for nothing.
            ModelsFetchOutcome::NotModified(disk) => {
                let cat = self.inner.catalog.read();
                if cat.generation != generation
                    || revalidate.is_some_and(|r| r != cat.revision)
                    || cat.fetched_at > Some(disk.list_fetched_at())
                {
                    return None;
                }
                self.note_fetch_succeeded();
                if cat
                    .prefetched
                    .as_ref()
                    .is_some_and(|m| same_rows(m, &disk.models))
                {
                    drop(cat);
                    self.spawn_cache_renewal();
                    return None;
                }
                fetched_at = Some(disk.list_fetched_at());
                new_etag = disk.etag;
                Some(disk.models)
            }
            ModelsFetchOutcome::Cached(rows) => {
                fetched_at = Some(rows.list_fetched_at());
                new_etag = rows.etag;
                Some(rows.models)
            }
            ModelsFetchOutcome::AuthRejected => {
                self.note_auth_rejected(credential);
                None
            }
            ModelsFetchOutcome::Unavailable => None,
            ModelsFetchOutcome::TimedOut => {
                let cat = self.inner.catalog.read();
                if cat.generation == generation && !cat.has_fetched_real_catalog {
                    self.inner
                        .catalog_progress
                        .send_replace(CatalogProgress::TimedOut);
                }
                tracing::warn!(
                    timeout_secs = crate::http::STARTUP_FETCH_TIMEOUT.as_secs(),
                    "model catalog fetch timed out"
                );
                None
            }
        };
        if !self
            .apply_refresh_result_fenced(cfg, models, new_etag, generation, revalidate, fetched_at)
        {
            return None;
        }
        if let Some(write) = deferred {
            write.publish();
        } else if renew {
            self.spawn_cache_renewal();
        }
        Some(!cached)
    }

    fn spawn_cache_renewal(&self) {
        let mgr = self.clone();
        let identity = self.cache_identity();
        let method = self.inner.fetch_auth.read().cache_auth_method();
        let origin = self.cache_origin();
        tokio::spawn(async move {
            mgr.inner.cache.renew_ttl(&identity, &method, &origin).await;
        });
    }

    fn notify_models_updated(&self) {
        let available = self.available();
        let current = self.current_model_id();
        let count = available.len();
        fuigo_telemetry::unified_log::info(
            "model catalog: notifying clients",
            None,
            Some(serde_json::json!({
                "model_count": count,
                "current_model_id": current.0.as_ref(),
            })),
        );
        if let Some(ref gw) = *self.inner.gateway.read() {
            let model_state =
                acp::SessionModelState::new(current, available.values().cloned().collect());
            if let Ok(params) = serde_json::value::to_raw_value(&model_state) {
                gw.forward_fire_and_forget(acp::ExtNotification::new(
                    "fuigo/models/update",
                    params.into(),
                ));
            }
        }
    }

    /// Hot-reload the catalog from `~/.fuigo/models_cache.json` after an external write (config-watcher detected).
    pub(crate) fn reload_from_disk_cache(&self) {
        self.reload_from_cache_manager(&self.inner.cache);
    }

    fn reload_from_cache_manager(&self, cache: &ModelsCacheManager) {
        let generation = self.inner.catalog.read().generation;
        let fetch_auth = *self.inner.fetch_auth.read();
        let Some(cached) = cache.load_fresh(
            &self.cache_identity(),
            &fetch_auth.cache_auth_method(),
            &self.cache_origin(),
        ) else {
            tracing::debug!("models cache changed on disk but is not loadable; ignoring");
            return;
        };

        let fetched_at = Some(cached.list_fetched_at());
        {
            let mut cat = self.inner.catalog.write();
            if cat.generation != generation || cat.fetched_at > fetched_at {
                return;
            }
            if cat.prefetched.as_ref().is_some_and(|current| {
                serde_json::to_string(current).ok() == serde_json::to_string(&cached.models).ok()
            }) {
                if cached.etag.is_some() {
                    cat.etag = cached.etag;
                }
                cat.fetched_at = fetched_at;
                tracing::debug!("models cache changed on disk but catalog is identical; skipping");
                return;
            }
        }

        let cfg = self.inner.cfg.read().clone();
        let count = cached.models.len();
        if !self.apply_catalog_fenced(
            &cfg,
            cached.models,
            cached.etag,
            generation,
            None,
            fetched_at,
        ) {
            return;
        }
        tracing::info!(count, "model catalog hot-reloaded from disk cache");
        fuigo_telemetry::unified_log::info(
            "model catalog: reloaded from external disk-cache write",
            None,
            Some(serde_json::json!({ "model_count": count })),
        );
        self.notify_models_updated();
    }

    /// Whether a catalog fetch has any credential to send. Mirrors [`ModelFetchAuth::resolve`], whose last
    /// arm falls back to `Session` when nothing is set up: that fetch can only be refused, so retrying it
    /// every few seconds (5 s up to 60 s) is a loop that cannot succeed. The list is built from the
    /// connections that exist instead (signed-in subscriptions and the user's own `[model.*]` tables).
    pub(crate) fn catalog_fetch_has_credential(&self) -> bool {
        match *self.inner.fetch_auth.read() {
            ModelFetchAuth::Session => self.inner.auth_manager.current_or_expired().is_some(),
            ModelFetchAuth::ApiKey | ModelFetchAuth::Deployment => true,
            // What `OaiModelSource` can send there: the key, or a login that may reach that address.
            ModelFetchAuth::CustomEndpoint => {
                crate::agent::auth_method::has_fuigo_api_key_env()
                    || self
                        .inner
                        .auth_manager
                        .current_or_expired()
                        .is_some_and(|auth| {
                            !crate::auth::session_delivery::is_session_credential(&auth)
                                || crate::auth::session_delivery::session_may_reach(
                                    &self.cache_origin(),
                                )
                        })
            }
        }
    }

    fn spawn_catalog_retry(&self, remote_fetch_enabled: bool) {
        if !self.catalog_fetch_has_credential() {
            tracing::debug!("model catalog retry skipped: no Flux credential to fetch with");
            return;
        }
        self.spawn_catalog_retry_with_backoff(
            remote_fetch_enabled,
            crate::tools::retry::BackoffConfig::new(5, 5_000, 60_000),
        );
    }

    /// [`Self::spawn_catalog_retry`] with an injectable backoff (fast in tests).
    fn spawn_catalog_retry_with_backoff(
        &self,
        remote_fetch_enabled: bool,
        backoff: crate::tools::retry::BackoffConfig,
    ) {
        if !remote_fetch_enabled {
            return;
        }
        if self
            .inner
            .retry_in_flight
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            tracing::debug!("model catalog retry already in flight, skipping");
            return;
        }

        // The whole retry sequence is one attempt to waiters.
        let attempt = FetchAttemptGuard::begin(&self.inner);
        let mgr = self.clone();
        tokio::task::spawn(async move {
            let _attempt = attempt;
            let _retry_guard = RetryInFlightGuard(mgr.inner.clone());
            let result = crate::tools::retry::execute_with_backoff(
                &backoff,
                || {
                    let mgr = mgr.clone();
                    async move {
                        if mgr.inner.catalog.read().has_fetched_real_catalog {
                            return Ok(());
                        }

                        mgr.fetch_and_apply().await;

                        if mgr.inner.catalog.read().has_fetched_real_catalog {
                            Ok(())
                        } else {
                            Err("model catalog fetch returned no models")
                        }
                    }
                },
                |attempt, max_retries, delay| async move {
                    fuigo_telemetry::unified_log::warn(
                        "model catalog: retry scheduled",
                        None,
                        Some(serde_json::json!({
                            "attempt": attempt,
                            "max_retries": max_retries,
                            "delay_ms": delay.as_millis() as u64,
                        })),
                    );
                },
            )
            .await;

            match result {
                Ok(()) => {
                    let count = mgr.available().len();
                    fuigo_telemetry::unified_log::info(
                        "model catalog: retry succeeded",
                        None,
                        Some(serde_json::json!({ "model_count": count })),
                    );
                    mgr.notify_models_updated();
                }
                Err(e) => {
                    fuigo_telemetry::unified_log::warn(
                        "model catalog: all retries exhausted",
                        None,
                        Some(serde_json::json!({ "error": e })),
                    );
                }
            }
        });
    }

    /// One-shot background catalog refresh after readiness; no-op when a fresh disk cache already loaded a real catalog.
    pub fn spawn_background_refresh(&self) {
        self.spawn_provider_model_refresh();
        self.spawn_background_refresh_inner(crate::util::config::resolve_remote_fetch_enabled());
    }

    pub fn spawn_provider_model_refresh(&self) {
        self.refresh_provider_lists(false);
    }

    fn refresh_provider_lists(&self, retry: bool) {
        let mgr = self.clone();
        // Before the spawn, so a request right behind startup sees that lists are coming.
        let first_load = self.inner.provider_lists.send_if_modified(|lists| {
            lists.loading += usize::from(retry || !lists.loaded);
            retry || !lists.loaded
        });
        tokio::spawn(async move {
            mgr.load_provider_lists(false).await;
            mgr.inner.provider_lists.send_modify(|lists| {
                lists.loading -= usize::from(first_load);
                lists.loaded |= lists.loading == 0;
            });
        });
    }

    async fn load_provider_lists(&self, force: bool) -> bool {
        let (providers, auth_providers) = {
            let cfg = self.inner.cfg.read();
            (cfg.model_providers.clone(), cfg.auth_providers.clone())
        };
        crate::auth::key_models::refresh_lists(&providers, &auth_providers, force, |id, listed| {
            self.inner.provider_lists.send_modify(|lists| {
                if listed {
                    lists.failed.remove(id);
                } else {
                    lists.failed.insert(id.to_owned());
                }
            });
            if listed {
                let cfg = self.inner.cfg.read().clone();
                {
                    // A concurrent Flux fetch may have replaced the base list.
                    let mut cat = self.inner.catalog.write();
                    let models = resolve_model_catalog(&cfg, cat.prefetched.clone());
                    if cat.has_fetched_real_catalog && validate_selectable(&cfg, &models).is_err() {
                        return;
                    }
                    if cat.has_fetched_real_catalog || effective_allowlist(&cfg).is_fleet() {
                        cat.allowlist_excludes_all = allowlist_matches_nothing(&cfg, &models);
                    }
                    cat.models = models;
                }
                self.note_catalog_reload();
                self.reselect_current_model_if_missing(&cfg);
                self.notify_models_updated();
            }
        })
        .await
        .iter()
        .any(|(_, listed)| *listed)
    }

    fn spawn_background_refresh_inner(&self, remote_fetch_enabled: bool) {
        if self.inner.catalog.read().has_fetched_real_catalog {
            tracing::debug!(
                "skipping startup background model refresh: fresh cache already loaded"
            );
            return;
        }
        self.spawn_catalog_retry(remote_fetch_enabled);
    }

    /// Refresh the model catalog on every auth token refresh.
    pub fn start_auth_refresh_watcher(&self, notify: Arc<tokio::sync::Notify>) {
        let mgr = self.clone();
        let had_catalog_at_start = self.inner.catalog.read().has_fetched_real_catalog;
        fuigo_telemetry::unified_log::info(
            "model catalog: auth refresh watcher started",
            None,
            Some(serde_json::json!({
                "had_real_catalog": had_catalog_at_start,
                "model_count": self.available().len(),
            })),
        );
        tokio::spawn(async move {
            loop {
                notify.notified().await;
                if !crate::util::config::resolve_remote_fetch_enabled() {
                    tracing::debug!(
                        "model catalog: auth refresh watcher skipped (remote_fetch disabled)"
                    );
                    continue;
                }
                let had_catalog = mgr.inner.catalog.read().has_fetched_real_catalog;
                let old_count = mgr.available().len();
                fuigo_telemetry::unified_log::info(
                    "model catalog: auth refresh watcher triggered",
                    None,
                    Some(serde_json::json!({
                        "had_real_catalog": had_catalog,
                        "model_count_before": old_count,
                    })),
                );
                mgr.fetch_and_apply().await;
                let has_catalog = mgr.inner.catalog.read().has_fetched_real_catalog;
                let new_count = mgr.available().len();
                if has_catalog {
                    if !had_catalog || new_count != old_count {
                        fuigo_telemetry::unified_log::info(
                            "model catalog: auth refresh watcher updated catalog",
                            None,
                            Some(serde_json::json!({
                                "model_count_before": old_count,
                                "model_count_after": new_count,
                                "was_recovery": !had_catalog,
                            })),
                        );
                    }
                    mgr.notify_models_updated();
                } else {
                    fuigo_telemetry::unified_log::warn(
                        "model catalog: auth refresh watcher fetch failed",
                        None,
                        Some(serde_json::json!({
                            "model_count": old_count,
                        })),
                    );
                }
            }
        });
    }

    /// Wipe in-memory state so a previous identity's catalog doesn't leak.
    fn clear(&self) {
        {
            let mut cat = self.inner.catalog.write();
            let generation = cat.generation + 1;
            *cat = CatalogState::default();
            cat.generation = generation;
            self.note_catalog_reload();
            self.inner
                .catalog_progress
                .send_replace(CatalogProgress::Pending);
        }
        // A new identity starts fresh: drop the prior user's pick so its first catalog reselects that identity's default
        self.inner
            .user_selected_model
            .store(false, Ordering::Relaxed);
    }

    /// Build a `SamplingConfig` from the current model and auth state.
    pub fn sampling_config(&self) -> SamplingConfig {
        let config = self.inner.cfg.read().clone();
        let auth_manager = self.inner.auth_manager.as_ref();
        let current_model_id = self.current_model_id();
        let all_models = self.models();
        let fallback;
        let current_model = match all_models
            .get(current_model_id.0.as_ref())
            .or_else(|| all_models.values().next())
        {
            Some(m) => m,
            None => {
                tracing::warn!("no models available in catalog; defaulting to bundled model");
                let default_id = crate::models::default_model().to_string();
                fallback = ModelEntry::fallback(&default_id, &config.endpoints);
                &fallback
            }
        };

        let session_auth = auth_manager.current_or_expired();
        let credentials =
            resolve_credentials(current_model, session_auth.as_ref().map(|a| a.key.as_str()));

        let mut sampler = sampling_config_for_model(
            current_model,
            credentials,
            config.endpoints.alpha_test_key.clone(),
            config.client_version.clone(),
            crate::managed_config::resolve_deployment_id(
                config.endpoints.deployment_key.as_deref(),
            ),
            None,
        );
        sampler.flux_base_url = Some(config.endpoints.fuigo_api_base_url.clone());
        sampler
    }

    fn cache_origin(&self) -> String {
        let endpoints = self.inner.cfg.read().endpoints.clone();
        let fetch_auth = *self.inner.fetch_auth.read();
        active_model_source(&endpoints, fetch_auth).cache_origin()
    }

    /// The account discriminator for this manager's live credentials.
    /// Read fresh on every call: `on_auth_changed` swaps the identity in place,
    /// and a cached value would key the new account's writes to the old one.
    ///
    /// `current()`, deliberately, and NOT `current_or_expired()`: the identity must
    /// name the credential the catalog was actually fetched WITH, and every write
    /// path resolves its auth that way — `resolve_disk_auth` for the startup
    /// prefetch (`fetch.rs`), `create_auth_manager().current()` at the server boot
    /// (`agent/server.rs`), and a just-refreshed token on the manager's own refresh
    /// (`bounded_startup_auth`, which returns `None` exactly when `current()` would).
    /// Reading through a wider accessor than the writer used makes an
    /// expired-but-present token a PERMANENT cache miss: the write stamps the
    /// credential-less identity while every read expects the account's, so
    /// `load_fresh` misses on every boot and `renew_ttl` logs "identity mismatch"
    /// and never renews. Collapsing to the credential-less identity while expired is
    /// correct rather than a leak: with no usable token the fetch is unauthenticated,
    /// so the catalog it writes carries no account's entitlements.
    fn cache_identity(&self) -> String {
        let endpoints = self.inner.cfg.read().endpoints.clone();
        let auth = self.inner.auth_manager.current();
        models_cache_identity(auth.as_ref(), &endpoints)
    }

    /// A hung IdP on a cold cache degrades to a session-less fetch instead of stalling boot; the catalog stays and the next refresh retries.
    async fn bounded_startup_auth(auth_manager: &Arc<AuthManager>) -> Option<FuigoAuth> {
        Self::bounded_auth_refresh(async { auth_manager.auth().await.ok() }).await
    }

    /// Bounds an auth-refresh future to `STARTUP_AUTH_REFRESH_TIMEOUT`, yielding `None` on timeout.
    /// Split out so the timeout contract is unit-testable without a live IdP.
    async fn bounded_auth_refresh<F>(fut: F) -> Option<FuigoAuth>
    where
        F: std::future::Future<Output = Option<FuigoAuth>>,
    {
        match tokio::time::timeout(crate::http::STARTUP_AUTH_REFRESH_TIMEOUT, fut).await {
            Ok(auth) => auth,
            Err(_) => {
                tracing::warn!(
                    timeout_secs = crate::http::STARTUP_AUTH_REFRESH_TIMEOUT.as_secs(),
                    "model catalog: auth refresh timed out; fetching without a fresh session"
                );
                None
            }
        }
    }

    fn spawn_fetch(&self, new_etag: Option<String>) {
        self.spawn_fetch_inner(
            new_etag,
            crate::util::config::resolve_remote_fetch_enabled(),
        );
    }

    fn spawn_fetch_inner(&self, new_etag: Option<String>, remote_fetch_enabled: bool) {
        self.spawn_refresh(new_etag, remote_fetch_enabled, false);
    }

    /// One background catalog fetch, single-flight; `revalidate` makes it conditional on the cached catalog.
    fn spawn_refresh(
        &self,
        new_etag: Option<String>,
        remote_fetch_enabled: bool,
        revalidate: bool,
    ) {
        if !remote_fetch_enabled {
            tracing::info!("model catalog refresh skipped: remote_fetch disabled");
            return;
        }
        if self
            .inner
            .refresh_in_flight
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            tracing::debug!("model catalog refresh already in flight, skipping");
            return;
        }
        // Generation first: an identity change after this point fails the apply fence instead of publishing an old-credential fetch
        let attempt = FetchAttemptGuard::begin(&self.inner);
        let generation = attempt.generation;
        let validated = revalidate.then(|| self.inner.catalog.read().revision);
        let mgr = self.clone();

        tokio::task::spawn(async move {
            let _attempt = attempt;
            let _refresh_guard = RefreshInFlightGuard(mgr.inner.clone());
            let auth = Self::bounded_startup_auth(&mgr.inner.auth_manager).await;
            let cfg = mgr.inner.cfg.read().clone();
            let fetch_auth = mgr.choose_fetch_auth(&cfg.endpoints);
            if mgr
                .fetch_throttled(&cfg, auth, fetch_auth, validated, generation, new_etag)
                .await
                .is_none()
            {
                return;
            }
            tracing::info!("models manager refreshed");
            mgr.notify_models_updated();
        });
    }

    async fn fetch_and_apply(&self) -> bool {
        self.fetch_and_apply_inner(crate::util::config::resolve_remote_fetch_enabled())
            .await
    }

    async fn fetch_and_apply_inner(&self, remote_fetch_enabled: bool) -> bool {
        if !remote_fetch_enabled {
            tracing::info!("model catalog refresh skipped: remote_fetch disabled");
            return false;
        }
        let attempt = FetchAttemptGuard::begin(&self.inner);
        let generation = attempt.generation;
        let auth = Self::bounded_startup_auth(&self.inner.auth_manager).await;
        let has_auth = auth.is_some();
        let cfg = self.inner.cfg.read().clone();
        let fetch_auth = self.choose_fetch_auth(&cfg.endpoints);
        fuigo_telemetry::unified_log::info(
            "model catalog: fetching",
            None,
            Some(serde_json::json!({
                "has_auth": has_auth,
                "fetch_auth": format!("{fetch_auth:?}"),
            })),
        );
        let Some(fetched) = self
            .fetch_throttled(&cfg, auth, fetch_auth, None, generation, None)
            .await
        else {
            return false;
        };
        fuigo_telemetry::unified_log::info(
            "model catalog: fetch succeeded",
            None,
            Some(serde_json::json!({
                "model_count": self.available().len(),
            })),
        );
        fetched
    }

    /// Rejects results for an old identity, superseded revalidations and older snapshots.
    fn apply_catalog_fenced(
        &self,
        cfg: &config::Config,
        models: IndexMap<String, ModelEntry>,
        new_etag: Option<String>,
        generation: u64,
        revision: Option<u64>,
        fetched_at: Option<DateTime<Utc>>,
    ) -> bool {
        let (first_real_catalog, excludes_all) = {
            let mut cat = self.inner.catalog.write();
            if cat.generation != generation {
                tracing::info!("model catalog result discarded: identity changed during fetch");
                return false;
            }
            if revision.is_some_and(|revision| revision != cat.revision)
                || fetched_at.is_some_and(|at| cat.fetched_at > Some(at))
            {
                tracing::info!(
                    "model catalog result discarded: a newer catalog is already applied"
                );
                return false;
            }
            cat.fetched_at = fetched_at.or(cat.fetched_at);
            cat.revision += 1;
            let first_real_catalog = !cat.has_fetched_real_catalog;
            cat.has_fetched_real_catalog = true;
            cat.prefetched = Some(models);
            cat.models = resolve_model_catalog(cfg, cat.prefetched.clone());
            self.note_catalog_reload();
            cat.etag = new_etag;
            cat.allowlist_excludes_all = allowlist_matches_nothing(cfg, &cat.models);
            // In the lock: the flag and its mirror can't desync vs `clear()`.
            self.inner
                .catalog_progress
                .send_replace(CatalogProgress::Ready);
            (first_real_catalog, cat.allowlist_excludes_all)
        };
        if excludes_all {
            tracing::error!("allowed_models excludes all fetched models; prompts will be blocked");
        }

        // Respect an explicit pre-catalog `/model` pick: auto-select the default on the first catalog only when the user hasn't chosen
        // Either way a now-invalid selection is replaced.
        if first_real_catalog && !self.inner.user_selected_model.load(Ordering::Relaxed) {
            self.reselect_default_model(cfg);
        } else {
            self.reselect_current_model_if_missing(cfg);
        }
        true
    }

    /// A same-identity refresh, as the fetch paths see it.
    #[cfg(test)]
    fn apply_refresh_result(
        &self,
        config: &config::Config,
        new_prefetched: Option<IndexMap<String, ModelEntry>>,
        new_etag: Option<String>,
    ) -> bool {
        let generation = self.inner.catalog.read().generation;
        self.apply_refresh_result_fenced(config, new_prefetched, new_etag, generation, None, None)
    }

    fn apply_refresh_result_fenced(
        &self,
        config: &config::Config,
        new_prefetched: Option<IndexMap<String, ModelEntry>>,
        new_etag: Option<String>,
        generation: u64,
        revision: Option<u64>,
        fetched_at: Option<DateTime<Utc>>,
    ) -> bool {
        let Some(new_prefetched) = new_prefetched else {
            tracing::warn!("model refresh failed, leaving existing models unchanged");
            // Lock held across the send: atomic against a racing `clear()`.
            {
                let cat = self.inner.catalog.read();
                if cat.generation == generation {
                    self.inner.catalog_progress.send_if_modified(|p| {
                        let first_failure = *p == CatalogProgress::Pending;
                        if first_failure {
                            *p = CatalogProgress::Failed;
                        }
                        first_failure
                    });
                }
            }
            fuigo_telemetry::unified_log::warn(
                "model catalog refresh failed",
                None,
                Some(serde_json::json!({
                    "had_real_catalog": self.inner.catalog.read().has_fetched_real_catalog,
                })),
            );
            return false;
        };
        self.apply_catalog_fenced(
            config,
            new_prefetched,
            new_etag,
            generation,
            revision,
            fetched_at,
        )
    }

    /// Whether this manager's config lets a reasoning-effort route reach model id `routed` (P169 fleet pin).
    pub(crate) fn effort_route_allowed(&self, routed: &str) -> bool {
        effort_route_allowed(&self.inner.cfg.read(), routed)
    }

    pub fn allowlist_excludes_all(&self) -> bool {
        self.inner.catalog.read().allowlist_excludes_all
    }

    /// Re-pick the default when the current model is gone or unselectable; auth visibility never evicts an explicit user pick.
    fn reselect_current_model_if_missing(&self, config: &config::Config) {
        let current = self.inner.current_model_id.read().clone();
        let user_selected = self.inner.user_selected_model.load(Ordering::Relaxed);
        let needs_reselection = {
            let cat = self.inner.catalog.read();
            let models = &cat.models;
            match models.get(current.0.as_ref()) {
                None => true,
                Some(entry) => {
                    !entry.info.user_selectable
                        || (!user_selected && !entry.info.visible_for_auth(self.is_session_auth()))
                }
            }
        };
        if !needs_reselection {
            return;
        }
        let (key, _, source) = {
            let cat = self.inner.catalog.read();
            let models = &cat.models;
            resolve_default_model(config, models, self.is_session_auth())
        };
        let new_id = acp::ModelId::new(Arc::from(key));
        tracing::info!(
            old = %current.0, new = %new_id.0, source = %source,
            "current model not in new catalog, reselecting default"
        );
        self.set_current_model_id_internal(new_id);
    }

    fn reselect_default_model(&self, config: &config::Config) {
        let (key, _, source) = {
            let cat = self.inner.catalog.read();
            let models = &cat.models;
            resolve_default_model(config, models, self.is_session_auth())
        };
        let new_id = acp::ModelId::new(Arc::from(key));
        let current = self.inner.current_model_id.read().clone();
        if current.0.as_ref() != new_id.0.as_ref() {
            tracing::info!(
                old = %current.0, new = %new_id.0, source = %source,
                "re-resolved default model after catalog populated"
            );
            self.set_current_model_id_internal(new_id);
        }
    }
}

mod cache;
mod endpoint;
mod fetch;
pub(crate) mod ranking;
mod resolution;
mod settings_cache;
pub mod startup_prefetch;

pub(crate) use cache::*;
pub(crate) use endpoint::*;
pub(crate) use fetch::*;
pub(crate) use resolution::*;
pub(crate) use settings_cache::*;

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests;
