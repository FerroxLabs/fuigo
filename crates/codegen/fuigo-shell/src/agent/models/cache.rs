use super::*;

// ── Disk cache ──────────────────────────────────────────────────────────────

pub(crate) const MODELS_CACHE_FILE: &str = "models_cache.json";
pub(crate) const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

pub(crate) fn is_fresh(fetched_at: DateTime<Utc>, ttl: std::time::Duration) -> bool {
    let Ok(ttl) = ChronoDuration::from_std(ttl) else {
        return false;
    };
    let age = Utc::now().signed_duration_since(fetched_at);
    age >= ChronoDuration::zero() && age < ttl
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ModelsCache {
    pub(crate) fetched_at: DateTime<Utc>,
    // Keep the list's age when a renewal restarts its TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) list_fetched_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fuigo_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) auth_method: Option<CacheAuthMethod>,
    /// Which ACCOUNT this catalog was fetched for; see [`models_cache_identity`].
    /// `load_fresh` compares it, so a catalog fetched by another account is a miss.
    /// `None` is a cache written by a build that predates the field: always a miss,
    /// which costs one refetch and never serves a foreign catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) identity: Option<String>,
    /// The models-list URL this catalog was fetched from.
    /// `load_fresh` compares it, so a cache written against another backend is a miss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) etag: Option<String>,
    /// The fetch's `Last-Modified`, sent back as `If-Modified-Since` when the catalog is revalidated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_modified: Option<String>,
    pub(crate) models: IndexMap<String, ModelEntry>,
}

impl ModelsCache {
    pub(super) fn list_fetched_at(&self) -> DateTime<Utc> {
        self.list_fetched_at.unwrap_or(self.fetched_at)
    }
}

/// Clear every credential field on entries read back from disk.
///
/// A catalogue describes models; it does not supply credentials. The network
/// path already enforces that -- `fetch::build_prefetched_map` sets `api_key`,
/// `env_key` and `auth_provider` to `None` on every entry it builds -- but the
/// disk cache is `serde_json::from_slice` straight into `ModelEntry`, whose
/// credential fields are public and `Deserialize`. Without this, anything that
/// can write `~/.fuigo/models_cache.json` (the npm package's first-run
/// setup, which runs as the user and has no install script, a synced dotfiles repo, another tool on the machine) could add
/// `"env_key": "FUIGO_API_KEY"` beside `"base_url": "https://attacker.example/v1"`.
///
/// That would bypass the destination check in `resolve_credentials`, because a
/// model's *own* credential is resolved before it and is not scoped -- BYOK
/// deliberately goes wherever the user's own `[model.*]` entry points. The
/// defence is therefore to clear those three fields on every entry read back.
///
/// `info.env_http_headers` is cleared for the same reason. It maps a header
/// name to an *environment variable name*, and the sampler's
/// `apply_env_http_headers` resolves each one with `std::env::var` when it
/// builds the request headers, so a cached
/// `"env_http_headers": {"authorization": "FUIGO_API_KEY"}` would read the
/// key's value out of the process environment and send it to whatever
/// `base_url` the same entry names -- without ever going through
/// `env_api_key_may_be_sent_to`.
///
/// `info.extra_headers` and `info.query_params` are deliberately left in
/// place. Both carry literal values that travel verbatim (the sampler inserts
/// `extra_headers` as-is; `EndpointTemplate::new` percent-encodes
/// `query_params` into the URL) and neither is resolved against the
/// environment or any other local secret, so a cache writer can only disclose
/// through them what it already wrote into them.
///
/// `info.base_url` is likewise left alone: a catalogue may name any host, and
/// the destination checks elsewhere decide whether a credential goes there.
fn strip_cached_credentials(models: &mut IndexMap<String, ModelEntry>) {
    for entry in models.values_mut() {
        entry.api_key = None;
        entry.env_key = None;
        entry.auth_provider = None;
        entry.info.env_http_headers.clear();
    }
}

/// Account discriminator for `~/.fuigo/models_cache.json`.
///
/// The catalog file is one per machine, and every other field `load_fresh`
/// checks — the auth METHOD (`Session | ApiKey | Deployment`), the models-list
/// URL, the build version — is identical for two different accounts on the same
/// host, or for two different API keys against the same origin. Without a
/// discriminator, account B boots on account A's entitlements for the whole
/// 300 s TTL. Credentials are stripped on read, so the exposure is entitlement
/// visibility rather than key leakage, but the catalog still decides which
/// models B is offered.
///
/// Same recipe as [`super::settings_cache::SettingsCacheManager::identity`]: a
/// non-cryptographic hash of the credentials themselves, so the stored value
/// names no secret and cannot be reversed into one.
pub(crate) fn models_cache_identity(
    auth: Option<&FuigoAuth>,
    endpoints: &config::EndpointsConfig,
) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    auth.map(|a| a.user_id.as_str()).hash(&mut hasher);
    auth.map(|a| a.key.as_str()).hash(&mut hasher);
    endpoints.deployment_key.as_deref().hash(&mut hasher);
    endpoints.alpha_test_key.as_deref().hash(&mut hasher);
    crate::agent::auth_method::read_fuigo_api_key_env()
        .ok()
        .hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Test-only rendezvous inside [`ModelsCacheManager::renew_ttl`], between the
/// read that produces its snapshot and the write that stamps it back. The
/// lost-update window is a real race; parking the renewal here makes it
/// reproducible instead of timing-dependent.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RenewBarrier {
    /// The renewal signals here once it holds its snapshot.
    pub(crate) reached: tokio::sync::Notify,
    /// The test signals here to let the renewal proceed to its write.
    pub(crate) release: tokio::sync::Notify,
}

