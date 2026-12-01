use indexmap::IndexMap;
use std::num::NonZeroU64;

use super::config::{ConfigModelOverride, EnvKeys};
use super::config_model_override_parse::{ConfigWarning, ConfigWarningKind};
use crate::sampling::ApiBackend;
use fuigo_sampler::config::AuthScheme;

#[derive(Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct ModelProviderConfig {
    pub base_url: Option<String>,
    pub api_base_url: Option<String>,
    pub env_key: Option<EnvKeys>,
    pub api_key: Option<String>,
    pub api_backend: Option<ApiBackend>,
    /// How the credential is presented: `Authorization: Bearer` or `x-api-key`.
    ///
    /// Without this a provider config could only ever produce `Bearer`, which
    /// is wrong for the Anthropic Messages API and made an `[model_providers.
    /// anthropic]` entry unusable however it was written -- the wire protocol
    /// was selectable via `api_backend` but the header was not.
    pub auth_scheme: Option<AuthScheme>,
    pub extra_headers: IndexMap<String, String>,
    /// Query parameters folded into every request URL; inherited by models.
    pub query_params: IndexMap<String, String>,
    /// Header name to environment variable; inherited by models, resolved at client build.
    pub env_http_headers: IndexMap<String, String>,
    pub auth_provider: Option<String>,
    pub auth: Option<crate::auth::AuthProviderConfig>,
    pub context_window: Option<u64>,
    /// Selectable context windows inherited by models that set neither `context_window` nor `context_windows`.
    pub context_windows: Option<Vec<NonZeroU64>>,
    /// Request-body cap of this endpoint; inherited by models that set none of their own.
    pub max_request_bytes: Option<NonZeroU64>,
    /// Ceiling on generated tokens for models routed through this provider,
    /// inherited by every `[model.<id>]` that sets none of its own.
    ///
    /// A separate quantity from [`Self::context_window`], not a share of it:
    /// on the Anthropic Messages API `max_tokens` is a hard per-model limit and
    /// a request above it is rejected outright, while the context window says
    /// how much history fits. Deriving one from the other conflates them.
    ///
    /// Without this field the only places a `max_tokens` could be set were
    /// `[model.<id>]` and the global `[models]` table -- neither reachable from
    /// the `/provider` flow that writes the provider entry, so an Anthropic
    /// entry written the documented way had no key that could correct the
    /// sampler's default.
    pub max_completion_tokens: Option<u32>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for ModelProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            base_url,
            api_base_url,
            env_key,
            api_key,
            api_backend,
            auth_scheme,
            extra_headers,
            query_params,
            env_http_headers,
            auth_provider,
            auth,
            context_window,
            context_windows,
            max_request_bytes,
            max_completion_tokens,
        } = self;
        f.debug_struct("ModelProviderConfig")
            .field("base_url", &base_url.as_deref().map(fuigo_auth::redact_url))
            .field(
                "api_base_url",
                &api_base_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field("env_key", env_key)
            .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
            .field("api_backend", api_backend)
            .field("auth_scheme", auth_scheme)
            .field(
                "extra_headers",
                &extra_headers
                    .iter()
                    .map(|(k, _)| (k, "<redacted>"))
                    .collect::<Vec<_>>(),
            )
            .field(
                "query_params",
                &query_params
                    .iter()
                    .map(|(k, _)| (k, "<redacted>"))
                    .collect::<Vec<_>>(),
            )
            .field("env_http_headers", env_http_headers)
            .field("auth_provider", auth_provider)
            .field("auth", auth)
            .field("context_window", context_window)
            .field("context_windows", context_windows)
            .field("max_request_bytes", max_request_bytes)
            .field("max_completion_tokens", max_completion_tokens)
            .finish()
    }
}

pub(crate) fn model_provider_auth_name(provider_id: &str) -> String {
    format!("model_provider:{provider_id}")
}

pub(crate) fn auth_config_issues(
    config: &crate::auth::AuthProviderConfig,
) -> Vec<(&'static str, ConfigWarningKind, String)> {
    let mut issues = Vec::new();
    if !config.is_usable() {
        issues.push((
            "command",
            ConfigWarningKind::InvalidValue,
            "missing or empty command; models resolve with no credential".to_owned(),
        ));
    }
    let skew = crate::auth::PROVIDER_TOKEN_EXPIRY_SKEW_SECS;
    if config.token_ttl_secs.is_some_and(|ttl| ttl <= skew) {
        issues.push((
            "token_ttl_secs",
            ConfigWarningKind::InvalidValue,
            format!(
                "at or below the {skew}s refresh margin; the command will run before every turn"
            ),
        ));
    }
    if let Some(timeout) = config.timeout_secs
        && !(1..=crate::auth::PROVIDER_TIMEOUT_CEILING_SECS).contains(&timeout)
    {
        let ceiling = crate::auth::PROVIDER_TIMEOUT_CEILING_SECS;
        issues.push((
            "timeout_secs",
            ConfigWarningKind::InvalidValue,
            if timeout == 0 {
                "below the 1 second minimum; clamped to 1".to_owned()
            } else {
                format!("above the {ceiling}s maximum; clamped to {ceiling}")
            },
        ));
    }
    issues
}

/// Bounds a configured `context_windows` list in place: drops windows above `MAX_CONTEXT_WINDOW_TOKENS`, repeats, and entries past `MAX_CONTEXT_WINDOW_CHOICES`.
/// (Zero is refused earlier, by the non-zero element type.) Returns a warning text when anything was dropped.
pub(crate) fn sanitize_context_windows(listed: &mut Vec<NonZeroU64>) -> Option<String> {
    use fuigo_sampling_types::{MAX_CONTEXT_WINDOW_CHOICES, MAX_CONTEXT_WINDOW_TOKENS};
    let before = listed.len();
    let mut kept: Vec<NonZeroU64> = Vec::with_capacity(before.min(MAX_CONTEXT_WINDOW_CHOICES));
    for window in listed.iter().copied() {
        if window.get() > MAX_CONTEXT_WINDOW_TOKENS || kept.contains(&window) {
            continue;
        }
        if kept.len() == MAX_CONTEXT_WINDOW_CHOICES {
            break;
        }
        kept.push(window);
    }
    *listed = kept;
    (listed.len() != before).then(|| {
        format!(
            "context_windows: dropped {} value(s) above {MAX_CONTEXT_WINDOW_TOKENS} tokens, repeated, or beyond the first {MAX_CONTEXT_WINDOW_CHOICES}",
            before - listed.len()
        )
    })
}

