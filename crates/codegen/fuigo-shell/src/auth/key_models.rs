//! What a provider API key can run.
//!
//! A key found in the environment is a connection, and a connection's models should be
//! listed with no setup. After a key is seen, Fuigo asks that provider's standard `GET {base_url}/models`
//! endpoint, caches the model IDs (IDs only, never the key) under `~/.fuigo/provider-keys/`, and the
//! resolved catalogue then carries one entry per model, routed with the key's variable NAME (the secret
//! stays in the environment). Those entries join the de-duplicated ranked list: a model that a key
//! reaches and Flux Router also serves is one row, with Flux Router first.
//!
//! The list is fetched at most once a day per provider, in the background, and on `fuigo login
//! --provider <id>`. A failure keeps whatever list was cached. Nothing is sent without a key, and a
//! destination the egress guard denies (the xAI API host) is skipped, never forced.
//!
//! The user's own `[model_providers.<id>]` entries are listed the same way (W-CLI-44): one with a `base_url` and an
//! `env_key` or a command `auth` (a gateway, a proxy, a vendor with no preset). Their rows name the provider entry
//! (`model_provider`), so its endpoint, credential and window settings apply exactly as for a hand-written row.
use crate::agent::config::{ConfigModelOverride, EnvKeys};
use crate::agent::key_discovery::{self, Provider};
use crate::agent::model_providers::ModelProviderConfig;
use crate::auth::AuthProviderConfig;
use futures::{FutureExt, StreamExt, stream};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A cache older than this is refreshed.
pub const STALE_SECS: u64 = 24 * 60 * 60;
/// A hostile or broken `/models` answer cannot grow memory or the cache.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_LISTS: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Serialize, Deserialize)]
struct Cache {
    fetched_at: u64,
    ids: Vec<String>,
    /// Input limits the provider reported beside its ids; ids without one are absent.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    context_windows: std::collections::BTreeMap<String, u64>,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Escape uppercase letters so distinct ids stay distinct even on a case-insensitive disk.
/// Lowercase ids keep their existing cache paths; `~` is not allowed in configured provider ids.
fn cache_path(home: &Path, provider_id: &str) -> PathBuf {
    let id: String = provider_id
        .chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                format!("~{:02x}", c as u8)
            } else {
                c.to_string()
            }
        })
        .collect();
    home.join("provider-keys").join(format!("models-{id}.json"))
}

/// Cached model IDs for a provider, in the order the provider listed them (newest first where it says).
pub fn cached_model_ids(home: &Path, provider_id: &str) -> Vec<String> {
    let Ok(bytes) = std::fs::read(cache_path(home, provider_id)).or_else(|e| {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(e);
        }
        std::fs::read(cache_path(home, &provider_id.to_ascii_lowercase()))
    }) else {
        return Vec::new();
    };
    if bytes.len() > 1024 * 1024 {
        return Vec::new();
    }
    serde_json::from_slice::<Cache>(&bytes)
        .map(|c| crate::auth::subscription::catalog::sanitize_ids(c.ids))
        .unwrap_or_default()
}

pub fn write_cached_model_ids(
    home: &Path,
    provider_id: &str,
    ids: &[String],
) -> std::io::Result<()> {
    write_cached_models(home, provider_id, ids, &Default::default())
}

/// [`write_cached_model_ids`] plus the input limits the provider reported for those ids.
#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
pub(crate) fn write_cached_models(
    home: &Path,
    provider_id: &str,
    ids: &[String],
    windows: &std::collections::BTreeMap<String, u64>,
) -> std::io::Result<()> {
    let path = cache_path(home, provider_id);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_string(&Cache {
        fetched_at: now(),
        ids: crate::auth::subscription::catalog::sanitize_ids(ids.iter().cloned()),
        context_windows: windows.clone(),
    })
    .map_err(std::io::Error::other)?;
    fuigo_config::fs_atomic::write_atomically(&path, &body, Some(0o600))
}

/// The input limits a provider reported for its cached ids (positive values only).
pub fn cached_context_windows(
    home: &Path,
    provider_id: &str,
) -> std::collections::BTreeMap<String, u64> {
    let Ok(bytes) = std::fs::read(cache_path(home, provider_id)).or_else(|e| {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(e);
        }
        std::fs::read(cache_path(home, &provider_id.to_ascii_lowercase()))
    }) else {
        return Default::default();
    };
    if bytes.len() > 1024 * 1024 {
        return Default::default();
    }
    serde_json::from_slice::<Cache>(&bytes)
        .map(|c| c.context_windows)
        .unwrap_or_default()
}

pub fn cache_is_stale(home: &Path, provider_id: &str) -> bool {
    let Ok(bytes) = std::fs::read(cache_path(home, provider_id)).or_else(|e| {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(e);
        }
        std::fs::read(cache_path(home, &provider_id.to_ascii_lowercase()))
    }) else {
        return true;
    };
    serde_json::from_slice::<Cache>(&bytes)
        .map(|c| now().saturating_sub(c.fetched_at) > STALE_SECS)
        .unwrap_or(true)
}

/// A model that cannot hold a chat is not offered: embeddings, speech, image and moderation models.
fn is_chat_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    ![
        "embed",
        "whisper",
        "tts",
        "dall-e",
        "moderation",
        "transcribe",
        "realtime",
        "audio",
        "image",
        "davinci",
        "babbage",
        "rerank",
    ]
    .iter()
    .any(|bad| id.contains(bad))
}

/// The model IDs in a provider `/models` body: `{"data": [{"id": ..., "created": ...}]}`. Newest
/// first when the provider gives creation times, otherwise in its own order. A leading `models/`
/// (the Gemini spelling) is dropped.
pub fn parse_model_ids(body: &serde_json::Value) -> Vec<String> {
    let Some(list) = body.get("data").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut rows: Vec<(String, Option<i64>)> = list
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?;
            let id = id.strip_prefix("models/").unwrap_or(id);
            let created = item.get("created").and_then(|c| c.as_i64());
            Some((id.to_owned(), created))
        })
        .filter(|(id, _)| is_chat_model(id))
        .collect();
    // Stable: ids without a creation time keep the provider's order.
    if rows.iter().any(|(_, c)| c.is_some()) {
        rows.sort_by_key(|(_, c)| std::cmp::Reverse(c.unwrap_or(i64::MIN)));
    }
    crate::auth::subscription::catalog::sanitize_ids(rows.into_iter().map(|(id, _)| id))
}

/// The positive input limit each listed model reports (`max_input_tokens`, as gateways and Flux Router
/// spell it), keyed like [`parse_model_ids`].
fn parse_input_limits(body: &serde_json::Value) -> std::collections::BTreeMap<String, u64> {
    let Some(list) = body.get("data").and_then(|v| v.as_array()) else {
        return Default::default();
    };
    list.iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?;
            let limit = ["max_input_tokens", "maxInputTokens"]
                .iter()
                .find_map(|k| item.get(*k).and_then(serde_json::Value::as_u64))
                .filter(|w| *w > 0)?;
            Some((id.strip_prefix("models/").unwrap_or(id).to_owned(), limit))
        })
        .collect()
}

/// A provider's listed model ids and the input limits it reported for them.
type Listed = (Vec<String>, std::collections::BTreeMap<String, u64>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchError {
    /// The egress guard does not allow this destination.
    Blocked,
    Transport,
    Status(u16),
    BadBody,
}

/// `GET {base_url}/models` with the provider's own credential scheme. The key is used for this one
/// request and is not logged.
pub async fn fetch_model_ids(
    provider: &Provider,
    base_url: &str,
    key: &str,
) -> Result<Listed, FetchError> {
    get_model_ids(
        base_url,
        key,
        provider.auth_scheme == "x_api_key",
        provider.extra_headers.iter().copied(),
        provider.id == "anthropic",
    )
    .await
}

/// `GET {base_url}/models`: `x_api_key` picks the header over a bearer, `limit_1000` asks the Anthropic page size.
async fn get_model_ids<'a>(
    base_url: &str,
    key: &str,
    x_api_key: bool,
    headers: impl Iterator<Item = (&'a str, &'a str)>,
    limit_1000: bool,
) -> Result<Listed, FetchError> {
    use fuigo_extra_ca::dispatch::{AsyncRequestBuilderExt as _, DispatchError};
    // Startup and an explicit refresh can overlap.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_CONCURRENT_LISTS);
    let _slot = SLOTS.acquire().await.map_err(|_| FetchError::Transport)?;
    let url = format!("{}/models", base_url.trim().trim_end_matches('/'));
    let mut request = crate::http::shared_client().get(&url).timeout(TIMEOUT);
    request = if x_api_key {
        request.header("x-api-key", key)
    } else {
        request.bearer_auth(key)
    };
    for (name, value) in headers {
        request = request.header(name, value);
    }
    if limit_1000 {
        request = request.query(&[("limit", "1000")]);
    }
    let response = request.send_checked().await.map_err(|e| match e {
        DispatchError::Denied(_) => FetchError::Blocked,
        DispatchError::Transport(_) => FetchError::Transport,
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(FetchError::Status(status.as_u16()));
    }
    let bytes = response.bytes().await.map_err(|_| FetchError::Transport)?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(FetchError::BadBody);
    }
    let body: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| FetchError::BadBody)?;
    let ids = parse_model_ids(&body);
    if ids.is_empty() {
        return Err(FetchError::BadBody);
    }
    let mut windows = parse_input_limits(&body);
    windows.retain(|id, _| ids.contains(id));
    Ok((ids, windows))
}

/// Bind a discovered standard key to an address. An entry with its own credential must explicitly
/// name this variable to receive it; address-only entries retain their existing proxy behavior.
pub fn base_url_for(
    provider: &Provider,
    env_var: &str,
    providers: &IndexMap<String, ModelProviderConfig>,
) -> Option<String> {
    let entry = providers.get(provider.id);
    if entry.is_some_and(|p| {
        !p.env_key
            .as_ref()
            .is_some_and(|keys| keys.names().contains(&env_var))
            && (p.env_key.is_some()
                || p.auth.is_some()
                || p.auth_provider.is_some()
                || p.api_key.is_some()
                || !p.env_http_headers.is_empty()
                || !p.query_params.is_empty()
                || p.extra_headers.iter().any(|(name, value)| {
                    !provider
                        .extra_headers
                        .iter()
                        .any(|(n, v)| name.eq_ignore_ascii_case(n) && value.as_str() == *v)
                }))
    }) {
        return None;
    }
    Some(
        entry
            .and_then(|p| p.base_url.as_deref())
            .filter(|u| !u.trim().is_empty())
            .unwrap_or(provider.base_url)
            .to_owned(),
    )
}

/// One provider refreshed: how many models were listed, or why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refreshed {
    pub provider_id: &'static str,
    pub label: &'static str,
    pub result: Result<usize, FetchError>,
}