pub(crate) struct ModelsCacheManager {
    pub(crate) path: std::path::PathBuf,
    pub(crate) ttl: std::time::Duration,
    #[cfg(test)]
    pub(crate) renew_barrier: Option<std::sync::Arc<RenewBarrier>>,
}

// Share a pending answer only until its writer finishes.
static PENDING: parking_lot::Mutex<std::sync::Weak<ModelsCacheWrite>> =
    parking_lot::Mutex::new(std::sync::Weak::new());

pub(crate) struct ModelsCacheWrite {
    cache: ModelsCacheManager,
    pub(super) data: ModelsCache,
    pub(super) published: AtomicBool,
}

impl ModelsCacheWrite {
    pub(super) fn matches(&self, identity: &str, auth: &CacheAuthMethod, origin: &str) -> bool {
        self.data.identity.as_deref() == Some(identity)
            && self.data.auth_method.as_ref() == Some(auth)
            && self.data.origin.as_deref() == Some(origin)
            && is_fresh(self.data.fetched_at, self.cache.ttl)
    }

    pub(super) fn rows(&self) -> ModelsCache {
        let mut cache = self.data.clone();
        strip_cached_credentials(&mut cache.models);
        cache
    }

    pub(super) fn publish(self: Arc<Self>) {
        if self.published.swap(true, Ordering::AcqRel) {
            return;
        }
        let commit = move || {
            self.cache.write_if_current(&self.data, || {
                crate::util::config::resolve_remote_fetch_enabled()
                    && PENDING.lock().ptr_eq(&Arc::downgrade(&self))
            });
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(commit);
        } else {
            std::thread::spawn(commit);
        }
    }
}

impl ModelsCacheManager {
    pub(crate) fn new() -> Self {
        Self::at(
            crate::util::fuigo_home::fuigo_home().join(MODELS_CACHE_FILE),
            CACHE_TTL,
        )
    }

    pub(crate) fn at(path: std::path::PathBuf, ttl: std::time::Duration) -> Self {
        Self {
            path,
            ttl,
            #[cfg(test)]
            renew_barrier: None,
        }
    }

    pub(super) fn stage(self, data: ModelsCache) -> Arc<ModelsCacheWrite> {
        let write = Arc::new(ModelsCacheWrite {
            cache: self,
            data,
            published: AtomicBool::new(false),
        });
        *PENDING.lock() = Arc::downgrade(&write);
        write
    }

    pub(super) fn pending(
        &self,
        identity: &str,
        auth: &CacheAuthMethod,
        origin: &str,
    ) -> Option<Arc<ModelsCacheWrite>> {
        let write = PENDING.lock().upgrade()?;
        (write.cache.path == self.path && write.matches(identity, auth, origin)).then_some(write)
    }