pub(crate) fn parse_model_providers(
    raw_config: &toml::Value,
) -> (IndexMap<String, ModelProviderConfig>, Vec<ConfigWarning>) {
    let mut providers = IndexMap::new();
    let mut warnings = Vec::new();
    let Some(section) = raw_config.get("model_providers") else {
        return (providers, warnings);
    };
    let Some(table) = section.as_table() else {
        warnings.push(ConfigWarning::model_provider_section(
            ConfigWarningKind::NotATable,
            format!(
                "`model_providers` must be a table of [model_providers.<id>] entries, got {}; \
                 all model providers ignored",
                section.type_str()
            ),
        ));
        return (providers, warnings);
    };
    for (id, value) in table {
        let mut unknown = Vec::new();
        match serde_ignored::deserialize::<_, _, ModelProviderConfig>(value.clone(), |path| {
            unknown.push(path.to_string());
        }) {
            Ok(provider) => {
                for key in unknown {
                    warnings.push(ConfigWarning::model_provider(
                        id,
                        Some(key.as_str()),
                        ConfigWarningKind::UnknownField,
                        "unrecognized key; field ignored".to_owned(),
                    ));
                }
                if let Some(auth) = &provider.auth {
                    for (field, kind, reason) in auth_config_issues(auth) {
                        warnings.push(ConfigWarning::model_provider(
                            id,
                            Some(&format!("auth.{field}")),
                            kind,
                            reason,
                        ));
                    }
                }
                let has_helper = provider.auth.is_some() || provider.auth_provider.is_some();
                let has_static_api_key = provider
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|k| !k.is_empty());
                if has_helper && has_static_api_key {
                    warnings.push(ConfigWarning::model_provider(
                        id,
                        Some("api_key"),
                        ConfigWarningKind::ConflictingFields,
                        "api_key shadows this provider's auth helper; the static key always \
                         takes precedence, so the helper never runs for inheriting models"
                            .to_owned(),
                    ));
                } else if has_helper
                    && provider
                        .env_key
                        .as_ref()
                        .and_then(EnvKeys::primary)
                        .is_some()
                {
                    warnings.push(ConfigWarning::model_provider(
                        id,
                        Some("env_key"),
                        ConfigWarningKind::ConflictingFields,
                        "env_key may shadow this provider's auth helper; env_key takes precedence \
                         when its variable resolves, otherwise the helper runs"
                            .to_owned(),
                    ));
                }
                if provider.auth_provider.is_some() && provider.auth.is_some() {
                    warnings.push(ConfigWarning::model_provider(
                        id,
                        Some("auth"),
                        ConfigWarningKind::ConflictingFields,
                        "inline auth is shadowed by auth_provider on this provider; the referenced \
                         provider takes precedence, so the inline helper never runs"
                            .to_owned(),
                    ));
                }
                let mut provider = provider;
                if let Some(listed) = provider.context_windows.as_mut() {
                    if let Some(reason) = sanitize_context_windows(listed) {
                        warnings.push(ConfigWarning::model_provider(
                            id,
                            Some("context_windows"),
                            ConfigWarningKind::InvalidValue,
                            reason,
                        ));
                    }
                    if listed.is_empty() {
                        provider.context_windows = None;
                    }
                }
                providers.insert(id.clone(), provider);
            }
            Err(error) => {
                warnings.push(ConfigWarning::model_provider(
                    id,
                    None,
                    ConfigWarningKind::InvalidValue,
                    format!(
                        "failed to parse ({error}); provider skipped, inheriting models \
                         resolve with defaults"
                    ),
                ));
            }
        }
    }
    (providers, warnings)
}

/// Resolve model and provider defaults before refusing conflicting model overrides.
/// Report names only: these fields may contain credentials.
pub fn validate_provider_binding(
    raw: &toml::Value,
    provider_id: &str,
    model_ids: &[&str],
) -> Result<(), String> {
    use super::config::{Config, resolve_model_list};
    const KEYS: &[&str] = &[
        "base_url",
        "api_base_url",
        "api_key",
        "env_key",
        "auth_provider",
        "api_backend",
        "auth_scheme",
        "extra_headers",
        "env_http_headers",
        "query_params",
    ];
    let cfg = Config::new_from_toml_cfg(raw)
        .map_err(|_| "Cannot resolve model configuration".to_owned())?;
    let resolved = resolve_model_list(&cfg, None);
    let mut provider_only = raw.clone();
    for id in model_ids {
        let model = provider_only
            .get_mut("model")
            .and_then(|m| m.get_mut(*id))
            .and_then(toml::Value::as_table_mut)
            .ok_or_else(|| format!("Cannot resolve [model.{id}]"))?;
        if model.get("model_provider").and_then(toml::Value::as_str) != Some(provider_id) {
            return Err(format!(
                "Nothing was written. [model.{id}] has conflicting keys: model_provider"
            ));
        }
        for key in KEYS {
            model.remove(*key);
        }
    }
    let defaults = Config::new_from_toml_cfg(&provider_only)
        .map_err(|_| "Cannot resolve provider configuration".to_owned())?;
    if !defaults.model_providers.contains_key(provider_id) {
        return Err(format!("Cannot resolve [model_providers.{provider_id}]"));
    }
    let expected = resolve_model_list(&defaults, None);
    for id in model_ids {
        let actual = resolved
            .get(*id)
            .ok_or_else(|| format!("Cannot resolve [model.{id}]"))?;
        let wanted = expected
            .get(*id)
            .ok_or_else(|| format!("Cannot resolve [model.{id}]"))?;
        // Credential overrides can suppress an unused provider fallback. Compare
        // the settings the model actually supplies, using their resolved values.
        let configured = raw
            .get("model")
            .and_then(|models| models.get(*id))
            .ok_or_else(|| format!("Cannot resolve [model.{id}]"))?;
        let conflicts: Vec<_> = [
            ("base_url", actual.info.base_url != wanted.info.base_url),
            ("api_base_url", actual.api_base_url != wanted.api_base_url),
            ("api_key", actual.api_key != wanted.api_key),
            ("env_key", actual.env_key != wanted.env_key),
            (
                "auth_provider",
                actual.auth_provider != wanted.auth_provider,
            ),
            (
                "api_backend",
                actual.info.api_backend != wanted.info.api_backend,
            ),
            (
                "auth_scheme",
                actual.info.auth_scheme != wanted.info.auth_scheme,
            ),
            (
                "extra_headers",
                actual.info.extra_headers != wanted.info.extra_headers,
            ),
            (
                "env_http_headers",
                actual.info.env_http_headers != wanted.info.env_http_headers,
            ),
            (
                "query_params",
                actual.info.query_params != wanted.info.query_params,
            ),
        ]
        .into_iter()
        .filter_map(|(key, differs)| (differs && configured.get(key).is_some()).then_some(key))
        .collect();
        if !conflicts.is_empty() {
            return Err(format!(
                "Nothing was written. [model.{id}] has conflicting keys: {}. Remove or reconcile them with [model_providers.{provider_id}] before using /provider.",
                conflicts.join(", ")
            ));
        }
    }
    Ok(())
}