/// Refresh the model list of each provider whose key is found. `only` limits it to one provider;
/// `force` ignores the cache age. `base_url` binds a provider and discovered variable to an allowed URL;
/// `None` skips it. A provider that is fresh, or has no key, is skipped (absent from the result).
pub async fn refresh(
    home: &Path,
    lookup: impl Fn(&str) -> Option<String>,
    only: Option<&str>,
    force: bool,
    base_url: impl Fn(&Provider, &str) -> Option<String>,
) -> Vec<Refreshed> {
    stream::iter(key_requests(home, lookup, only, force, base_url))
        .buffered(MAX_CONCURRENT_LISTS)
        .collect()
        .await
}

fn key_requests(
    home: &Path,
    lookup: impl Fn(&str) -> Option<String>,
    only: Option<&str>,
    force: bool,
    base_url: impl Fn(&Provider, &str) -> Option<String>,
) -> Vec<impl Future<Output = Refreshed>> {
    let mut out = Vec::new();
    for found in key_discovery::discover_matching(&lookup, |p, var| base_url(p, var).is_some()) {
        let p = found.provider;
        if p.applies_to_configured_endpoint || only.is_some_and(|id| id != p.id) {
            continue;
        }
        if !force && !cache_is_stale(home, p.id) {
            continue;
        }
        let Some(base) = base_url(p, found.env_var) else {
            continue;
        };
        out.push(async move {
            let result = match fetch_model_ids(p, &base, found.key()).await {
                Ok((ids, windows)) => write_cached_models(home, p.id, &ids, &windows)
                    .map(|()| ids.len())
                    .map_err(|_| FetchError::BadBody),
                Err(e) => Err(e),
            };
            Refreshed {
                provider_id: p.id,
                label: p.label,
                result,
            }
        });
    }
    out
}

/// A `[model_providers.<id>]` entry whose models Fuigo lists: an id that is safe as a file name, a `base_url`, and an
/// `env_key` or a command `auth`. A literal `api_key` alone lists only built-in entries, whose own credential must
/// replace the standard key. Only an exact built-in id inherits that provider's defaults: its entry's own credential
/// lists it, at the entry's `base_url` or the provider's own, unless the entry accepts a discovered standard key
/// (see [`entry_lists_built_in`]). Differently spelled ids are independent entries.
fn listable_config_providers(
    providers: &IndexMap<String, ModelProviderConfig>,
) -> impl Iterator<Item = (&str, &ModelProviderConfig, &str, Option<&'static Provider>)> {
    providers.iter().filter_map(|(id, p)| {
        let safe_id = !id.is_empty()
            && id.len() <= 64
            && !id.starts_with('.')
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        let built_in = key_discovery::PROVIDERS
            .iter()
            .find(|b| b.id == id.as_str());
        if built_in.is_some_and(|b| b.applies_to_configured_endpoint) {
            return None;
        }
        let base = p
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .or(built_in.map(|b| b.base_url))?;
        let has_credential = p.env_key.is_some()
            || p.auth.is_some()
            || p.auth_provider.is_some()
            || (built_in.is_some() && p.api_key.is_some());
        (safe_id && has_credential).then_some((id.as_str(), p, base, built_in))
    })
}

/// A built-in provider whose standard key is found keeps its 1.0.50 `<id>-key/<model>` rows (the `/provider`
/// wizard writes `base_url` + that same `env_key`), so saved sessions and the default keep their model. Its entry lists
/// it when no standard key is accepted (a different `env_key`, command auth, or literal key).
fn entry_lists_built_in(
    built_in: Option<&'static Provider>,
    providers: &IndexMap<String, ModelProviderConfig>,
    lookup: &impl Fn(&str) -> Option<String>,
) -> bool {
    built_in.is_none_or(|b| {
        !key_discovery::discover_matching(lookup, |p, var| {
            base_url_for(p, var, providers).is_some()
        })
        .iter()
        .any(|f| f.provider.id == b.id)
    })
}

/// The name of the command helper a provider entry uses, if any: its inline `auth`, or a named `auth_provider`.
fn config_provider_auth_name(id: &str, provider: &ModelProviderConfig) -> Option<String> {
    provider.auth_provider.clone().or_else(|| {
        provider
            .auth
            .as_ref()
            .map(|_| crate::agent::model_providers::model_provider_auth_name(id))
    })
}

/// The credential for one listing request: a literal key, the `env_key` value, else a token from the command helper
/// (the same named slot the session uses, so a fresh token is reused). A subscription helper is not a command.
/// Unforced (the startup refresh), the helper is never run, only a token it already minted is used: it runs at first
/// use, never at startup.
async fn config_provider_credential(
    id: &str,
    provider: &ModelProviderConfig,
    auth_providers: &IndexMap<String, AuthProviderConfig>,
    lookup: &impl Fn(&str) -> Option<String>,
    force: bool,
) -> Option<String> {
    if let Some(key) = provider.api_key.as_ref().filter(|k| !k.trim().is_empty()) {
        return Some(key.clone());
    }
    if let Some(key) = provider.env_key.as_ref().and_then(|keys| {
        keys.names()
            .into_iter()
            .find_map(|name| lookup(name).filter(|v| !v.trim().is_empty()))
    }) {
        return Some(key);
    }
    let name = config_provider_auth_name(id, provider)?;
    let helper = auth_providers.get(&name)?;
    if helper.subscription.is_some() {
        return None;
    }
    let mut helper_ref = crate::auth::AuthProviderRef::unresolved(name);
    helper_ref.attach_trusted_config(Some(helper));
    if !force {
        return helper_ref.cached_token();
    }
    match helper_ref.ensure_fresh_token(None).await {
        super::auth_provider::ProviderRefreshOutcome::Rotated(token) => Some(token),
        _ => None,
    }
}

/// Refresh the model list of each listable `[model_providers.<id>]` entry (see [`listable_config_providers`]).
/// `only` limits it to one id; `force` ignores the cache age. An entry that is fresh, or whose credential cannot be
/// had, is skipped (absent from the result). `auth_providers` is the config's `[auth_provider.*]` table, which holds
/// each entry's inline `auth` under `model_provider:<id>`. Public for the `/provider` wizard's on-demand list.
pub async fn refresh_config_providers(
    home: &Path,
    providers: &IndexMap<String, ModelProviderConfig>,
    auth_providers: &IndexMap<String, AuthProviderConfig>,
    lookup: impl Fn(&str) -> Option<String>,
    only: Option<&str>,
    force: bool,
) -> Vec<(String, Result<usize, FetchError>)> {
    let requests = config_requests(home, providers, auth_providers, &lookup, only, force);
    stream::iter(requests)
        .buffered(MAX_CONCURRENT_LISTS)
        .filter_map(std::future::ready)
        .collect()
        .await
}

type ConfigListResult = (String, Result<usize, FetchError>);

fn config_requests(
    home: &Path,
    providers: &IndexMap<String, ModelProviderConfig>,
    auth_providers: &IndexMap<String, AuthProviderConfig>,
    lookup: &impl Fn(&str) -> Option<String>,
    only: Option<&str>,
    force: bool,
) -> Vec<impl Future<Output = Option<ConfigListResult>>> {
    let entries = listable_config_providers(providers).filter(|&(id, _, _, built_in)| {
        only.is_none_or(|wanted| wanted == id)
            && (force || cache_is_stale(home, id))
            && entry_lists_built_in(built_in, providers, lookup)
    });
    let requests = entries.map(|(id, provider, base, built_in)| async move {
        let key = config_provider_credential(id, provider, auth_providers, lookup, force).await?;
        // What the entry leaves unset comes from the built-in provider it names.
        let x_api_key = provider.auth_scheme.map_or_else(
            || built_in.is_some_and(|b| b.auth_scheme == "x_api_key"),
            |scheme| scheme == fuigo_sampler::config::AuthScheme::XApiKey,
        );
        let preset_headers = built_in
            .filter(|_| provider.extra_headers.is_empty())
            .map_or(&[][..], |b| b.extra_headers);
        let headers = provider
            .extra_headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .chain(preset_headers.iter().copied());
        let anthropic = built_in.is_some_and(|b| b.id == "anthropic");
        let result = match get_model_ids(base, &key, x_api_key, headers, anthropic).await {
            Ok((ids, windows)) => write_cached_models(home, id, &ids, &windows)
                .map(|()| ids.len())
                .map_err(|_| FetchError::BadBody),
            Err(e) => Err(e),
        };
        Some((id.to_owned(), result))
    });
    requests.collect()
}

/// Whether `FUIGO_DISABLE_MODEL_REFRESH` turns the background model-list fetches off: any
/// non-empty value except `0`. Shared with the subscription catalogue refresh so both fetches
/// read the switch the same way.
pub fn model_refresh_disabled(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

pub async fn refresh_stale(
    providers: &IndexMap<String, ModelProviderConfig>,
    auth_providers: &IndexMap<String, AuthProviderConfig>,
) -> Vec<(String, bool)> {
    refresh_lists(providers, auth_providers, false, |_, _| {}).await
}

pub async fn refresh_config_providers_forced(
    providers: &IndexMap<String, ModelProviderConfig>,
    auth_providers: &IndexMap<String, AuthProviderConfig>,
) -> bool {
    refresh_lists(providers, auth_providers, true, |_, _| {})
        .await
        .iter()
        .any(|(_, listed)| *listed)
}

pub(crate) async fn refresh_lists(
    providers: &IndexMap<String, ModelProviderConfig>,
    auth_providers: &IndexMap<String, AuthProviderConfig>,
    force: bool,
    publish: impl FnMut(&str, bool),
) -> Vec<(String, bool)> {
    let Some(home) = fuigo_dirs::resolve_fuigo_home() else {
        return Vec::new();
    };
    refresh_all_in(
        Path::new(&home),
        |name| std::env::var(name).ok(),
        model_refresh_disabled(std::env::var_os("FUIGO_DISABLE_MODEL_REFRESH").as_deref()),
        force,
        providers,
        auth_providers,
        publish,
    )
    .await
}

#[cfg(test)]
async fn refresh_stale_in(
    home: &Path,
    lookup: impl Fn(&str) -> Option<String>,
    disabled: bool,
    providers: &IndexMap<String, ModelProviderConfig>,
    auth_providers: &IndexMap<String, AuthProviderConfig>,
) -> Vec<(String, bool)> {
    refresh_all_in(
        home,
        lookup,
        disabled,
        false,
        providers,
        auth_providers,
        |_, _| {},
    )
    .await
}

async fn refresh_all_in(
    home: &Path,
    lookup: impl Fn(&str) -> Option<String>,
    disabled: bool,
    force: bool,
    providers: &IndexMap<String, ModelProviderConfig>,
    auth_providers: &IndexMap<String, AuthProviderConfig>,
    mut publish: impl FnMut(&str, bool),
) -> Vec<(String, bool)> {
    if disabled {
        return Vec::new();
    }
    let keyed = key_requests(home, &lookup, None, force, |p, var| {
        base_url_for(p, var, providers)
    })
    .into_iter()
    .map(|request| {
        request
            .map(|r| Some((r.provider_id.to_owned(), r.result)))
            .left_future()
    });
    let configured = config_requests(home, providers, auth_providers, &lookup, None, force)
        .into_iter()
        .map(FutureExt::right_future);
    let requests: Vec<_> = keyed.chain(configured).collect();
    let mut answers = stream::iter(requests).buffer_unordered(MAX_CONCURRENT_LISTS);
    let mut listed = Vec::new();
    while let Some(answer) = answers.next().await {
        if let Some((id, result)) = answer {
            publish(&id, result.is_ok());
            listed.push((id, result.is_ok()));
        }
    }
    listed
}

fn parse_serde<T: serde::de::DeserializeOwned>(spelling: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(spelling.to_owned())).ok()
}