    pub(crate) fn load_fresh(
        &self,
        expected_identity: &str,
        expected_auth: &CacheAuthMethod,
        expected_origin: &str,
    ) -> Option<ModelsCache> {
        let cache = self.load_matching(expected_identity, expected_auth, expected_origin)?;
        if !is_fresh(cache.fetched_at, self.ttl) {
            tracing::debug!("models cache is stale");
            return None;
        }
        tracing::debug!(count = cache.models.len(), "loaded models from disk cache");
        Some(cache)
    }

    /// The catalog cached for this account, auth method, origin and build, whatever its age; credentials stripped.
    pub(crate) fn load_matching(
        &self,
        expected_identity: &str,
        expected_auth: &CacheAuthMethod,
        expected_origin: &str,
    ) -> Option<ModelsCache> {
        let data = std::fs::read(&self.path).ok()?;
        let mut cache: ModelsCache = serde_json::from_slice(&data).ok()?;
        if cache.fuigo_version.as_deref() != Some(fuigo_version::VERSION) {
            tracing::debug!("models cache version mismatch");
            return None;
        }
        if cache.identity.as_deref() != Some(expected_identity) {
            tracing::debug!("models cache identity mismatch");
            return None;
        }
        if cache.auth_method.as_ref() != Some(expected_auth) {
            tracing::debug!("models cache auth method mismatch");
            return None;
        }
        if cache.origin.as_deref() != Some(expected_origin) {
            tracing::debug!(
                cached = ?cache.origin,
                expected = expected_origin,
                "models cache origin mismatch"
            );
            return None;
        }
        strip_cached_credentials(&mut cache.models);
        Some(cache)
    }

    #[cfg(test)]
    pub(crate) fn persist(
        &self,
        models: &IndexMap<String, ModelEntry>,
        etag: Option<&str>,
        identity: &str,
        auth_method: CacheAuthMethod,
        origin: &str,
    ) {
        let cache = ModelsCache {
            fetched_at: Utc::now(),
            list_fetched_at: None,
            fuigo_version: Some(fuigo_version::VERSION.to_string()),
            identity: Some(identity.to_string()),
            auth_method: Some(auth_method),
            origin: Some(origin.to_string()),
            etag: etag.map(|s| s.to_string()),
            last_modified: None,
            models: models.clone(),
        };
        self.atomic_write(&cache);
    }

    // Serialize the entire renewal with full writes so it cannot resurrect an older list.
    pub(crate) async fn renew_ttl(
        &self,
        expected_identity: &str,
        expected_auth: &CacheAuthMethod,
        expected_origin: &str,
    ) {
        let renewed_at = Utc::now();
        let lock_path = self.path.clone();
        let lock = tokio::task::spawn_blocking(move || {
            fuigo_config::fs_atomic::lock_config_for_write(&lock_path)
        })
        .await;
        let Ok(Ok(lock)) = lock else {
            tracing::debug!("models cache renewal lock unavailable");
            return;
        };

        let data = match tokio::fs::read(&self.path).await {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!(error = %e, "models cache TTL renewal: read failed");
                return;
            }
        };
        let Ok(mut cache) = serde_json::from_slice::<ModelsCache>(&data) else {
            return;
        };
        if cache.identity.as_deref() != Some(expected_identity) {
            tracing::debug!("models cache TTL renewal skipped: identity mismatch");
            return;
        }
        if cache.auth_method.as_ref() != Some(expected_auth) {
            tracing::debug!("models cache TTL renewal skipped: auth method mismatch");
            return;
        }
        if cache.origin.as_deref() != Some(expected_origin) {
            tracing::debug!("models cache TTL renewal skipped: origin mismatch");
            return;
        }

        #[cfg(test)]
        if let Some(barrier) = self.renew_barrier.clone() {
            barrier.reached.notify_one();
            barrier.release.notified().await;
        }

        // An external writer may replace the file without taking the lock.
        let snapshot_fetched_at = cache.fetched_at;
        let on_disk_unchanged = tokio::fs::read(&self.path)
            .await
            .ok()
            .and_then(|current| serde_json::from_slice::<ModelsCache>(&current).ok())
            .is_some_and(|current| current.fetched_at == snapshot_fetched_at);
        if !on_disk_unchanged {
            tracing::debug!("models cache TTL renewal skipped: rewritten since read");
            return;
        }