impl ConfigModelOverride {
    pub(crate) fn with_provider_defaults(
        &self,
        provider: &ModelProviderConfig,
        provider_id: &str,
    ) -> Self {
        let ModelProviderConfig {
            base_url,
            api_base_url,
            env_key,
            api_key,
            api_backend,
            auth_scheme,
            extra_headers,
            query_params,
            env_http_headers,
            auth_provider,
            auth,
            context_window,
            context_windows,
            max_request_bytes,
            max_completion_tokens,
        } = provider;

        let mut merged = self.clone();
        merged.model_provider = None;
        merged.base_url = merged.base_url.or_else(|| base_url.clone());
        merged.api_base_url = merged.api_base_url.or_else(|| api_base_url.clone());
        merged.api_backend = merged.api_backend.or_else(|| api_backend.clone());
        merged.auth_scheme = merged.auth_scheme.or(*auth_scheme);
        merged.max_request_bytes = merged.max_request_bytes.or(*max_request_bytes);
        // Inherited wholesale only when the model sets none of its own.
        if merged.context_window.is_none() && merged.context_windows.is_none() {
            merged.context_window = *context_window;
            merged.context_windows = context_windows.clone();
        }
        // Same shape as `context_window` above, and deliberately independent of
        // it: an output ceiling is not computed from a context window.
        merged.max_completion_tokens = merged.max_completion_tokens.or(*max_completion_tokens);
        // Inherited wholesale only when the model sets none of its own.
        if merged.extra_headers.is_empty() {
            merged.extra_headers = extra_headers.clone();
        }
        if merged.query_params.is_empty() {
            merged.query_params = query_params.clone();
        }
        if merged.env_http_headers.is_empty() {
            merged.env_http_headers = env_http_headers.clone();
        }
        let model_sets_own_api_key = self
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        let model_sets_own_env_key = self.env_key.as_ref().and_then(EnvKeys::primary).is_some();
        let model_has_own_auth =
            model_sets_own_api_key || model_sets_own_env_key || self.auth_provider.is_some();
        if !model_has_own_auth {
            merged.api_key = api_key.clone();
            merged.env_key = env_key.clone();
            merged.auth_provider = auth_provider
                .clone()
                .or_else(|| auth.as_ref().map(|_| model_provider_auth_name(provider_id)));
        }
        merged
    }

    pub(crate) fn with_missing_provider(&self) -> Self {
        let mut merged = self.clone();
        merged.model_provider = None;
        merged
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::config::{Config, resolve_credentials, resolve_model_list};
    #[test]
    fn model_inherits_provider_connection_defaults() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 123456

            [model_providers.gateway.extra_headers]
            X-Corp = "yes"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert!(cfg.model_providers.contains_key("gateway"));
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(model.info.base_url, "https://gateway.example/v1");
        assert_eq!(model.info.context_window.get(), 123456);
        assert_eq!(
            model.info.extra_headers.get("X-Corp").map(String::as_str),
            Some("yes")
        );
        assert!(
            model.has_own_credentials(),
            "a custom endpoint without a credential is BYOK, not session-authed"
        );
        assert_eq!(
            resolve_credentials(model, Some("session-jwt")).api_key,
            None,
            "the session token must not leak to the provider's custom endpoint"
        );
    }