/// OpenAI's own endpoint rejects function tools for its reasoning models on `/chat/completions`, so
/// those rows use Responses, as the ChatGPT subscription does. Proxies and older or search models keep
/// the provider's protocol.
fn openai_reasoning_backend(
    provider: &Provider,
    base: &str,
    id: &str,
) -> Option<fuigo_sampler::ApiBackend> {
    let id = id.to_ascii_lowercase();
    (provider.id == "openai"
        && base.trim_end_matches('/') == provider.base_url
        && crate::agent::config::is_openai_model_slug(&id)
        && !id.contains("search")
        && !["gpt-3", "gpt-4", "chatgpt-4"]
            .iter()
            .any(|old| id.starts_with(old)))
    .then_some(fuigo_sampler::ApiBackend::Responses)
}

/// OpenAI refuses reasoning summaries to an API-key organization that is not verified, which would fail every
/// turn, so API-key rows moved to Responses ask for none. A user's own `[model.<key>]` table, which
/// replaces the listed row, can still ask for one with `reasoning_summary`.
fn no_summary_on_api_key(on_responses: bool) -> Option<fuigo_sampling_types::ReasoningSummary> {
    on_responses.then_some(fuigo_sampling_types::ReasoningSummary::None)
}

/// `[model.<key>]` overrides for the models each found key reaches: keys `<provider>-key/<id>`.
/// Routed with the variable NAME (`env_key`), the provider's own wire protocol and credential scheme.
/// Then the models each listable `[model_providers.<id>]` entry reaches: keys `<id>/<model>`, routed through that
/// entry (`model_provider`), so its endpoint, credential, headers and window apply.
/// Local state only (the cache next to the credential store); an id the user already routes
/// through that provider by hand is not repeated. `user_models` is the user's own `[model.*]`;
/// `providers` the config's `[model_providers.*]`.
pub fn model_overrides(
    home: &Path,
    lookup: impl Fn(&str) -> Option<String>,
    providers: &IndexMap<String, ModelProviderConfig>,
    user_models: &indexmap::IndexMap<String, ConfigModelOverride>,
) -> Vec<(String, ConfigModelOverride)> {
    model_overrides_with_windows(home, lookup, providers, user_models)
        .into_iter()
        .map(|(key, row, _)| (key, row))
        .collect()
}