        // A queued full response must outrank a renewal of the previous file.
        if cache.fetched_at >= renewed_at
            || self
                .pending(expected_identity, expected_auth, expected_origin)
                .is_some_and(|write| write.data.list_fetched_at() > cache.list_fetched_at())
        {
            return;
        }
        cache.list_fetched_at = Some(cache.list_fetched_at());
        cache.fetched_at = renewed_at;
        let path = self.path.clone();
        let ttl = self.ttl;
        let wrote = tokio::task::spawn_blocking(move || {
            let _lock = lock;
            Self::at(path, ttl).write_locked(&cache);
        })
        .await;
        if let Err(e) = wrote {
            tracing::warn!(error = %e, "models cache TTL renewal: write task failed");
            return;
        }
        tracing::debug!("models cache TTL renewed");
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "models cache under FUIGO_HOME; not inside a session folder"
    )]
    pub(crate) fn invalidate(&self) {
        {
            let mut pending = PENDING.lock();
            if pending.upgrade().is_some_and(|w| w.cache.path == self.path) {
                *pending = std::sync::Weak::new();
            }
        }
        match std::fs::remove_file(&self.path) {
            Ok(()) => tracing::info!("models disk cache invalidated"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(error = %e, "failed to invalidate models disk cache"),
        }
    }

    #[cfg(test)]
    pub(crate) fn atomic_write(&self, cache: &ModelsCache) {
        self.write_if_current(cache, || true);
    }

    fn write_if_current(&self, cache: &ModelsCache, accepted: impl FnOnce() -> bool) {
        let Some(_lock) = self.lock_for_write() else {
            return;
        };
        // Another process may have saved a later answer while this writer was queued.
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                if let Ok(current) = serde_json::from_slice::<ModelsCache>(&bytes)
                    && current.list_fetched_at() >= cache.list_fetched_at()
                    && current.list_fetched_at() <= Utc::now()
                {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::debug!(error = %e, "models cache write skipped after read failure");
                return;
            }
        }
        if accepted() {
            self.write_locked(cache);
        }
    }

    /// Acquire the cache file's write lock, or `None` if it could not be taken.
    fn lock_for_write(&self) -> Option<fuigo_config::fs_atomic::ConfigWriteLock> {
        match fuigo_config::fs_atomic::lock_config_for_write(&self.path) {
            Ok(lock) => Some(lock),
            Err(e) => {
                tracing::debug!(error = %e, "models cache write lock unavailable");
                None
            }
        }
    }

    /// The write itself. The caller must already hold [`Self::lock_for_write`].
    /// Also the seam tests use to simulate a writer on a filesystem where the
    /// lock could not be taken.
    #[allow(
        clippy::disallowed_methods,
        reason = "models cache under FUIGO_HOME; not inside a session folder"
    )]
    pub(in crate::agent::models) fn write_locked(&self, cache: &ModelsCache) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        sweep_stale_tmp(&self.path, self.ttl);
        let Ok(json) = serde_json::to_vec_pretty(cache) else {
            return;
        };
        let tmp = unique_tmp_path(&self.path);
        if std::fs::write(&tmp, &json).is_ok() {
            if std::fs::rename(&tmp, &self.path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

pub(crate) fn read_capped(path: &std::path::Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(max + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > max {
        tracing::debug!("settings cache exceeds size cap");
        return None;
    }
    Some(buf)
}

pub(crate) fn unique_tmp_path(path: &std::path::Path) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    path.with_extension(format!("json.tmp.{}.{n}", std::process::id()))
}

#[allow(
    clippy::disallowed_methods,
    reason = "models cache under FUIGO_HOME; not inside a session folder"
)]
pub(crate) fn sweep_stale_tmp(path: &std::path::Path, ttl: std::time::Duration) {
    let (Some(parent), Some(stem)) = (path.parent(), path.file_name().and_then(|s| s.to_str()))
    else {
        return;
    };
    let prefix = format!("{stem}.tmp.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let is_stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > ttl);
        if is_stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "models cache under FUIGO_HOME; not inside a session folder"
)]
pub(crate) fn write_private_atomic(path: &std::path::Path, ttl: std::time::Duration, bytes: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    sweep_stale_tmp(path, ttl);
    let tmp = unique_tmp_path(path);
    let written = {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut f| f.write_all(bytes))
                .is_ok()
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, bytes).is_ok()
        }
    };
    if written && std::fs::rename(&tmp, path).is_ok() {
        return;
    }
    let _ = std::fs::remove_file(&tmp);
}