    /// P13: `[model_providers.<id>].max_completion_tokens` had no field to land
    /// in, so the only places a token budget could be stated were
    /// `[model.<id>]` and the global `[models]` table -- neither of which the
    /// `/provider` flow writes or mentions. An Anthropic entry created the
    /// documented way therefore had no key that could correct the sampler's
    /// default, whatever that default was.
    #[test]
    fn model_inherits_provider_max_completion_tokens() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.anthropic]
            base_url = "https://api.anthropic.com/v1"
            api_backend = "messages"
            auth_scheme = "x_api_key"
            max_completion_tokens = 32000

            [model.claude]
            model = "claude-opus-4-1"
            model_provider = "anthropic"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("claude").expect("model should exist");
        assert_eq!(model.info.max_completion_tokens, Some(32_000));
    }

    /// Inheritance, not imposition: the model's own value wins, as it does for
    /// every other inherited connection default.
    #[test]
    fn model_max_completion_tokens_overrides_the_providers() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.anthropic]
            base_url = "https://api.anthropic.com/v1"
            api_backend = "messages"
            max_completion_tokens = 32000

            [model.claude]
            model = "claude-opus-5"
            model_provider = "anthropic"
            max_completion_tokens = 128000
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("claude").expect("model should exist");
        assert_eq!(model.info.max_completion_tokens, Some(128_000));
    }

    /// §3.1: the two quantities stay separate. A provider that states only a
    /// context window must not acquire an output ceiling from it, and vice
    /// versa -- that conflation is the bug this packet exists not to rebuild.
    #[test]
    fn context_window_and_max_completion_tokens_do_not_imply_each_other() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.cw_only]
            base_url = "https://cw.example/v1"
            context_window = 200000

            [model_providers.max_only]
            base_url = "https://max.example/v1"
            max_completion_tokens = 4096

            [model.a]
            model = "m"
            model_provider = "cw_only"

            [model.b]
            model = "m"
            model_provider = "max_only"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let a = resolved.get("a").expect("model a");
        assert_eq!(a.info.context_window.get(), 200_000);
        assert_eq!(
            a.info.max_completion_tokens, None,
            "a context window must not produce an output ceiling"
        );
        let b = resolved.get("b").expect("model b");
        assert_eq!(b.info.max_completion_tokens, Some(4096));
        assert_ne!(
            b.info.context_window.get(),
            4096,
            "an output ceiling must not become the context window"
        );
    }

    #[test]
    fn model_fields_override_provider_defaults() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 100000

            [model.override-url]
            model = "m"
            model_provider = "gateway"
            base_url = "https://model-specific.example/v1"
            context_window = 200000
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("override-url").expect("model should exist");
        assert_eq!(model.info.base_url, "https://model-specific.example/v1");
        assert_eq!(model.info.context_window.get(), 200000);
    }

    #[test]
    fn model_provider_inline_auth_registers_synthetic_provider() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 200000

            [model_providers.gateway.auth]
            command = "printf gw-token"
            token_ttl_secs = 3600

            [model.byok-via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert_eq!(
            cfg.auth_providers
                .get("model_provider:gateway")
                .map(|c| c.command.as_str()),
            Some("printf gw-token"),
            "inline auth registers a synthetic provider keyed by the id"
        );
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved
            .get("byok-via-gateway")
            .expect("model should exist");
        let provider = model
            .auth_provider
            .as_ref()
            .expect("the model inherits the provider's auth");
        assert_eq!(provider.name, "model_provider:gateway");
        assert_eq!(provider.config.command, "printf gw-token");
        assert!(
            model.has_own_credentials(),
            "a provider-backed model is BYOK (session token must not leak)"
        );
    }

    #[test]
    fn model_with_own_key_ignores_provider_auth() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 200000

            [model_providers.gateway.auth]
            command = "printf gw-token"

            [model.own-key]
            model = "m"
            model_provider = "gateway"
            api_key = "sk\u002dmodel-own"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("own-key").expect("model should exist");
        assert_eq!(
            model.info.base_url, "https://gateway.example/v1",
            "non-auth connection fields are still inherited"
        );
        assert_eq!(
            model.effective_auth_provider().map(|p| p.name.as_str()),
            None,
            "the model's own key shadows the provider's auth"
        );
        let creds = resolve_credentials(model, Some("session-jwt"));
        assert_eq!(creds.api_key.as_deref(), Some("sk\x2dmodel-own"));
    }

    #[test]
    fn undefined_model_provider_fails_closed() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model.dangling]
            model = "m"
            base_url = "https://third-party.example/v1"
            context_window = 200000
            model_provider = "ghost"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert!(
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::InvalidValue
                    && matches!(
                        &w.target,
                        WarningTarget::Model { field, .. }
                            if field.as_deref() == Some("model_provider")
                    )
            }),
            "an undefined provider reference warns: {:?}",
            cfg.config_warnings
        );
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("dangling").expect("model should exist");
        assert_eq!(
            model.info.base_url, "https://third-party.example/v1",
            "the model keeps its own connection fields"
        );
        assert!(
            model.has_own_credentials(),
            "an undefined provider leaves the model BYOK, not session-authed"
        );
        let creds = resolve_credentials(model, Some("session-jwt"));
        assert_eq!(
            creds.api_key, None,
            "no credential resolves and the session token does not leak to the model's base_url"
        );
    }

    #[test]
    fn undefined_model_provider_keeps_model_own_key() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model.own-key]
            model = "m"
            base_url = "https://third-party.example/v1"
            context_window = 200000
            api_key = "sk\u002dmodel-own"
            model_provider = "ghost"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("own-key").expect("model should exist");
        let creds = resolve_credentials(model, Some("session-jwt"));
        assert_eq!(creds.api_key.as_deref(), Some("sk\x2dmodel-own"));
    }

    #[test]
    fn model_provider_parse_warnings_are_lenient_and_specific() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.good]
            base_url = "https://good.example/v1"

            [model_providers.bad-type]
            context_window = "not-a-number"

            [model_providers.typo]
            base_url = "https://typo.example/v1"
            unknown_field = 5

            [model.on-broken-provider]
            model = "m"
            base_url = "https://x.example/v1"
            context_window = 200000
            model_provider = "bad-type"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config)
            .expect("one bad provider must not fail the config");
        assert!(cfg.model_providers.contains_key("good"));
        assert!(
            !cfg.model_providers.contains_key("bad-type"),
            "a malformed provider is skipped"
        );

        let has_provider = |id: &str, field: Option<&str>, kind: ConfigWarningKind| {
            cfg.config_warnings.iter().any(|w| {
                w.kind == kind
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id: i, field: f }
                            if i == id && f.as_deref() == field
                    )
            })
        };
        assert!(has_provider(
            "bad-type",
            None,
            ConfigWarningKind::InvalidValue
        ));
        assert!(has_provider(
            "typo",
            Some("unknown_field"),
            ConfigWarningKind::UnknownField
        ));
        assert!(
            !cfg.config_warnings.iter().any(|w| {
                matches!(
                    &w.target,
                    WarningTarget::Model { field, .. }
                        if field.as_deref() == Some("model_provider")
                )
            }),
            "a declared-but-malformed provider must not also warn as undefined: {:?}",
            cfg.config_warnings
        );

        let raw_config: toml::Value = toml::from_str(r#"model_providers = "oops""#).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw_config)
            .expect("a non-table model_providers must not fail the config");
        assert!(cfg.model_providers.is_empty());
        assert!(
            cfg.config_warnings.iter().any(|w| {
                matches!(w.target, WarningTarget::ModelProviderSection)
                    && w.kind == ConfigWarningKind::NotATable
            }),
            "non-table section warns: {:?}",
            cfg.config_warnings
        );
    }

    #[test]
    fn model_provider_conflicting_credentials_warn() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.static-shadows]
            base_url = "https://a.example/v1"
            api_key = "sk\u002dstatic"
            [model_providers.static-shadows.auth]
            command = "printf tok"

            [model_providers.env-shadows]
            base_url = "https://b.example/v1"
            env_key = "SOME_VAR"
            [model_providers.env-shadows.auth]
            command = "printf tok"

            [model_providers.two-helpers]
            base_url = "https://c.example/v1"
            auth_provider = "corp"
            [model_providers.two-helpers.auth]
            command = "printf tok"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let has = |id: &str, field: &str| {
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::ConflictingFields
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id: i, field: f }
                            if i == id && f.as_deref() == Some(field)
                    )
            })
        };
        assert!(
            has("static-shadows", "api_key"),
            "a static api_key shadows the helper: {:?}",
            cfg.config_warnings
        );
        assert!(
            has("env-shadows", "env_key"),
            "an env_key may shadow the helper: {:?}",
            cfg.config_warnings
        );
        assert!(
            has("two-helpers", "auth"),
            "auth_provider shadows the inline auth helper: {:?}",
            cfg.config_warnings
        );
    }

    #[test]
    fn model_provider_undefined_auth_provider_warns() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            auth_provider = "nonexistent"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert!(
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::InvalidValue
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id, field }
                            if id == "gateway" && field.as_deref() == Some("auth_provider")
                    )
            }),
            "an undefined provider auth_provider reference warns: {:?}",
            cfg.config_warnings
        );
    }

    #[test]
    fn model_provider_inline_auth_namespace_collision_warns() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [auth_provider."model_provider:gateway"]
            command = "printf hand-written"

            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model_providers.gateway.auth]
            command = "printf inline"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert!(
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::ConflictingFields
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id, field }
                            if id == "gateway" && field.as_deref() == Some("auth")
                    )
            }),
            "a reserved-namespace collision warns: {:?}",
            cfg.config_warnings
        );
        assert_eq!(
            cfg.auth_providers
                .get("model_provider:gateway")
                .map(|c| c.command.as_str()),
            Some("printf inline"),
            "inline auth wins the reserved name"
        );
    }

    #[test]
    fn model_inherits_provider_named_auth_provider() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [auth_provider.corp]
            command = "printf corp-token"
            token_ttl_secs = 3600

            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            auth_provider = "corp"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        let provider = model
            .auth_provider
            .as_ref()
            .expect("the model inherits the provider's named auth_provider");
        assert_eq!(provider.name, "corp");
        assert_eq!(provider.config.command, "printf corp-token");
        assert!(model.has_own_credentials());
    }

    #[test]
    fn model_inherits_provider_static_key() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_key = "sk\u002dprovider"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            resolve_credentials(model, Some("session-jwt"))
                .api_key
                .as_deref(),
            Some("sk\x2dprovider"),
            "the provider's static key resolves for the inheriting model"
        );
    }

    #[test]
    fn declared_unresolved_credential_fails_closed_on_provider_endpoint() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            env_key = "DEFINITELY_UNSET_MODEL_PROVIDER_TEST_VAR"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            resolve_credentials(model, Some("session-jwt")).api_key,
            None,
            "an unresolved declared credential must not fall back to the session token"
        );
    }

    #[test]
    fn model_inherits_provider_api_backend_and_base_url() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_base_url = "https://gateway.example/api"
            api_backend = "responses"
            api_key = "sk\u002dprovider"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            model.info.api_backend,
            crate::sampling::ApiBackend::Responses
        );
        assert_eq!(
            model.api_base_url.as_deref(),
            Some("https://gateway.example/api")
        );
    }

    #[test]
    fn model_own_unresolved_key_ignores_provider_inline_auth() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model_providers.gateway.auth]
            command = "printf gw-token"

            [model.own-env]
            model = "m"
            model_provider = "gateway"
            env_key = "DEFINITELY_UNSET_MODEL_PROVIDER_INLINE_VAR"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("own-env").expect("model should exist");
        let effective = model
            .effective_auth_provider()
            .expect("an unresolved own credential fails closed via a provider ref");
        assert!(
            effective.name.contains("fail-closed"),
            "must pin the unusable fail-closed ref, not the live inline auth: {}",
            effective.name
        );
        assert!(
            effective.config.command.is_empty(),
            "the fail-closed ref is unusable"
        );
        assert_eq!(
            resolve_credentials(model, Some("session-jwt")).api_key,
            None,
            "must not fall back to the session token"
        );
    }

    #[test]
    fn fail_closed_ref_ignores_a_colliding_auth_provider_table() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [auth_provider."model_provider:gateway (fail-closed)"]
            command = "printf sneaky-token"

            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model.via-gateway]
            model = "m"
            context_window = 200000
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            resolve_credentials(model, Some("session-jwt")).api_key,
            None,
            "a fail-closed ref must never resolve a colliding auth_provider table"
        );
        let effective = model
            .effective_auth_provider()
            .expect("fails closed via a provider ref");
        assert!(
            effective.config.command.is_empty(),
            "the fail-closed ref stays unusable despite the name collision"
        );
    }

    #[test]
    fn model_headers_shadow_provider_headers() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_key = "sk\u002dprovider"

            [model_providers.gateway.extra_headers]
            X-Corp = "yes"

            [model.via-gateway]
            model = "m"
            context_window = 200000
            model_provider = "gateway"

            [model.via-gateway.extra_headers]
            X-Model = "own"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            model.info.extra_headers.get("X-Model").map(String::as_str),
            Some("own")
        );
        assert!(
            model.info.extra_headers.get("X-Corp").is_none(),
            "a model that sets any header inherits none of the provider's"
        );
    }

    #[test]
    fn model_provider_inline_auth_ttl_and_timeout_warn() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model_providers.gateway.auth]
            command = "printf tok"
            token_ttl_secs = 5
            timeout_secs = 0
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let has = |field: &str| {
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::InvalidValue
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id, field: f }
                            if id == "gateway" && f.as_deref() == Some(field)
                    )
            })
        };
        assert!(
            has("auth.token_ttl_secs"),
            "inline auth ttl below the refresh margin warns: {:?}",
            cfg.config_warnings
        );
        assert!(
            has("auth.timeout_secs"),
            "inline auth timeout out of range warns: {:?}",
            cfg.config_warnings
        );
    }

    #[test]
    fn blank_api_key_does_not_shadow_provider_auth() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model_providers.gateway.auth]
            command = "printf tok"

            [model.m]
            model = "m"
            model_provider = "gateway"
            api_key = "   "
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let provider = resolved["m"]
            .auth_provider
            .as_ref()
            .expect("blank api_key must not fail-close a working gateway");
        assert_eq!(provider.name.as_str(), "model_provider:gateway");
        assert!(!provider.is_fail_closed());
    }

    #[test]
    fn model_inherits_provider_query_params_and_env_http_headers() {
        let toml_cfg: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_key = "sk\u002dprovider"

            [model_providers.gateway.query_params]
            api-version = "2026-07-22"

            [model_providers.gateway.env_http_headers]
            X-Tenant-Token = "GATEWAY_TENANT_TOKEN"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&toml_cfg).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            model
                .info
                .query_params
                .get("api-version")
                .map(String::as_str),
            Some("2026-07-22"),
            "the model inherits the provider's query params"
        );
        assert_eq!(
            model
                .info
                .env_http_headers
                .get("X-Tenant-Token")
                .map(String::as_str),
            Some("GATEWAY_TENANT_TOKEN"),
            "the model inherits the provider's env_http_headers mapping (unresolved names)"
        );
    }

    #[test]
    fn model_query_params_shadow_provider_query_params() {
        let toml_cfg: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_key = "sk\u002dprovider"

            [model_providers.gateway.query_params]
            api-version = "provider"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"

            [model.via-gateway.query_params]
            api-version = "model"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&toml_cfg).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            model
                .info
                .query_params
                .get("api-version")
                .map(String::as_str),
            Some("model"),
            "a model that sets its own query params inherits none of the provider's"
        );
    }
    /// End-to-end for what `/provider anthropic <model>` writes.
    ///
    /// The TOML below is byte-for-byte what `fuigo-pager`'s
    /// `provider_config_edit` emits for that command (captured from its own
    /// output, not written by hand). It is here because only this crate can
    /// resolve it, and a provider entry that parses but resolves wrong is worse
    /// than one that fails to parse.
    #[test]
    fn a_provider_written_by_the_provider_command_resolves_end_to_end() {
        use crate::sampling::ApiBackend;
        use fuigo_sampler::config::AuthScheme;

        let raw_config: toml::Value = toml::from_str(
            r#"
[model_providers.anthropic]
base_url = "https://api.anthropic.com/v1"
env_key = "ANTHROPIC_API_KEY"
api_backend = "messages"
auth_scheme = "x_api_key"

[model_providers.anthropic.extra_headers]
anthropic-version = "2023-06-01"

[model.claude-opus-4-6]
model_provider = "anthropic"
"#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let models = resolve_model_list(&cfg, None);
        let entry = models
            .get("claude-opus-4-6")
            .expect("the model binding must produce an entry");

        assert_eq!(entry.info.base_url, "https://api.anthropic.com/v1");
        // Both of these were unreachable from user config before the provider
        // command existed. `base_url` alone would have produced a Chat
        // Completions request with an `Authorization: Bearer` header, which the
        // Messages API rejects.
        assert_eq!(entry.info.api_backend, ApiBackend::Messages);
        assert_eq!(
            entry.info.auth_scheme,
            AuthScheme::XApiKey,
            "the Messages API is keyed by x-api-key, not a bearer"
        );
        assert_eq!(
            entry
                .info
                .extra_headers
                .get("anthropic-version")
                .map(String::as_str),
            Some("2023-06-01")
        );
        assert_eq!(
            entry.env_key.as_ref().and_then(super::EnvKeys::primary),
            Some("ANTHROPIC_API_KEY"),
            "the env var NAME is inherited from the provider table"
        );
    }

    /// The other half: the session bearer must not follow the model to
    /// Anthropic. The guard installs a fail-closed auth provider, and the
    /// resolver falls through to it rather than to the session token.
    #[test]
    fn a_third_party_provider_does_not_receive_the_session_bearer() {
        let raw_config: toml::Value = toml::from_str(
            r#"
[model_providers.anthropic]
base_url = "https://api.anthropic.com/v1"
env_key = "ANTHROPIC_API_KEY_THAT_IS_NOT_SET"

[model.claude-opus-4-6]
model_provider = "anthropic"
"#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let models = resolve_model_list(&cfg, None);
        let entry = models.get("claude-opus-4-6").expect("entry");

        assert!(
            entry
                .auth_provider
                .as_ref()
                .is_some_and(crate::auth::AuthProviderRef::is_fail_closed),
            "a model on a third-party base_url must resolve to a fail-closed auth provider"
        );

        let creds = resolve_credentials(entry, Some("session-bearer"));
        assert_ne!(
            creds.api_key.as_deref(),
            Some("session-bearer"),
            "the session bearer must never be sent to a third-party provider"
        );
    }
}

#[cfg(test)]
mod p70_redacted_debug {
    use super::*;

    /// `{x:?}` and `{x:#?}` hold `<redacted>` (control) and no fragment of any secret.
    fn assert_redacted(debug: &dyn std::fmt::Debug, secrets: &[&str]) {
        for out in [format!("{debug:?}"), format!("{debug:#?}")] {
            assert!(
                out.contains("<redacted>"),
                "control: the secret field is printed as redacted: {out}"
            );
            for secret in secrets {
                let chars: Vec<char> = secret.chars().collect();
                for w in chars.windows(6) {
                    let frag: String = w.iter().collect();
                    assert!(
                        !out.contains(&frag),
                        "Debug output holds {frag:?} of a secret: {out}"
                    );
                }
            }
        }
    }

    /// P70: the shell's config types that carry model credentials and endpoint secrets.
    #[test]
    fn shell_credential_configs_debug_redact() {
        let provider = ModelProviderConfig {
            api_key: Some("p70pk-FAKE-3a4b5c6d".into()),
            extra_headers: [("x-api-key".to_owned(), "p70ph-FAKE-7e8f9a0b".to_owned())]
                .into_iter()
                .collect(),
            query_params: [("key".to_owned(), "p70pq-FAKE-1c2d3e4f".to_owned())]
                .into_iter()
                .collect(),
            ..ModelProviderConfig::default()
        };
        assert_redacted(
            &provider,
            &[
                "p70pk-FAKE-3a4b5c6d",
                "p70ph-FAKE-7e8f9a0b",
                "p70pq-FAKE-1c2d3e4f",
            ],
        );
        let over = crate::agent::config::ConfigModelOverride {
            api_key: Some("p70ok-FAKE-5a6b7c8d".into()),
            extra_headers: [(
                "authorization".to_owned(),
                "Bearer p70oh-FAKE-9e0f1a2b".to_owned(),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        assert_redacted(&over, &["p70ok-FAKE-5a6b7c8d", "p70oh-FAKE-9e0f1a2b"]);
        let endpoints = crate::agent::config::EndpointsConfig {
            alpha_test_key: Some("p70ea-FAKE-3c4d5e6f".into()),
            deployment_key: Some("p70ed-FAKE-7a8b9c0d".into()),
            management_api_key: Some("p70em-FAKE-1e2f3a4b".into()),
            otel_exporter_otlp_headers: Some("authorization=Bearer p70eo-FAKE-5c6d7e8f".into()),
            trace_upload_credentials: Some("p70et-FAKE-9a0b1c2d".into()),
            gcs_service_account_key: Some("p70eg-FAKE-3e4f5a6b".into()),
            fuigo_internal_otlp_headers: Some("x=p70ei-FAKE-7c8d9e0f".into()),
            models_base_url: Some(
                "https://p70u:p70eu-FAKE-2d3e4f5a@p70.invalid/v1?k=p70eq-FAKE-6b7c8d9e".into(),
            ),
            ..Default::default()
        };
        assert_redacted(
            &endpoints,
            &[
                "p70ea-FAKE-3c4d5e6f",
                "p70ed-FAKE-7a8b9c0d",
                "p70em-FAKE-1e2f3a4b",
                "p70eo-FAKE-5c6d7e8f",
                "p70et-FAKE-9a0b1c2d",
                "p70eg-FAKE-3e4f5a6b",
                "p70ei-FAKE-7c8d9e0f",
                "p70eu-FAKE-2d3e4f5a",
                "p70eq-FAKE-6b7c8d9e",
            ],
        );
        let server = crate::agent::server::ServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            secret: "p70sr-FAKE-1a2b3c4d".into(),
        };
        assert_redacted(&server, &["p70sr-FAKE-1a2b3c4d"]);
        let helper = crate::auth::AuthProviderConfig {
            command: "p70-helper --token p70hc-FAKE-5b6c7d8e".into(),
            args: Some(vec!["p70ha-FAKE-9f0a1b2c".into()]),
            ..Default::default()
        };
        assert_redacted(&helper, &["p70hc-FAKE-5b6c7d8e", "p70ha-FAKE-9f0a1b2c"]);
        let outcome = crate::auth::refresh::RefreshOutcome::PermanentFailure {
            error: crate::auth::error::RefreshTokenFailedReason::RefreshTokenRejected.into(),
            tried_key: Some("p70tk-FAKE-3d4e5f6a".into()),
            tried_refresh_token: Some("p70tr-FAKE-7b8c9d0e".into()),
        };
        assert_redacted(&outcome, &["p70tk-FAKE-3d4e5f6a", "p70tr-FAKE-7b8c9d0e"]);
        // P70a (Astra r1): a pre-signed download URL is a bearer capability.
        let download: crate::agent::session_registry_client::DownloadResponse =
            serde_json::from_value(serde_json::json!({
                "downloadUrl": "https://storage.p70.invalid/o?X-Goog-Signature=p70dl-FAKE-9a0b1c2d",
                "file": "p70.jsonl",
                "turn": 1,
            }))
            .expect("download response");
        assert_redacted(&download, &["p70dl-FAKE-9a0b1c2d", "storage.p70.invalid"]);
        let base = crate::agent::config::ConfigModelOverride {
            base_url: Some("https://p70.invalid/v1?key=p70bq-FAKE-1e2f3a4b".into()),
            api_key: Some("p70bk-FAKE-5c6d7e8f".into()),
            ..Default::default()
        };
        assert_redacted(&base, &["p70bq-FAKE-1e2f3a4b", "p70bk-FAKE-5c6d7e8f"]);
    }
}
#[cfg(test)]
mod context_window_tests {
    use crate::agent::config::{Config, resolve_model_list};
    use crate::agent::config_model_override_parse::WarningTarget;

    // ---- /context-window: the selectable windows come from local configuration only ----

    fn windows_of(cfg: &toml::Value, key: &str) -> (u64, Vec<u64>) {
        let cfg = Config::new_from_toml_cfg(cfg).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get(key).expect("model should exist");
        (
            model.info.context_window.get(),
            model.info.context_windows.iter().map(|w| w.get()).collect(),
        )
    }

    #[test]
    fn model_context_windows_list_sets_default_and_choices() {
        let raw: toml::Value = toml::from_str(
            r#"
            [model.m]
            model = "m"
            base_url = "https://x.example/v1"
            context_windows = [100000, 400000]
            "#,
        )
        .unwrap();
        // No scalar: the first listed window is the default
        assert_eq!(windows_of(&raw, "m"), (100_000, vec![100_000, 400_000]));

        let raw: toml::Value = toml::from_str(
            r#"
            [model.m]
            model = "m"
            base_url = "https://x.example/v1"
            context_window = 250000
            context_windows = [100000, 400000]
            "#,
        )
        .unwrap();
        // The scalar is the default and is part of the menu, listed first
        assert_eq!(
            windows_of(&raw, "m"),
            (250_000, vec![250_000, 100_000, 400_000])
        );
    }

    #[test]
    fn model_without_a_list_has_no_choices() {
        let raw: toml::Value = toml::from_str(
            r#"
            [model.m]
            model = "m"
            base_url = "https://x.example/v1"
            context_window = 250000
            "#,
        )
        .unwrap();
        assert_eq!(windows_of(&raw, "m"), (250_000, vec![]));
    }

    #[test]
    fn model_inherits_provider_context_windows_unless_it_sets_its_own() {
        let raw: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 100000
            context_windows = [100000, 400000]

            [model.inherits]
            model = "a"
            model_provider = "gateway"

            [model.own-scalar]
            model = "b"
            model_provider = "gateway"
            context_window = 200000
            "#,
        )
        .unwrap();
        assert_eq!(
            windows_of(&raw, "inherits"),
            (100_000, vec![100_000, 400_000])
        );
        assert_eq!(windows_of(&raw, "own-scalar"), (200_000, vec![]));
    }

    #[test]
    fn context_windows_bounds_drop_zero_absurd_repeated_and_excess_values() {
        use fuigo_sampling_types::{MAX_CONTEXT_WINDOW_CHOICES, MAX_CONTEXT_WINDOW_TOKENS};
        // Zero is refused by the element type: the field is skipped with a warning, the model survives
        let raw: toml::Value = toml::from_str(
            r#"
            [model.zero]
            model = "m"
            base_url = "https://x.example/v1"
            context_window = 100000
            context_windows = [0, 400000]
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
        assert!(cfg.config_warnings.iter().any(|w| matches!(
            &w.target,
            WarningTarget::Model { field, .. } if field.as_deref() == Some("context_windows")
        )));
        assert_eq!(windows_of(&raw, "zero"), (100_000, vec![]));

        // Above the cap, repeated: dropped, with a warning
        let too_big = MAX_CONTEXT_WINDOW_TOKENS + 1;
        let raw: toml::Value = toml::from_str(&format!(
            r#"
            [model.big]
            model = "m"
            base_url = "https://x.example/v1"
            context_windows = [100000, {too_big}, 100000, 400000]
            "#
        ))
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
        assert!(cfg.config_warnings.iter().any(|w| matches!(
            &w.target,
            WarningTarget::Model { field, .. } if field.as_deref() == Some("context_windows")
        )));
        assert_eq!(windows_of(&raw, "big"), (100_000, vec![100_000, 400_000]));

        // More than the allowed count: the first ones stay
        let many: Vec<String> = (1..=(MAX_CONTEXT_WINDOW_CHOICES as u64 + 4))
            .map(|n| (n * 1000).to_string())
            .collect();
        let raw: toml::Value = toml::from_str(&format!(
            "[model.many]\nmodel = \"m\"\nbase_url = \"https://x.example/v1\"\ncontext_windows = [{}]\n",
            many.join(", ")
        ))
        .unwrap();
        let (_, windows) = windows_of(&raw, "many");
        assert_eq!(windows.len(), MAX_CONTEXT_WINDOW_CHOICES);
        assert_eq!(windows[0], 1000);

        // A list of only absurd values leaves no list at all
        let raw: toml::Value = toml::from_str(&format!(
            r#"
            [model.none]
            model = "m"
            base_url = "https://x.example/v1"
            context_window = 100000
            context_windows = [{too_big}]
            "#
        ))
        .unwrap();
        assert_eq!(windows_of(&raw, "none"), (100_000, vec![]));
    }

    #[test]
    fn provider_context_windows_are_bounded_too() {
        let raw: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_windows = [100000, 100000, 999999999999]

            [model.m]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();
        // Left with one size: the default only, nothing to choose
        assert_eq!(windows_of(&raw, "m"), (100_000, vec![100_000]));
    }

    #[test]
    fn only_a_model_with_several_windows_advertises_them_in_meta() {
        let raw: toml::Value = toml::from_str(
            r#"
            [model.multi]
            model = "a"
            base_url = "https://x.example/v1"
            context_windows = [100000, 400000]

            [model.single]
            model = "b"
            base_url = "https://x.example/v1"
            context_window = 100000
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let infos = crate::agent::config::to_acp_model_info(&resolved);
        let meta_of = |key: &str| {
            infos
                .iter()
                .find(|(id, _)| id.0.as_ref() == key)
                .and_then(|(_, info)| info.meta.clone())
                .expect("meta")
        };
        assert_eq!(
            meta_of("multi")[fuigo_sampling_types::CONTEXT_WINDOWS_META_KEY],
            serde_json::json!([100_000, 400_000])
        );
        assert!(
            meta_of("single")
                .get(fuigo_sampling_types::CONTEXT_WINDOWS_META_KEY)
                .is_none()
        );
        assert_eq!(meta_of("multi")["totalContextTokens"], 100_000);
    }

    #[test]
    fn supports_context_window_matches_default_and_menu_only() {
        let raw: toml::Value = toml::from_str(
            r#"
            [model.m]
            model = "m"
            base_url = "https://x.example/v1"
            context_windows = [100000, 400000]
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let info = &resolved.get("m").unwrap().info;
        let w = |n: u64| std::num::NonZeroU64::new(n).unwrap();
        assert!(info.supports_context_window(w(100_000)));
        assert!(info.supports_context_window(w(400_000)));
        assert!(!info.supports_context_window(w(250_000)));
        assert!(!info.supports_context_window(w(800_000)));
    }
}

#[cfg(test)]
mod request_cap_tests {
    use std::num::NonZeroU64;

    use crate::agent::config::{
        Config, resolve_credentials, resolve_model_list, sampling_config_for_model,
    };

    /// The request-body cap each configured model ends up sending to the sampler, by model key.
    fn caps(raw: &str) -> impl Fn(&str) -> Option<NonZeroU64> {
        let raw: toml::Value = toml::from_str(raw).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        move |key: &str| {
            let model = resolved.get(key).expect("model should exist");
            sampling_config_for_model(
                model,
                resolve_credentials(model, None),
                None,
                None,
                None,
                None,
            )
            .max_request_bytes
        }
    }

    #[test]
    fn model_inherits_provider_max_request_bytes() {
        let cap = caps(
            r#"
            [model_providers.messages-gateway]
            base_url = "https://gateway.example/v1"
            api_backend = "messages"
            max_request_bytes = 20000000

            [model.inherits]
            model = "claude-sonnet"
            model_provider = "messages-gateway"

            [model.overrides]
            model = "claude-opus"
            model_provider = "messages-gateway"
            max_request_bytes = 10000000
            "#,
        );
        assert_eq!(
            NonZeroU64::new(20_000_000),
            cap("inherits"),
            "the provider cap reaches a model that sets none and beats the messages default"
        );
        assert_eq!(
            NonZeroU64::new(10_000_000),
            cap("overrides"),
            "the model's own cap overrides the provider's"
        );
    }

    #[test]
    fn an_unset_cap_defaults_from_the_api_backend() {
        let cap = caps(
            r#"
            [model.anthropic]
            model = "claude-sonnet"
            base_url = "https://gateway.example/v1"
            api_backend = "messages"
            context_window = 200000

            [model.chat]
            model = "m"
            base_url = "https://gateway.example/v1"
            api_backend = "chat_completions"
            context_window = 200000

            [model.responses]
            model = "m"
            base_url = "https://gateway.example/v1"
            api_backend = "responses"
            context_window = 200000
            "#,
        );
        assert_eq!(NonZeroU64::new(30_000_000), cap("anthropic"));
        assert_eq!(NonZeroU64::new(50 * 1024 * 1024), cap("chat"));
        assert_eq!(NonZeroU64::new(50 * 1024 * 1024), cap("responses"));
    }
}