/// [`model_overrides`] with the input limit the provider reported for each row's model, if any. The limit is
/// a report for the row's endpoint, not a user setting, so it never rides on the override itself.
pub fn model_overrides_with_windows(
    home: &Path,
    lookup: impl Fn(&str) -> Option<String>,
    providers: &IndexMap<String, ModelProviderConfig>,
    user_models: &indexmap::IndexMap<String, ConfigModelOverride>,
) -> Vec<(String, ConfigModelOverride, Option<u64>)> {
    let mut out = Vec::new();
    // As for a found key: an `env_key` whose variable is unset offers nothing.
    let configured: Vec<_> = listable_config_providers(providers)
        .filter(|(_, provider, _, built_in)| {
            entry_lists_built_in(*built_in, providers, &lookup)
                && (provider.auth.is_some()
                    || provider.auth_provider.is_some()
                    || provider.api_key.is_some()
                    || provider.env_key.as_ref().is_some_and(|keys| {
                        keys.names()
                            .into_iter()
                            .any(|name| lookup(name).is_some_and(|v| !v.trim().is_empty()))
                    }))
        })
        .collect();
    for found in key_discovery::discover_matching(&lookup, |p, var| {
        base_url_for(p, var, providers).is_some()
    }) {
        let p = found.provider;
        if p.applies_to_configured_endpoint
            || configured
                .iter()
                .any(|(_, _, _, b)| b.is_some_and(|b| b.id == p.id))
        {
            continue;
        }
        let Some(base) = base_url_for(p, found.env_var, providers) else {
            continue;
        };
        let windows = cached_context_windows(home, p.id);
        for id in cached_model_ids(home, p.id) {
            let by_hand = user_models.values().any(|m| {
                m.model.as_deref() == Some(id.as_str())
                    && (m.model_provider.as_deref() == Some(p.id)
                        || m.env_key.as_ref().and_then(|e| e.primary()) == Some(found.env_var))
            });
            if by_hand {
                continue;
            }
            let responses = openai_reasoning_backend(p, &base, &id);
            out.push((
                format!("{}-key/{id}", p.id),
                ConfigModelOverride {
                    model: Some(id.clone()),
                    base_url: Some(base.clone()),
                    name: Some(format!("{id} ({} key)", p.label)),
                    env_key: Some(EnvKeys::single(found.env_var)),
                    reasoning_summary: no_summary_on_api_key(responses.is_some()),
                    api_backend: responses.or_else(|| parse_serde(p.api_backend)),
                    auth_scheme: parse_serde(p.auth_scheme),
                    extra_headers: p
                        .extra_headers
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect(),
                    max_completion_tokens: p.max_completion_tokens,
                    ..Default::default()
                },
                windows.get(&id).copied(),
            ));
        }
    }
    for (pid, provider, base, built_in) in configured {
        // A built-in id keeps its wire defaults even at a custom address; explicit entry fields win.
        let preset = built_in;
        let windows = cached_context_windows(home, pid);
        for id in cached_model_ids(home, pid) {
            let by_hand = user_models.values().any(|m| {
                m.model.as_deref() == Some(id.as_str()) && m.model_provider.as_deref() == Some(pid)
            });
            if by_hand {
                continue;
            }
            let responses = preset
                .filter(|_| provider.api_backend.is_none())
                .and_then(|b| openai_reasoning_backend(b, base, &id));
            out.push((
                format!("{pid}/{id}"),
                ConfigModelOverride {
                    model: Some(id.clone()),
                    model_provider: Some(pid.to_owned()),
                    name: Some(format!("{id} ({pid})")),
                    base_url: preset.map(|_| base.to_owned()),
                    reasoning_summary: no_summary_on_api_key(responses.is_some()),
                    api_backend: responses.or_else(|| {
                        preset
                            .filter(|_| provider.api_backend.is_none())
                            .and_then(|b| parse_serde(b.api_backend))
                    }),
                    auth_scheme: preset
                        .filter(|_| provider.auth_scheme.is_none())
                        .and_then(|b| parse_serde(b.auth_scheme)),
                    extra_headers: preset
                        .filter(|_| provider.extra_headers.is_empty())
                        .map(|b| {
                            b.extra_headers
                                .iter()
                                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                                .collect()
                        })
                        .unwrap_or_default(),
                    ..Default::default()
                },
                windows.get(&id).copied(),
            ));
        }
    }
    out
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        extract::State,
        http::{HeaderMap, StatusCode, Uri},
        routing::{get, post},
    };
    use std::sync::{Arc, Mutex};

    const OPENAI_KEY: &str = "sk\x2dtest-openai-key-0123456789";
    const ANTHROPIC_KEY: &str = "sk\x2dant-test-key-0123456789";

    /// One recorded request: its path and its headers.
    type Request = (String, Vec<(String, String)>);

    #[derive(Clone, Default)]
    struct Seen(Arc<Mutex<Vec<Request>>>);

    /// A mock provider: records the path and headers of each request and answers `body`.
    async fn mock(body: serde_json::Value) -> (String, Seen) {
        let seen = Seen::default();
        let app =
            Router::new()
                .route(
                    "/v1/models",
                    get(
                        |State((seen, body)): State<(Seen, serde_json::Value)>,
                         headers: HeaderMap| async move {
                            let hs = headers
                                .iter()
                                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_owned()))
                                .collect();
                            seen.0.lock().unwrap().push(("/v1/models".into(), hs));
                            axum::Json(body)
                        },
                    ),
                )
                .route("/v1/chat/completions", post(record_chat))
                .route("/v1/messages", post(record_chat))
                .with_state((seen.clone(), body));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/v1"), seen)
    }

    // A terminal HTTP error avoids response-fixture dependencies while exercising the real sampler transport.
    async fn record_chat(
        State((seen, _)): State<(Seen, serde_json::Value)>,
        uri: Uri,
        headers: HeaderMap,
    ) -> StatusCode {
        let hs = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_owned()))
            .collect();
        seen.0.lock().unwrap().push((uri.path().to_owned(), hs));
        StatusCode::BAD_REQUEST
    }

    fn saw_only_credential(seen: &Seen, expected: &str, x_api_key: bool) {
        let requests = seen.0.lock().unwrap();
        assert!(!requests.is_empty());
        let (header, value) = if x_api_key {
            ("x-api-key", expected.to_owned())
        } else {
            ("authorization", format!("Bearer {expected}"))
        };
        // Boolean assertions intentionally never print credentials, even when they fail.
        let other_header = if x_api_key {
            "authorization"
        } else {
            "x-api-key"
        };
        assert!(
            requests.iter().all(|(_, hs)| {
                hs.iter().any(|(k, v)| k == header && v == &value)
                    && !hs.iter().any(|(k, _)| k == other_header)
            }),
            "unexpected credential headers"
        );
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    fn provider(id: &str) -> &'static Provider {
        key_discovery::PROVIDERS
            .iter()
            .find(|p| p.id == id)
            .unwrap()
    }

    #[test]
    fn the_models_body_keeps_chat_models_newest_first_and_drops_the_rest() {
        let body = serde_json::json!({ "data": [
            { "id": "gpt-4o", "created": 100 },
            { "id": "text-embedding-3-small", "created": 400 },
            { "id": "gpt-5", "created": 300 },
            { "id": "whisper-1", "created": 50 },
            { "id": "models/gemini-2.5-pro", "created": 200 },
            { "id": "bad id with spaces", "created": 999 },
        ]});
        assert_eq!(
            parse_model_ids(&body),
            ["gpt-5", "gemini-2.5-pro", "gpt-4o"]
        );
        // No creation times: the provider's own order stands.
        let plain = serde_json::json!({ "data": [{ "id": "b" }, { "id": "a" }] });
        assert_eq!(parse_model_ids(&plain), ["b", "a"]);
        assert!(parse_model_ids(&serde_json::json!({ "nope": 1 })).is_empty());
    }

    #[tokio::test]
    async fn a_key_lists_its_providers_models_from_the_mock_and_caches_ids_only() {
        let home = tempfile::tempdir().unwrap();
        let (base, seen) = mock(serde_json::json!({ "data": [
            { "id": "gpt-5", "created": 2 }, { "id": "gpt-4o", "created": 1 }
        ]}))
        .await;
        let pairs = [("OPENAI_API_KEY", OPENAI_KEY)];
        let got = refresh(home.path(), env(&pairs), None, false, |_, _| {
            Some(base.clone())
        })
        .await;
        assert_eq!(
            got.len(),
            1,
            "only the provider whose key is set is asked: {got:?}"
        );
        assert_eq!((got[0].provider_id, got[0].result), ("openai", Ok(2)));
        // The provider was asked once, with the bearer scheme.
        let seen = seen.0.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let auth = seen[0]
            .1
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str());
        assert_eq!(auth, Some(format!("Bearer {OPENAI_KEY}").as_str()));
        // Cached IDs, and no secret anywhere in the cache.
        assert_eq!(cached_model_ids(home.path(), "openai"), ["gpt-5", "gpt-4o"]);
        let raw = std::fs::read_to_string(cache_path(home.path(), "openai")).unwrap();
        assert!(!raw.contains(OPENAI_KEY) && !raw.contains("sk-"), "{raw}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(cache_path(home.path(), "openai"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "owner-only cache");
        }
    }

    #[tokio::test]
    async fn a_fresh_cache_is_not_asked_again_and_no_key_asks_nobody() {
        let home = tempfile::tempdir().unwrap();
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "gpt-5" }] })).await;
        let pairs = [("OPENAI_API_KEY", OPENAI_KEY)];
        refresh(home.path(), env(&pairs), None, false, |_, _| {
            Some(base.clone())
        })
        .await;
        let again = refresh(home.path(), env(&pairs), None, false, |_, _| {
            Some(base.clone())
        })
        .await;
        assert!(again.is_empty(), "fresh cache: not asked again");
        assert_eq!(seen.0.lock().unwrap().len(), 1);
        // `force` (a login) asks again.
        let forced = refresh(home.path(), env(&pairs), Some("openai"), true, |_, _| {
            Some(base.clone())
        })
        .await;
        assert_eq!(forced.len(), 1);
        assert_eq!(seen.0.lock().unwrap().len(), 2);
        // No key: nothing is sent.
        let other = tempfile::tempdir().unwrap();
        let none = refresh(other.path(), env(&[]), None, true, |_, _| {
            Some(base.clone())
        })
        .await;
        assert!(none.is_empty());
        assert_eq!(seen.0.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn anthropic_is_asked_with_its_own_key_header_and_a_failure_keeps_the_cache() {
        let home = tempfile::tempdir().unwrap();
        write_cached_model_ids(home.path(), "anthropic", &["claude-old".to_owned()]).unwrap();
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "claude-new" }] })).await;
        let pairs = [("ANTHROPIC_API_KEY", ANTHROPIC_KEY)];
        let got = refresh(home.path(), env(&pairs), Some("anthropic"), true, |_, _| {
            Some(base.clone())
        })
        .await;
        assert_eq!(got[0].result, Ok(1));
        let headers = seen.0.lock().unwrap()[0].1.clone();
        let find = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        assert_eq!(find("x-api-key").as_deref(), Some(ANTHROPIC_KEY));
        assert!(find("anthropic-version").is_some());
        assert!(
            find("authorization").is_none(),
            "Anthropic does not take a bearer"
        );
        // The server goes away: the refresh fails and the earlier list stands.
        let dead = "http://127.0.0.1:9/v1".to_owned();
        let failed = refresh(home.path(), env(&pairs), Some("anthropic"), true, |_, _| {
            Some(dead.clone())
        })
        .await;
        assert!(failed[0].result.is_err());
        assert_eq!(cached_model_ids(home.path(), "anthropic"), ["claude-new"]);
    }

    #[test]
    fn listed_models_become_env_key_routes_without_the_secret_and_skip_hand_written_ones() {
        let home = tempfile::tempdir().unwrap();
        write_cached_model_ids(home.path(), "openai", &["gpt-5".into(), "gpt-4o".into()]).unwrap();
        write_cached_model_ids(home.path(), "anthropic", &["claude-x".into()]).unwrap();
        let pairs = [
            ("OPENAI_API_KEY", OPENAI_KEY),
            ("ANTHROPIC_API_KEY", ANTHROPIC_KEY),
        ];
        let mut mine = indexmap::IndexMap::new();
        mine.insert(
            "my-gpt-4o".to_owned(),
            ConfigModelOverride {
                model: Some("gpt-4o".into()),
                model_provider: Some("openai".into()),
                ..Default::default()
            },
        );
        let got = model_overrides(home.path(), env(&pairs), &IndexMap::new(), &mine);
        let keys: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["anthropic-key/claude-x", "openai-key/gpt-5"],
            "hand-written gpt-4o is not repeated"
        );
        let (_, openai) = got.iter().find(|(k, _)| k == "openai-key/gpt-5").unwrap();
        assert_eq!(
            openai.base_url.as_deref(),
            Some(provider("openai").base_url)
        );
        assert_eq!(
            openai.env_key.as_ref().and_then(|e| e.primary()),
            Some("OPENAI_API_KEY")
        );
        assert_eq!(openai.name.as_deref(), Some("gpt-5 (OpenAI key)"));
        assert!(
            openai.api_key.is_none(),
            "the secret never enters the override"
        );
        let (_, anthropic) = got
            .iter()
            .find(|(k, _)| k == "anthropic-key/claude-x")
            .unwrap();
        assert!(anthropic.api_backend.is_some() && anthropic.auth_scheme.is_some());
        assert!(anthropic.extra_headers.contains_key("anthropic-version"));
        // A user's [model_providers.openai].base_url wins; no key means no entries.
        let proxied = model_overrides(
            home.path(),
            env(&pairs),
            &IndexMap::from([(
                "openai".to_owned(),
                ModelProviderConfig {
                    base_url: Some("http://proxy.test/v1".to_owned()),
                    ..Default::default()
                },
            )]),
            &Default::default(),
        );
        assert_eq!(
            proxied
                .iter()
                .find(|(k, _)| k == "openai-key/gpt-5")
                .unwrap()
                .1
                .base_url
                .as_deref(),
            Some("http://proxy.test/v1")
        );
        assert!(
            model_overrides(home.path(), env(&[]), &IndexMap::new(), &Default::default())
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_gateway_listing_keeps_each_reported_input_limit_beside_its_id() {
        let home = tempfile::tempdir().unwrap();
        let (base, _) = mock(serde_json::json!({ "data": [
            { "id": "corp-small", "max_input_tokens": 32768 },
            { "id": "corp-zero", "max_input_tokens": 0 },
            { "id": "corp-big" }
        ]}))
        .await;
        let providers = IndexMap::from([("gw".to_owned(), gateway(&base, Some("GW_KEY"), None))]);
        let pairs = [("GW_KEY", "gw-key-0123456789")];
        let got = refresh_config_providers(
            home.path(),
            &providers,
            &IndexMap::new(),
            env(&pairs),
            None,
            true,
        )
        .await;
        assert_eq!(got, [("gw".to_owned(), Ok(3))]);
        let rows =
            model_overrides_with_windows(home.path(), env(&pairs), &providers, &Default::default());
        let window = |key: &str| rows.iter().find(|(k, _, _)| k == key).unwrap().2;
        assert_eq!(window("gw/corp-small"), Some(32_768));
        assert_eq!(window("gw/corp-zero"), None, "a zero limit is no report");
        assert_eq!(window("gw/corp-big"), None);
        assert!(
            rows.iter().all(|(_, row, _)| row.context_window.is_none()),
            "a reported limit is not a user window"
        );
    }

    #[test]
    fn openai_key_reasoning_models_use_responses_and_proxies_keep_chat_completions() {
        use fuigo_sampler::ApiBackend;
        let home = tempfile::tempdir().unwrap();
        let ids = ["gpt-6.2-astra", "o3", "gpt-4o", "gpt-5-search-api"];
        let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
        write_cached_model_ids(home.path(), "openai", &ids).unwrap();
        write_cached_model_ids(home.path(), "corp", &ids).unwrap();
        let pairs = [("OPENAI_API_KEY", OPENAI_KEY), ("CORP_KEY", "corp-secret")];
        let backend = |rows: &[(String, ConfigModelOverride)], key: &str| {
            rows.iter()
                .find(|(k, _)| k == key)
                .unwrap_or_else(|| panic!("{key} missing"))
                .1
                .api_backend
                .clone()
        };
        let corp = (
            "corp".to_owned(),
            ModelProviderConfig {
                base_url: Some("http://corp.test/v1".to_owned()),
                env_key: Some(EnvKeys::single("CORP_KEY")),
                ..Default::default()
            },
        );
        let rows = model_overrides(
            home.path(),
            env(&pairs),
            &IndexMap::from([corp.clone()]),
            &Default::default(),
        );
        let chat = Some(ApiBackend::ChatCompletions);
        assert_eq!(
            backend(&rows, "openai-key/gpt-6.2-astra"),
            Some(ApiBackend::Responses)
        );
        assert_eq!(backend(&rows, "openai-key/o3"), Some(ApiBackend::Responses));
        assert_eq!(backend(&rows, "openai-key/gpt-4o"), chat);
        assert_eq!(backend(&rows, "openai-key/gpt-5-search-api"), chat);
        // Rows moved to Responses ask for no reasoning summary (an unverified organization is refused one).
        let summary = |key: &str| {
            rows.iter()
                .find(|(k, _)| k == key)
                .unwrap()
                .1
                .reasoning_summary
        };
        let none = Some(fuigo_sampling_types::ReasoningSummary::None);
        assert_eq!(summary("openai-key/o3"), none);
        assert_eq!(summary("openai-key/gpt-6.2-astra"), none);
        assert_eq!(summary("openai-key/gpt-4o"), None);
        assert_eq!(summary("corp/gpt-6.2-astra"), None);
        // An OpenAI-compatible provider keeps its own protocol for the same ids.
        assert_eq!(backend(&rows, "corp/gpt-6.2-astra"), None);
        // OpenAI's key at a proxy address keeps chat completions.
        let proxy = (
            "openai".to_owned(),
            ModelProviderConfig {
                base_url: Some("http://proxy.test/v1".to_owned()),
                ..Default::default()
            },
        );
        let proxied = model_overrides(
            home.path(),
            env(&pairs),
            &IndexMap::from([proxy]),
            &Default::default(),
        );
        assert_eq!(backend(&proxied, "openai-key/gpt-6.2-astra"), chat);
    }

    /// The backend survives resolution: an OpenAI key row of a reasoning model resolves to Responses and an
    /// OpenAI-compatible provider's row of the same id stays on chat completions.
    #[test]
    fn openai_key_reasoning_rows_resolve_to_responses_and_compatible_rows_do_not() {
        use crate::agent::config::{Config, resolve_model_list};
        use fuigo_sampler::ApiBackend;
        let home = tempfile::tempdir().unwrap();
        let ids = ["gpt-6.9-probe".to_owned()];
        write_cached_model_ids(home.path(), "openai", &ids).unwrap();
        write_cached_model_ids(home.path(), "corp", &ids).unwrap();
        let pairs = [("OPENAI_API_KEY", OPENAI_KEY), ("CORP_KEY", "corp-secret")];
        let mut cfg = Config::default();
        cfg.model_providers.insert(
            "corp".to_owned(),
            ModelProviderConfig {
                base_url: Some("http://corp.test/v1".to_owned()),
                env_key: Some(EnvKeys::single("CORP_KEY")),
                ..Default::default()
            },
        );
        let rows = model_overrides(
            home.path(),
            env(&pairs),
            &cfg.model_providers,
            &Default::default(),
        );
        cfg.config_models.extend(rows);
        let resolved = resolve_model_list(&cfg, None);
        assert_eq!(
            resolved["openai-key/gpt-6.9-probe"].info.api_backend,
            ApiBackend::Responses
        );
        assert_eq!(
            resolved["corp/gpt-6.9-probe"].info.api_backend,
            ApiBackend::ChatCompletions
        );
        assert_eq!(
            resolved["openai-key/gpt-6.9-probe"].info.reasoning_summary,
            Some(fuigo_sampling_types::ReasoningSummary::None)
        );
        assert_eq!(resolved["corp/gpt-6.9-probe"].info.reasoning_summary, None);
    }

    /// `/models` lists a provider found only by its standard key, even while its cache is fresh.
    #[tokio::test]
    async fn a_forced_refresh_lists_a_found_key_provider_with_a_fresh_cache() {
        let home = tempfile::tempdir().unwrap();
        write_cached_model_ids(home.path(), "openai", &["gpt-old".to_owned()]).unwrap();
        assert!(!cache_is_stale(home.path(), "openai"));
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "gpt-new" }] })).await;
        let pairs = [("OPENAI_API_KEY", OPENAI_KEY)];
        let providers = IndexMap::from([(
            "openai".to_owned(),
            ModelProviderConfig {
                base_url: Some(base),
                ..Default::default()
            },
        )]);
        let lazy = refresh_all_in(
            home.path(),
            env(&pairs),
            false,
            false,
            &providers,
            &IndexMap::new(),
            |_, _| {},
        )
        .await;
        assert!(lazy.is_empty() && seen.0.lock().unwrap().is_empty());
        let forced = refresh_all_in(
            home.path(),
            env(&pairs),
            false,
            true,
            &providers,
            &IndexMap::new(),
            |_, _| {},
        )
        .await;
        assert_eq!(forced, [("openai".to_owned(), true)]);
        assert_eq!(cached_model_ids(home.path(), "openai"), ["gpt-new"]);
    }

    #[tokio::test]
    async fn the_disable_switch_stops_the_background_fetch_and_keeps_the_cache() {
        let home = tempfile::tempdir().unwrap();
        write_cached_model_ids(home.path(), "openai", &["cached-model".to_owned()]).unwrap();
        // Make the cache stale so only the switch can stop the request.
        let stale = now() - STALE_SECS - 10;
        let path = cache_path(home.path(), "openai");
        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        raw["fetched_at"] = stale.into();
        std::fs::write(&path, raw.to_string()).unwrap();
        assert!(cache_is_stale(home.path(), "openai"), "{raw}");
        let (base, seen) =
            mock(serde_json::json!({ "data": [{ "id": "gpt-5", "created": 1 }]})).await;
        let pairs = [("OPENAI_API_KEY", OPENAI_KEY)];
        let providers = IndexMap::from([(
            "openai".to_owned(),
            ModelProviderConfig {
                base_url: Some(base.clone()),
                ..Default::default()
            },
        )]);
        let none = IndexMap::new();

        let done = refresh_stale_in(home.path(), env(&pairs), true, &providers, &none).await;
        assert!(done.is_empty());
        assert!(seen.0.lock().unwrap().is_empty(), "switch on: no request");
        assert_eq!(cached_model_ids(home.path(), "openai"), ["cached-model"]);

        // Control: the same setup with the switch off does ask.
        let done = refresh_stale_in(home.path(), env(&pairs), false, &providers, &none).await;
        assert_eq!(done, [("openai".to_owned(), true)]);
        assert_eq!(seen.0.lock().unwrap().len(), 1);
    }

    fn gateway(base: &str, env_key: Option<&str>, api_key: Option<&str>) -> ModelProviderConfig {
        ModelProviderConfig {
            base_url: Some(base.to_owned()),
            env_key: env_key.map(EnvKeys::single),
            api_key: api_key.map(str::to_owned),
            ..Default::default()
        }
    }

    /// W-CLI-44: only a `[model_providers.<id>]` entry whose id is a safe file name and whose credential stays out of
    /// the config file is listed; its rows name the entry, never the secret. (A built-in id is listed too since R-101:
    /// `r101_a_built_in_id_with_a_configured_env_key_lists_with_it`.)
    #[tokio::test]
    async fn only_safe_non_built_in_config_providers_with_a_kept_out_credential_are_listed() {
        let home = tempfile::tempdir().unwrap();
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "gw-model" }] })).await;
        let providers = IndexMap::from([
            ("../escape".to_owned(), gateway(&base, Some("GW_KEY"), None)),
            (
                "literal".to_owned(),
                gateway(&base, None, Some(concat!("sk-", "literal"))),
            ),
            ("gw".to_owned(), gateway(&base, Some("GW_KEY"), None)),
        ]);
        let pairs = [("GW_KEY", "gw-key-0123456789")];
        let got = refresh_config_providers(
            home.path(),
            &providers,
            &IndexMap::new(),
            env(&pairs),
            None,
            true,
        )
        .await;
        assert_eq!(got, [("gw".to_owned(), Ok(1))]);
        assert_eq!(
            seen.0.lock().unwrap().len(),
            1,
            "one request, for `gw` only"
        );
        let written: Vec<_> = std::fs::read_dir(home.path().join("provider-keys"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            written,
            ["models-gw.json"],
            "nothing written for another id"
        );
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 1);

        let rows = model_overrides(home.path(), env(&pairs), &providers, &Default::default());
        let keys: Vec<&str> = rows.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["gw/gw-model"]);
        let row = &rows[0].1;
        assert_eq!(
            row.model_provider.as_deref(),
            Some("gw"),
            "routed through the entry"
        );
        assert!(row.base_url.is_none() && row.env_key.is_none() && row.api_key.is_none());
        // A row the user routes through that entry by hand is not repeated.
        let mine = IndexMap::from([(
            "mine".to_owned(),
            ConfigModelOverride {
                model: Some("gw-model".into()),
                model_provider: Some("gw".into()),
                ..Default::default()
            },
        )]);
        assert!(model_overrides(home.path(), env(&pairs), &providers, &mine).is_empty());
        // The variable is unset now: the cached list offers nothing.
        assert!(model_overrides(home.path(), env(&[]), &providers, &Default::default()).is_empty());
    }

    /// W-CLI-33/35: an entry whose credential is a command helper lists with the helper's token.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_config_provider_with_command_auth_lists_with_the_helpers_token() {
        let home = tempfile::tempdir().unwrap();
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "vx-model" }] })).await;
        let helper = AuthProviderConfig {
            command: "printf".to_owned(),
            args: Some(vec!["cmd-token-0123456789".to_owned()]),
            ..Default::default()
        };
        let providers = IndexMap::from([(
            "vx".to_owned(),
            ModelProviderConfig {
                base_url: Some(base.clone()),
                auth: Some(helper.clone()),
                ..Default::default()
            },
        )]);
        let auth_providers = IndexMap::from([(
            crate::agent::model_providers::model_provider_auth_name("vx"),
            helper,
        )]);
        let got = refresh_config_providers(
            home.path(),
            &providers,
            &auth_providers,
            env(&[]),
            None,
            true,
        )
        .await;
        assert_eq!(got, [("vx".to_owned(), Ok(1))]);
        let headers = seen.0.lock().unwrap()[0].1.clone();
        let auth = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str());
        assert_eq!(auth, Some("Bearer cmd-token-0123456789"));
        let raw = std::fs::read_to_string(cache_path(home.path(), "vx")).unwrap();
        assert!(!raw.contains("cmd-token"), "{raw}");
    }

    #[test]
    fn the_switch_reads_any_non_empty_value_but_zero() {
        use std::ffi::OsStr;
        assert!(!model_refresh_disabled(None));
        assert!(!model_refresh_disabled(Some(OsStr::new(""))));
        assert!(!model_refresh_disabled(Some(OsStr::new("0"))));
        assert!(model_refresh_disabled(Some(OsStr::new("1"))));
        assert!(model_refresh_disabled(Some(OsStr::new("true"))));
    }

    /// A differently spelled id is an independent gateway, not the built-in provider.
    #[tokio::test]
    async fn provkey_r317_mixed_case_gateway_keeps_standard_key_at_official_address() {
        use crate::agent::config::Config;

        let home = tempfile::tempdir().unwrap();
        let (gateway_base, gateway_seen) =
            mock(serde_json::json!({"data": [{"id": "gateway-chat"}]})).await;
        let (official_base, official_seen) =
            mock(serde_json::json!({"data": [{"id": "official-chat"}]})).await;
        let raw: toml::Value = toml::from_str(&format!(
            "[model_providers.OpenAI]\nbase_url = \"{gateway_base}\"\nenv_key = \"GATEWAY_KEY\"\n"
        ))
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        let gateway_key = "g".repeat(32);
        let pairs = [
            ("OPENAI_API_KEY", OPENAI_KEY),
            ("GATEWAY_KEY", gateway_key.as_str()),
        ];
        let listed = refresh(home.path(), env(&pairs), Some("openai"), true, |p, var| {
            let target = base_url_for(p, var, &cfg.model_providers);
            assert_eq!(target.as_deref(), Some(p.base_url));
            // Stand in for the verified official address without using the network outside loopback.
            target.map(|_| official_base.clone())
        })
        .await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].result, Ok(1));
        let listed = refresh_config_providers(
            home.path(),
            &cfg.model_providers,
            &cfg.auth_providers,
            env(&pairs),
            Some("OpenAI"),
            true,
        )
        .await;
        assert_eq!(listed, [("OpenAI".to_owned(), Ok(1))]);
        assert!(
            refresh(home.path(), env(&pairs), Some("OpenAI"), true, |_, _| {
                Some(official_base.clone())
            })
            .await
            .is_empty()
        );
        assert!(
            refresh_config_providers(
                home.path(),
                &cfg.model_providers,
                &cfg.auth_providers,
                env(&pairs),
                Some("openai"),
                true,
            )
            .await
            .is_empty()
        );
        saw_only_credential(&gateway_seen, &gateway_key, false);
        saw_only_credential(&official_seen, OPENAI_KEY, false);
        assert_eq!(gateway_seen.0.lock().unwrap().len(), 1);
        assert_eq!(official_seen.0.lock().unwrap().len(), 1);
        let rows = model_overrides(
            home.path(),
            env(&pairs),
            &cfg.model_providers,
            &Default::default(),
        );
        assert_eq!(rows.len(), 2);
        let (_, official) = rows
            .iter()
            .find(|(id, _)| id == "openai-key/official-chat")
            .unwrap();
        assert_eq!(
            official.base_url.as_deref(),
            Some(provider("openai").base_url)
        );
        assert_eq!(
            official.env_key.as_ref().and_then(EnvKeys::primary),
            Some("OPENAI_API_KEY"),
        );
        assert!(official.model_provider.is_none());
        let (_, gateway) = rows
            .iter()
            .find(|(id, _)| id == "OpenAI/gateway-chat")
            .unwrap();
        assert_eq!(gateway.model_provider.as_deref(), Some("OpenAI"));
        assert!(gateway.env_key.is_none() && gateway.api_key.is_none());
    }

    /// HEAD accepts X-Request-Id, unlisted credential headers and query parameters, so the
    /// no-request and no-cached-key-row assertions fail for those cases. Fixed headers still work.
    #[tokio::test]
    async fn provkey_r3_any_header_or_query_blocks_standard_keys() {
        for p in key_discovery::PROVIDERS
            .iter()
            .filter(|p| !p.applies_to_configured_endpoint)
        {
            for header in [
                "Authorization",
                "aUtHoRiZaTiOn",
                "X-API-Key",
                "api-key",
                "env-custom",
                "X-Request-Id",
                "Ocp-Apim-Subscription-Key",
                "x-goog-api-key",
                "Proxy-Authorization",
                "Cookie",
                "Helicone-Auth",
                "cf-aig-authorization",
                "query",
                "fixed",
            ] {
                for names_standard in [false, true] {
                    let home = tempfile::tempdir().unwrap();
                    let (base, seen) =
                        mock(serde_json::json!({"data": [{"id": "header-chat"}]})).await;
                    write_cached_model_ids(home.path(), p.id, &["old-header-chat".into()]).unwrap();
                    std::fs::write(
                        cache_path(home.path(), p.id),
                        r#"{"fetched_at":0,"ids":["old-header-chat"]}"#,
                    )
                    .unwrap();
                    let standard = format!(
                        "{}provkey-header-0123456789",
                        p.key_prefix.unwrap_or("vendor-")
                    );
                    let pairs = [(p.env_vars[0], standard.as_str())];
                    let mut entry = gateway(&base, None, None);
                    if header == "env-custom" {
                        entry
                            .env_http_headers
                            .insert("X-Gateway-Credential".into(), "UNSET_HEADER_KEY".into());
                    } else if header == "query" {
                        entry.query_params.insert("key".into(), String::new());
                    } else if header == "fixed" {
                        entry.extra_headers = p
                            .extra_headers
                            .iter()
                            .map(|(n, v)| (n.to_ascii_uppercase(), (*v).to_owned()))
                            .collect();
                    } else {
                        entry.extra_headers.insert(header.into(), String::new());
                    }
                    if names_standard {
                        entry.env_key = Some(EnvKeys::single(p.env_vars[0]));
                    }
                    let providers = IndexMap::from([(p.id.to_owned(), entry)]);
                    let compatible = names_standard || header == "fixed";
                    assert_eq!(
                        refresh_stale_in(
                            home.path(),
                            env(&pairs),
                            false,
                            &providers,
                            &IndexMap::new(),
                        )
                        .await
                        .iter()
                        .any(|(_, listed)| *listed),
                        compatible
                    );
                    let rows =
                        model_overrides(home.path(), env(&pairs), &providers, &Default::default());
                    assert_eq!(
                        rows.iter()
                            .any(|(key, _)| key.starts_with(&format!("{}-key/", p.id))),
                        compatible
                    );
                    let forced = refresh(home.path(), env(&pairs), Some(p.id), true, |p, var| {
                        base_url_for(p, var, &providers)
                    })
                    .await;
                    assert_eq!(forced.len(), usize::from(compatible));
                    if compatible {
                        assert_eq!(seen.0.lock().unwrap().len(), 2);
                        saw_only_credential(&seen, &standard, p.auth_scheme == "x_api_key");
                    } else {
                        assert!(
                            seen.0.lock().unwrap().is_empty(),
                            "header-owned gateway received a standard-key request"
                        );
                    }
                }
            }
        }
    }

    /// HEAD chooses the first set variable before checking the binding, so a second-variable
    /// entry loses its saved `<id>-key/` row and startup lists it as a configured provider instead.
    #[tokio::test]
    async fn provkey_r3_a_named_second_standard_variable_keeps_key_rows() {
        for pid in ["google", "xai"] {
            let p = provider(pid);
            assert!(p.env_vars.len() >= 2);
            for named in p.env_vars {
                let home = tempfile::tempdir().unwrap();
                let (base, seen) = mock(serde_json::json!({"data": [{"id": "second-chat"}]})).await;
                let credentials: Vec<_> = p
                    .env_vars
                    .iter()
                    .enumerate()
                    .map(|(i, _)| {
                        format!(
                            "{}{}",
                            p.key_prefix.unwrap_or("vendor-"),
                            char::from(b'a' + i as u8).to_string().repeat(32)
                        )
                    })
                    .collect();
                let pairs: Vec<_> = p
                    .env_vars
                    .iter()
                    .zip(&credentials)
                    .map(|(name, key)| (*name, key.as_str()))
                    .collect();
                let providers =
                    IndexMap::from([(pid.to_owned(), gateway(&base, Some(*named), None))]);
                assert!(
                    refresh_stale_in(
                        home.path(),
                        env(&pairs),
                        false,
                        &providers,
                        &IndexMap::new(),
                    )
                    .await
                    .iter()
                    .any(|(_, listed)| *listed)
                );
                let rows = model_overrides(home.path(), env(&pairs), &providers, &IndexMap::new());
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].0, format!("{pid}-key/second-chat"));
                assert_eq!(
                    rows[0].1.env_key.as_ref().and_then(EnvKeys::primary),
                    Some(*named),
                );
                assert!(rows[0].1.model_provider.is_none());
                let refreshed = refresh(home.path(), env(&pairs), Some(pid), true, |p, var| {
                    base_url_for(p, var, &providers)
                })
                .await;
                assert_eq!(refreshed.len(), 1);
                assert!(
                    refresh_config_providers(
                        home.path(),
                        &providers,
                        &IndexMap::new(),
                        env(&pairs),
                        Some(pid),
                        true,
                    )
                    .await
                    .is_empty()
                );
                assert_eq!(seen.0.lock().unwrap().len(), 2);
                let chosen = pairs.iter().find(|(name, _)| name == named).unwrap().1;
                saw_only_credential(&seen, chosen, p.auth_scheme == "x_api_key");
            }
        }
    }

    /// Round 1 drops built-in defaults when base_url is set; the first Anthropic backend assertion
    /// fails. Each explicit field is also checked independently so one override cannot mask another.
    #[test]
    fn provkey_builtin_defaults_at_custom_addresses_preserve_explicit_fields() {
        for p in key_discovery::PROVIDERS
            .iter()
            .filter(|p| !p.applies_to_configured_endpoint)
        {
            for field in ["none", "backend", "scheme", "headers", "all"] {
                let home = tempfile::tempdir().unwrap();
                write_cached_model_ids(home.path(), p.id, &["wire-chat".into()]).unwrap();
                let mut entry = gateway("http://127.0.0.1:9/v1", Some("GATEWAY_KEY"), None);
                if matches!(field, "backend" | "all") {
                    entry.api_backend = Some(fuigo_sampler::ApiBackend::Responses);
                }
                if matches!(field, "scheme" | "all") {
                    entry.auth_scheme = Some(if p.auth_scheme == "x_api_key" {
                        fuigo_sampler::AuthScheme::Bearer
                    } else {
                        fuigo_sampler::AuthScheme::XApiKey
                    });
                }
                if matches!(field, "headers" | "all") {
                    entry
                        .extra_headers
                        .insert("anthropic-version".into(), "explicit-version".into());
                }
                let backend = entry
                    .api_backend
                    .clone()
                    .unwrap_or_else(|| parse_serde(p.api_backend).unwrap());
                let scheme = entry
                    .auth_scheme
                    .unwrap_or_else(|| parse_serde(p.auth_scheme).unwrap());
                let headers = if entry.extra_headers.is_empty() {
                    p.extra_headers
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect()
                } else {
                    entry.extra_headers.clone()
                };
                let providers = IndexMap::from([(p.id.to_owned(), entry)]);
                let rows = model_overrides(
                    home.path(),
                    env(&[("GATEWAY_KEY", "gateway-wire-key")]),
                    &providers,
                    &Default::default(),
                );
                assert_eq!(rows.len(), 1);
                let (key, row) = &rows[0];
                let model = row.with_provider_defaults(&providers[p.id], p.id).apply(
                    key,
                    None,
                    &Default::default(),
                );
                assert_eq!(model.info().api_backend, backend);
                assert_eq!(model.info().auth_scheme, scheme);
                assert!(
                    model.info().extra_headers == headers,
                    "wire headers did not follow entry precedence"
                );
            }
        }
    }

    /// Ordinary TOML supplies no protocol, auth scheme, or headers. Round 1 resolves the Anthropic
    /// entry to Chat Completions/Bearer, so its backend assertion fails for both literal and command
    /// credentials. The backend-aware sampler must actually send Messages/x-api-key to the mock.
    #[cfg(unix)]
    #[tokio::test]
    async fn provkey_ordinary_config_chat_uses_builtin_transport_and_own_credentials() {
        use crate::agent::config::{
            Config, resolve_credentials, resolve_model_list, sampling_config_for_model,
        };
        use fuigo_sampling_types::ConversationRequest;

        for pid in ["anthropic", "openai"] {
            for kind in ["literal", "command"] {
                let home = tempfile::tempdir().unwrap();
                let (base, seen) =
                    mock(serde_json::json!({"data": [{"id": "ordinary-chat"}]})).await;
                let helper_name = format!("provkey-ordinary-chat-{pid}");
                let credential = if kind == "literal" {
                    "api_key = \"provkey-ordinary-token\"".to_owned()
                } else {
                    format!(
                        "auth_provider = \"{helper_name}\"\n[auth_provider.\"{helper_name}\"]\ncommand = \"printf provkey-ordinary-token\"\ntoken_ttl_secs = 3600"
                    )
                };
                let raw: toml::Value = toml::from_str(&format!(
                    "[model_providers.{pid}]\nbase_url = \"{base}\"\n{credential}"
                ))
                .unwrap();
                let mut cfg =
                    Config::new_from_toml_cfg(&raw).expect("ordinary config should parse");
                let p = provider(pid);
                let pairs = [(
                    p.env_vars[0],
                    if pid == "anthropic" {
                        ANTHROPIC_KEY
                    } else {
                        OPENAI_KEY
                    },
                )];
                let listed = refresh_config_providers(
                    home.path(),
                    &cfg.model_providers,
                    &cfg.auth_providers,
                    env(&pairs),
                    Some(pid),
                    true,
                )
                .await;
                assert_eq!(listed, [(pid.to_owned(), Ok(1))]);
                saw_only_credential(&seen, "provkey-ordinary-token", pid == "anthropic");
                seen.0.lock().unwrap().clear();
                let rows = model_overrides(
                    home.path(),
                    env(&pairs),
                    &cfg.model_providers,
                    &Default::default(),
                );
                assert_eq!(rows.len(), 1);
                let key = rows[0].0.clone();
                cfg.config_models.extend(rows);
                let resolved = resolve_model_list(&cfg, None);
                let model = resolved
                    .get(&key)
                    .expect("entry's cached model should resolve");
                let config = sampling_config_for_model(
                    model,
                    resolve_credentials(model, None),
                    None,
                    None,
                    None,
                    None,
                );
                assert_eq!(
                    config.api_backend,
                    parse_serde::<fuigo_sampler::ApiBackend>(p.api_backend).unwrap()
                );
                assert_eq!(
                    config.auth_scheme,
                    parse_serde::<fuigo_sampler::AuthScheme>(p.auth_scheme).unwrap()
                );
                for (name, value) in p.extra_headers {
                    assert!(
                        config
                            .extra_headers
                            .get(*name)
                            .is_some_and(|v| v.as_str() == *value),
                        "missing built-in wire header"
                    );
                }
                let client = fuigo_sampler::SamplingClient::new(config).unwrap();
                assert!(
                    client
                        .conversation_collect(ConversationRequest {
                            model: Some("ordinary-chat".into()),
                            ..Default::default()
                        })
                        .await
                        .is_err()
                );
                let requests = seen.0.lock().unwrap();
                assert_eq!(requests.len(), 1);
                assert_eq!(
                    requests[0].0,
                    if pid == "anthropic" {
                        "/v1/messages"
                    } else {
                        "/v1/chat/completions"
                    }
                );
                for (name, value) in p.extra_headers {
                    assert!(
                        requests[0]
                            .1
                            .iter()
                            .any(|(k, v)| k.as_str() == *name && v.as_str() == *value),
                        "mock missed built-in wire header"
                    );
                }
                drop(requests);
                saw_only_credential(&seen, "provkey-ordinary-token", pid == "anthropic");
            }
        }
    }

    /// Before SEC/PROVKEY the stale refresh sends the standard key to this mock, and the entry's
    /// forced refresh is skipped. Covers every built-in scheme, missing credentials, and old cache IDs.
    #[tokio::test]
    async fn provkey_startup_and_forced_entries_never_borrow_a_standard_key() {
        for p in key_discovery::PROVIDERS
            .iter()
            .filter(|p| !p.applies_to_configured_endpoint)
        {
            for kind in [
                "env", "literal", "missing", "auth", "named", "same", "many", "address",
            ] {
                let home = tempfile::tempdir().unwrap();
                let (base, seen) =
                    mock(serde_json::json!({"data": [{"id": "gateway-model"}]})).await;
                write_cached_model_ids(home.path(), p.id, &["old-model".into()]).unwrap();
                // A stale pre-fix cache must neither authorize the standard key nor block the entry.
                std::fs::write(
                    cache_path(home.path(), p.id),
                    r#"{"fetched_at":0,"ids":["old-model"]}"#,
                )
                .unwrap();
                let standard = format!(
                    "{}provkey-standard-0123456789",
                    p.key_prefix.unwrap_or("vendor-")
                );
                let gateway_key = "gateway-credential-0123456789";
                let standard_var = *p.env_vars.last().unwrap();
                let pairs = [
                    (standard_var, standard.as_str()),
                    ("GATEWAY_KEY", gateway_key),
                ];
                let mut entry = gateway(&base, None, None);
                match kind {
                    "env" => entry.env_key = Some(EnvKeys::single("GATEWAY_KEY")),
                    "literal" => entry.api_key = Some(gateway_key.into()),
                    "missing" => entry.env_key = Some(EnvKeys::single("UNSET_GATEWAY_KEY")),
                    "auth" => entry.auth = Some(AuthProviderConfig::default()),
                    "named" => entry.auth_provider = Some("unconfigured-provkey-helper".into()),
                    "same" => entry.env_key = Some(EnvKeys::single(standard_var)),
                    "many" => entry.env_key = Some(EnvKeys::new(["GATEWAY_KEY", standard_var])),
                    "address" => {}
                    _ => unreachable!(),
                }
                let providers = IndexMap::from([(p.id.to_owned(), entry)]);
                let compatible = matches!(kind, "same" | "many" | "address");
                let usable = compatible || matches!(kind, "env" | "literal");
                let expected = if compatible {
                    standard.as_str()
                } else {
                    gateway_key
                };
                let changed = refresh_stale_in(
                    home.path(),
                    env(&pairs),
                    false,
                    &providers,
                    &IndexMap::new(),
                )
                .await;
                assert_eq!(changed.iter().any(|(_, listed)| *listed), usable);
                let rows =
                    model_overrides(home.path(), env(&pairs), &providers, &Default::default());
                assert_eq!(
                    rows.iter()
                        .any(|(key, _)| key.starts_with(&format!("{}-key/", p.id))),
                    compatible
                );
                if usable {
                    assert_eq!(cached_model_ids(home.path(), p.id), ["gateway-model"]);
                    saw_only_credential(&seen, expected, p.auth_scheme == "x_api_key");
                } else {
                    assert!(seen.0.lock().unwrap().is_empty());
                }
                let forced = refresh_config_providers(
                    home.path(),
                    &providers,
                    &IndexMap::new(),
                    env(&pairs),
                    Some(p.id),
                    true,
                )
                .await;
                assert_eq!(forced.len(), usize::from(usable && !compatible));
                if usable {
                    assert_eq!(seen.0.lock().unwrap().len(), if compatible { 1 } else { 2 });
                    saw_only_credential(&seen, expected, p.auth_scheme == "x_api_key");
                }
            }
        }
    }

    /// Before SEC/PROVKEY these cache IDs regenerate standard-key rows at the gateway; the first
    /// ownership assertion fails. The same test sends real sampler requests for both auth schemes,
    /// and preserves same-variable, multi-variable, and address-only entries as controls.
    #[tokio::test]
    async fn provkey_cached_chat_routes_keep_keys_bound_and_compatible_entries_work() {
        use crate::agent::config::{resolve_credentials, sampling_config_for_model};
        use fuigo_sampling_types::ConversationRequest;

        for pid in ["openai", "anthropic"] {
            let p = provider(pid);
            let standard = if pid == "openai" {
                OPENAI_KEY
            } else {
                ANTHROPIC_KEY
            };
            for kind in [
                "different",
                "literal",
                "missing",
                "auth",
                "named",
                "same",
                "many",
                "address",
            ] {
                let home = tempfile::tempdir().unwrap();
                let (base, seen) = mock(serde_json::json!({"data": [{"id": "unused"}]})).await;
                write_cached_model_ids(home.path(), pid, &["cached-chat".into()]).unwrap();
                let gateway_key = "gateway-chat-credential-0123456789";
                let pairs = [(p.env_vars[0], standard), ("GATEWAY_KEY", gateway_key)];
                let mut entry = gateway(&base, None, None);
                match kind {
                    "different" => entry.env_key = Some(EnvKeys::single("GATEWAY_KEY")),
                    "literal" => entry.api_key = Some(gateway_key.into()),
                    "missing" => entry.env_key = Some(EnvKeys::single("UNSET_GATEWAY_KEY")),
                    "auth" => entry.auth = Some(AuthProviderConfig::default()),
                    "named" => entry.auth_provider = Some("unconfigured-provkey-helper".into()),
                    "same" => entry.env_key = Some(EnvKeys::single(p.env_vars[0])),
                    "many" => entry.env_key = Some(EnvKeys::new(["GATEWAY_KEY", p.env_vars[0]])),
                    "address" => {}
                    _ => unreachable!(),
                }
                let providers = IndexMap::from([(pid.to_owned(), entry)]);
                let rows =
                    model_overrides(home.path(), env(&pairs), &providers, &Default::default());
                let compatible = matches!(kind, "same" | "many" | "address");
                let saved = format!("{pid}-key/cached-chat");
                assert_eq!(rows.iter().any(|(key, _)| key == &saved), compatible);
                if kind == "missing" {
                    assert!(rows.is_empty());
                    continue;
                }
                assert_eq!(rows.len(), 1);
                let (key, row) = &rows[0];
                let merged = match row.model_provider.as_deref() {
                    Some(id) => row.with_provider_defaults(providers.get(id).unwrap(), id),
                    None => row.clone(),
                };
                let mut model = merged.apply(key, None, &Default::default());
                assert_eq!(
                    model.info().api_backend,
                    parse_serde::<fuigo_sampler::ApiBackend>(p.api_backend).unwrap()
                );
                assert_eq!(
                    model.info().auth_scheme,
                    parse_serde::<fuigo_sampler::AuthScheme>(p.auth_scheme).unwrap()
                );
                if matches!(kind, "auth" | "named") {
                    // No helper token is available: the standard key still cannot enter this route.
                    assert!(model.env_key.is_none() && model.api_key.is_none());
                    assert!(model.auth_provider.is_some());
                    continue;
                }
                // Resolve only the test's variable lookup, without mutating the process environment.
                if model.api_key.is_none() {
                    model.api_key = model
                        .env_key
                        .as_ref()
                        .and_then(|keys| keys.names().into_iter().find_map(env(&pairs)));
                }
                let credentials = resolve_credentials(&model, None);
                let config = sampling_config_for_model(&model, credentials, None, None, None, None);
                let client = fuigo_sampler::SamplingClient::new(config).unwrap();
                let request = ConversationRequest {
                    model: Some("cached-chat".into()),
                    ..Default::default()
                };
                // The mock deliberately returns 400 after recording the actual inference request.
                assert!(client.conversation_collect(request).await.is_err());
                assert_eq!(seen.0.lock().unwrap().len(), 1);
                let expected = if compatible { standard } else { gateway_key };
                let x_api_key = pid == "anthropic";
                saw_only_credential(&seen, expected, x_api_key);
                let path = if x_api_key {
                    "/v1/messages"
                } else {
                    "/v1/chat/completions"
                };
                assert_eq!(seen.0.lock().unwrap()[0].0, path);
            }
        }
    }

    /// Before SEC/PROVKEY the standard key suppresses both inline and named command listing.
    /// Startup must stay lazy; a forced entry refresh must use the helper's token, including x-api-key.
    #[cfg(unix)]
    #[tokio::test]
    async fn provkey_command_entries_list_with_their_own_token_even_with_a_standard_key() {
        for pid in ["openai", "anthropic"] {
            for inline in [true, false] {
                let home = tempfile::tempdir().unwrap();
                let (base, seen) = mock(serde_json::json!({"data": [{"id": "helper-chat"}]})).await;
                let helper = AuthProviderConfig {
                    command: "printf provkey-helper-token-0123456789".into(),
                    token_ttl_secs: Some(3600),
                    ..Default::default()
                };
                let name = if inline {
                    crate::agent::model_providers::model_provider_auth_name(pid)
                } else {
                    format!("provkey-named-{pid}")
                };
                let mut entry = gateway(&base, None, None);
                if inline {
                    entry.auth = Some(helper.clone());
                } else {
                    entry.auth_provider = Some(name.clone());
                }
                let providers = IndexMap::from([(pid.to_owned(), entry)]);
                let helpers = IndexMap::from([(name, helper)]);
                let pairs = [(
                    provider(pid).env_vars[0],
                    if pid == "openai" {
                        OPENAI_KEY
                    } else {
                        ANTHROPIC_KEY
                    },
                )];
                assert!(
                    !refresh_stale_in(home.path(), env(&pairs), false, &providers, &helpers)
                        .await
                        .iter()
                        .any(|(_, listed)| *listed)
                );
                assert!(
                    seen.0.lock().unwrap().is_empty(),
                    "startup must not mint a helper token"
                );
                let listed = refresh_config_providers(
                    home.path(),
                    &providers,
                    &helpers,
                    env(&pairs),
                    Some(pid),
                    true,
                )
                .await;
                assert_eq!(listed, [(pid.to_owned(), Ok(1))]);
                saw_only_credential(&seen, "provkey-helper-token-0123456789", pid == "anthropic");
                std::fs::remove_file(cache_path(home.path(), pid)).unwrap();
                assert!(
                    refresh_stale_in(home.path(), env(&pairs), false, &providers, &helpers)
                        .await
                        .iter()
                        .any(|(_, listed)| *listed)
                );
                assert_eq!(seen.0.lock().unwrap().len(), 2);
                saw_only_credential(&seen, "provkey-helper-token-0123456789", pid == "anthropic");
            }
        }
    }

    /// A built-in provider id whose entry names its own `env_key` lists that provider's models with that
    /// credential, though the provider's standard variable is unset; its rows are routed through the entry.
    #[tokio::test]
    async fn r101_a_built_in_id_with_a_configured_env_key_lists_with_it() {
        let home = tempfile::tempdir().unwrap();
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "gpt-r101" }] })).await;
        let providers = IndexMap::from([(
            "openai".to_owned(),
            gateway(&base, Some("MY_OPENAI_KEY"), None),
        )]);
        let pairs = [("MY_OPENAI_KEY", "my-openai-key-0123456789")];
        let got = refresh_config_providers(
            home.path(),
            &providers,
            &IndexMap::new(),
            env(&pairs),
            None,
            true,
        )
        .await;
        assert_eq!(got, [("openai".to_owned(), Ok(1))]);
        let headers = seen.0.lock().unwrap()[0].1.clone();
        let auth = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str());
        assert_eq!(auth, Some("Bearer my-openai-key-0123456789"));
        let rows = model_overrides(home.path(), env(&pairs), &providers, &Default::default());
        let keys: Vec<&str> = rows.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["openai/gpt-r101"]);
        assert_eq!(rows[0].1.model_provider.as_deref(), Some("openai"));
    }

    /// 1.0.50 parity. The `/provider` wizard writes `base_url` + `env_key = "ANTHROPIC_API_KEY"` for a
    /// built-in id. With that standard key set, the found-key rows keep their 1.0.50 keys (`anthropic-key/<model>`),
    /// so a session or default saved on one still resolves; the entry neither lists nor adds `anthropic/<model>` rows.
    #[tokio::test]
    async fn r104_a_wizard_built_in_entry_keeps_the_1050_key_rows() {
        let home = tempfile::tempdir().unwrap();
        write_cached_model_ids(home.path(), "anthropic", &["claude-x".into()]).unwrap();
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "claude-y" }] })).await;
        let providers = IndexMap::from([(
            "anthropic".to_owned(),
            gateway(&base, Some("ANTHROPIC_API_KEY"), None),
        )]);
        let pairs = [("ANTHROPIC_API_KEY", ANTHROPIC_KEY)];
        let listed = refresh_config_providers(
            home.path(),
            &providers,
            &IndexMap::new(),
            env(&pairs),
            None,
            true,
        )
        .await;
        assert!(
            listed.is_empty() && seen.0.lock().unwrap().is_empty(),
            "the found key lists anthropic; the wizard entry does not list it again: {listed:?}"
        );
        let rows = model_overrides(home.path(), env(&pairs), &providers, &Default::default());
        let keys: Vec<&str> = rows.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            ["anthropic-key/claude-x"],
            "the saved 1.0.50 key resolves"
        );
        assert_eq!(
            rows[0].1.env_key.as_ref().and_then(|e| e.primary()),
            Some("ANTHROPIC_API_KEY")
        );
    }

    /// A command `auth` helper runs at first use, not at startup. The background (unforced) refresh never
    /// runs it; the wizard's forced listing does, once; after that, a background refresh lists with the token the
    /// helper already minted and does not run it again.
    #[cfg(unix)]
    #[tokio::test]
    async fn r101_a_command_auth_helper_runs_lazily_not_at_startup() {
        let home = tempfile::tempdir().unwrap();
        let runs = tempfile::tempdir().unwrap();
        let count = runs.path().join("count");
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "lazy-model" }] })).await;
        let helper = AuthProviderConfig {
            command: format!(
                "echo run >> {}; printf tok-r101-0123456789",
                count.display()
            ),
            token_ttl_secs: Some(3600),
            ..Default::default()
        };
        let providers = IndexMap::from([(
            "lazy-r101".to_owned(),
            ModelProviderConfig {
                base_url: Some(base.clone()),
                auth: Some(helper.clone()),
                ..Default::default()
            },
        )]);
        let auth_providers = IndexMap::from([(
            crate::agent::model_providers::model_provider_auth_name("lazy-r101"),
            helper,
        )]);
        let runs_so_far = || {
            std::fs::read_to_string(&count)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };
        let background = refresh_config_providers(
            home.path(),
            &providers,
            &auth_providers,
            env(&[]),
            None,
            false,
        )
        .await;
        assert_eq!(
            runs_so_far(),
            0,
            "the startup refresh must not run the helper"
        );
        assert!(background.is_empty() && seen.0.lock().unwrap().is_empty());

        let forced = refresh_config_providers(
            home.path(),
            &providers,
            &auth_providers,
            env(&[]),
            None,
            true,
        )
        .await;
        assert_eq!(forced, [("lazy-r101".to_owned(), Ok(1))]);
        assert_eq!(runs_so_far(), 1, "the forced listing runs it once");

        std::fs::remove_file(cache_path(home.path(), "lazy-r101")).unwrap();
        let again = refresh_config_providers(
            home.path(),
            &providers,
            &auth_providers,
            env(&[]),
            None,
            false,
        )
        .await;
        assert_eq!(
            again,
            [("lazy-r101".to_owned(), Ok(1))],
            "the minted token lists it"
        );
        assert_eq!(runs_so_far(), 1, "with no second run");
    }

    #[test]
    fn r318_legacy_lowercase_cache_is_read_only_fallback() {
        let home = tempfile::tempdir().unwrap();
        write_cached_model_ids(home.path(), "corp", &["legacy-model".to_owned()]).unwrap();
        let legacy_path = cache_path(home.path(), "corp");
        let legacy_bytes = std::fs::read(&legacy_path).unwrap();
        assert_eq!(cached_model_ids(home.path(), "Corp"), ["legacy-model"]);
        assert!(!cache_is_stale(home.path(), "Corp"));
        assert!(!cache_path(home.path(), "Corp").exists());

        let mut stale: Cache = serde_json::from_slice(&legacy_bytes).unwrap();
        stale.fetched_at = now().saturating_sub(STALE_SECS + 1);
        std::fs::write(&legacy_path, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(cache_is_stale(home.path(), "Corp"));
        let stale_bytes = std::fs::read(&legacy_path).unwrap();

        write_cached_model_ids(home.path(), "Corp", &["exact-model".to_owned()]).unwrap();
        assert_eq!(cached_model_ids(home.path(), "Corp"), ["exact-model"]);
        assert!(!cache_is_stale(home.path(), "Corp"));
        assert_eq!(std::fs::read(&legacy_path).unwrap(), stale_bytes);

        // A present but invalid exact cache must not resurrect the old cache.
        std::fs::write(cache_path(home.path(), "Corp"), b"invalid json").unwrap();
        assert!(cached_model_ids(home.path(), "Corp").is_empty());
        assert!(cache_is_stale(home.path(), "Corp"));
    }

    /// Exact provider ids have separate caches even on a case-insensitive disk.
    #[tokio::test]
    async fn r317_config_provider_cache_keys_preserve_exact_ids() {
        let home = tempfile::tempdir().unwrap();
        let (base, seen) = mock(serde_json::json!({ "data": [{ "id": "gw-model" }] })).await;
        let providers = IndexMap::from([
            ("OpenAI".to_owned(), gateway(&base, Some("GW_KEY"), None)),
            ("GW".to_owned(), gateway(&base, Some("GW_KEY"), None)),
            ("gw".to_owned(), gateway(&base, Some("GW_KEY"), None)),
        ]);
        let pairs = [("GW_KEY", "gw-key-0123456789")];
        refresh_config_providers(
            home.path(),
            &providers,
            &IndexMap::new(),
            env(&pairs),
            None,
            true,
        )
        .await;
        let mut written: Vec<_> = std::fs::read_dir(home.path().join("provider-keys"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        written.sort();
        assert_eq!(
            written,
            [
                "models-gw.json",
                "models-~47~57.json",
                "models-~4fpen~41~49.json"
            ],
        );
        assert_eq!(seen.0.lock().unwrap().len(), 3, "one request per exact id");
    }
}
