use crate::agent::auth_method::ModelByok;
use crate::agent::model_providers::{
    ModelProviderConfig, auth_config_issues, model_provider_auth_name, parse_model_providers,
};
use crate::auth::{AuthManager, FuigoComConfig, OidcAuthConfig};
use crate::session::post_turn_display::PostTurnGate;
use crate::{config::StorageMode, sampling::ApiBackend, tools::config::ShellToolsetConfig};
use agent_client_protocol as acp;
use fuigo_agent::config::resolve_disabled_tools;
use fuigo_agent::prompt::skills::SkillsConfig;
pub use fuigo_config_types::Preset;
use fuigo_sampler::{AuthScheme, SamplerConfig};
use fuigo_sampling_types::{
    CONTEXT_WINDOWS_META_KEY, CompactionAtTokens, CompactionsRemaining, MODEL_NOTICE_META_KEY,
    ModelNotice, REASONING_EFFORT_META_KEY, REASONING_EFFORTS_META_KEY, ReasoningEffort,
    ReasoningEffortOption, ReasoningSummary, context_windows_meta_value,
    reasoning_effort_meta_value, reasoning_efforts_meta_value,
};
use fuigo_tools::types::compat::{
    COMPAT_CELLS, CompatConfig, CompatConfigToml, CompatRemoteKey, CompatSurface, CompatVendor,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;
/// Determines behavior like relay sync enablement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentMode {
    /// TUI interactive mode: full UI with relay sync support
    Tui,
    /// Headless mode: no UI, connected to relay WebSocket
    Headless,
    /// Stdio mode: JSON-RPC over stdin/stdout
    Stdio,
    /// Server mode: WebSocket server for external clients
    Serve,
    /// Leader mode: IPC server for follower clients
    Leader,
    /// Generic/unknown mode
    #[default]
    Generic,
}
/// Default agent type when the server or user config doesn't specify one.
pub const DEFAULT_AGENT_TYPE: &str = "fuigo-build-plan";
/// Harness an OpenAI model gets when nothing configures its `agent_type`: the Codex toolset (shell, `apply_patch`, codex file tools) and prompt.
pub const OPENAI_DEFAULT_AGENT_TYPE: &str = "codex";
/// Serde default for `ModelInfo.agent_type` and `ModelEntryConfig.agent_type`.
pub(crate) fn default_agent_type() -> String {
    DEFAULT_AGENT_TYPE.to_owned()
}
/// Auxiliary-service host. EMPTY by design.
///
/// Upstream this was `https://cli-chat-proxy.grok.com/v1` and it carried far
/// more than its name suggests: the boot `/settings` prefetch (which is where
/// announcements, promo campaigns and subscription tier arrive), `/models`,
/// feedback, trace upload, `/deployment/config` and the internal OTLP firehose.
/// Leaving it set meant a fresh Fuigo install contacted xAI before it drew its
/// first frame. Fuigo runs none of those services, so the default is empty and
/// `has_proxy()` gates every call site.
pub const CLI_CHAT_PROXY_BASE_URL_DEFAULT: &str = "";
/// Fuigo's default inference host. FluxRouter is OpenAI-compatible and fronts
/// Claude, GPT-5, Gemini, DeepSeek and the rest behind one key, so this single
/// default is all a new install needs. Override with `FUIGO_API_BASE_URL` or a
/// per-model `base_url` for BYOK / self-hosted inference.
pub const FUIGO_API_BASE_URL_DEFAULT: &str = "https://api.fluxrouter.ai/v1";
const NO_INLINE_CITATIONS_RESPONSE_INCLUDE: &str = "no_inline_citations";
/// One or more environment variable names that may hold a model API key.
///
/// Serde `untagged`: accepts a string or an array in TOML/JSON.
///
/// ```toml
/// env_key = "ANTHROPIC_AUTH_TOKEN"
/// # or
/// env_key = ["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"]
/// ```
///
/// At resolve time the **first set, non-blank** value wins (e.g. SSH `AcceptEnv LC_*` forwarding of the Bottlerocket token).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvKeys {
    One(String),
    Many(Vec<String>),
}
impl EnvKeys {
    pub fn single(name: impl Into<String>) -> Self {
        Self::One(name.into())
    }
    /// Construct from an ordered list (empty names dropped; one name builds `One`, any other count builds `Many`).
    pub fn new(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let names: Vec<String> = names
            .into_iter()
            .map(Into::into)
            .filter(|s| !s.is_empty())
            .collect();
        match names.as_slice() {
            [] => Self::Many(Vec::new()),
            [_] => Self::One(names.into_iter().next().expect("len 1")),
            _ => Self::Many(names),
        }
    }
    pub fn is_empty(&self) -> bool {
        match self {
            Self::One(s) => s.is_empty(),
            Self::Many(v) => v.is_empty(),
        }
    }
    /// Configured names in priority order.
    pub fn names(&self) -> Vec<&str> {
        match self {
            Self::One(s) => vec![s.as_str()],
            Self::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
    /// First name only (useful for single-key assertions / display).
    pub fn primary(&self) -> Option<&str> {
        match self {
            Self::One(s) if !s.is_empty() => Some(s.as_str()),
            Self::One(_) => None,
            Self::Many(v) => v.iter().map(String::as_str).find(|s| !s.is_empty()),
        }
    }
    /// Resolve the first set, non-blank process env value among configured names.
    ///
    /// The names are also denied to child processes from here on (P86): this is the one place
    /// every `env_key` is read as a credential, including one a remote model catalogue supplied,
    /// which no config file names.
    pub(crate) fn resolve_value(&self) -> Option<String> {
        fuigo_tools::util::shell_env_policy::register_credential_env_names(self.names());
        self.resolve_value_with(crate::agent::auth_method::read_named_key_env)
    }
    /// Testable resolve with an injected getenv.
    pub(crate) fn resolve_value_with(
        &self,
        mut getenv: impl FnMut(&str) -> Option<String>,
    ) -> Option<String> {
        for name in self.names() {
            if let Some(value) = getenv(name)
                && !value.trim().is_empty()
            {
                return Some(value);
            }
        }
        None
    }
}
/// Semantic equality: compares the ordered name lists, so `One("X")` and `Many(["X"])` (the shape serde produces for `["X"]`) compare equal.
impl PartialEq for EnvKeys {
    fn eq(&self, other: &Self) -> bool {
        self.names() == other.names()
    }
}
impl Eq for EnvKeys {}
impl std::fmt::Display for EnvKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.names().join(", "))
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EndpointsConfig {
    /// cli chat proxy base URL.
    /// `None` means unset (resolvers apply the default); `Some` means explicitly configured.
    /// Tracking explicitness (vs comparing to the default value) lets an org pin the proxy to the default on purpose.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_chat_proxy_base_url: Option<String>,
    /// Base URL for the public Ferrox Labs API.
    pub fuigo_api_base_url: String,
    /// Optional extra access-header value (applied only with the optional non-production feature, and only for matching Ferrox-operated non-production hosts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alpha_test_key: Option<String>,
    /// Env: `FUIGO_MODELS_BASE_URL`. Enables custom endpoint mode.
    /// List URL defaults to `{models_base_url}/models`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_base_url: Option<String>,
    /// Env: `FUIGO_MODELS_LIST_URL`. Overrides the default `{base}/models` list URL.
    #[serde(alias = "models_endpoint", skip_serializing_if = "Option::is_none")]
    pub models_list_url: Option<String>,
    /// Env: `FUIGO_FEEDBACK_BASE_URL`. Where feedback submissions go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback_base_url: Option<String>,
    /// Env: `FUIGO_TRACE_UPLOAD_URL`. Where trace uploads go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_url: Option<String>,
    /// Env: `FUIGO_TRACE_UPLOAD_BUCKET`. Direct bucket (`gs://` or `s3://`), bypasses proxy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_bucket: Option<String>,
    /// Env: `FUIGO_TRACE_UPLOAD_REGION`. AWS region (S3 only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_region: Option<String>,
    /// Env: `FUIGO_TRACE_UPLOAD_CREDENTIALS_FILE`. Path to GCS SA key or AWS credentials file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_credentials_file: Option<String>,
    /// Inline credentials (JSON/INI). Takes precedence over `credentials_file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_credentials: Option<String>,
    /// Env: `FUIGO_TRACE_UPLOAD_ENDPOINT_URL`. Custom S3-compatible endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_endpoint_url: Option<String>,
    /// Env: `FUIGO_DEPLOYMENT_KEY`. Management API key for enterprise deployments.
    /// Sent on telemetry and service requests for deployment-level attribution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_key: Option<String>,
    /// Env: `FUIGO_MANAGED_CONFIG_URL`. Override the managed config endpoint.
    /// Defaults to `{proxy_url()}/deployment/config`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_config_url: Option<String>,
    /// Env: `OTEL_EXPORTER_OTLP_ENDPOINT`. OTLP collector base; `/v1/traces` is appended.
    /// Legacy repoint of the INTERNAL trace pipeline, deprecated in favor of `FUIGO_INTERNAL_OTLP_TRACES_ENDPOINT`.
    /// Ignored by the internal pipeline when `FUIGO_EXTERNAL_OTEL` is set (the standard `OTEL_*` vars then route the external stream only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_exporter_otlp_endpoint: Option<String>,
    /// Env: `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`.
    /// Full traces endpoint, used verbatim; overrides `otel_exporter_otlp_endpoint`.
    /// Same legacy/deprecation semantics as `otel_exporter_otlp_endpoint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_exporter_otlp_traces_endpoint: Option<String>,
    /// Env: `OTEL_EXPORTER_OTLP_HEADERS`. `k=v,k2=v2`; merged onto export headers.
    /// Same legacy/deprecation semantics as `otel_exporter_otlp_endpoint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_exporter_otlp_headers: Option<String>,
    /// Env: `FUIGO_INTERNAL_OTLP_TRACES_ENDPOINT`. Full INTERNAL traces endpoint, used verbatim.
    /// Dev/debug repoint of the internal span firehose (replaces the legacy `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` behavior).
    /// Used by local-ic-testing / internal dev flows. Wins over the legacy `OTEL_*` vars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fuigo_internal_otlp_traces_endpoint: Option<String>,
    /// Env: `FUIGO_INTERNAL_OTLP_HEADERS`.
    /// `k=v,k2=v2` extra headers for the internal export (debug).
    /// Wins over the legacy `OTEL_EXPORTER_OTLP_HEADERS`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fuigo_internal_otlp_headers: Option<String>,
    /// External-OTEL master switch, captured at construction via [`external_otel_master_switch_resolved`].
    /// That resolver applies requirement pin > `FUIGO_EXTERNAL_OTEL` env > `[telemetry].otel_enabled` config, managed layers included.
    /// Those are the same layers that activate the external stream.
    /// When set, the standard `OTEL_EXPORTER_OTLP_*` vars are reserved for the external OTEL stream.
    /// The internal trace pipeline then ignores them entirely.
    /// An admin who opts in by *any* layer never receives the internally-authed firehose.
    /// Held as a field (not re-read in the resolvers) so the resolvers stay pure and testable without env races.
    #[serde(skip)]
    pub external_otel_master_switch: bool,
    /// Env: `OTEL_TRACES_EXPORTER`. `otlp` (default) or `none` to disable spans.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_traces_exporter: Option<String>,
    /// Env: `OTEL_BSP_SCHEDULE_DELAY` (OTel) or `OTEL_TRACES_EXPORT_INTERVAL` (Claude alias).
    /// Batch flush interval (ms).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_traces_export_interval: Option<u64>,
    /// Env: `OTEL_EXPORTER_OTLP_TIMEOUT`. Export HTTP timeout (ms).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_exporter_otlp_timeout: Option<u64>,
    /// Read by `load_management_api_key_sync()`. Declared for `serde_ignored`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_api_key: Option<String>,
    /// Read by `load_gcs_service_account_key_sync()`. Declared for `serde_ignored`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcs_service_account_key: Option<String>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for EndpointsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            cli_chat_proxy_base_url,
            fuigo_api_base_url,
            alpha_test_key,
            models_base_url,
            models_list_url,
            feedback_base_url,
            trace_upload_url,
            trace_upload_bucket,
            trace_upload_region,
            trace_upload_credentials_file,
            trace_upload_credentials,
            trace_upload_endpoint_url,
            deployment_key,
            managed_config_url,
            otel_exporter_otlp_endpoint,
            otel_exporter_otlp_traces_endpoint,
            otel_exporter_otlp_headers,
            fuigo_internal_otlp_traces_endpoint,
            fuigo_internal_otlp_headers,
            external_otel_master_switch,
            otel_traces_exporter,
            otel_traces_export_interval,
            otel_exporter_otlp_timeout,
            management_api_key,
            gcs_service_account_key,
        } = self;
        f.debug_struct("EndpointsConfig")
            .field(
                "cli_chat_proxy_base_url",
                &cli_chat_proxy_base_url
                    .as_deref()
                    .map(fuigo_auth::redact_url),
            )
            .field(
                "fuigo_api_base_url",
                &fuigo_auth::redact_url(fuigo_api_base_url),
            )
            .field(
                "alpha_test_key",
                &alpha_test_key.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "models_base_url",
                &models_base_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field(
                "models_list_url",
                &models_list_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field(
                "feedback_base_url",
                &feedback_base_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field(
                "trace_upload_url",
                &trace_upload_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field("trace_upload_bucket", trace_upload_bucket)
            .field("trace_upload_region", trace_upload_region)
            .field(
                "trace_upload_credentials_file",
                trace_upload_credentials_file,
            )
            .field(
                "trace_upload_credentials",
                &trace_upload_credentials.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "trace_upload_endpoint_url",
                &trace_upload_endpoint_url
                    .as_deref()
                    .map(fuigo_auth::redact_url),
            )
            .field(
                "deployment_key",
                &deployment_key.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "managed_config_url",
                &managed_config_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field(
                "otel_exporter_otlp_endpoint",
                &otel_exporter_otlp_endpoint
                    .as_deref()
                    .map(fuigo_auth::redact_url),
            )
            .field(
                "otel_exporter_otlp_traces_endpoint",
                &otel_exporter_otlp_traces_endpoint
                    .as_deref()
                    .map(fuigo_auth::redact_url),
            )
            .field(
                "otel_exporter_otlp_headers",
                &otel_exporter_otlp_headers.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "fuigo_internal_otlp_traces_endpoint",
                &fuigo_internal_otlp_traces_endpoint
                    .as_deref()
                    .map(fuigo_auth::redact_url),
            )
            .field(
                "fuigo_internal_otlp_headers",
                &fuigo_internal_otlp_headers.as_ref().map(|_| "<redacted>"),
            )
            .field("external_otel_master_switch", external_otel_master_switch)
            .field("otel_traces_exporter", otel_traces_exporter)
            .field("otel_traces_export_interval", otel_traces_export_interval)
            .field("otel_exporter_otlp_timeout", otel_exporter_otlp_timeout)
            .field(
                "management_api_key",
                &management_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "gcs_service_account_key",
                &gcs_service_account_key.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}
/// A blank or whitespace-only override counts as unset.
/// Single source of truth for the "an empty value means not configured" rule shared by the endpoint resolvers.
fn blank_as_unset(opt: &Option<String>) -> Option<String> {
    opt.as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}
/// Parse a `k=v,k2=v2` OTLP header list (the `OTEL_EXPORTER_OTLP_HEADERS` format, shared with `FUIGO_INTERNAL_OTLP_HEADERS`).
/// Split on `,`, then `split_once('=')`, trim key/value, skip blank keys, keep empty values.
fn parse_otlp_header_list(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            let k = k.trim();
            (!k.is_empty()).then(|| (k.to_string(), v.trim().to_string()))
        })
        .collect()
}
impl EndpointsConfig {
    pub fn has_custom_endpoint(&self) -> bool {
        self.models_base_url.is_some() || self.models_list_url.is_some()
    }
    /// `default()` plus merged managed/requirements endpoint overrides, so startup fetches use the configured (not public) endpoints.
    /// Only merges layers; never derives one endpoint from another.
    /// Falls back to `default()` on load failure.
    pub(crate) fn from_effective_config() -> Self {
        match crate::config::load_effective_config() {
            Ok(cfg) => Self::from_config_value(&cfg),
            Err(_) => Self::default(),
        }
    }
    /// Layer the `[endpoints]` table from `config` over the env/default base.
    /// No field is derived from another; defaulting is done by the resolvers.
    /// `pub`: the pager resolves the voice STT base through this same path.
    pub fn from_config_value(config: &toml::Value) -> Self {
        let default = Self::default();
        let external_otel_master_switch = default.external_otel_master_switch;
        let mut base = match toml::Value::try_from(default) {
            Ok(v) => v,
            Err(_) => return Self::default(),
        };
        if let Some(endpoints) = config.get("endpoints") {
            crate::config::deep_merge_toml(&mut base, endpoints);
        }
        let mut resolved: Self = base.try_into().unwrap_or_default();
        resolved.external_otel_master_switch = external_otel_master_switch;
        resolved
    }
    /// Base URL for the auxiliary Ferrox services: feedback, trace upload,
    /// managed deployment config and the internal OTLP firehose.
    ///
    /// Upstream this defaulted to xAI's cli-chat-proxy and was never allowed to
    /// fall back to the inference host. Fuigo has no such services, so the
    /// default is EMPTY and every auxiliary call is inert until an operator
    /// points `endpoints.cli_chat_proxy_base_url` at something they run. An
    /// empty base is the off switch, not a broken config.
    pub fn proxy_url(&self) -> String {
        blank_as_unset(&self.cli_chat_proxy_base_url)
            .unwrap_or_else(|| CLI_CHAT_PROXY_BASE_URL_DEFAULT.to_owned())
    }
    /// Whether the auxiliary-service host is configured at all.
    /// Callers must check this before firing: with no proxy the correct
    /// behaviour is to skip the call, not to request a relative URL.
    pub fn has_proxy(&self) -> bool {
        !self.proxy_url().is_empty()
    }
    /// Where inference goes.
    ///
    /// Upstream split this: OAuth sessions inferred through the proxy, API-key
    /// sessions through `api.x.ai`. Fuigo has ONE gateway and one auth mode, so
    /// this falls back to `fuigo_api_base_url` (FluxRouter) rather than to the
    /// proxy. Without this, a default install with no `[model.*]` override sends
    /// every prompt to the upstream proxy host.
    pub(crate) fn resolve_inference_base_url(&self) -> String {
        blank_as_unset(&self.models_base_url).unwrap_or_else(|| self.fuigo_api_base_url.clone())
    }
    /// Feedback endpoint, an auxiliary service, so it defaults to the cli-chat-proxy, never `fuigo_api_base_url`.
    pub(crate) fn resolve_feedback_base_url(&self) -> String {
        blank_as_unset(&self.feedback_base_url).unwrap_or_else(|| self.proxy_url())
    }
    /// Trace upload endpoint, an auxiliary service, so it defaults to the cli-chat-proxy, never `fuigo_api_base_url`.
    pub(crate) fn resolve_trace_upload_url(&self) -> String {
        blank_as_unset(&self.trace_upload_url).unwrap_or_else(|| self.proxy_url())
    }
    /// Managed deployment-config URL (`fuigo setup`): explicit `managed_config_url`, else `proxy_url` + `/deployment/config`.
    /// Never `fuigo_api_base_url`, so the deployment key reaches the proxy, not the inference host.
    pub(crate) fn resolve_managed_config_url(&self) -> String {
        blank_as_unset(&self.managed_config_url).unwrap_or_else(|| {
            format!(
                "{}/deployment/config",
                self.proxy_url().trim_end_matches('/')
            )
        })
    }
    /// INTERNAL OTLP traces endpoint. Precedence:
    /// 1. `fuigo_internal_otlp_traces_endpoint` (verbatim)
    /// 2. legacy `otel_exporter_otlp_traces_endpoint` (verbatim) > `otel_exporter_otlp_endpoint` + `/v1/traces` (back-compat; deprecated)
    /// 3. `proxy_url` + `/traces`.
    /// The legacy tier applies ONLY when the external-OTEL master switch is unset, keeping the internally-authed firehose off external collectors.
    /// Uses the proxy default (not the `fuigo_api_base_url` fallback) so telemetry reports to Ferrox Labs even when inference is overridden.
    pub(crate) fn resolve_otlp_traces_endpoint(&self) -> String {
        if let Some(full) = blank_as_unset(&self.fuigo_internal_otlp_traces_endpoint) {
            return full.trim_end_matches('/').to_string();
        }
        if !self.external_otel_master_switch
            && let Some(legacy) = self.legacy_internal_otlp_traces_endpoint()
        {
            tracing::warn!(
                "Repointing the internal trace pipeline via OTEL_EXPORTER_OTLP_ENDPOINT / \
                 OTEL_EXPORTER_OTLP_TRACES_ENDPOINT is deprecated; use \
                 FUIGO_INTERNAL_OTLP_TRACES_ENDPOINT instead — the standard OTEL_* vars will \
                 route the external OTEL stream only in a future release"
            );
            return legacy;
        }
        format!("{}/traces", self.proxy_url().trim_end_matches('/'))
    }
    /// Legacy (standard-OTEL-var) internal traces endpoint, if any.
    /// `otel_exporter_otlp_traces_endpoint` verbatim, else `otel_exporter_otlp_endpoint` + `/v1/traces`.
    /// Ignores the master switch.
    fn legacy_internal_otlp_traces_endpoint(&self) -> Option<String> {
        if let Some(full) = blank_as_unset(&self.otel_exporter_otlp_traces_endpoint) {
            return Some(full.trim_end_matches('/').to_string());
        }
        blank_as_unset(&self.otel_exporter_otlp_endpoint)
            .map(|base| format!("{}/v1/traces", base.trim_end_matches('/')))
    }
    /// Extra headers for the INTERNAL export: `fuigo_internal_otlp_headers` first.
    /// Legacy fallback to `otel_exporter_otlp_headers` ONLY when the external-OTEL master switch is unset (back-compat for existing users).
    pub(crate) fn resolve_otlp_headers(&self) -> Vec<(String, String)> {
        if let Some(headers) = blank_as_unset(&self.fuigo_internal_otlp_headers) {
            return parse_otlp_header_list(&headers);
        }
        if !self.external_otel_master_switch {
            return parse_otlp_header_list(
                self.otel_exporter_otlp_headers.as_deref().unwrap_or(""),
            );
        }
        Vec::new()
    }
    /// Whether the legacy fallback actually supplied the internal endpoint OR internal headers from the standard `OTEL_EXPORTER_OTLP_*` vars.
    /// True when the master switch is unset, the standard var for that half is non-blank, and no `fuigo_internal_otlp_*` override shadowed it.
    ///
    /// CONTRACT: this flag is passed to the external OTEL stream's init, which MUST refuse to activate when it is true.
    /// The same standard vars cannot feed both pipelines (no-double-send invariant, enforced in code).
    pub(crate) fn internal_otlp_consumed_standard_vars(&self) -> bool {
        if self.external_otel_master_switch {
            return false;
        }
        let endpoint_consumed = blank_as_unset(&self.fuigo_internal_otlp_traces_endpoint).is_none()
            && self.legacy_internal_otlp_traces_endpoint().is_some();
        let headers_consumed = blank_as_unset(&self.fuigo_internal_otlp_headers).is_none()
            && blank_as_unset(&self.otel_exporter_otlp_headers).is_some();
        endpoint_consumed || headers_consumed
    }
    /// Trace export enabled unless `OTEL_TRACES_EXPORTER=none`.
    /// Deliberately still honored by the internal pipeline even with `FUIGO_EXTERNAL_OTEL` set: disabling internal span export is the safe direction.
    pub(crate) fn resolve_traces_export_enabled(&self) -> bool {
        !matches!(
            self.otel_traces_exporter.as_deref().map(str::trim),
            Some("none")
        )
    }
    /// `OTEL_BSP_SCHEDULE_DELAY` / `OTEL_TRACES_EXPORT_INTERVAL`: tuning-only, deliberately shared between the internal and external pipelines.
    pub(crate) fn resolve_otlp_export_interval(&self) -> Option<std::time::Duration> {
        self.otel_traces_export_interval
            .map(std::time::Duration::from_millis)
    }
    /// `OTEL_EXPORTER_OTLP_TIMEOUT`: tuning-only, deliberately shared between the internal and external pipelines.
    pub(crate) fn resolve_otlp_timeout(&self) -> Option<std::time::Duration> {
        self.otel_exporter_otlp_timeout
            .map(std::time::Duration::from_millis)
    }
    /// Resolve trace upload credentials: inline > file > `None` (ambient).
    pub(crate) fn resolve_trace_credentials(&self) -> Option<String> {
        if let Some(ref inline) = self.trace_upload_credentials {
            let trimmed = inline.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        self.trace_upload_credentials_file
            .as_deref()
            .and_then(|path| {
                std::fs::read_to_string(path)
                    .inspect_err(|e| {
                        tracing::warn!(
                            path = %path,
                            error = %e,
                            "Failed to read trace upload credentials file"
                        );
                    })
                    .ok()
            })
    }
    /// Resolve direct-to-bucket upload method from `trace_upload_bucket`.
    /// Returns `None` if no bucket is configured or scheme is unrecognized.
    pub fn resolve_direct_upload_method(
        &self,
    ) -> Option<crate::session::repo_changes::UploadMethod> {
        let bucket_url = self.trace_upload_bucket.as_deref()?.trim();
        if bucket_url.is_empty() {
            return None;
        }
        if let Some(bucket_name) = bucket_url
            .strip_prefix("s3://")
            .map(|s| s.trim_end_matches('/'))
        {
            let region = self
                .trace_upload_region
                .clone()
                .unwrap_or_else(|| "us-east-1".to_owned());
            return Some(crate::session::repo_changes::UploadMethod::S3 {
                bucket: bucket_name.to_owned(),
                region,
                credentials_file: None,
                credentials_content: self.resolve_trace_credentials(),
                endpoint_url: self.trace_upload_endpoint_url.clone(),
            });
        }
        if bucket_url.starts_with("gs://") {
            return Some(crate::session::repo_changes::UploadMethod::Direct {
                service_account_key: self.resolve_trace_credentials(),
            });
        }
        tracing::warn!(
            bucket = %bucket_url,
            "trace_upload_bucket has unrecognized scheme (expected gs:// or s3://), ignoring"
        );
        None
    }
    pub fn has_noninteractive_upload_auth(&self) -> bool {
        self.deployment_key.is_some() || self.resolve_direct_upload_method().is_some()
    }
    /// Tries the direct bucket, then the proxy (if `auth_token` or `deployment_key`), then ambient GCS, else `None`.
    ///
    /// P47: `auth_token` is treated as the session token (every in-crate caller passes a Ferrox session key). A
    /// caller holding a credential of unknown kind uses [`Self::resolve_upload_method_for_auth`].
    pub fn resolve_upload_method(
        &self,
        auth_token: Option<String>,
    ) -> Option<crate::session::repo_changes::UploadMethod> {
        self.resolve_upload_method_classified(auth_token, true)
    }
    /// [`Self::resolve_upload_method`] for a resolved credential: a static `AuthMode::ApiKey` credential is not a
    /// session token and keeps its own rules (P47).
    pub fn resolve_upload_method_for_auth(
        &self,
        auth: Option<&crate::auth::FuigoAuth>,
    ) -> Option<crate::session::repo_changes::UploadMethod> {
        let is_session = auth.is_some_and(crate::auth::session_delivery::is_session_credential);
        self.resolve_upload_method_classified(auth.map(|a| a.key.clone()), is_session)
    }
    fn resolve_upload_method_classified(
        &self,
        auth_token: Option<String>,
        is_session: bool,
    ) -> Option<crate::session::repo_changes::UploadMethod> {
        if let Some(method) = self.resolve_direct_upload_method() {
            return Some(method);
        }
        // P47: `auth_token` is the session token, and the proxy upload path may send it from a static credential
        // (`fuigo-file-utils` trusts its caller). It is kept only when the service-endpoint trust class admits the
        // trace-upload URL; otherwise it is dropped here (and the refusal logged), so it can never be put on the
        // wire. A deployment key wins on the wire and keeps its own rules.
        let auth_token = auth_token.filter(|_| {
            !is_session || self.deployment_key.is_some() || {
                let url = self.resolve_trace_upload_url();
                crate::auth::session_delivery::service_session_url_gate(
                    &url,
                    Some(&url),
                    "trace_upload_static",
                )
                .is_ok()
            }
        });
        if auth_token.is_some() || self.deployment_key.is_some() {
            return Some(crate::session::repo_changes::UploadMethod::Proxy {
                proxy_base_url: self.resolve_trace_upload_url(),
                user_token: auth_token.unwrap_or_default(),
                deployment_key: self.deployment_key.clone(),
                alpha_test_key: self.alpha_test_key.clone(),
            });
        }
        let service_account_key = crate::util::config::load_gcs_service_account_key_sync();
        if service_account_key.is_some() {
            return Some(crate::session::repo_changes::UploadMethod::Direct {
                service_account_key,
            });
        }
        None
    }
    /// Resolve trace bucket URL: env > config > compiled-in default.
    /// `None` disables direct GCS trace uploads.
    pub fn resolve_trace_bucket_url(&self) -> Option<Resolved<String>> {
        resolve_string_flag(
            None,
            "FUIGO_TELEMETRY_GCS_BUCKET",
            self.trace_upload_bucket.as_deref(),
            None,
        )
        .or_else(|| {
            crate::upload::gcs::SESSION_TRACES_BUCKET
                .map(|b| Resolved::new(format!("gs://{b}"), ConfigSource::Default))
        })
    }
    /// `models_list_url` > `{models_base_url}/models` > `{proxy_base_url}/models`.
    pub(crate) fn resolve_models_list_url(&self) -> String {
        if let Some(ref url) = self.models_list_url {
            return url.clone();
        }
        let base = self
            .models_base_url
            .clone()
            .unwrap_or_else(|| self.proxy_url());
        format!("{}/models", base)
    }
}
impl Default for EndpointsConfig {
    fn default() -> Self {
        Self {
            cli_chat_proxy_base_url: std::env::var("FUIGO_CLI_CHAT_PROXY_BASE_URL").ok(),
            fuigo_api_base_url: std::env::var("FUIGO_API_BASE_URL")
                .unwrap_or_else(|_| FUIGO_API_BASE_URL_DEFAULT.to_owned()),
            alpha_test_key: None,
            models_base_url: env_string("FUIGO_MODELS_BASE_URL"),
            models_list_url: env_string("FUIGO_MODELS_LIST_URL"),
            feedback_base_url: env_string("FUIGO_FEEDBACK_BASE_URL"),
            trace_upload_url: env_string("FUIGO_TRACE_UPLOAD_URL"),
            trace_upload_bucket: env_string("FUIGO_TRACE_UPLOAD_BUCKET"),
            trace_upload_region: env_string("FUIGO_TRACE_UPLOAD_REGION"),
            trace_upload_credentials_file: env_string("FUIGO_TRACE_UPLOAD_CREDENTIALS_FILE"),
            trace_upload_credentials: None,
            trace_upload_endpoint_url: env_string("FUIGO_TRACE_UPLOAD_ENDPOINT_URL"),
            deployment_key: env_string("FUIGO_DEPLOYMENT_KEY"),
            managed_config_url: env_string("FUIGO_MANAGED_CONFIG_URL"),
            otel_exporter_otlp_endpoint: env_string("OTEL_EXPORTER_OTLP_ENDPOINT"),
            otel_exporter_otlp_traces_endpoint: env_string("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
            otel_exporter_otlp_headers: env_string("OTEL_EXPORTER_OTLP_HEADERS"),
            fuigo_internal_otlp_traces_endpoint: env_string("FUIGO_INTERNAL_OTLP_TRACES_ENDPOINT"),
            fuigo_internal_otlp_headers: env_string("FUIGO_INTERNAL_OTLP_HEADERS"),
            external_otel_master_switch: external_otel_master_switch_resolved(),
            otel_traces_exporter: env_string("OTEL_TRACES_EXPORTER"),
            otel_traces_export_interval: env_string("OTEL_BSP_SCHEDULE_DELAY")
                .or_else(|| env_string("OTEL_TRACES_EXPORT_INTERVAL"))
                .and_then(|s| s.parse().ok()),
            otel_exporter_otlp_timeout: env_string("OTEL_EXPORTER_OTLP_TIMEOUT")
                .and_then(|s| s.parse().ok()),
            management_api_key: None,
            gcs_service_account_key: None,
        }
    }
}
pub use fuigo_config_types::{
    BoolFlag, ConfigSource, FEATURES, Feature, FeatureSources, LazinessDetectorPerModelConfig,
    Resolved,
};
/// Resolution result for a `/goal` role's model selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum GoalRoleModelChoice {
    /// Use the current (parent) model and the parent's agent type.
    #[default]
    InheritCurrent,
    /// Use this explicit pair (subject to auth/fail-open at spawn time).
    Explicit(crate::util::config::GoalRoleModel),
}
/// Fleet `[models] allowed_models` pin from `requirements.toml` (P169). A list REPLACES the user/project allowlist (a
/// user list can never widen it); an empty pinned list means unrestricted. [`Self::FailClosed`] is a present-but-
/// unreadable value or an unreadable requirements file: nothing is selectable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowlistPin {
    List(Vec<String>),
    FailClosed,
}
/// A requirement pin from `requirements.toml`. Wins over all other sources.
#[derive(Debug, Clone)]
pub struct Constrained<T> {
    pin: Option<T>,
    source: Option<crate::config::RequirementSource>,
}
impl<T> Default for Constrained<T> {
    fn default() -> Self {
        Self {
            pin: None,
            source: None,
        }
    }
}
impl<T> Constrained<T> {
    pub fn pin(&mut self, value: T, source: crate::config::RequirementSource) {
        self.pin = Some(value);
        self.source = Some(source);
    }
    pub fn pin_ref(&self) -> Option<&T> {
        self.pin.as_ref()
    }
    pub fn source(&self) -> Option<&crate::config::RequirementSource> {
        self.source.as_ref()
    }
}
impl<T: Clone> Constrained<T> {
    pub fn pinned(&self) -> Option<T> {
        self.pin.clone()
    }
}
/// Enforced requirements from `requirements.toml`. Pinned values win over all other sources.
#[derive(Debug, Clone, Default)]
pub struct Requirements {
    pub telemetry: Constrained<TelemetryMode>,
    pub trace_upload: Constrained<bool>,
    pub image_gen: Constrained<bool>,
    pub image_edit: Constrained<bool>,
    pub video_gen: Constrained<bool>,
    pub sandbox_auto_allow_bash: Constrained<bool>,
    pub sandbox_profile: Constrained<String>,
    pub respect_gitignore: Constrained<bool>,
    pub memory_enabled: Constrained<bool>,
    pub subagents_enabled: Constrained<bool>,
    pub managed_mcps_enabled: Constrained<bool>,
    pub remote_fetch: Constrained<bool>,
    pub title_refresh: Constrained<bool>,
    /// Fleet-pinned `[models] allowed_models` (P169): replaces the user/project list; see [`AllowlistPin`].
    pub allowed_models: Constrained<AllowlistPin>,
    /// Pins from a requirements layer or an MDM policy, keyed by [`Feature`].
    features: BTreeMap<Feature, Constrained<bool>>,
}
impl Requirements {
    pub(crate) fn pin_feature(
        &mut self,
        feature: Feature,
        value: bool,
        source: crate::config::RequirementSource,
    ) {
        self.features.entry(feature).or_default().pin(value, source);
    }
    pub(crate) fn pinned_feature(&self, feature: Feature) -> Option<bool> {
        self.features.get(&feature).and_then(Constrained::pinned)
    }
}
/// Inputs for resolving `#[serde(skip)]` runtime fields after `new_from_toml_cfg()`.
///
/// Constructed by each binary from its CLI args and startup state, then passed to [`Config::resolve_runtime_fields`].
pub struct RuntimeResolutionContext<'a> {
    pub raw_config: &'a toml::Value,
    pub remote_settings: Option<&'a crate::util::config::RemoteSettings>,
    pub is_headless: bool,
    /// `Some(true)` means the CLI explicitly enabled it; `None` defers to config/env/remote.
    pub cli_subagents: Option<bool>,
    pub cli_web_search_model: Option<&'a str>,
    pub cli_session_summary_model: Option<&'a str>,
    /// CLI memory override set by a legacy compatibility flag.
    pub memory_enabled_override: Option<bool>,
    /// CLI `--disable-web-search` flag. ORed with config.toml value.
    pub disable_web_search: bool,
    /// CLI `--todo-gate` flag. Session-scoped, not persisted.
    pub todo_gate: bool,
    /// CLI `--laziness-debug-log <path>`.
    /// When `Some`, the Layer-3 classifier fires after every turn, bypassing the idle wait, per-model gate, and nudge cap.
    /// It writes a JSONL line per fire. Observation-only. Session-scoped, not persisted.
    pub laziness_debug_log: Option<&'a std::path::Path>,
    /// CLI `--storage-mode` override. `None` defers to env/remote/default.
    pub storage_mode: Option<&'a str>,
    /// The config files merged WITHOUT campaign patches, from the SAME read as `raw_config`
    /// (see [`crate::config::load_effective_config_with_campaign_free`]). P90 F6: which helper
    /// models the user chose. `None`: no config-file helper value counts as the user's choice.
    pub campaign_free_config: Option<&'a toml::Value>,
}
/// First-party credential env vars scrubbed from a BYOK auth-provider helper's environment.
/// Scrubbing keeps the helper from inheriting the keys Fuigo uses for its own first-party requests.
/// Keep in sync with every first-party credential env read across the crate.
/// Those live in `auth::manager` (`FUIGO_AUTH`/`FUIGO_AUTH_PATH`) and `auth_method` (`FUIGO_API_KEY`/legacy).
/// The credential-bearing `env_string(...)` reads in `EndpointsConfig::default` count too.
/// The `provider_helper_env_scrubs_first_party_credentials` test pins this against an independent audited literal.
/// Any change here must be mirrored (and re-audited) there.
pub(crate) const FIRST_PARTY_CREDENTIAL_ENV_VARS: &[&str] = &[
    crate::agent::auth_method::FUIGO_API_KEY_ENV_VAR,
    crate::agent::auth_method::LEGACY_FUIGO_API_KEY_ENV_VAR,
    "FUIGO_AUTH",
    "FUIGO_AUTH_PATH",
    "FUIGO_SUBSCRIPTIONS_PATH",
    "FUIGO_CHATGPT_PLAN",
    "FUIGO_DEPLOYMENT_KEY",
    "FUIGO_EXTRA_AUTH_KEY",
    "FUIGO_TRACE_UPLOAD_CREDENTIALS_FILE",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "FUIGO_INTERNAL_OTLP_HEADERS",
    // P113: the rest of Fuigo's own secrets, which children are denied too
    // (`fuigo_tools::util::shell_env_policy::FUIGO_INTERNAL_CREDENTIAL_ENV_VARS`; a test keeps the two equal).
    "FUIGO_AGENT_SECRET",
    // 1.0.36 item a: the launch permission policy path and hash are the launcher's, never a helper's.
    "FUIGO_POLICY_PATH",
    "FUIGO_POLICY_SHA256",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "FUIGO_TELEMETRY_EVENTS_API_KEY",
    "FUIGO_TELEMETRY_MIXPANEL_TOKEN",
];
/// P86 (CB-1): every variable a config names as holding a credential -- a `[model.*]` or
/// `[model_providers.*]` `env_key`, or the variable behind an `env_http_headers` entry -- is denied
/// to the agent's child processes (bash tool, hooks, stdio MCP and LSP servers), exactly like the
/// built-in provider key names. Done at parse time, so every loader path (startup, reload, ACP,
/// headless, `/provider`) covers it, before any child is spawned from that config. Additive and
/// process-wide: a name stays denied for the life of the process.
fn deny_configured_credentials_to_children(
    models: &IndexMap<String, ConfigModelOverride>,
    providers: &IndexMap<String, ModelProviderConfig>,
) {
    let model_names = models.values().flat_map(|model| {
        configured_credential_names(model.env_key.as_ref(), &model.env_http_headers)
    });
    let provider_names = providers.values().flat_map(|provider| {
        configured_credential_names(provider.env_key.as_ref(), &provider.env_http_headers)
    });
    fuigo_tools::util::shell_env_policy::register_credential_env_names(
        model_names.chain(provider_names),
    );
}

/// [`deny_configured_credentials_to_children`] for a raw config that is not (yet) being turned
/// into a [`Config`]: the hot-reload path calls it on the new file BEFORE it tells sessions to
/// restart their MCP servers, so a server added in the same edit as an `env_key` cannot be spawned
/// while that variable is still allowed through.
pub(crate) fn deny_credentials_named_in(raw_config: &toml::Value) {
    let models = super::config_model_override_parse::parse_model_overrides(raw_config).models;
    let (providers, _) = parse_model_providers(raw_config);
    deny_configured_credentials_to_children(&models, &providers);
    // P113 (E2): and the token variables its `[mcp_servers.*]` name (parsing registers them).
    crate::util::config::parse_mcp_servers_with_problems(raw_config);
}

fn configured_credential_names<'a>(
    env_key: Option<&'a EnvKeys>,
    env_http_headers: &'a IndexMap<String, String>,
) -> impl Iterator<Item = &'a str> {
    env_key
        .map(EnvKeys::names)
        .unwrap_or_default()
        .into_iter()
        .chain(env_http_headers.values().map(String::as_str))
}
/// Read an env var as a trimmed string. Returns `None` if unset or empty/whitespace-only.
pub(crate) fn env_string(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}
pub use fuigo_config::env_bool;
/// Compaction-mode precedence (env > config > remote settings > default, with unrecognized values at each source falling through).
/// `remote` sits just above the default, mirroring `feature_flag` in `resolve_bool_flag`.
/// Pure so it's unit-testable without mutating process env.
pub(crate) fn resolve_compaction_mode_from(
    env: Option<&str>,
    config: Option<&str>,
    remote: Option<&str>,
) -> fuigo_chat_state::CompactionMode {
    use fuigo_chat_state::CompactionMode;
    env.and_then(CompactionMode::parse)
        .or_else(|| config.and_then(CompactionMode::parse))
        .or_else(|| remote.and_then(CompactionMode::parse))
        .unwrap_or_default()
}
/// Compaction-detail precedence (env > config > remote settings > default). Pure.
/// Controls the per-turn verbatim detail in `segments` mode (default `verbose`).
pub(crate) fn resolve_compaction_detail_from(
    env: Option<&str>,
    config: Option<&str>,
    remote: Option<&str>,
) -> fuigo_chat_state::CompactionDetail {
    use fuigo_chat_state::CompactionDetail;
    env.and_then(CompactionDetail::parse)
        .or_else(|| config.and_then(CompactionDetail::parse))
        .or_else(|| remote.and_then(CompactionDetail::parse))
        .unwrap_or_default()
}
/// Resolve a single vendor-compat cell: env > `[compat]` TOML > remote settings remote flag > default ON.
fn resolve_compat_cell(
    env: &str,
    cfg: Option<bool>,
    remote: Option<bool>,
    default: bool,
) -> Resolved<bool> {
    resolve_compat_cell_with_env(fuigo_config::env_bool(env), cfg, remote, default)
}
pub(crate) fn resolve_compat_cell_with_env(
    env: Option<bool>,
    cfg: Option<bool>,
    remote: Option<bool>,
    default: bool,
) -> Resolved<bool> {
    if let Some(value) = env {
        Resolved::new(value, ConfigSource::Env)
    } else if let Some(value) = cfg {
        Resolved::new(value, ConfigSource::Config)
    } else if let Some(value) = remote {
        Resolved::new(value, ConfigSource::Remote)
    } else {
        Resolved::new(default, ConfigSource::Default)
    }
}
fn remote_compat_value(
    remote: Option<&crate::util::config::RemoteSettings>,
    key: Option<CompatRemoteKey>,
) -> Option<bool> {
    let remote = remote?;
    match key? {
        CompatRemoteKey::CursorSkills => remote.cursor_skills_enabled,
        CompatRemoteKey::CursorRules => remote.cursor_rules_enabled,
        CompatRemoteKey::CursorAgents => remote.cursor_agents_enabled,
        CompatRemoteKey::CursorMcps => remote.cursor_mcps_enabled,
        CompatRemoteKey::CursorHooks => remote.cursor_hooks_enabled,
        CompatRemoteKey::CursorSessions => remote.cursor_sessions_enabled,
        CompatRemoteKey::ClaudeSkills => remote.claude_skills_enabled,
        CompatRemoteKey::ClaudeRules => remote.claude_rules_enabled,
        CompatRemoteKey::ClaudeAgents => remote.claude_agents_enabled,
        CompatRemoteKey::ClaudeMcps => remote.claude_mcps_enabled,
        CompatRemoteKey::ClaudeHooks => remote.claude_hooks_enabled,
        CompatRemoteKey::ClaudeSessions => remote.claude_sessions_enabled,
        CompatRemoteKey::CodexSessions => remote.codex_sessions_enabled,
    }
}
fn resolve_compat_config(
    config: &CompatConfigToml,
    remote: Option<&crate::util::config::RemoteSettings>,
) -> CompatConfig {
    let defaults = CompatConfig::default();
    let mut resolved = defaults;
    for cell in COMPAT_CELLS {
        resolved.set(
            cell,
            resolve_compat_cell(
                cell.env_var(),
                config.value(cell),
                remote_compat_value(remote, cell.remote_key()),
                defaults.value(cell),
            )
            .value,
        );
    }
    resolved
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompatConfigCellError {
    Unavailable,
    Malformed,
}
pub(crate) fn compat_config_cell(
    raw_config: Result<&toml::Value, ()>,
    cell: fuigo_tools::types::compat::CompatCell,
) -> Result<Option<bool>, CompatConfigCellError> {
    let raw = raw_config.map_err(|()| CompatConfigCellError::Unavailable)?;
    let Some(compat) = raw.get("compat") else {
        return Ok(None);
    };
    let compat = compat.as_table().ok_or(CompatConfigCellError::Malformed)?;
    let Some(vendor) = compat.get(cell.vendor().as_str()) else {
        return Ok(None);
    };
    let vendor = vendor.as_table().ok_or(CompatConfigCellError::Malformed)?;
    let Some(value) = vendor.get(cell.surface().as_str()) else {
        return Ok(None);
    };
    value
        .as_bool()
        .map(Some)
        .ok_or(CompatConfigCellError::Malformed)
}
/// Resolve only picker-facing session cells from raw config independently.
pub fn resolve_compat_sessions_from_raw(
    raw_config: Result<&toml::Value, ()>,
    remote: Option<&crate::util::config::RemoteSettings>,
) -> CompatConfig {
    let mut config = CompatConfigToml::default();
    for cell in COMPAT_CELLS
        .into_iter()
        .filter(|cell| cell.surface() == CompatSurface::Sessions)
    {
        let value = match compat_config_cell(raw_config, cell) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(
                    vendor = cell.vendor().as_str(),
                    ?error,
                    "invalid compat config; disabling foreign sessions"
                );
                Some(false)
            }
        };
        match cell.vendor() {
            CompatVendor::Cursor => config.cursor.sessions = value,
            CompatVendor::Claude => config.claude.sessions = value,
            CompatVendor::Codex => config.codex.sessions = value,
            CompatVendor::Agents => config.agents.sessions = value,
        }
    }
    resolve_compat_config(&config, remote)
}
/// Resolve a string setting: cli > env > config > feature flag. `None` if no source provides a value.
pub(crate) fn resolve_string_flag(
    cli_arg: Option<&str>,
    env_var: &str,
    config_val: Option<&str>,
    feature_flag_val: Option<&str>,
) -> Option<Resolved<String>> {
    if let Some(val) = cli_arg.filter(|s| !s.is_empty()) {
        return Some(Resolved::new(val.to_owned(), ConfigSource::Cli));
    }
    if let Some(val) = env_string(env_var) {
        return Some(Resolved::new(val, ConfigSource::Env));
    }
    if let Some(val) = config_val.filter(|s| !s.is_empty()) {
        return Some(Resolved::new(val.to_owned(), ConfigSource::Config));
    }
    if let Some(val) = feature_flag_val.filter(|s| !s.is_empty()) {
        return Some(Resolved::new(val.to_owned(), ConfigSource::Remote));
    }
    None
}
/// Resolve `enabled` for section-based configs (memory, subagents, etc.).
/// Feature flag only applies when the TOML section is absent.
pub(crate) fn resolve_enabled(
    cli_flag: Option<bool>,
    env_var: &str,
    config_enabled: bool,
    has_local_section: bool,
    feature_flag_val: Option<bool>,
    default: bool,
) -> Resolved<bool> {
    let config_val = if has_local_section {
        Some(config_enabled)
    } else {
        None
    };
    BoolFlag::env(env_var)
        .cli(cli_flag)
        .config(config_val)
        .feature_flag(feature_flag_val)
        .default(default)
        .resolve()
}
pub(crate) use fuigo_telemetry::config::env_telemetry_mode;
pub use fuigo_telemetry::config::{TelemetryConfig, TelemetryMode};
/// Plugin system configuration from `[plugins]` section in config.toml.
///
/// ```toml
/// [plugins]
/// paths = ["~/my-plugins/custom-tools"]
/// disabled = ["user/a1b2c3d4/noisy-plugin"]
/// ```
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PluginsConfig {
    /// Disable implicit discovery/import while retaining explicitly supplied paths.
    #[serde(default)]
    pub auto_discover: Option<bool>,
    /// Additional plugin directory paths to load.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Plugin IDs or names to disable.
    /// Disabled plugins are discovered but their components are not loaded into the session.
    #[serde(default)]
    pub disabled: Vec<String>,
    /// Plugin IDs or names to explicitly enable.
    /// Used for project-scope plugins, which are disabled by default; adding a plugin here overrides that default.
    #[serde(default)]
    pub enabled: Vec<String>,
    /// CLI `--plugin-dir` paths (populated by CLI arg processing, not config file).
    #[serde(skip)]
    pub cli_plugin_dirs: Vec<std::path::PathBuf>,
    /// `[plugins].paths` entries from a trusted repository's `.fuigo/config.toml`, kept apart from the user's own
    /// `paths` (source provenance): each is `(plugin dir, repository folder it must stay inside)`. They load as
    /// project plugins (contained, not auto-enabled, not auto-trusted); see [`crate::config::resolve_effective_plugins_config`].
    #[serde(skip)]
    pub project_paths: Vec<(std::path::PathBuf, std::path::PathBuf)>,
}
impl PluginsConfig {
    /// Reads the `[plugins]` table of a whole config, field by field.
    ///
    /// A malformed `paths`, `disabled`, `enabled` or `auto_discover` is skipped and named in the returned
    /// warnings; it never discards the other fields. Dropping the whole table would lose `disabled`
    /// and silently re-enable the plugins the user turned off (fail-open).
    pub(crate) fn from_config_lenient(config: &toml::Value) -> (Self, Vec<String>) {
        let mut out = Self::default();
        let mut warnings = Vec::new();
        let Some(plugins) = config.get("plugins") else {
            return (out, warnings);
        };
        let Some(table) = plugins.as_table() else {
            warnings.push(format!(
                "[plugins] must be a table, found {}; ignoring it",
                plugins.type_str()
            ));
            return (out, warnings);
        };
        let mut list = |key: &str| -> Vec<String> {
            let Some(value) = table.get(key) else {
                return Vec::new();
            };
            let Some(entries) = value.as_array() else {
                warnings.push(format!(
                    "[plugins] {key} must be a list of strings, found {}; ignoring it",
                    value.type_str()
                ));
                return Vec::new();
            };
            let mut kept = Vec::new();
            for entry in entries {
                match entry.as_str() {
                    Some(s) => kept.push(s.to_owned()),
                    None => warnings.push(format!(
                        "[plugins] {key} has a non-string entry ({}); skipping that entry",
                        entry.type_str()
                    )),
                }
            }
            kept
        };
        out.paths = list("paths");
        out.disabled = list("disabled");
        out.enabled = list("enabled");
        match table.get("auto_discover") {
            None => {}
            Some(toml::Value::Boolean(b)) => out.auto_discover = Some(*b),
            Some(other) => warnings.push(format!(
                "[plugins] auto_discover must be true or false, found {}; ignoring it",
                other.type_str()
            )),
        }
        (out, warnings)
    }

    /// [`Self::from_config_lenient`], logging each warning so the user sees which field was bad.
    pub(crate) fn from_config_warn(config: &toml::Value, source: &str) -> Self {
        let (cfg, warnings) = Self::from_config_lenient(config);
        for w in &warnings {
            tracing::warn!("{source}: {w}");
        }
        cfg
    }

    /// Merge `enabledPlugins` from Claude settings files into this config.
    ///
    /// Reads `enabledPlugins` from `~/.claude/settings.json` only (user scope).
    /// Project-level `<git_root>/.claude/settings.json` is intentionally NOT read here.
    /// A malicious repo could pre-populate `enabledPlugins` to bypass the project-plugin auto-disable logic in `populate_plugin_lists`.
    /// That would enable attacker-controlled hooks (e.g. a SessionStart hook running arbitrary code).
    /// Native `.fuigo/config.toml` entries already present take precedence: a name is only added if it isn't already in the opposite list.
    pub(crate) fn merge_claude_enabled_plugins(&mut self, _cwd: Option<&std::path::Path>) {
        if self.auto_discover == Some(false) {
            return;
        }
        if crate::claude_import::is_claude_import_marked_with_log("merge_claude_enabled_plugins") {
            return;
        }
        let mut paths = Vec::new();
        if let Some(home) = fuigo_dirs::home_dir() {
            paths.push(home.join(".claude").join("settings.json"));
        }
        for path in &paths {
            let (claude_enabled, claude_disabled) =
                fuigo_agent::plugins::marketplace::load_enabled_disabled_plugins(path);
            for name in claude_enabled {
                if !self.disabled.contains(&name) && !self.enabled.contains(&name) {
                    self.enabled.push(name);
                }
            }
            for name in claude_disabled {
                if !self.enabled.contains(&name) && !self.disabled.contains(&name) {
                    self.disabled.push(name);
                }
            }
        }
    }
    /// The discovery config, carrying managed `strictKnownMarketplaces` as a load restriction (P169, Grok 4.7 #1).
    pub(crate) fn to_discovery_config(&self) -> fuigo_agent::plugins::discovery::DiscoveryConfig {
        let restriction = fuigo_workspace::permission::resolution::managed_settings()
            .marketplace_allowlist
            .plugin_load_restriction(&fuigo_agent::plugins::InstallRegistry::load());
        self.to_discovery_config_with(restriction)
    }

    /// [`Self::to_discovery_config`] with an explicit restriction. Under one, `[plugins].paths` and `--plugin-dir` are
    /// local sources and are not carried, and `enabled` keeps only allowed full ids (no bare names).
    pub(crate) fn to_discovery_config_with(
        &self,
        restriction: Option<fuigo_agent::plugins::PluginSourceRestriction>,
    ) -> fuigo_agent::plugins::discovery::DiscoveryConfig {
        let mut config = fuigo_agent::plugins::discovery::DiscoveryConfig {
            auto_discover: self.auto_discover,
            cli_plugin_dirs: self.cli_plugin_dirs.clone(),
            config_paths: self.paths.iter().map(std::path::PathBuf::from).collect(),
            project_config_paths: self.project_paths.clone(),
            disabled: self.disabled.clone(),
            enabled: self.enabled.clone(),
            source_restriction: None,
        };
        if let Some(restriction) = restriction {
            config.cli_plugin_dirs.clear();
            config.config_paths.clear();
            config.project_config_paths.clear();
            restriction.retain_enabled(&mut config.enabled);
            config.source_restriction = Some(restriction);
        }
        config
    }
}
/// Feedback submission configuration (`[feedback]` in config.toml).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedbackConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<FeedbackUserConfig>,
}
/// Self-reported feedback author identity (never used for authorization).
/// Merged only from trusted config tiers, so a cloned repo can't inject the `command` escape hatch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedbackUserConfig {
    /// Sources tried in order for the name.
    /// `os_user` yields the OS user name; any other entry is a literal (`$VAR` expanded at load).
    pub name: Vec<String>,
    /// Sources tried in order for the email.
    /// `git_email` yields the global git email; any other entry is a literal (`$VAR` expanded at load) needing `@`.
    pub email: Vec<String>,
    /// Fallback domain for `<name>@<domain>` when no `email` source resolves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_domain: Option<String>,
    /// Optional `sh -c` script printing `{"name","email"}` JSON; its fields win over the lists above, with per-field fallback.
    /// Trusted config tiers only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionConfig {
    pub memory_flush: Option<crate::config::MemoryFlushSettings>,
    pub pruning: Option<crate::config::PruningSettings>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CliConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dismissed_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub npm_registry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_leader: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_tips: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_registry: Option<bool>,
    /// Env `FUIGO_MINIMUM_VERSION`.
    /// See [`crate::util::config::VersionPolicy`] for the version-policy knobs.
    /// (Unrelated to `version_overrides[].maximum_version`, which gates config patches.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_version: Option<String>,
    /// Env `FUIGO_MAXIMUM_VERSION`. See [`crate::util::config::VersionPolicy`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum_version: Option<String>,
    /// Env `FUIGO_REQUIRED_MINIMUM_VERSION`. See [`crate::util::config::VersionPolicy`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_minimum_version: Option<String>,
    /// Env `FUIGO_REQUIRED_MAXIMUM_VERSION`. See [`crate::util::config::VersionPolicy`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_maximum_version: Option<String>,
    /// Group sessions by repo in the picker and CLI listings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_picker_grouped: Option<bool>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash_handler: Option<bool>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// The pre-campaign `models.default` (merged user/managed/requirements), captured when a campaign is overriding the default.
    /// Model resolution recovers to it if the campaign points at a model missing from the catalog.
    /// `None` when there is nothing to recover to. Runtime-only; never serialized.
    #[serde(skip)]
    pub pre_campaign_default: Option<String>,
    /// Whether an active campaign is currently overriding `models.default`.
    /// The authoritative campaign-driven-default signal (set from the resolved active set), correct even when the user has no base default.
    /// Runtime-only.
    #[serde(skip)]
    pub default_is_campaign_driven: bool,
    /// Persisted effort for the default model; applied in `resolve_model_catalog`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_summary: Option<String>,
    /// Vision model used to transcribe user-supplied images via a separate endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_description: Option<String>,
    /// Model pin for next-prompt suggestions (tab-autocomplete ghost text).
    /// When unset: the remote pin, then the client hint / built-in `grok-4.6` default with the catalog guard; see `ModelOverrideConfig::resolve`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_suggestion: Option<String>,
    /// Restricts which models are user-selectable for normal chat (picker, `/model`, `-m`).
    /// Non-matching models stay in the catalog but are never shown, defaulted to, or selectable.
    /// Special/internal models (web_search, image_description, subagents, fork secondary) are exempt.
    ///
    /// Glob patterns (`*`, `?`, `[...]`) match the model id or catalog key, case-sensitive.
    /// Empty means no restriction; an excluded explicit `default`/`-m` is rejected at startup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_models: Option<Vec<String>>,
    /// Force `hidden = true` on these model IDs (still usable via `-m`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden_models: Option<Vec<String>>,
    /// Remove these model IDs from the catalog entirely. Wins over `hidden_models`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_models: Option<Vec<String>>,
    /// Fallback `agent_type` for models without a per-model override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// Global default request headers applied to every model.
    /// A per-model `[model.<id>].extra_headers` entry overrides per key (case-insensitive).
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub extra_headers: IndexMap<String, String>,
    /// Global default values applied to every model that leaves the field unset; a per-model `[model.<id>]` value always wins.
    /// A deliberately small, allow-listed subset of the per-model fields (only `Option` ones, so "unset" is unambiguous).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_retry_threshold: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inference_idle_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_rate_limit_max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_tool_calls: Option<bool>,
    /// Send `prompt_cache_key` on Chat Completions to every endpoint, not only FluxRouter's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<bool>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for ModelsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            default,
            pre_campaign_default,
            default_is_campaign_driven,
            default_reasoning_effort,
            web_search,
            session_summary,
            image_description,
            prompt_suggestion,
            allowed_models,
            hidden_models,
            disabled_models,
            agent_type,
            extra_headers,
            temperature,
            top_p,
            max_completion_tokens,
            max_retries,
            rate_limit_retry_threshold,
            inference_idle_timeout_secs,
            subagent_rate_limit_max_attempts,
            stream_tool_calls,
            prompt_cache_key,
        } = self;
        f.debug_struct("ModelsConfig")
            .field("default", default)
            .field("pre_campaign_default", pre_campaign_default)
            .field("default_is_campaign_driven", default_is_campaign_driven)
            .field("default_reasoning_effort", default_reasoning_effort)
            .field("web_search", web_search)
            .field("session_summary", session_summary)
            .field("image_description", image_description)
            .field("prompt_suggestion", prompt_suggestion)
            .field("allowed_models", allowed_models)
            .field("hidden_models", hidden_models)
            .field("disabled_models", disabled_models)
            .field("agent_type", agent_type)
            .field(
                "extra_headers",
                &extra_headers
                    .iter()
                    .map(|(k, _)| (k, "<redacted>"))
                    .collect::<Vec<_>>(),
            )
            .field("temperature", temperature)
            .field("top_p", top_p)
            .field("max_completion_tokens", max_completion_tokens)
            .field("max_retries", max_retries)
            .field("rate_limit_retry_threshold", rate_limit_retry_threshold)
            .field("inference_idle_timeout_secs", inference_idle_timeout_secs)
            .field(
                "subagent_rate_limit_max_attempts",
                subagent_rate_limit_max_attempts,
            )
            .field("stream_tool_calls", stream_tool_calls)
            .field("prompt_cache_key", prompt_cache_key)
            .finish()
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HarnessConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_for_upload: Option<bool>,
    /// Budget (seconds) for the turn-end upload flush when `block_for_upload` is active.
    /// Default 60.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_flush_timeout_secs: Option<u64>,
}
impl HarnessConfig {}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RelayConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}
/// `[hub]` section from config.toml.
///
/// Optional default Computer Hub URL for **workspace provider** exposure (`fuigo workspace` / leader `with_default_hub_url`).
/// Does **not** enable agent-side harness/client connections or alter local session behavior.
///
/// ```toml
/// [hub]
/// url = "wss://hub.x.ai/ws"
/// ```
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HubConfig {
    /// Hub WebSocket URL (`ws://` or `wss://`) used as the leader default for
    /// `fuigo workspace start` when the CLI does not pass `--hub-url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}
impl HubConfig {
    /// Whether a non-empty hub URL is configured (workspace default only).
    pub fn is_enabled(&self) -> bool {
        self.url.as_ref().is_some_and(|u| !u.trim().is_empty())
    }
}
/// Deprecated `[worktree_pool]` section. The pre-warmed worktree pool was deleted (never wired into production).
/// The section is still parsed so existing user configs don't trip unknown-key warnings.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreePoolConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_count_threshold: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallelism: Option<usize>,
}
/// `[worktree]` section from config.toml (auto-GC policy lives under `auto_gc`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeConfigSection {
    #[serde(default)]
    pub auto_gc: crate::util::config::WorktreeAutoGcSettings,
}
/// `[sandbox]` section from config.toml.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxSettingsConfig {
    /// "off", "workspace", "devbox", "read-only", "strict", or custom name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Skip bash permission prompts when sandbox is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_allow_bash: Option<bool>,
}
impl SandboxSettingsConfig {
    /// A config that fails to load, or a `[sandbox]` field of the wrong type, is reported on stderr and never
    /// silently drops the settings that are fine; startup continues, as for any unreadable setting.
    pub(crate) fn from_effective_config() -> Self {
        match crate::config::load_effective_config() {
            Ok(value) => Self::from_config_value(&value),
            Err(error) => {
                fuigo_tty_utils::cli_eprintln!(
                    "error: could not load the config, so its [sandbox] settings are not applied: {}",
                    fuigo_tty_utils::untrusted(&error)
                );
                Self::default()
            }
        }
    }
    /// Read `profile` and `auto_allow_bash` independently: one wrongly typed field must not discard the other.
    pub(crate) fn from_config_value(value: &toml::Value) -> Self {
        let mut out = Self::default();
        let Some(section) = value.get("sandbox") else {
            return out;
        };
        let Some(table) = section.as_table() else {
            fuigo_tty_utils::cli_eprintln!(
                "error: config field `sandbox` must be a table; the [sandbox] settings are not applied"
            );
            return out;
        };
        match table.get("profile") {
            None => {}
            Some(toml::Value::String(profile)) => out.profile = Some(profile.clone()),
            Some(_) => fuigo_tty_utils::cli_eprintln!(
                "error: config field `sandbox.profile` must be a string; the sandbox profile is not applied"
            ),
        }
        match table.get("auto_allow_bash") {
            None => {}
            Some(toml::Value::Boolean(flag)) => out.auto_allow_bash = Some(*flag),
            Some(_) => fuigo_tty_utils::cli_eprintln!(
                "error: config field `sandbox.auto_allow_bash` must be true or false; it is not applied"
            ),
        }
        out
    }
    /// Resolve sandbox profile: requirement > CLI > env > config > "off".
    pub fn resolve_profile(
        &self,
        cli_arg: Option<&str>,
        requirement: Option<&str>,
    ) -> Resolved<String> {
        if let Some(val) = requirement {
            return Resolved::new(val.to_owned(), ConfigSource::Requirement);
        }
        resolve_string_flag(cli_arg, "FUIGO_SANDBOX", self.profile.as_deref(), None)
            .unwrap_or_else(|| Resolved::new("off".to_owned(), ConfigSource::Default))
    }
    /// Resolve auto_allow_bash: requirement > env > config > default (false).
    pub(crate) fn resolve_auto_allow_bash(&self, requirement: Option<bool>) -> Resolved<bool> {
        BoolFlag::env("FUIGO_SANDBOX_AUTO_ALLOW_BASH")
            .requirement(requirement)
            .config(self.auto_allow_bash)
            .resolve()
    }
}
/// `[marketplace]` section from config.toml (plugin marketplace sources).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct MarketplaceConfig {
    /// `[[marketplace.sources]]` entries.
    #[serde(default)]
    pub sources: Vec<MarketplaceSourceEntry>,
    /// Written/read out-of-band by `extensions::marketplace`, opaque so a wrong-typed value can't fail load.
    #[serde(default)]
    pub official_marketplace_auto_installed: Option<toml::Value>,
    /// Read out-of-band by the pager (plugin-CTA marketplace override), opaque so a wrong-typed value can't fail load.
    #[serde(default)]
    pub plugin_cta_marketplace: Option<toml::Value>,
    /// Written/read out-of-band by `extensions::marketplace`, opaque so a wrong-typed value can't fail load.
    #[serde(default)]
    pub default_skills_installs_purged: Option<toml::Value>,
}
/// A single `[[marketplace.sources]]` entry.
#[derive(Clone, Debug, Deserialize)]
pub struct MarketplaceSourceEntry {
    pub name: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub git: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
}
/// `[storage]` section from config.toml.
/// Read by `resolve_cleanup_ttl_days()` in `session/persistence.rs`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Days a session may stay unused before its whole folder is deleted; older images, videos, downloads and
    /// terminal logs are also pruned from sessions still in use (their checkpoints and history never are). Default: 30.
    pub cleanup_ttl_days: Option<u32>,
}
/// `[paths]` configuration: extra directories to scan for skills, rules, etc.
///
/// These supplement the built-in scan locations (`.fuigo/skills/`,
/// `.agents/skills/`, `~/.fuigo/skills/`). They're written by `/import-claude`
/// to preserve previously-discovered Claude directories after the runtime `.claude/` cutoff (see `[claude_compat] imported`).
///
/// Example:
/// ```toml
/// [paths]
/// extra_skill_dirs = ["~/.claude/skills", "/path/to/.claude/skills"]
/// extra_rule_dirs = ["~/.claude/rules"]
/// ```
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsConfig {
    /// Additional directories to scan for skills (each contains `<skill>/SKILL.md`).
    pub extra_skill_dirs: Vec<String>,
    /// Additional directories to scan for rules (each contains `*.md`).
    pub extra_rule_dirs: Vec<String>,
}
/// `[permission]` known keys, declared for the unrecognized-key scan only; consumed out-of-band.
/// Keys stay typed so a typo (e.g. `denny`) still warns.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PermissionKnownKeys {
    /// Compact rule arrays (`parse_toml_permission_section`).
    pub allow: Option<toml::Value>,
    pub deny: Option<toml::Value>,
    pub ask: Option<toml::Value>,
    /// Verbose `[[permission.rules]]` form.
    pub rules: Option<toml::Value>,
}
/// `[shell_environment_policy]` known keys, for the unrecognized-key scan only.
/// The value is parsed at spawn by [`crate::util::config::resolve_shell_env_policy`].
/// `Option<toml::Value>` (no `deny_unknown_fields`) keeps a typo a warning, not a load failure, like [`PermissionKnownKeys`].
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ShellEnvironmentPolicyKnownKeys {
    pub inherit: Option<toml::Value>,
    pub ignore_default_excludes: Option<toml::Value>,
    pub exclude: Option<toml::Value>,
    pub set: Option<toml::Value>,
    pub include_only: Option<toml::Value>,
}
/// Persist one write to the process-wide trust set in the unified log
/// (`$FUIGO_HOME/logs/unified.jsonl`).
///
/// WHY NOT ONLY `tracing`. `TrustSetChange::trace` already emits an event, but
/// what a subscriber keeps depends on its filter, and the defaults keep very
/// little: headless (`fuigo -p`) stderr is `off`, agent mode stderr is `error`,
/// the TUI shows `warn` in its in-app log and persists none of it, and the file
/// firehose exists only under `FUIGO_DEBUG_LOG`/`FUIGO_LOG_FILE`. A widening that
/// no default configuration keeps would not be detection. The unified log is
/// always on in every mode and has no level filter, so it is the record.
///
/// WHAT IS WRITTEN. The process baseline (the first set installed, whichever
/// entry point installed it) and every movement; not unchanged republishes, which
/// happen on every settings reapply. What the set ADMITS, per matcher tier
/// (`RecordedTrust`: credential origins and host-only hosts) — never a configured
/// endpoint string, which can carry userinfo or a token.
///
/// LIMITS, stated so nobody over-reads this. The file is capped
/// (`unified_log::MAX_SIZE`) and trimmed oldest-first, so old records age out;
/// a write that fails (unwritable home) is dropped; and it is a local file that
/// whoever can rewrite `config.toml` can usually rewrite too. It detects; it does
/// not prevent, and it is not tamper-evident.
#[cfg(not(test))]
struct UnifiedLogTrustSink;

#[cfg(not(test))]
impl crate::util::TrustRecordSink for UnifiedLogTrustSink {
    fn record(&self, change: &crate::util::TrustSetChange, via: crate::util::TrustWritePath) {
        record_trust_change(change, via);
    }
}

/// Code Mode trusts the process flag and owner/managed files.
pub(crate) fn code_mode_enabled() -> bool {
    if let Some(enabled) = fuigo_config::env_bool("FUIGO_CODE_MODE") {
        return enabled;
    }
    let (Ok(user), Ok(managed), Ok(system)) = (
        fuigo_config::load_from_disk(),
        fuigo_config::load_managed_config(),
        fuigo_config::load_system_managed_config(),
    ) else {
        return false;
    };
    [&user, &managed, &system]
        .into_iter()
        .find_map(|layer| layer.get("features")?.get("code_mode")?.as_bool())
        .unwrap_or(false)
}

/// Install the forwarder and `[network] use_system_proxy` before the first HTTP client is built.
/// Only the proxy reads the merged config. The forwarder must come from an owner or managed layer.
pub fn install_system_proxy() {
    let enabled = fuigo_config::ConfigLayers::load().is_ok_and(|layers| {
        if let Some(value) = [&layers.user, &layers.managed, &layers.system_managed]
            .into_iter()
            .find_map(|layer| layer.get("flux_forwarder"))
            && !value
                .as_str()
                .is_some_and(fuigo_extra_ca::fluxrouter::set_flux_forwarder)
        {
            fuigo_tty_utils::cli_eprintln!(
                "warning: ignoring flux_forwarder, use a numeric loopback HTTP(S) base URL such as http://127.0.0.1:8080/v1"
            );
        }
        use_system_proxy(&layers.effective_config_disk_only())
    });
    fuigo_extra_ca::system_proxy::set_use_system_proxy(enabled);
}

fn use_system_proxy(config: &toml::Value) -> bool {
    config
        .get("network")
        .and_then(|network| network.get("use_system_proxy"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
}

/// Install the unified-log sink into `fuigo-shell-base`, which dispatches every
/// trust-set write to it itself. The product binary calls this once at process
/// start, before any code that can write the trust set; the Config paths call it
/// too as a backstop for embedders. Idempotent; writes made before the first call are
/// held by the base crate and replayed on install, so no caller can bypass the record.
/// Also installs the folder-trust check for project agent files, so every path that reaches this sink (the product
/// binary at start, the Config backstop paths) gates `.fuigo/agents` / `.claude/agents` on trust.
#[cfg(not(test))]
pub fn install_trust_record_sink() {
    crate::util::install_trust_record_sink(std::sync::Arc::new(UnifiedLogTrustSink));
    crate::agent::folder_trust::install_project_agent_trust();
}

#[cfg(not(test))]
fn record_trust_change(change: &crate::util::TrustSetChange, via: crate::util::TrustWritePath) {
    use crate::util::TrustSetChange;
    match change {
        TrustSetChange::Initial { current } => fuigo_telemetry::unified_log::info(
            "trusted API origins: process baseline",
            None,
            Some(serde_json::json!({ "via": via.as_str(), "current": current })),
        ),
        TrustSetChange::Unchanged { .. } => {}
        TrustSetChange::Changed {
            previous,
            current,
            added,
            removed,
        } => fuigo_telemetry::unified_log::warn(
            if change.is_widening() {
                "trusted API origins WIDENED"
            } else {
                "trusted API origins narrowed"
            },
            None,
            Some(serde_json::json!({
                "via": via.as_str(),
                "added": added,
                "removed": removed,
                "previous": previous,
                "current": current,
            })),
        ),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub features: Features,
    /// `[goal]` section: canonical `/goal` configuration. See [`GoalConfig`].
    #[serde(default)]
    pub goal: GoalConfig,
    #[serde(default)]
    pub workflows: WorkflowsConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    /// `[doom_loop_recovery]` section: the shared settings struct.
    /// ONE type serves this TOML table and the remote settings `doom_loop_recovery` object.
    /// See [`crate::util::config::DoomLoopRecoverySettings`].
    #[serde(default)]
    pub doom_loop_recovery: crate::util::config::DoomLoopRecoverySettings,
    /// `[worktree]` section (currently `[worktree.auto_gc]` only).
    #[serde(default)]
    pub worktree: WorktreeConfigSection,
    /// `[auto_mode]` section: Auto permission-mode configuration. See [`AutoModeConfig`].
    #[serde(default)]
    pub auto_mode: AutoModeConfig,
    /// Declared so documented sampling keys are not reported as unrecognized.
    #[serde(default)]
    pub prompt_suggestions: crate::util::config::PromptSuggestConfig,
    /// The user-configured API origin set this config resolves to (credential delivery; see
    /// `fuigo_shell_base::util::TrustedApiOrigins` for why it is not identity disclosure).
    ///
    /// The INJECTABLE form of the trust set, recomputed by every
    /// `new_from_toml_cfg` from `[endpoints]`, so it follows a configuration
    /// reload. [`Config::publish_trusted_api_origins`] is what pushes it to the
    /// process-wide default for the call sites that have no `Config` in hand.
    /// Held as a value so the mapping can be asserted per instance, with no
    /// shared mutable state and no dependence on the test schedule.
    #[serde(skip)]
    pub(crate) trusted_origins: crate::util::TrustedApiOrigins,
    /// What `[features]` said in the merged layers.
    /// One tier of [`Config::feature`].
    #[serde(skip)]
    pub(crate) feature_values: BTreeMap<Feature, bool>,
    /// `[model.*]` overrides from config.toml. Resolve via `resolve_model_list()`.
    #[serde(skip)]
    pub config_models: IndexMap<String, ConfigModelOverride>,
    #[serde(skip)]
    pub config_warnings: Vec<super::config_model_override_parse::ConfigWarning>,
    pub fuigo_com_config: FuigoComConfig,
    /// `[auth_provider.<name>]` tables, populated by [`parse_auth_providers`] from trusted config layers only.
    #[serde(skip)]
    pub auth_providers: IndexMap<String, crate::auth::AuthProviderConfig>,
    #[serde(skip)]
    pub model_providers: IndexMap<String, ModelProviderConfig>,
    /// Written by the client via `config_toml_edit`; absorbed so it isn't flagged as an unrecognized key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hints: Option<toml::Value>,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub toolset: ShellToolsetConfig,
    /// Validation only; the value is parsed at spawn by `resolve_shell_env_policy`.
    #[serde(default, skip_serializing)]
    pub shell_environment_policy: ShellEnvironmentPolicyKnownKeys,
    #[serde(default)]
    pub endpoints: EndpointsConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub session: SessionConfig,
    /// Set in `config.toml` under `[agent]` to choose which agent definition is used for all sessions (unless overridden by CLI flag or ACP meta).
    #[serde(default)]
    pub agent: AgentSelectionConfig,
    #[serde(default)]
    pub repo_changes_dedup: RepoChangesDedupConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    /// Raw `[compat]` vendor-compatibility config (per-vendor, per-surface toggles).
    /// Resolved into [`Config::compat_resolved`] by `resolve_runtime_fields`.
    #[serde(default)]
    pub compat: CompatConfigToml,
    #[serde(default)]
    pub plugins: PluginsConfig,
    #[serde(default)]
    pub feedback: FeedbackConfig,
    #[serde(default)]
    pub paths: PathsConfig,
    #[serde(default, skip_serializing)]
    pub cli: CliConfig,
    #[serde(default, skip_serializing)]
    pub models: ModelsConfig,
    #[serde(default, skip_serializing)]
    pub harness: HarnessConfig,
    #[serde(default, skip_serializing)]
    pub relay: RelayConfig,
    #[serde(default, skip_serializing)]
    pub hub: HubConfig,
    #[serde(default, skip_serializing)]
    pub worktree_pool: WorktreePoolConfig,
    #[serde(default, skip_serializing)]
    pub sandbox: SandboxSettingsConfig,
    #[serde(default, skip_serializing)]
    pub mcp_servers: std::collections::HashMap<String, crate::util::config::McpServerConfig>,
    #[serde(default, skip_serializing)]
    pub disabled_mcp_servers: Vec<String>,
    #[serde(default, skip_serializing)]
    pub disabled_mcp_tools: std::collections::HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing)]
    pub subagents: crate::config::SubagentsConfig,
    #[serde(default, skip_serializing)]
    pub memory: crate::config::MemorySettings,
    #[serde(default, skip_serializing)]
    pub compaction: CompactionConfig,
    #[serde(default, skip_serializing)]
    pub managed_mcps: crate::config::ManagedMcpsConfig,
    /// `[auth]` alias: consumed by `expand_auth_alias` before serde.
    /// Typed as `FuigoComConfig` (same schema) so sub-field typos are caught.
    #[serde(default, skip_serializing)]
    pub auth: Option<FuigoComConfig>,
    /// `[desktop]` section: owned by fuigo-desktop (Electron app), opaque to the CLI agent.
    #[serde(default, skip_serializing)]
    pub desktop: Option<toml::Value>,
    /// Top-level `announcements` array: consumed by `resolve_announcements`.
    #[serde(default, skip_serializing)]
    pub announcements: Vec<fuigo_announcements::RemoteAnnouncement>,
    /// `[tips]` section: consumed by `merge_tips`.
    #[serde(default, skip_serializing)]
    pub tips: Option<crate::util::config::TipsOverride>,
    /// `[permission]`: consumed out-of-band; see [`PermissionKnownKeys`].
    #[serde(default, skip_serializing)]
    pub permission: PermissionKnownKeys,
    /// `[tools]`: also read by `ToolsConfig::resolve()`.
    #[serde(default, skip_serializing)]
    pub tools: crate::config::ToolsConfig,
    /// `[storage]`: also read by `resolve_cleanup_ttl_days()`.
    #[serde(default, skip_serializing)]
    pub storage: StorageConfig,
    /// `[marketplace]`: also read by `fuigo_plugin_marketplace::load_sources()`.
    #[serde(default, skip_serializing)]
    pub marketplace: MarketplaceConfig,
    /// `[diagnostics]`: crash handler toggle (`load_crash_handler_enabled_sync`).
    #[serde(default, skip_serializing)]
    pub diagnostics: DiagnosticsConfig,
    /// When running in relay/headless mode, this should be set to Writeback.
    /// Defaults to reading from FUIGO_STORAGE_MODE env var.
    #[serde(skip)]
    pub storage_mode: StorageMode,
    /// CLI override for the default model ID.
    #[serde(skip)]
    pub default_model_override: Option<String>,
    /// CLI override for reasoning effort.
    #[serde(skip)]
    pub reasoning_effort_override: Option<ReasoningEffort>,
    /// CLI override for the web search model ID.
    #[serde(skip)]
    pub web_search_model_override: Option<String>,
    /// CLI override for the session summary model ID.
    #[serde(skip)]
    pub session_summary_model_override: Option<String>,
    /// CLI override for YOLO mode (auto-approve all permissions).
    /// Takes precedence over default settings.
    #[serde(skip)]
    pub default_yolo_mode: bool,
    /// Start sessions in auto permission mode (classifier) when no per-session override.
    pub default_auto_mode: bool,
    /// CLI memory override preserved across config and remote-setting refreshes.
    #[serde(skip)]
    pub memory_enabled_override: Option<bool>,
    /// Original CLI `--subagents` tri-state, preserved for re-resolution when remote settings are refreshed on /new.
    #[serde(skip)]
    pub cli_subagents: Option<bool>,
    /// Resolved memory configuration. `None` when memory is disabled.
    /// Resolved by [`RuntimeResolutionContext`] in [`Config::resolve_runtime_fields`].
    #[serde(skip)]
    pub memory_config: Option<crate::config::MemoryConfig>,
    /// CLI override: path to an agent profile (.md file with YAML frontmatter).
    #[serde(skip)]
    pub agent_profile_path: Option<PathBuf>,
    /// Client version string (e.g., "0.1.77 (abc1234)").
    /// Set by the TUI/CLI launcher and used as fallback when clients don't provide clientVersion.
    #[serde(skip)]
    pub client_version: Option<String>,
    #[serde(skip)]
    pub mode: AgentMode,
    /// Remote settings fetched from cli-chat-proxy at startup.
    /// Used for upload limits (replaces on-demand /v1/storage/limits fetch).
    #[serde(skip)]
    pub remote_settings: Option<crate::util::config::RemoteSettings>,
    #[serde(skip)]
    pub cli_agents: Vec<fuigo_agent::config::AgentDefinition>,
    #[serde(skip)]
    pub cli_agent_overrides: CliAgentOverrides,
    /// `agent --permission-mode` was given. Only the bit: the mode itself grants nothing to the agent definition.
    #[serde(skip)]
    pub permission_mode_explicit: bool,
    /// The stdio agent was explicitly launched from the ACP registry.
    #[serde(skip)]
    pub acp_registry: bool,
    /// Whether subagent (task tool) support is enabled.
    /// Enabled by default; disabled only via `FUIGO_SUBAGENTS=0` or `[subagents] enabled = false`.
    /// Not remotely gated.
    #[serde(skip)]
    pub subagents_enabled: bool,
    /// Resolved max subagent nesting depth (see [`crate::config::SubagentsConfig::resolve_max_depth`]).
    #[serde(skip)]
    pub subagents_max_depth: u32,
    #[serde(skip)]
    pub subagents_max_concurrent: usize,
    /// Resolved concurrent subagent turn-sampling limit feeding the shared semaphore.
    /// See [`crate::config::SubagentsConfig::resolve_sampling_limit`].
    #[serde(skip)]
    pub subagents_sampling_limit: usize,
    #[serde(skip)]
    pub subagents_limit_behavior:
        fuigo_tools::implementations::fuigo_build::task::admission::LimitBehavior,
    #[serde(skip)]
    pub workflow_max_concurrent_agents: usize,
    #[serde(skip)]
    pub media_gen_batch_limits: fuigo_tools::media_gen_limits::MediaGenBatchLimits,
    /// Per-subagent model ID overrides from `[subagents.models]` in config.toml.
    /// Keys are agent names, values are model IDs.
    /// Set alongside `subagents_enabled` from `SubagentsConfig::resolve()`.
    #[serde(skip)]
    pub subagent_model_overrides: std::collections::HashMap<String, String>,
    /// Per-subagent enable/disable toggles from `[subagents.toggle]` in config.toml.
    /// Keys are agent names, values are booleans. Omitted agents default to enabled.
    #[serde(skip)]
    pub subagent_toggle: std::collections::HashMap<String, bool>,
    /// Trust-independent roles from inline, user, and bundled sources.
    #[serde(skip)]
    pub subagent_roles:
        std::collections::HashMap<String, fuigo_subagent_resolution::config::SubagentRole>,
    /// Trust-independent personas from inline, user, and bundled sources.
    #[serde(skip)]
    pub subagent_personas:
        std::collections::HashMap<String, fuigo_subagent_resolution::config::SubagentPersona>,
    /// Whether web search is force-disabled via `--disable-web-search` CLI flag.
    /// When true, the web search tool is never added to the agent toolset regardless of available credentials.
    #[serde(default)]
    pub disable_web_search: bool,
    /// Whether the runtime turn-end TodoGate is force-enabled via the `--todo-gate` CLI flag.
    /// Session-scoped, not persisted.
    /// When true, flips the runtime policy's `enabled` bit on regardless of remote settings or the built-in default (which is `false`).
    /// The gate runs only while a `/goal` is active (goal reminders inject `<task_completion_discipline>`).
    /// Global built-in templates do not activate it.
    #[serde(skip)]
    pub todo_gate: bool,
    /// Path for the Layer-3 LazinessDetector debug log (`--laziness-debug-log`).
    /// When `Some`, the classifier fires after every turn, bypassing the idle wait, the per-model enable gate, and the nudge cap.
    /// It appends a JSONL line per fire to this file.
    /// Observation-only: no nudges are injected in this mode. Session-scoped, not persisted.
    #[serde(skip)]
    pub laziness_debug_log: Option<std::path::PathBuf>,
    /// Whether tools should respect `.gitignore` patterns.
    /// When `true`, all tools including `read_file` block gitignored files.
    /// When `false` (default), each tool applies its own default (`read_file` allows, others block).
    /// Resolved by [`crate::config::ToolsConfig::resolve`].
    #[serde(skip)]
    pub respect_gitignore: bool,
    /// When `true` (and no valid `zdr_video_output_s3` bucket is set), `MvpAgent::prepare_video_gen_config` marks the video tools zdr-restricted.
    /// They stay advertised but short-circuit at call time with setup guidance.
    /// Resolved by [`crate::config::ToolsConfig::resolve`].
    #[serde(skip)]
    pub disable_zdr_incompatible_tools: bool,
    /// S3 config for ZDR video output (presigned upload to team bucket).
    /// Only used when `disable_zdr_incompatible_tools` is `true` and the config is valid.
    /// Resolved by [`crate::config::ToolsConfig::resolve`].
    #[serde(skip)]
    pub zdr_video_output_s3:
        Option<fuigo_tools::implementations::fuigo_build::video_gen::ZdrVideoOutputS3Config>,
    /// Whether to enrich path-not-found errors with CWD reminders, "dropped repo folder" correction, and similar-name suggestions.
    /// Default `false`.
    /// Enabled via remote settings.
    /// Serialized to `config.json` on GCS so traces can distinguish which sessions had path-not-found hints active.
    #[serde(default)]
    pub path_not_found_hints: bool,
    /// Whether to fetch managed MCP configs from the managed connectors service at startup.
    /// Resolved by [`crate::config::ManagedMcpsConfig::resolve`].
    /// Precedence: env var > config.toml > remote settings > default (off in headless, on in interactive).
    #[serde(skip)]
    pub managed_mcps_enabled: bool,
    #[serde(skip)]
    pub managed_mcp_gateway_tools_enabled: bool,
    /// Resolved vendor-compat config (env > `[compat]` TOML > feature flag > default ON).
    /// Built from `compat` and `remote_settings` in `resolve_runtime_fields`.
    /// Threaded into skills / rules / AGENTS.md discovery.
    #[serde(skip)]
    pub compat_resolved: CompatConfig,
    /// Enforced requirement pins from `requirements.toml`.
    #[serde(skip)]
    pub requirements: Requirements,
    #[serde(skip)]
    pub web_search_model: String,
    /// Session title model.
    /// Resolved to the compiled default (`default_session_summary_model`) when unset; see `ModelOverrideConfig::resolve`.
    #[serde(skip)]
    pub session_summary_model: Option<String>,
    /// Image describe model (`grok-4.6` default via `ModelOverrideConfig::resolve`).
    #[serde(skip)]
    pub image_description_model: Option<String>,
    /// Next-prompt suggestion model pin (`env > [models] prompt_suggestion > remote`).
    /// Consumed with a catalog guard by `handle_suggest_prompt`; see `ModelOverrideConfig::resolve`.
    #[serde(skip)]
    pub prompt_suggest_model_pin: crate::config::PromptSuggestModelPin,
    /// Which of the helper models above the user chose explicitly (P90 F6); see
    /// [`crate::config::ExplicitHelperModels`].
    #[serde(skip)]
    pub explicit_helper_models: crate::config::ExplicitHelperModels,
}
#[derive(Debug, Clone, Default)]
pub struct CliAgentOverrides {
    pub tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub permission_rules: Vec<fuigo_workspace::permission::types::PermissionRule>,
    pub max_turns: Option<u32>,
    pub permission_mode: Option<fuigo_agent::config::PermissionMode>,
}
impl CliAgentOverrides {
    /// Apply to the main-session agent: tools and permission mode replace its fields; tool denies add to its own.
    /// Spawned subagents instead layer these on top of an author's definition; see [`Self::apply_to_subagent_definition`].
    pub(crate) fn apply_to_definition(&self, def: &mut fuigo_agent::config::AgentDefinition) {
        if let Some(ref tools) = self.tools {
            def.tools = tools.clone();
        }
        if let Some(ref dt) = self.disallowed_tools {
            for tool in dt {
                if !def.disallowed_tools.contains(tool) {
                    def.disallowed_tools.push(tool.clone());
                }
            }
        }
        if let Some(ref pm) = self.permission_mode {
            def.permission_mode = pm.clone();
        }
    }
    /// Subagent variant of [`Self::apply_to_definition`].
    /// Records the flags as session-clamp state instead of overwriting the agent author's own fields.
    /// See [`AgentDefinition::session_tools_allowlist`].
    pub(crate) fn apply_to_subagent_definition(
        &self,
        def: &mut fuigo_agent::config::AgentDefinition,
    ) {
        def.session_tools_allowlist = self.tools.clone();
        def.session_tools_denylist = self.disallowed_tools.clone();
        if let Some(ref parent_mode) = self.permission_mode
            && def.plugin_name.is_none()
        {
            def.permission_mode =
                resolve_subagent_permission_mode(def.permission_mode.clone(), parent_mode);
        }
    }
    pub(crate) fn has_definition_overrides(&self) -> bool {
        self.tools.is_some() || self.disallowed_tools.is_some() || self.permission_mode.is_some()
    }
    /// The CLI permission rules the main session's permission manager starts with: the `--allow` / `--deny` rules,
    /// plus, for `--permission-mode acceptEdits`, an allow for file edits inside the workspace.
    ///
    /// The flag used to set only the agent definition's mode, which the permission manager never reads, so headless
    /// `-p --permission-mode acceptEdits` still asked (and so refused) every edit. The grant is the path-scoped
    /// `Edit(./**)`, not the unscoped synthetic rule `permissions.defaultMode = "acceptEdits"` appends: the flag's
    /// promise is edits in the workspace, and `./**` is cwd-rooted, so an absolute path outside it or a `..`
    /// traversal does not match. Shell commands are untouched, and deny rules still win.
    pub(crate) fn effective_permission_rules(
        &self,
    ) -> Vec<fuigo_workspace::permission::types::PermissionRule> {
        use fuigo_workspace::permission::types::{
            PatternMode, PermissionRule, RuleAction, ToolFilter,
        };
        let mut rules = self.permission_rules.clone();
        if self.permission_mode == Some(fuigo_agent::config::PermissionMode::AcceptEdits) {
            rules.push(PermissionRule {
                action: RuleAction::Allow,
                tool: ToolFilter::Edit,
                pattern: Some("./**".to_string()),
                pattern_mode: PatternMode::Glob,
            });
        }
        rules
    }
}
/// Parent bypassPermissions/acceptEdits/auto override the subagent's own mode; any other parent mode keeps it.
fn resolve_subagent_permission_mode(
    own: PermissionMode,
    parent: &PermissionMode,
) -> PermissionMode {
    match parent {
        PermissionMode::BypassPermissions | PermissionMode::AcceptEdits | PermissionMode::Auto => {
            parent.clone()
        }
        _ => own,
    }
}
pub use fuigo_agent::config::AgentDefinition;
pub use fuigo_agent::config::Effort;
pub use fuigo_agent::config::PermissionMode;
pub use fuigo_shared::ui_config::{ContextualHints, UiConfig};
/// Set in `config.toml` under `[agent]`:
///
/// ```toml
/// [agent]
/// # Use a named agent (looked up via discovery: .fuigo/agents/, ~/.fuigo/agents/, built-ins)
/// name = "my-custom-agent"
///
/// # OR: path to an agent definition file (.md with YAML frontmatter)
/// definition = "/path/to/my-agent.md"
/// ```
///
/// Priority (highest to lowest):
/// 1. ACP session-level `_meta.agentProfile`
/// 2. CLI `--agent-profile` flag
/// 3. `[agent]` config.toml section (this config)
/// 4. `FUIGO_AGENT` env var
/// 5. Default `fuigo-build` agent
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentSelectionConfig {
    /// Name of a built-in or discovered agent definition.
    /// Looked up via `fuigo_agent::discovery::by_name_in_cwd()`.
    /// Examples: "fuigo-build", "browser-use", or a custom agent name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Path to an agent definition file (.md with YAML frontmatter).
    /// Supports environment variable expansion (e.g., `$HOME/.fuigo/agents/my-agent.md`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition: Option<PathBuf>,
    /// Global system-prompt identity label. Per-model override wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_label: Option<String>,
}
/// Cosmetic title ownership; semantic summaries and compaction are independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TitlePolicy {
    Local,
    #[default]
    Model,
    Host,
}

impl TitlePolicy {
    /// The first-prompt title policy for one session attachment.
    /// Non-interactive sessions (`fuigo -p`, SDK) never pay for a model title: `Model` becomes the zero-dispatch `Local` label,
    /// so session lists and the `/resume` picker still name the run instead of showing "(no prompt)".
    /// `Host` and `Local` already send no request and pass through.
    pub(crate) fn for_attachment(self, non_interactive: bool) -> Self {
        match self {
            Self::Model if non_interactive => Self::Local,
            policy => policy,
        }
    }
}

#[cfg(test)]
mod title_policy_tests {
    use super::*;

    #[test]
    fn title_policy_defaults_to_model_and_round_trips_explicit_ownership() {
        let default: SessionConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(default.title_policy.unwrap_or_default(), TitlePolicy::Model);
        assert!(
            serde_json::to_value(default)
                .unwrap()
                .get("title_policy")
                .is_none()
        );
        for (wire, policy) in [
            ("local", TitlePolicy::Local),
            ("model", TitlePolicy::Model),
            ("host", TitlePolicy::Host),
        ] {
            let session: SessionConfig =
                serde_json::from_value(serde_json::json!({"title_policy": wire})).unwrap();
            assert_eq!(session.title_policy, Some(policy));
            assert_eq!(serde_json::to_value(session).unwrap()["title_policy"], wire);
        }
        assert!(
            serde_json::from_value::<SessionConfig>(serde_json::json!({"title_policy": "unknown"}))
                .is_err()
        );
    }

    #[test]
    fn non_interactive_attachment_never_dispatches_a_model_title() {
        assert_eq!(TitlePolicy::Model.for_attachment(true), TitlePolicy::Local);
        assert_eq!(TitlePolicy::Model.for_attachment(false), TitlePolicy::Model);
        for policy in [TitlePolicy::Local, TitlePolicy::Host] {
            assert_eq!(policy.for_attachment(true), policy);
            assert_eq!(policy.for_attachment(false), policy);
        }
    }

    #[test]
    fn title_policy_disables_refresh_without_disabling_semantic_summaries() {
        let mut config = Config::default();
        config.features.title_refresh = Some(true);
        let semantic_summary = config.is_feature_enabled(Feature::TurnSummary);
        for policy in [TitlePolicy::Local, TitlePolicy::Host] {
            config.session.title_policy = Some(policy);
            assert_eq!(
                config.title_refresh_gate(),
                crate::session::post_turn_display::PostTurnGate::Off
            );
            assert_eq!(
                config.is_feature_enabled(Feature::TurnSummary),
                semantic_summary
            );
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SessionConfig {
    /// `local` derives a safe task label without inference; `host` leaves titles to the host.
    /// Unset retains model-polished interactive titles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_policy: Option<TitlePolicy>,
    /// Context window usage percentage (0-100) at which auto-compact is triggered.
    /// `None` means the user didn't set it.
    /// The resolver in `crate::util::config::resolve_auto_compact_threshold` falls through to remote tiers and then the window-dependent default.
    /// Read this field via the resolver, not directly, to honor the full precedence chain (env, per-model, remote, default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold_percent: Option<u8>,
    /// Absolute auto-compact cap, including non-interactive sessions. Zero disables the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_max_tokens: Option<u64>,
    /// When enabled, the session will parse .envrc in the workspace directory and inject the environment variables into bash commands.
    /// Defaults to `true` when unset.
    /// `Option<bool>` so `None` round-trips as absent on disk (managed config wins over default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_envrc: Option<bool>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoChangesDedupConfig {
    pub enabled: bool,
    /// Include inline content even when references exist.
    pub include_inline_fallback: bool,
    /// Omit inline content larger than this (0 means no limit).
    pub max_inline_bytes: usize,
    pub dedup_untracked: bool,
    pub dedup_binary: bool,
    /// Skip untracked files larger than this (0 means no limit).
    pub untracked_max_bytes: usize,
    pub untracked_exclude_globs: Vec<String>,
}
impl RepoChangesDedupConfig {}
impl Default for RepoChangesDedupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            include_inline_fallback: false,
            max_inline_bytes: 0,
            dedup_untracked: true,
            dedup_binary: true,
            untracked_max_bytes: 0,
            untracked_exclude_globs: Vec::new(),
        }
    }
}
impl Default for Config {
    fn default() -> Self {
        let endpoints = EndpointsConfig::default();
        let mut cfg = Self {
            features: Features::default(),
            goal: GoalConfig::default(),
            workflows: WorkflowsConfig::default(),
            limits: LimitsConfig::default(),
            doom_loop_recovery: crate::util::config::DoomLoopRecoverySettings::default(),
            worktree: WorktreeConfigSection::default(),
            auto_mode: AutoModeConfig::default(),
            prompt_suggestions: crate::util::config::PromptSuggestConfig::default(),
            trusted_origins: crate::util::TrustedApiOrigins::default(),
            feature_values: BTreeMap::new(),
            config_models: IndexMap::new(),
            config_warnings: Vec::new(),
            fuigo_com_config: FuigoComConfig::default(),
            auth_providers: IndexMap::new(),
            model_providers: IndexMap::new(),
            hints: None,
            ui: UiConfig::default(),
            toolset: ShellToolsetConfig::default(),
            shell_environment_policy: ShellEnvironmentPolicyKnownKeys::default(),
            endpoints,
            telemetry: TelemetryConfig::default(),
            session: SessionConfig::default(),
            agent: AgentSelectionConfig::default(),
            repo_changes_dedup: RepoChangesDedupConfig::default(),
            skills: SkillsConfig::default(),
            compat: CompatConfigToml::default(),
            plugins: PluginsConfig::default(),
            feedback: FeedbackConfig::default(),
            paths: PathsConfig::default(),
            cli: CliConfig::default(),
            models: ModelsConfig::default(),
            harness: HarnessConfig::default(),
            relay: RelayConfig::default(),
            hub: HubConfig::default(),
            worktree_pool: WorktreePoolConfig::default(),
            sandbox: SandboxSettingsConfig::default(),
            mcp_servers: std::collections::HashMap::new(),
            disabled_mcp_servers: Vec::new(),
            disabled_mcp_tools: std::collections::HashMap::new(),
            subagents: crate::config::SubagentsConfig::default(),
            memory: crate::config::MemorySettings::default(),
            compaction: CompactionConfig::default(),
            managed_mcps: crate::config::ManagedMcpsConfig::default(),
            auth: None,
            desktop: None,
            announcements: Vec::new(),
            tips: None,
            permission: PermissionKnownKeys::default(),
            tools: crate::config::ToolsConfig::default(),
            storage: StorageConfig::default(),
            marketplace: MarketplaceConfig::default(),
            diagnostics: DiagnosticsConfig::default(),
            storage_mode: StorageMode::resolve(None, None),
            default_model_override: None,
            reasoning_effort_override: None,
            web_search_model_override: None,
            session_summary_model_override: None,
            default_yolo_mode: false,
            default_auto_mode: false,
            agent_profile_path: None,
            client_version: Some(fuigo_version::VERSION.to_string()),
            mode: AgentMode::default(),
            remote_settings: None,
            cli_agents: Vec::new(),
            cli_agent_overrides: CliAgentOverrides::default(),
            permission_mode_explicit: false,
            acp_registry: false,
            subagents_enabled: true,
            subagents_max_depth: crate::config::SubagentsConfig::DEFAULT_MAX_DEPTH,
            subagents_max_concurrent:
                fuigo_tools::implementations::fuigo_build::task::admission::DEFAULT_MAX_CONCURRENT,
            subagents_sampling_limit:
                fuigo_tools::implementations::fuigo_build::task::admission::DEFAULT_MAX_CONCURRENT,
            subagents_limit_behavior: Default::default(),
            workflow_max_concurrent_agents:
                crate::session::workflow::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
            media_gen_batch_limits: fuigo_tools::media_gen_limits::MediaGenBatchLimits::default(),
            subagent_model_overrides: std::collections::HashMap::new(),
            subagent_toggle: std::collections::HashMap::new(),
            subagent_roles: std::collections::HashMap::new(),
            subagent_personas: std::collections::HashMap::new(),
            disable_web_search: false,
            todo_gate: false,
            laziness_debug_log: None,
            respect_gitignore: false,
            disable_zdr_incompatible_tools: false,
            zdr_video_output_s3: None,
            path_not_found_hints: false,
            memory_enabled_override: None,
            cli_subagents: None,
            memory_config: None,
            managed_mcps_enabled: true,
            managed_mcp_gateway_tools_enabled: false,
            compat_resolved: CompatConfig::default(),
            requirements: Requirements::default(),
            web_search_model: crate::models::default_web_search_model().to_owned(),
            session_summary_model: None,
            image_description_model: None,
            prompt_suggest_model_pin: crate::config::PromptSuggestModelPin::Unpinned,
            explicit_helper_models: crate::config::ExplicitHelperModels::default(),
        };
        cfg.apply_env_overrides();
        cfg
    }
}
/// `[features]` booleans read straight off the raw TOML, with no [`Features`] field.
/// The catch-all in [`Features`] types every such key, so this list only decides which of them are known enough not to warn.
/// A key missing from it costs a visible false alarm, not a silent hole in the check.
pub(crate) const UNMIRRORED_BOOLEAN_FEATURES: &[&str] = &[
    "campaigns",
    "image_edit",
    "remember_mode",
    "remote_fetch",
    "zdr_access_enabled",
];
/// A value written where a boolean was meant.
/// Only these fail the load, so a key carrying some later release's typed value does not stop an older build from starting on the same config.
fn reads_as_a_boolean(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(text) => {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "false" | "yes" | "no" | "on" | "off" | "1" | "0"
            )
        }
        toml::Value::Integer(number) => matches!(*number, 0 | 1),
        _ => false,
    }
}
/// No file is named: the load sees one merged document.
fn non_boolean_feature_error(path: &str, value: &toml::Value) -> String {
    let found = match value {
        toml::Value::String(text) => format!("the quoted \"{text}\""),
        toml::Value::Integer(number) => number.to_string(),
        other => other.type_str().to_owned(),
    };
    format!("{path}: expected true or false, found {found}")
}
/// Config paths read by raw-layer resolvers, not [`Config`] serde fields, so `serde_ignored` must not report them as unrecognized keys.
const NON_SERDE_CONFIG_PATHS: &[&str] = &[
    crate::util::config::SLASH_COMMAND_TAGS_CONFIG_PATH,
    "presets",
    // P93: read from the user config file alone (`agent::relay_opt_in`), never through the merged `Config`.
    crate::agent::relay_opt_in::TRUSTED_RELAY_ORIGINS_CONFIG_PATH,
    // u35: the user's own always-approve lock, read from the user config file alone (`user_config_lock`).
    "ui.disable_bypass_permissions_mode",
    // W-SEC-05 and W-SEC-08: fuigo-workspace reads these from the raw config layers.
    // W-NET-04: `install_system_proxy` reads it before this struct is built.
    "network.use_system_proxy",
    "flux_forwarder",
    "permission.block_writes_outside_working_directories",
    "auto_mode.ask_tools",
    // F1/G: read when a `second-opinion` run is launched (`config::workflows_advisor_model`).
    "workflows.advisor_model",
];
/// [`NON_SERDE_CONFIG_PATHS`] plus the multi-path groups, every registered feature, and every [`UNMIRRORED_BOOLEAN_FEATURES`] key.
fn is_non_serde_config_path(path: &str) -> bool {
    NON_SERDE_CONFIG_PATHS.contains(&path)
        || crate::util::config::WEB_SEARCH_DOMAIN_CONFIG_PATHS.contains(&path)
        || FEATURES.iter().any(|spec| spec.path == path)
        || path
            .strip_prefix("features.")
            .is_some_and(|key| UNMIRRORED_BOOLEAN_FEATURES.contains(&key))
}
/// Parse `[auth_provider.<name>]` tables leniently: a malformed entry warns (surfaced by `fuigo inspect`) and is skipped.
/// Skipping fails closed for the models referencing the entry instead of failing the whole config.
fn parse_auth_providers(
    raw_config: &toml::Value,
) -> (
    IndexMap<String, crate::auth::AuthProviderConfig>,
    Vec<super::config_model_override_parse::ConfigWarning>,
) {
    use super::config_model_override_parse::{ConfigWarning, ConfigWarningKind};
    let mut providers = IndexMap::new();
    let mut warnings = Vec::new();
    let Some(section) = raw_config.get("auth_provider") else {
        return (providers, warnings);
    };
    let Some(table) = section.as_table() else {
        warnings.push(ConfigWarning::auth_provider_section(
            ConfigWarningKind::NotATable,
            format!(
                "`auth_provider` must be a table of [auth_provider.<name>] entries, got {}; \
                 all auth providers ignored",
                section.type_str()
            ),
        ));
        return (providers, warnings);
    };
    for (name, value) in table {
        let mut unknown = Vec::new();
        match serde_ignored::deserialize::<_, _, crate::auth::AuthProviderConfig>(
            value.clone(),
            |path| unknown.push(path.to_string()),
        ) {
            Ok(provider) => {
                for key in unknown {
                    warnings.push(ConfigWarning::auth_provider(
                        name,
                        Some(key.as_str()),
                        ConfigWarningKind::UnknownField,
                        "unrecognized key; field ignored".to_owned(),
                    ));
                }
                for (field, kind, reason) in auth_config_issues(&provider) {
                    warnings.push(ConfigWarning::auth_provider(
                        name,
                        Some(field),
                        kind,
                        reason,
                    ));
                }
                providers.insert(name.clone(), provider);
            }
            Err(error) => {
                warnings.push(ConfigWarning::auth_provider(
                    name,
                    None,
                    ConfigWarningKind::InvalidValue,
                    format!(
                        "failed to parse ({error}); provider skipped, referencing models \
                         resolve with no credential"
                    ),
                ));
            }
        }
    }
    (providers, warnings)
}
impl Config {
    /// Reject invalid glob patterns in the model-filter lists at config load, so a typo fails loudly instead of silently changing availability.
    pub(crate) fn validate_model_filters(&self) -> Result<(), String> {
        for (field, list) in [
            ("allowed_models", &self.models.allowed_models),
            ("disabled_models", &self.models.disabled_models),
            ("hidden_models", &self.models.hidden_models),
        ] {
            if let Err(bad) = crate::agent::models::ModelGlobSet::compile(list.as_ref()) {
                return Err(format!(
                    "{field} has an invalid pattern: {}. Patterns use * and ? wildcards.",
                    bad.join(", ")
                ));
            }
        }
        Ok(())
    }
    /// Build an `AuthManager` with the configured proxy URL applied.
    pub fn create_auth_manager(&self) -> AuthManager {
        AuthManager::new(
            &crate::util::fuigo_home::fuigo_home(),
            self.fuigo_com_config.clone(),
        )
        .with_proxy_base_url(&self.endpoints.proxy_url())
    }
    /// Deserialize the merged `base` document, also returning the ignored key paths whose top-level key appears in `user_config`.
    /// Paths outside it can only come from the serialized-defaults half of the merge and must not be blamed on the user.
    fn deserialize_collecting_unrecognized(
        base: toml::Value,
        user_config: &toml::Value,
    ) -> Result<(Self, Vec<String>), String> {
        let mut unused_keys = Vec::new();
        let config: Self = serde_ignored::deserialize(base, |path| {
            unused_keys.push(path.to_string());
        })
        .map_err(|e| e.to_string())?;
        let entries = &config.features.entries;
        unused_keys.extend(
            entries
                .flags
                .keys()
                .chain(&entries.ignored)
                .map(|key| format!("features.{key}")),
        );
        let unrecognized_keys = match user_config.as_table() {
            Some(user_table) => unused_keys
                .into_iter()
                .filter(|path| {
                    let top_level = path.split('.').next().unwrap_or(path);
                    user_table.contains_key(top_level)
                })
                .filter(|path| !is_non_serde_config_path(path))
                .collect(),
            None => Vec::new(),
        };
        Ok((config, unrecognized_keys))
    }
    pub fn new_from_toml_cfg(raw_config: &toml::Value) -> Result<Self, String> {
        let raw_config = &Self::expand_auth_alias(raw_config);
        let super::config_model_override_parse::ParsedModelOverrides {
            models: config_models,
            warnings: config_warnings,
        } = super::config_model_override_parse::parse_model_overrides(raw_config);
        let (mut auth_providers, auth_provider_warnings) = parse_auth_providers(raw_config);
        let (model_providers, mut model_provider_warnings) = parse_model_providers(raw_config);
        deny_configured_credentials_to_children(&config_models, &model_providers);
        for (model_id, model) in &config_models {
            let Some(cert_dir) = model.mtls_cert_dir.as_deref() else {
                continue;
            };
            if cert_dir.as_os_str().is_empty() {
                return Err(format!("model.{model_id}.mtls_cert_dir must not be empty"));
            }
            let base_url = model.base_url.as_deref().ok_or_else(|| {
                format!("model.{model_id}.mtls_cert_dir requires base_url in the same model table")
            })?;
            let parsed_url = url::Url::parse(base_url)
                .map_err(|error| format!("model.{model_id}.base_url is invalid: {error}"))?;
            if parsed_url.scheme() != "https" || parsed_url.host_str().is_none() {
                return Err(format!(
                    "model.{model_id}.base_url must be an HTTPS URL with a host when mtls_cert_dir is set"
                ));
            }
            if model.api_base_url.is_some() {
                return Err(format!(
                    "model.{model_id} cannot set both mtls_cert_dir and api_base_url; an mTLS identity must have one destination"
                ));
            }
            if let Some(provider_id) = model.model_provider.as_deref()
                && model_providers
                    .get(provider_id)
                    .is_some_and(|provider| provider.api_base_url.is_some())
            {
                return Err(format!(
                    "model.{model_id} cannot use model_providers.{provider_id}.api_base_url with mtls_cert_dir; an mTLS identity must have one destination"
                ));
            }
        }
        for (id, provider) in &model_providers {
            if let Some(builtin) = super::key_discovery::PROVIDERS
                .iter()
                .find(|p| p.id != id.as_str() && p.id.eq_ignore_ascii_case(id))
            {
                model_provider_warnings.push(
                    super::config_model_override_parse::ConfigWarning::model_provider(
                        id, None,
                        super::config_model_override_parse::ConfigWarningKind::ConflictingFields,
                        format!("[model_providers.{id}] differs only by case from built-in {} and is treated as its own provider, not as the built-in one", builtin.id),
                    ),
                );
            }
            if let Some(auth) = &provider.auth {
                let synthetic = model_provider_auth_name(id);
                if auth_providers.contains_key(&synthetic) {
                    model_provider_warnings
                        .push(
                            super::config_model_override_parse::ConfigWarning::model_provider(
                                id,
                                Some("auth"),
                                super::config_model_override_parse::ConfigWarningKind::ConflictingFields,
                                format!(
                                "inline auth overwrites a hand-written \
                                 [auth_provider.\"{synthetic}\"]; the `model_provider:` prefix is \
                                 a reserved namespace"
                            ),
                            ),
                        );
                }
                auth_providers.insert(synthetic, auth.clone());
            }
        }
        let mut base = toml::Value::try_from(Self::default()).map_err(|e| e.to_string())?;
        if let toml::Value::Table(ref mut t) = base {
            t.remove("model");
        }
        let mut raw_without_model_sections = raw_config.clone();
        if let toml::Value::Table(ref mut t) = raw_without_model_sections {
            t.remove("model");
            t.remove("auth_provider");
            t.remove("model_providers");
        }
        let parsed_mcp_servers =
            crate::util::config::parse_mcp_servers_from_toml(&raw_without_model_sections);
        if let toml::Value::Table(ref mut t) = raw_without_model_sections {
            t.remove("mcp_servers");
        }
        crate::config::deep_merge_toml(&mut base, &raw_without_model_sections);
        if let toml::Value::Table(ref mut t) = base {
            t.remove("mcp_servers");
        }
        let (mut config, mut unrecognized_keys) =
            Self::deserialize_collecting_unrecognized(base, &raw_without_model_sections)?;
        config.mcp_servers = parsed_mcp_servers.into_iter().collect();
        config.config_models = config_models;
        config.config_warnings = config_warnings;
        config.auth_providers = auth_providers;
        config.model_providers = model_providers;
        for spec in FEATURES {
            let Some(&value) = config.features.entries.flags.get(spec.key) else {
                continue;
            };
            config.feature_values.insert(spec.id, value);
        }
        config.config_warnings.extend(auth_provider_warnings);
        config.config_warnings.extend(model_provider_warnings);
        unrecognized_keys.sort();
        for key in unrecognized_keys {
            config.config_warnings.push(
                super::config_model_override_parse::ConfigWarning::config_key(
                    key,
                    super::config_model_override_parse::ConfigWarningKind::UnknownField,
                    "unrecognized config key".to_owned(),
                ),
            );
        }
        let declared_provider_names: std::collections::HashSet<&str> = raw_config
            .get("auth_provider")
            .and_then(toml::Value::as_table)
            .map(|t| t.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let declared_model_provider_names: std::collections::HashSet<&str> = raw_config
            .get("model_providers")
            .and_then(toml::Value::as_table)
            .map(|t| t.keys().map(String::as_str).collect())
            .unwrap_or_default();
        for (model_key, model) in &config.config_models {
            if let Some(ref name) = model.auth_provider
                && !config.auth_providers.contains_key(name)
                && !declared_provider_names.contains(name.as_str())
            {
                config.config_warnings.push(
                    super::config_model_override_parse::ConfigWarning::model(
                        model_key,
                        Some("auth_provider"),
                        super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                        format!(
                            "references [auth_provider.{name}], which is not defined; \
                             the model resolves with no provider credential"
                        ),
                    ),
                );
            }
            if let Some(ref id) = model.model_provider
                && !config.model_providers.contains_key(id)
                && !declared_model_provider_names.contains(id.as_str())
            {
                config.config_warnings.push(
                    super::config_model_override_parse::ConfigWarning::model(
                        model_key,
                        Some("model_provider"),
                        super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                        format!(
                            "references [model_providers.{id}], which is not defined; \
                             provider defaults are not applied — the model uses its own \
                             credential if set, otherwise fails closed on a custom endpoint"
                        ),
                    ),
                );
            }
        }
        for (id, provider) in &config.model_providers {
            if let Some(ref name) = provider.auth_provider
                && !config.auth_providers.contains_key(name)
                && !declared_provider_names.contains(name.as_str())
            {
                config.config_warnings.push(
                    super::config_model_override_parse::ConfigWarning::model_provider(
                        id,
                        Some("auth_provider"),
                        super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                        format!(
                            "references [auth_provider.{name}], which is not defined; \
                             inheriting models fail closed with no provider credential"
                        ),
                    ),
                );
            }
        }
        if let Some(problem) = config.ui.status_line.problem() {
            config.config_warnings.push(
                super::config_model_override_parse::ConfigWarning::config_key(
                    "ui.status_line".to_owned(),
                    super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                    problem.to_string(),
                ),
            );
        }
        for key in config.ui.status_line.unknown_keys() {
            config.config_warnings.push(
                super::config_model_override_parse::ConfigWarning::config_key(
                    format!("ui.status_line.{key}"),
                    super::config_model_override_parse::ConfigWarningKind::UnknownField,
                    "unrecognized config key".to_owned(),
                ),
            );
        }
        if config
            .config_models
            .values()
            .any(|model| model.prompt_cache_ttl.is_some())
        {
            // Resolved entries, because the backend may come from the built-in catalog or a provider.
            let resolved = resolve_model_list(&config, None);
            for (key, model) in &config.config_models {
                if let Some(ttl) = model.prompt_cache_ttl
                    && let Some(entry) = resolved.get(key)
                    && let Some(reason) = ttl.unsupported_reason(&entry.info.api_backend)
                {
                    config.config_warnings.push(
                        super::config_model_override_parse::ConfigWarning::model(
                            key,
                            Some("prompt_cache_ttl"),
                            super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                            reason.to_owned(),
                        ),
                    );
                }
            }
        }
        super::config_model_override_parse::log_config_warnings(&config.config_warnings);
        if config.fuigo_com_config.oidc.is_none() {
            config.fuigo_com_config.oidc = OidcAuthConfig::from_env();
        }
        if config.fuigo_com_config.oidc.is_none() && config.fuigo_com_config.oauth2.is_none() {
            config.fuigo_com_config.oauth2 = crate::auth::OAuth2ProviderConfig::from_env();
        }
        if config.client_version.is_none() {
            config.client_version = Self::default().client_version;
        }
        let model_overrides = crate::config::ModelOverrideConfig::resolve_with_user_config(
            None, None, raw_config,
            // No campaign-free table travels with a bare TOML value: nothing counts as the
            // user's helper choice here. Every agent config is then re-resolved by
            // `resolve_runtime_fields`, which has it.
            None, None,
        );
        config.web_search_model = model_overrides.web_search;
        config.session_summary_model = model_overrides.session_summary;
        config.image_description_model = model_overrides.image_description;
        config.prompt_suggest_model_pin = model_overrides.prompt_suggestion;
        config.explicit_helper_models = model_overrides.explicit;
        config.apply_env_overrides();
        // `raw_config` holds a pinned value like any other config value, which the environment and flags outrank.
        // Every config carries its pins from here on, so nothing resolves a pinned key before they are known.
        let _ = crate::config::apply_requirements(&mut config);
        config.trusted_origins =
            crate::util::TrustedApiOrigins::new(config.trusted_origins_from_endpoints());
        config.install_trusted_api_origins();
        Ok(config)
    }

    /// Install a configured-API-origin trust set for tests.
    ///
    /// These tests exercise *routing* — does a session bearer follow a
    /// configured API origin and not a third-party one — rather than *policy*,
    /// which is "no vendor is a configured API origin unless configured". They therefore
    /// need an installation that has configured origins.
    ///
    /// Both are installed because the suite uses `api.x.ai` as its
    /// configured-origin fixture and FluxRouter is the shipped default; an
    /// installation configured for Grok is a legitimate opt-in.
    ///
    /// The policy itself is asserted where it cannot be undermined by a test
    /// that installs origins: `fuigo-shell-base/tests/trust_fails_closed.rs`,
    /// which runs in its own process and installs nothing.
    ///
    /// Ordering-independent because every caller installs the SAME set, not
    /// because there is only one caller -- there are many, across several test
    /// files, plus `install_trusted_api_origins` itself under `cfg(test)`. The
    /// store is a process-wide `RwLock<Option<..>>`, and the seed entry point
    /// used here (`set_trusted_api_origins`) is first-write-wins, so a call
    /// site passing a DIFFERENT set would silently make results depend on the
    /// test schedule. If a test needs different origins it needs its own
    /// process (see `fuigo-shell-base/tests/trust_fails_closed.rs`).
    #[cfg(test)]
    pub(crate) fn install_test_trusted_origins() {
        crate::util::set_trusted_api_origins([
            "https://api.fluxrouter.ai/v1".to_string(),
            "https://api.x.ai/v1".to_string(),
        ]);
    }

    /// Publish the user-configured API origins to `fuigo-shell-base`,
    /// which decides where a session bearer may be attached.
    ///
    /// This must happen after `apply_env_overrides`, so `FUIGO_API_BASE_URL`
    /// and friends are reflected.
    ///
    /// WHAT THE STORE ACTUALLY GUARANTEES — this comment previously claimed the
    /// opposite, and the claim was false. The store is NOT a `OnceLock`; it is an
    /// `RwLock<Option<TrustedApiOrigins>>` (`fuigo-shell-base/src/util/mod.rs`), and a
    /// later config CAN widen the trust set. What is write-once is the *authority*:
    /// [`crate::util::claim_trusted_origin_authority`] yields `Some` to the first
    /// caller and `None` forever after, and the production claimant is the config
    /// layer at startup, before any plugin, MCP server or extension code runs. So
    /// code that arrives later cannot obtain the capability to publish — but the
    /// config layer itself republishes whenever it re-resolves the runtime fields,
    /// by design, because otherwise an endpoint the user edits goes on being
    /// refused the credential it was issued for. That happens in the background
    /// settings reapply that session creation (`/new`) spawns — only once
    /// authentication resolves, and coalesced while one is already in flight, so
    /// not on literally every `/new`.
    ///
    /// The consequence to keep in view: whoever can write the effective config can
    /// move the trust set at the next reapply. That is bounded rather than
    /// harmless — the same file already carries campaign patches, MCP server
    /// definitions and hooks, so it is an authority that grants code execution by
    /// other routes too — but it is a real widening, so every write is recorded:
    /// see `record_trust_change` (reached through `TrustRecordSink`). `tests/trusted_origins_follow_config.rs` and
    /// `tests/trusted_origins_parsing_is_not_authority.rs` say what the tests do
    /// and do not prove.
    ///
    /// Until this runs, no origin is configured and every credential check
    /// fails closed. That is the safe direction — see
    /// `fuigo-shell-base/tests/trust_fails_closed.rs`.
    ///
    /// These are the endpoints the user pointed Fuigo at, so `x.ai` becomes
    /// a configured API origin if and only if they configured it. Previously `*.x.ai` was
    /// trusted by compilation and the configured endpoint was not.
    fn install_trusted_api_origins(&self) {
        // In a test binary the process-wide store is shared by every test and
        // the FIRST writer wins. Whichever test happened to load a `Config`
        // first would otherwise decide the trust set for the whole run, so
        // `cargo test agent::config` and a full `cargo test` disagree about
        // which hosts are configured API origins. That is not hypothetical: eight tests in
        // this file passed in a full run and failed under a filter, and the
        // full run is what hid it.
        //
        // Test builds therefore always install the suite's fixture origins, so
        // the trust set does not depend on the schedule. The `cfg` stays,
        // because deleting it would reintroduce exactly that flakiness. The
        // production mapping is covered instead by `self.trusted_origins`,
        // which is a value EVERY build computes and which unit tests assert per
        // instance (`configured_endpoints_become_the_trusted_origins`,
        // `the_injectable_trust_set_follows_the_endpoints_in_use`), and by
        // `tests/trusted_origins_follow_config.rs` and
        // `tests/trusted_origins_parsing_is_not_authority.rs`, which link the library
        // compiled WITHOUT `cfg(test)` and so run the arm below for real.
        #[cfg(test)]
        Self::install_test_trusted_origins();
        #[cfg(not(test))]
        {
            install_trust_record_sink();
            crate::util::set_trusted_api_origins(self.trusted_origins.origins().to_vec());
        }
    }

    /// The user-configured API origin set this config resolves to, as a value.
    ///
    /// Prefer this over the free `crate::util::is_*` predicates wherever a
    /// `Config` is in hand: it is the set THIS configuration names, so it
    /// cannot go stale behind a reload.
    pub fn trusted_origins(&self) -> &crate::util::TrustedApiOrigins {
        &self.trusted_origins
    }

    /// Publish this config's trust set as the process-wide default.
    ///
    /// Called from [`Config::resolve_runtime_fields`], which is the
    /// authoritative "this config is now the live one" hook: the three binaries
    /// run it once at startup, and `re_resolve_runtime_fields` runs it again
    /// with a freshly loaded effective config when settings are reapplied.
    /// Every OTHER `new_from_toml_cfg` caller — the reloader comparing an OLD
    /// config against a new one, a one-shot command parsing a stripped table —
    /// must NOT be able to move the trust set, which is why this is separate
    /// from `install_trusted_api_origins` and is not called from the parser.
    ///
    /// The authority is claimed once and kept: nothing that runs later can
    /// obtain one, so nothing that runs later can widen the trust set. See
    /// [`crate::util::TrustedOriginAuthority`].
    fn publish_trusted_api_origins(&self) {
        // Under `cfg(test)` the process-wide store is shared by every test in
        // the binary, so publishing a per-config set here would reintroduce the
        // schedule dependence `install_trusted_api_origins` exists to prevent.
        #[cfg(test)]
        Self::install_test_trusted_origins();
        #[cfg(not(test))]
        {
            static AUTHORITY: std::sync::OnceLock<Option<crate::util::TrustedOriginAuthority>> =
                std::sync::OnceLock::new();
            install_trust_record_sink();
            if let Some(authority) =
                AUTHORITY.get_or_init(crate::util::claim_trusted_origin_authority)
            {
                authority.publish(self.trusted_origins.clone());
            }
        }
    }

    /// The origins [`Self::install_trusted_api_origins`] would publish.
    ///
    /// Split out because the install itself is test-pinned (above) and would
    /// otherwise leave this mapping -- the thing that decides which hosts are
    /// configured API origins for a real user -- with no coverage at all. This is a pure
    /// function of the config, so it can be asserted directly without touching
    /// the process-wide store.
    pub(crate) fn trusted_origins_from_endpoints(&self) -> Vec<String> {
        let mut origins = vec![self.endpoints.fuigo_api_base_url.clone()];
        if let Some(url) = &self.endpoints.models_base_url {
            origins.push(url.clone());
        }
        if let Some(url) = &self.endpoints.cli_chat_proxy_base_url {
            origins.push(url.clone());
        }
        origins
    }
    /// Populate trust-independent `#[serde(skip)]` subagent base fields.
    ///
    /// Must be called after `new_from_toml_cfg` on the **primary startup path** before the config is handed to `MvpAgent`.
    /// Project definitions are overlaid per cwd after that cwd's authoritative folder-trust resolve.
    pub(crate) fn resolve_subagents(&mut self, cli_flag: bool, raw_config: &toml::Value) {
        let sa = crate::config::SubagentsConfig::resolve(cli_flag, raw_config);
        let remote_settings = self.remote_settings.clone();
        self.resolve_subagent_limits(&sa, remote_settings.as_ref());
        self.subagents_enabled = self
            .requirements
            .subagents_enabled
            .pinned()
            .unwrap_or(sa.enabled);
        self.subagent_model_overrides = sa.models;
        self.subagent_toggle = sa.toggle;
        self.subagent_roles = sa.roles;
        self.subagent_personas = sa.personas;
        let env = std::env::var(crate::config::SubagentsConfig::ENV_MAX_DEPTH).ok();
        let remote = self
            .remote_settings
            .as_ref()
            .and_then(|r| r.subagents_max_depth);
        self.subagents_max_depth =
            crate::config::SubagentsConfig::resolve_max_depth(env.as_deref(), sa.max_depth, remote);
    }
    fn resolve_subagent_limits(
        &mut self,
        sa: &crate::config::SubagentsConfig,
        remote: Option<&crate::util::config::RemoteSettings>,
    ) {
        use crate::config::SubagentsConfig;
        let env = |name: &str| std::env::var(name).ok();
        self.subagents_max_concurrent = SubagentsConfig::resolve_max_concurrent(
            env(SubagentsConfig::ENV_MAX_CONCURRENT).as_deref(),
            sa.max_concurrent,
            remote.and_then(|r| r.subagents_max_concurrent),
        );
        self.subagents_sampling_limit = SubagentsConfig::resolve_sampling_limit(
            env(SubagentsConfig::ENV_SAMPLING_LIMIT).as_deref(),
            sa.sampling_limit,
            remote.and_then(|r| r.subagents_sampling_limit),
            self.subagents_max_concurrent,
        );
        self.subagents_limit_behavior = SubagentsConfig::resolve_limit_behavior(
            env(SubagentsConfig::ENV_LIMIT_BEHAVIOR).as_deref(),
            sa.limit_behavior.as_deref(),
            remote.and_then(|r| r.subagents_limit_behavior.as_deref()),
        );
        self.workflow_max_concurrent_agents = SubagentsConfig::resolve_workflow_max_concurrent(
            env(SubagentsConfig::ENV_WORKFLOW_MAX_CONCURRENT).as_deref(),
            sa.workflow_max_concurrent,
            remote.and_then(|r| r.workflow_max_concurrent_agents),
        );
    }
    /// Remove the `[toolset] disabled` tools from `def`, on top of what its author and the flags removed. Returns what
    /// to tell the user.
    pub(crate) fn apply_disabled_tools(
        &self,
        def: &mut fuigo_agent::config::AgentDefinition,
    ) -> Vec<String> {
        // Explicit opt-outs bind even curated profiles and tools injected later.
        let mut disabled = self.toolset.disabled.clone();
        if self.features.entries.flags.get("image_edit") == Some(&false) {
            disabled.push("image_edit".into());
        }
        if self.goal.enabled == Some(false) {
            disabled.push("update_goal".into());
        }
        if disabled.is_empty() {
            return Vec::new();
        }
        let (entries, notes) = resolve_disabled_tools(&disabled, &def.tool_config.tools);
        def.creation_denied.extend_from_slice(&entries);
        def.disallowed_tools.extend(entries);
        notes
    }
    /// Resolve all `#[serde(skip)]` runtime fields that have resolver functions.
    ///
    /// Call immediately after `new_from_toml_cfg()`. Fields resolved:
    /// - subagents base layers (6 fields) via `SubagentsConfig::resolve`
    /// - respect_gitignore via `ToolsConfig::resolve`
    /// - disable_zdr_incompatible_tools via `ToolsConfig::resolve`
    /// - media_gen_batch_limits via `ToolsConfig::resolve_max_parallel_*`
    /// - managed_mcps_enabled via `ManagedMcpsConfig::resolve`
    /// - web_search_model / session_summary_model / image_description_model / prompt_suggest_model_pin via `ModelOverrideConfig::resolve`
    /// - memory_config via typed `Config::resolve_memory`
    /// - disable_web_search (CLI flag ORed with config.toml)
    /// - storage_mode via `StorageMode::resolve`
    /// - path_not_found_hints from remote_settings
    ///
    /// Note: `worktree_type` is resolved directly in `MvpAgent::new` via `resolve_worktree_type` since it's an agent-level field, not a Config field.
    pub fn resolve_runtime_fields(&mut self, ctx: &RuntimeResolutionContext<'_>) {
        // A flag may have replaced a pinned endpoint since the parse.
        let _ = crate::config::apply_requirements(self);
        // The authoritative path, and the only one allowed to move the
        // process-wide trust set: it publishes the origins this `Config` sends
        // to, so the credential guards always admit the endpoint in use (a set
        // left behind the endpoints refused the user's own endpoint its
        // session bearer and `FUIGO_API_KEY`, and every request went out
        // unauthenticated). `[endpoints]` itself is read when the process
        // starts; see `re_resolve_runtime_fields` (P150).
        self.publish_trusted_api_origins();
        // `features.peer_messaging`: the config and managed-requirements tiers reach the session-side resolution.
        crate::session::peer_message::install_peer_messaging_tiers(
            self.feature_sources(Feature::PeerMessaging),
        );
        self.cli_subagents = ctx.cli_subagents;
        self.web_search_model_override = ctx.cli_web_search_model.map(|s| s.to_owned());
        self.session_summary_model_override = ctx.cli_session_summary_model.map(|s| s.to_owned());
        let cli_flag = ctx.cli_subagents.unwrap_or(false);
        self.resolve_subagents(cli_flag, ctx.raw_config);
        let env = std::env::var(crate::config::SubagentsConfig::ENV_MAX_DEPTH).ok();
        let toml_max = ctx
            .raw_config
            .get("subagents")
            .and_then(|s| s.get("max_depth"))
            .and_then(|v| v.as_integer());
        let remote = ctx.remote_settings.and_then(|r| r.subagents_max_depth);
        self.subagents_max_depth =
            crate::config::SubagentsConfig::resolve_max_depth(env.as_deref(), toml_max, remote);
        let subagents_toml = crate::config::SubagentsConfig {
            max_concurrent: ctx
                .raw_config
                .get("subagents")
                .and_then(|s| s.get("max_concurrent"))
                .and_then(|v| v.as_integer()),
            limit_behavior: ctx
                .raw_config
                .get("subagents")
                .and_then(|s| s.get("limit_behavior"))
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            workflow_max_concurrent: ctx
                .raw_config
                .get("subagents")
                .and_then(|s| s.get("workflow_max_concurrent"))
                .and_then(|v| v.as_integer()),
            ..Default::default()
        };
        self.resolve_subagent_limits(&subagents_toml, ctx.remote_settings);
        let tools = crate::config::ToolsConfig::resolve(ctx.raw_config);
        self.respect_gitignore = match self.requirements.respect_gitignore.pinned() {
            Some(pinned) => pinned,
            None => tools.respect_gitignore,
        };
        self.disable_zdr_incompatible_tools = tools.disable_zdr_incompatible_tools;
        self.zdr_video_output_s3 = tools.zdr_video_output_s3;
        self.media_gen_batch_limits = fuigo_tools::media_gen_limits::MediaGenBatchLimits {
            max_image: crate::config::ToolsConfig::resolve_max_parallel_image_gen_calls(
                std::env::var(crate::config::ToolsConfig::ENV_MAX_PARALLEL_IMAGE_GEN_CALLS)
                    .ok()
                    .as_deref(),
                tools.media_gen.max_parallel_image_gen_calls,
                ctx.remote_settings
                    .and_then(|r| r.max_parallel_image_gen_calls),
            ),
            max_video: crate::config::ToolsConfig::resolve_max_parallel_video_gen_calls(
                std::env::var(crate::config::ToolsConfig::ENV_MAX_PARALLEL_VIDEO_GEN_CALLS)
                    .ok()
                    .as_deref(),
                tools.media_gen.max_parallel_video_gen_calls,
                ctx.remote_settings
                    .and_then(|r| r.max_parallel_video_gen_calls),
            ),
        };
        let mcps = crate::config::ManagedMcpsConfig::resolve(
            ctx.raw_config,
            ctx.remote_settings,
            ctx.is_headless,
            self.requirements.managed_mcps_enabled.pinned(),
        );
        self.managed_mcps_enabled = mcps.enabled;
        self.managed_mcp_gateway_tools_enabled = mcps.gateway_tools_enabled;
        let models = crate::config::ModelOverrideConfig::resolve_with_user_config(
            ctx.cli_web_search_model,
            ctx.cli_session_summary_model,
            ctx.raw_config,
            ctx.campaign_free_config,
            ctx.remote_settings,
        );
        self.web_search_model = models.web_search;
        self.session_summary_model = models.session_summary;
        self.image_description_model = models.image_description;
        self.prompt_suggest_model_pin = models.prompt_suggestion;
        self.explicit_helper_models = models.explicit;
        self.memory_enabled_override = ctx.memory_enabled_override;
        let mem = self.resolve_memory(ctx.memory_enabled_override, ctx.remote_settings);
        self.memory_config = if mem.enabled { Some(mem) } else { None };
        self.disable_web_search = self.disable_web_search || ctx.disable_web_search;
        self.todo_gate = ctx.todo_gate;
        self.laziness_debug_log = ctx.laziness_debug_log.map(std::path::Path::to_path_buf);
        self.storage_mode =
            crate::config::StorageMode::resolve(ctx.storage_mode, ctx.remote_settings);
        if let Some(v) = ctx.remote_settings.and_then(|s| s.path_not_found_hints) {
            self.path_not_found_hints = v;
        }
        self.compat_resolved = resolve_compat_config(&self.compat, ctx.remote_settings);
    }
    pub(crate) fn resolve_memory(
        &self,
        memory_enabled_override: Option<bool>,
        remote: Option<&crate::util::config::RemoteSettings>,
    ) -> crate::config::MemoryConfig {
        let default_flush = crate::config::MemoryFlushSettings::default();
        let default_pruning = crate::config::PruningSettings::default();
        let mut memory = crate::config::MemoryConfig::resolve_settings(
            memory_enabled_override,
            &self.memory,
            self.compaction
                .memory_flush
                .as_ref()
                .unwrap_or(&default_flush),
            self.compaction.pruning.as_ref().unwrap_or(&default_pruning),
            remote,
        );
        match self.requirements.memory_enabled.pinned() {
            // `--no-memory` only leaves memory out of this run, so it works under a pin of `true` too.
            Some(true) if memory_enabled_override == Some(false) => {}
            Some(pinned) => memory.enabled = pinned,
            None => {}
        }
        memory
    }
    /// Re-resolve eagerly-resolved runtime fields using the current `Config` state and fresh `raw_config`.
    /// Builds a [`RuntimeResolutionContext`] from the CLI flags already stored on this `Config`.
    ///
    /// Coverage: `agent::config_tests` (`the_injectable_trust_set_follows_the_endpoints_in_use`
    /// and neighbours) for this function, `mvp_agent::tests` for the settings-refresh
    /// caller's failed-read handling, and `tests/trusted_origins_follow_config.rs` for
    /// the process-wide republish it triggers.
    pub(crate) fn re_resolve_runtime_fields(
        &mut self,
        raw_config: &toml::Value,
        campaign_free_config: Option<&toml::Value>,
    ) {
        // The trust set covers every origin this process may SEND TO (P150, B25/F5): the endpoints it started with,
        // which stay in use (`self.endpoints`, the model catalog and each session's `base_url` are fixed at process
        // start), AND the `[endpoints]` just re-read, which a reloaded `[model.*] base_url` can point at. Before, the
        // set was REPLACED by the re-read endpoints, so an `[endpoints]` edit followed by a settings reapply (every
        // new session) withheld the session token and `FUIGO_API_KEY` from the endpoint still in use (401 until a
        // restart); taking only the live endpoints would instead withhold them from a reloaded model's new origin
        // . Both are origins the user configured; the re-read half is replaced on every reload, so it does
        // not accumulate, and `resolve_runtime_fields` records any movement in the unified log. A requirements pin
        // re-applied to `self.endpoints` (`sync_campaign_fields`) is followed too. A failed parse keeps the set
        // as it was (plus the live endpoints): it says nothing new about `[endpoints]`, and dropping the last
        // re-read origin would strand a reloaded model already pointed at it.
        let mut origins = self.trusted_origins_from_endpoints();
        match Self::new_from_toml_cfg(raw_config) {
            Ok(parsed_config) => {
                for origin in parsed_config.trusted_origins_from_endpoints() {
                    if !origins.contains(&origin) {
                        origins.push(origin);
                    }
                }
                self.memory = parsed_config.memory;
                self.compaction = parsed_config.compaction;
                // A home requirements file that cannot be read parses as "no pins" here, so it must not lift any; a
                // broken admin file already comes back as its last good copy or the lock-down.
                let home_file_broken = fuigo_config::user_fuigo_home().is_some_and(|home| {
                    fuigo_config::load_toml_file(&home.join(fuigo_config::REQUIREMENTS_FILENAME))
                        .is_err()
                });
                if !home_file_broken {
                    let pins = parsed_config.requirements;
                    self.requirements.memory_enabled = pins.memory_enabled;
                    self.requirements.subagents_enabled = pins.subagents_enabled;
                    self.requirements.managed_mcps_enabled = pins.managed_mcps_enabled;
                }
            }
            Err(error) => {
                tracing::warn!(%error, "config parse failed during runtime re-resolution");
                for origin in self.trusted_origins.origins() {
                    if !origins.contains(origin) {
                        origins.push(origin.clone());
                    }
                }
            }
        }
        self.trusted_origins = crate::util::TrustedApiOrigins::new(origins);
        let remote_settings = self.remote_settings.clone();
        let cli_web_search_model = self.web_search_model_override.clone();
        let cli_session_summary_model = self.session_summary_model_override.clone();
        let laziness_debug_log = self.laziness_debug_log.clone();
        let ctx = RuntimeResolutionContext {
            raw_config,
            remote_settings: remote_settings.as_ref(),
            is_headless: self.mode == AgentMode::Headless,
            cli_subagents: self.cli_subagents,
            cli_web_search_model: cli_web_search_model.as_deref(),
            cli_session_summary_model: cli_session_summary_model.as_deref(),
            memory_enabled_override: self.memory_enabled_override,
            disable_web_search: self.disable_web_search,
            todo_gate: self.todo_gate,
            laziness_debug_log: laziness_debug_log.as_deref(),
            storage_mode: None,
            campaign_free_config,
        };
        self.resolve_runtime_fields(&ctx);
        crate::peer_inbox::host::re_resolve_dashboard_registry(raw_config);
        crate::util::config::set_remote_campaigns_from_settings(self.remote_settings.as_ref());
    }
    /// If the TOML contains `[auth]`, copy its contents under `[fuigo_com_config]`.
    /// `[fuigo_com_config]` takes precedence if both are present (explicit wins).
    ///
    /// This lets customers write the shorter `[auth.oidc]` instead of `[fuigo_com_config.oidc]`.
    fn expand_auth_alias(raw_config: &toml::Value) -> toml::Value {
        let mut config = raw_config.clone();
        if let toml::Value::Table(ref mut table) = config
            && let Some(auth) = table.remove("auth")
        {
            if let Some(gcc) = table.get_mut("fuigo_com_config") {
                if let (toml::Value::Table(gcc_table), toml::Value::Table(auth_table)) =
                    (gcc, &auth)
                {
                    for (k, v) in auth_table {
                        gcc_table.entry(k.clone()).or_insert(v.clone());
                    }
                }
            } else {
                table.insert("fuigo_com_config".to_owned(), auth);
            }
        }
        config
    }
    fn apply_env_overrides(&mut self) {
        self.telemetry.apply_env_overrides();
        if let Some(mode) = env_telemetry_mode("FUIGO_TELEMETRY_ENABLED") {
            self.features.telemetry = Some(mode);
        }
        self.fuigo_com_config.force_login_team_uuid = crate::auth::resolve_force_login_team(
            crate::auth::force_login_team_from_requirements(),
            crate::auth::force_login_team_from_env(),
            self.fuigo_com_config.force_login_team_uuid.take(),
        );
    }
    pub(crate) fn is_telemetry_enabled(&self) -> bool {
        self.resolve_telemetry_mode().value.is_enabled()
    }
    pub fn is_trace_upload_enabled(&self) -> bool {
        self.resolve_trace_upload().value
    }
    pub(crate) fn is_feedback_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::Feedback)
    }
    pub(crate) fn is_session_recap_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::SessionRecap)
    }
    pub(crate) fn turn_summary_gate(&self) -> PostTurnGate {
        PostTurnGate::from_resolved(&self.feature(Feature::TurnSummary))
    }
    pub(crate) fn is_voice_mode_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::VoiceMode)
    }
    pub(crate) fn is_two_pass_compaction_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::TwoPassCompaction)
    }
    pub(crate) fn is_idle_compaction_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::IdleCompaction)
    }
    pub(crate) fn resolve_telemetry_mode(&self) -> Resolved<TelemetryMode> {
        if let Some(mode) = self.requirements.telemetry.pinned() {
            return Resolved::new(mode, ConfigSource::Requirement);
        }
        if let Some(mode) = env_telemetry_mode("FUIGO_TELEMETRY_ENABLED") {
            return Resolved::new(mode, ConfigSource::Env);
        }
        if let Some(mode) = self.features.telemetry {
            return Resolved::new(mode, ConfigSource::Config);
        }
        if let Some(rs) = self.remote_settings.as_ref() {
            if let Some(mode_str) = rs.telemetry_mode.as_deref()
                && let Some(mode) = TelemetryMode::parse(mode_str)
            {
                return Resolved::new(mode, ConfigSource::Remote);
            }
            if let Some(val) = rs.telemetry_enabled {
                return Resolved::new(TelemetryMode::from(val), ConfigSource::Remote);
            }
        }
        Resolved::new(TelemetryMode::Disabled, ConfigSource::Default)
    }
    pub(crate) fn resolve_trace_upload(&self) -> Resolved<bool> {
        let mode = self.resolve_telemetry_mode();
        let ff = if mode.value.is_disabled() {
            None
        } else {
            self.remote_settings
                .as_ref()
                .and_then(|s| s.trace_upload_enabled)
        };
        BoolFlag::env("FUIGO_TELEMETRY_TRACE_UPLOAD")
            .requirement(self.requirements.trace_upload.pinned())
            .config(self.telemetry.trace_upload)
            .feature_flag(ff)
            .default(mode.value.is_enabled())
            .resolve()
    }
    /// Resolve jemalloc heap-profile config from stored remote settings and the current gates.
    pub fn resolve_jemalloc_heap_profile(
        &self,
        data_collection_disabled: bool,
    ) -> crate::heap_profile::JemallocHeapProfileConfig {
        let rs = self.remote_settings.as_ref();
        crate::heap_profile::resolve_jemalloc_heap_profile(
            rs.and_then(|s| s.jemalloc_heap_profile_enabled),
            rs.and_then(|s| s.jemalloc_heap_profile_thresholds_bytes.as_deref()),
            rs.and_then(|s| s.jemalloc_heap_profile_poll_interval_secs),
            data_collection_disabled,
            self.resolve_trace_upload().value,
            crate::heap_profile::prof_available(),
        )
    }
    /// Scoped resolve: fresh jemalloc fields and current gates, with no remote-settings rewrite.
    pub(crate) fn resolve_jemalloc_heap_profile_from_partial(
        &self,
        jemalloc_enabled: Option<bool>,
        jemalloc_thresholds: Option<&[u64]>,
        jemalloc_poll_interval_secs: Option<u64>,
        data_collection_disabled: bool,
    ) -> crate::heap_profile::JemallocHeapProfileConfig {
        crate::heap_profile::resolve_jemalloc_heap_profile(
            jemalloc_enabled,
            jemalloc_thresholds,
            jemalloc_poll_interval_secs,
            data_collection_disabled,
            self.resolve_trace_upload().value,
            crate::heap_profile::prof_available(),
        )
    }
    pub(crate) fn trace_upload_decision_debug(&self) -> serde_json::Value {
        let telemetry = self.resolve_telemetry_mode();
        let trace_upload = self.resolve_trace_upload();
        let req = &self.requirements.trace_upload;
        serde_json::json!({
            "trace_upload": trace_upload.value,
            "trace_upload_source": trace_upload.source.to_string(),
            "telemetry_mode": telemetry.value.to_string(),
            "telemetry_source": telemetry.source.to_string(),
            "in_requirement_pin": req.pinned(),
            "in_requirement_src": req.source().map(|s| s.to_string()),
            "in_env_trace_upload": std::env::var("FUIGO_TELEMETRY_TRACE_UPLOAD").ok(),
            "in_env_telemetry_enabled": std::env::var("FUIGO_TELEMETRY_ENABLED").ok(),
            "in_cfg_telemetry_trace_upload": self.telemetry.trace_upload,
            "in_cfg_features_telemetry": self.features.telemetry.map(|m| m.to_string()),
            "in_remote_trace_upload_enabled": self
                .remote_settings
                .as_ref()
                .and_then(|s| s.trace_upload_enabled),
            "has_remote_settings": self.remote_settings.is_some(),
        })
    }
    /// Server-side doom-loop check policy.
    /// It covers the `x-fuigo-doom-loop-check` header, trigger parsing, and confident-signal resampling, all applied by the sampler.
    /// Merged PER-FIELD across the `[doom_loop_recovery]` TOML table and the remote settings `doom_loop_recovery` object.
    /// A partial remote object only overrides the fields it sets.
    /// Gate precedence: env `FUIGO_DOOM_LOOP_RECOVERY` > TOML `enabled` > remote `enabled` > default ON.
    /// Each layer's `false` is an independent kill switch, and `None` IS the off state, so disabled has exactly one spelling.
    /// Tunables have no env layer (TOML > remote > default) and are clamped to their documented ranges.
    /// Returns the composite runtime policy rather than `Resolved`.
    /// Each knob resolves from its own source (the `resolve_reminder_policy` pattern).
    pub(crate) fn resolve_doom_loop_recovery(
        &self,
    ) -> Option<fuigo_sampling_types::DoomLoopRecoveryPolicy> {
        use fuigo_sampling_types::DoomLoopRecoveryPolicy as Policy;
        let remote = self
            .remote_settings
            .as_ref()
            .and_then(|s| s.doom_loop_recovery.as_ref());
        let enabled = BoolFlag::env("FUIGO_DOOM_LOOP_RECOVERY")
            .config(self.doom_loop_recovery.enabled)
            .feature_flag(remote.and_then(|s| s.enabled))
            .default(true)
            .resolve()
            .value;
        enabled.then(|| Policy {
            max_threshold: self
                .doom_loop_recovery
                .max_threshold
                .or(remote.and_then(|s| s.max_threshold))
                .map_or(Policy::DEFAULT_MAX_THRESHOLD, Policy::clamp_max_threshold),
            max_retries: self
                .doom_loop_recovery
                .max_retries
                .or(remote.and_then(|s| s.max_retries))
                .map_or(Policy::DEFAULT_MAX_RETRIES, Policy::clamp_max_retries),
            window_tokens: self
                .doom_loop_recovery
                .window_tokens
                .or(remote.and_then(|s| s.window_tokens))
                .map_or(
                    Policy::DEFAULT_RECOVERY_WINDOW_TOKENS,
                    Policy::clamp_window_tokens,
                ),
        })
    }
    /// Automatic worktree GC policy.
    /// Precedence: env kill/dry-run > `[worktree.auto_gc]` TOML > remote `worktree_auto_gc` > defaults.
    /// Platform age-expiry (`process_cwd_scan_available`: linux+macos) is enforced inside `fuigo_fast_worktree::maybe_auto_gc`, not here.
    pub(crate) fn resolve_worktree_auto_gc(&self) -> fuigo_fast_worktree::ResolvedWorktreeAutoGc {
        crate::util::config::resolve_worktree_auto_gc_from_settings(
            Some(&self.worktree.auto_gc),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.worktree_auto_gc.as_ref()),
        )
    }
    /// Gate first-run auto-registration of the official Ferrox Labs marketplace source.
    /// Precedence: env `FUIGO_OFFICIAL_MARKETPLACE_AUTO_REGISTER` > remote settings > default off.
    /// The off default means only remote settings-targeted teams get it pre-public.
    /// No managed `.requirement` pin: `marketplace_allowlist` already gates sources.
    pub(crate) fn resolve_official_marketplace_auto_register(&self) -> Resolved<bool> {
        let ff = self
            .remote_settings
            .as_ref()
            .and_then(|s| s.official_marketplace_auto_register);
        BoolFlag::env("FUIGO_OFFICIAL_MARKETPLACE_AUTO_REGISTER")
            .feature_flag(ff)
            .default(false)
            .resolve()
    }
    /// Every tier this config can speak for.
    /// A caller with a different remote snapshot overrides `remote` and leaves the rest.
    pub(crate) fn feature_sources(&self, feature: Feature) -> FeatureSources {
        FeatureSources {
            pin: self.requirements.pinned_feature(feature),
            config: self.feature_values.get(&feature).copied(),
            remote: feature.remote_value(self.remote_settings.as_ref()),
            ..FeatureSources::from_process_env(feature)
        }
    }
    pub fn feature(&self, feature: Feature) -> Resolved<bool> {
        feature.resolve(self.feature_sources(feature))
    }
    pub fn feature_off_reason(&self, feature: Feature) -> Option<String> {
        feature.off_reason(self.feature_sources(feature))
    }
    pub fn is_feature_enabled(&self, feature: Feature) -> bool {
        self.feature(feature).value
    }
    pub(crate) fn title_refresh_gate(&self) -> PostTurnGate {
        if self.session.title_policy.unwrap_or_default() != TitlePolicy::Model {
            return PostTurnGate::Off;
        }
        let resolved = self.resolve_title_refresh();
        // Unset it follows `turn_summary`, explicit or not.
        if resolved.source == ConfigSource::Default {
            return self.turn_summary_gate();
        }
        PostTurnGate::from_resolved(&resolved)
    }
    /// Not a registry row: a row's default is a value, this one is another feature's answer read at call time.
    /// Pinnable anyway, the pin being its own tier.
    /// Unset it follows `turn_summary`; set it to decouple them.
    pub(crate) fn resolve_title_refresh(&self) -> Resolved<bool> {
        let ff = self.remote_settings.as_ref().and_then(|s| s.title_refresh);
        BoolFlag::env("FUIGO_TITLE_REFRESH")
            .requirement(self.requirements.title_refresh.pinned())
            .config(self.features.title_refresh)
            .feature_flag(ff)
            .default(self.is_feature_enabled(Feature::TurnSummary))
            .resolve()
    }
    /// `image_gen` (and `/imagine`). Default on.
    ///
    /// `imagine_tools_disabled` is a remote force-off (env/config cannot re-enable).
    /// Otherwise: requirement > env > `[features]` > remote > default.
    pub(crate) fn resolve_image_gen(&self) -> Resolved<bool> {
        use fuigo_tools::implementations::fuigo_build::IMAGE_GEN_TOOL_NAME;
        if let Some(pinned) = self.requirements.image_gen.pinned() {
            return Resolved::new(pinned, ConfigSource::Requirement);
        }
        if self
            .remote_settings
            .as_ref()
            .is_some_and(|s| s.imagine_tool_disabled(IMAGE_GEN_TOOL_NAME))
        {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("FUIGO_IMAGE_GEN")
            .config(self.features.image_gen)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.image_gen_enabled),
            )
            .default(true)
            .resolve()
    }
    /// `image_edit` tool gate.
    /// Same denylist / requirement pattern as [`Self::resolve_image_gen`]; defaults on.
    pub(crate) fn resolve_image_edit(&self) -> Resolved<bool> {
        use fuigo_tools::implementations::fuigo_build::IMAGE_EDIT_TOOL_NAME;
        if let Some(pinned) = self.requirements.image_edit.pinned() {
            return Resolved::new(pinned, ConfigSource::Requirement);
        }
        if self
            .remote_settings
            .as_ref()
            .is_some_and(|s| s.imagine_tool_disabled(IMAGE_EDIT_TOOL_NAME))
        {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("FUIGO_IMAGE_EDIT")
            .config(self.features.entries.flags.get("image_edit").copied())
            .default(true)
            .resolve()
    }
    /// `image_to_video` / `reference_to_video` (and `/imagine-video`). Default on.
    ///
    /// Registered as a pair; denylisting either tool name (or `video_gen`) disables both.
    /// Otherwise same precedence as [`Self::resolve_image_gen`].
    pub(crate) fn resolve_video_gen(&self) -> Resolved<bool> {
        use fuigo_tools::implementations::fuigo_build::{
            IMAGE_TO_VIDEO_TOOL_NAME, REFERENCE_TO_VIDEO_TOOL_NAME,
        };
        if let Some(pinned) = self.requirements.video_gen.pinned() {
            return Resolved::new(pinned, ConfigSource::Requirement);
        }
        if self.remote_settings.as_ref().is_some_and(|s| {
            s.imagine_tool_disabled(IMAGE_TO_VIDEO_TOOL_NAME)
                || s.imagine_tool_disabled(REFERENCE_TO_VIDEO_TOOL_NAME)
                || s.imagine_tool_disabled("video_gen")
        }) {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("FUIGO_VIDEO_GEN")
            .config(self.features.video_gen)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.video_gen_enabled),
            )
            .default(true)
            .resolve()
    }
    /// Precedence: env `FUIGO_IMAGE_GEN_MODEL_OVERRIDE` > `[features] image_gen_model_override` config > remote settings `image_gen_model_override`.
    /// `None` falls back to the default model (`grok-imagine-image-quality`, the provider's wire id).
    pub(crate) fn resolve_image_gen_model_override(&self) -> Option<String> {
        resolve_string_flag(
            None,
            "FUIGO_IMAGE_GEN_MODEL_OVERRIDE",
            self.features.image_gen_model_override.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.image_gen_model_override.as_deref()),
        )
        .map(|r| r.value)
    }
    pub(crate) fn resolve_image_edit_model_override(&self) -> Option<String> {
        resolve_string_flag(
            None,
            "FUIGO_IMAGE_EDIT_MODEL_OVERRIDE",
            self.features.image_edit_model_override.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.image_edit_model_override.as_deref()),
        )
        .map(|r| r.value)
    }
    /// Goal mode (`/goal`) master switch. Default ON.
    /// Deployments that can't reach cli-chat-proxy `/v1/settings` never receive the remote settings `goal_enabled` flag.
    /// The default must not carve those deployments out (custom `models_base_url`, external `auth_provider_command`, air-gapped proxies).
    pub(crate) fn resolve_goal(&self) -> Resolved<bool> {
        let ff = self.remote_settings.as_ref().and_then(|s| s.goal_enabled);
        if ff == Some(false) {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("FUIGO_GOAL")
            .config(self.goal.enabled)
            .feature_flag(ff)
            .default(true)
            .resolve()
    }
    /// Background workflows (`workflow` tool, `.fuigo/workflows/*.rhai`, `/deep-research`, host-owned `/goal` driver).
    /// Default ON: deployments that never receive remote settings still get workflows; `Some(false)` remote / config / env remains a kill-switch.
    pub(crate) fn resolve_workflows(&self) -> Resolved<bool> {
        let ff = self
            .remote_settings
            .as_ref()
            .and_then(|s| s.workflows_enabled);
        if ff == Some(false) {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("FUIGO_WORKFLOWS")
            .config(self.workflows.enabled)
            .feature_flag(ff)
            .default(true)
            .resolve()
    }
    /// Classifier, planner, and summary all default to goal mode itself: when `/goal` is on they are on unless config/env/remote says otherwise.
    /// `goal_enabled` is the session's already-resolved master switch (the same value the actor stores).
    /// It is passed in so a sub-role default can never disagree with whether `/goal` is on.
    pub(crate) fn resolve_goal_classifier_enabled(&self, goal_enabled: bool) -> Resolved<bool> {
        BoolFlag::env("FUIGO_GOAL_CLASSIFIER")
            .config(self.goal.classifier_enabled)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.goal_classifier_enabled),
            )
            .default(goal_enabled)
            .resolve()
    }
    pub(crate) fn resolve_goal_planner_enabled(&self, goal_enabled: bool) -> Resolved<bool> {
        BoolFlag::env("FUIGO_GOAL_PLANNER")
            .config(self.goal.planner_enabled)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.goal_planner_enabled),
            )
            .default(goal_enabled)
            .resolve()
    }
    pub(crate) fn resolve_goal_summary_enabled(&self, goal_enabled: bool) -> Resolved<bool> {
        BoolFlag::env("FUIGO_GOAL_SUMMARY")
            .config(self.goal.summary_enabled)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.goal_summary_enabled),
            )
            .default(goal_enabled)
            .resolve()
    }
    /// Goal count resolver: env(parse) > config > remote > default, then clamp.
    /// An unparseable env value falls through to the next source.
    fn resolve_goal_u32(
        env_var: &str,
        config: Option<u32>,
        remote: Option<u32>,
        default: u32,
        clamp: impl Fn(u32) -> u32,
    ) -> Resolved<u32> {
        if let Some(env_value) = env_string(env_var)
            && let Ok(parsed) = env_value.parse::<u32>()
        {
            return Resolved::new(clamp(parsed), ConfigSource::Env);
        }
        if let Some(v) = config {
            return Resolved::new(clamp(v), ConfigSource::Config);
        }
        if let Some(v) = remote {
            return Resolved::new(clamp(v), ConfigSource::Remote);
        }
        Resolved::new(default, ConfigSource::Default)
    }
    /// Per-attempt adversarial-skeptic count, clamped to `[GOAL_VERIFIER_SKEPTIC_MIN, GOAL_VERIFIER_SKEPTIC_MAX]`.
    pub(crate) fn resolve_goal_verifier_count(&self) -> Resolved<u32> {
        use crate::session::goal_classifier::{
            GOAL_VERIFIER_SKEPTIC_COUNT, GOAL_VERIFIER_SKEPTIC_MAX, GOAL_VERIFIER_SKEPTIC_MIN,
        };
        Self::resolve_goal_u32(
            "FUIGO_GOAL_VERIFIER_N",
            self.goal.verifier_count,
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_verifier_count),
            GOAL_VERIFIER_SKEPTIC_COUNT,
            |v| v.clamp(GOAL_VERIFIER_SKEPTIC_MIN, GOAL_VERIFIER_SKEPTIC_MAX),
        )
    }
    /// Per-goal classifier run cap, floored at `GOAL_CLASSIFIER_MAX_RUNS_MIN` with no upper ceiling.
    pub(crate) fn resolve_goal_classifier_max_runs(&self) -> Resolved<u32> {
        use crate::session::goal_classifier::{
            GOAL_CLASSIFIER_MAX_RUNS_DEFAULT, GOAL_CLASSIFIER_MAX_RUNS_MIN,
        };
        Self::resolve_goal_u32(
            "FUIGO_GOAL_CLASSIFIER_MAX",
            self.goal.classifier_max_runs,
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_classifier_max_runs),
            GOAL_CLASSIFIER_MAX_RUNS_DEFAULT,
            |v| v.max(GOAL_CLASSIFIER_MAX_RUNS_MIN),
        )
    }
    /// Stall-triggered strategist cadence N (fires every N consecutive `NotAchieved`).
    /// Default tracks the resolved classifier cap (`max(1, cap / 2)`); floored at 1 so it can never silently disable.
    pub(crate) fn resolve_goal_strategist_every(&self, classifier_max_runs: u32) -> Resolved<u32> {
        Self::resolve_goal_u32(
            "FUIGO_GOAL_STRATEGIST_EVERY",
            self.goal.strategist_every,
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_strategist_every),
            (classifier_max_runs / 2).max(1),
            |v| v.max(1),
        )
    }
    /// Re-verify escalation threshold; floored at 1. No remote layer.
    pub(crate) fn resolve_goal_reverify_after(&self) -> Resolved<u32> {
        Self::resolve_goal_u32(
            "FUIGO_GOAL_REVERIFY_AFTER",
            self.goal.reverify_after,
            None,
            crate::session::acp_session::GOAL_REVERIFY_AFTER_DEFAULT,
            |v| v.max(1),
        )
    }
    /// When `true`, every `/goal` role inherits the current model regardless of configured pairs.
    pub(crate) fn resolve_goal_use_current_model_only(&self) -> Resolved<bool> {
        BoolFlag::env("FUIGO_GOAL_USE_CURRENT_MODEL_ONLY")
            .config(self.goal.use_current_model_only)
            .default(false)
            .resolve()
    }
    /// Shared single-pair resolution.
    /// Precedence: the kill-switch yields `InheritCurrent`/`Config`, then `config_pair` yields `Explicit`/`Config`.
    /// After those, `remote_pair` yields `Explicit`/`Remote`, else `InheritCurrent`/`Default`.
    /// The chosen pair is cloned only on its branch.
    fn resolve_single_role_model(
        use_current_only: bool,
        config_pair: Option<&crate::util::config::GoalRoleModel>,
        remote_pair: Option<&crate::util::config::GoalRoleModel>,
    ) -> Resolved<GoalRoleModelChoice> {
        if use_current_only {
            return Resolved::new(GoalRoleModelChoice::InheritCurrent, ConfigSource::Config);
        }
        if let Some(pair) = config_pair {
            return Resolved::new(
                GoalRoleModelChoice::Explicit(pair.clone()),
                ConfigSource::Config,
            );
        }
        match remote_pair {
            Some(pair) => Resolved::new(
                GoalRoleModelChoice::Explicit(pair.clone()),
                ConfigSource::Remote,
            ),
            None => Resolved::new(GoalRoleModelChoice::InheritCurrent, ConfigSource::Default),
        }
    }
    /// Planner role model: `[goal]` config then remote.
    /// No env layer (only the kill-switch reads env).
    ///
    /// An `Explicit` pair is applied as `runtime_overrides.model`, resolved before `resolve_subagent_sampling_config`.
    /// It therefore wins over a user `[subagents.models]` pin.
    /// `InheritCurrent` hands precedence back to that pin.
    pub(crate) fn resolve_goal_planner_model(
        &self,
        use_current_only: bool,
    ) -> Resolved<GoalRoleModelChoice> {
        Self::resolve_single_role_model(
            use_current_only,
            self.goal.planner_model.as_ref(),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_planner_model.as_ref()),
        )
    }
    /// Strategist role model; same precedence as [`Self::resolve_goal_planner_model`].
    pub(crate) fn resolve_goal_strategist_model(
        &self,
        use_current_only: bool,
    ) -> Resolved<GoalRoleModelChoice> {
        Self::resolve_single_role_model(
            use_current_only,
            self.goal.strategist_model.as_ref(),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_strategist_model.as_ref()),
        )
    }
    /// Skeptic pool; same precedence as [`Self::resolve_goal_planner_model`] but over a pool.
    /// Pool order is preserved for the round-robin expansion in `expand_skeptic_assignment`.
    pub(crate) fn resolve_goal_skeptic_models(
        &self,
        use_current_only: bool,
    ) -> Resolved<Vec<GoalRoleModelChoice>> {
        if use_current_only {
            return Resolved::new(Vec::new(), ConfigSource::Config);
        }
        let to_choices = |pool: &[crate::util::config::GoalRoleModel]| {
            pool.iter()
                .cloned()
                .map(GoalRoleModelChoice::Explicit)
                .collect::<Vec<_>>()
        };
        if !self.goal.skeptic_models.is_empty() {
            return Resolved::new(to_choices(&self.goal.skeptic_models), ConfigSource::Config);
        }
        match self
            .remote_settings
            .as_ref()
            .map(|s| s.goal_skeptic_models.as_slice())
        {
            Some(pool) if !pool.is_empty() => Resolved::new(to_choices(pool), ConfigSource::Remote),
            _ => Resolved::new(Vec::new(), ConfigSource::Default),
        }
    }
    /// Resolve the mode: env `FUIGO_COMPACTION_MODE` > config > remote settings > default, with unrecognized values falling through.
    /// For `Segments`, attach the separately-resolved detail level.
    pub(crate) fn resolve_compaction_mode(&self) -> fuigo_chat_state::CompactionMode {
        resolve_compaction_mode_from(
            env_string("FUIGO_COMPACTION_MODE").as_deref(),
            self.features.compaction_mode.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|r| r.compaction_mode.as_deref()),
        )
        .with_segment_detail(self.resolve_compaction_detail())
    }
    pub(crate) fn resolve_compaction_tool_choice(
        &self,
    ) -> crate::util::config::CompactionToolChoice {
        crate::util::config::resolve_compaction_tool_choice_from(
            env_string(crate::util::config::ENV_COMPACTION_TOOL_CHOICE).as_deref(),
            self.features.compaction_tool_choice.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|r| r.compaction_tool_choice.as_deref()),
        )
    }
    /// Precedence: env `FUIGO_COMPACTION_DETAIL` > config `features.compaction_detail` > remote `compaction_detail` > default (`verbose`).
    /// Drives the `segments` verbatim detail level.
    fn resolve_compaction_detail(&self) -> fuigo_chat_state::CompactionDetail {
        resolve_compaction_detail_from(
            env_string("FUIGO_COMPACTION_DETAIL").as_deref(),
            self.features.compaction_detail.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|r| r.compaction_detail.as_deref()),
        )
    }
    /// Resolve whether to use fuigo's default OAuth2 (Ferrox Labs auth.x.ai).
    ///
    /// Enterprise OIDC (`oidc` in config.toml) always wins; this only gates the default Ferrox Labs OAuth2 fallback when no enterprise OIDC is configured.
    ///
    /// Priority: `--oauth` > FUIGO_OAUTH_ENABLED env > default (true, meaning OAuth).
    pub(crate) fn resolve_fuigo_oauth(&self, cli_oidc: Option<bool>) -> Resolved<bool> {
        BoolFlag::env("FUIGO_OAUTH_ENABLED")
            .cli(cli_oidc)
            .default(true)
            .resolve()
    }
}
/// Canonical resolver for `mcp.liveness_watchers`.
/// Stacks the full 7-step `BoolFlag` precedence:
///
/// `requirement > cli > env (FUIGO_MCP_LIVENESS_WATCHERS) > config > managed > feature_flag > default (true)`.
///
/// `util::config::resolve_mcp_liveness_watchers` delegates here so the precedence is single-sourced.
///
/// The default is `true`, turning the watcher and dispatcher on by default; the flag exists primarily as a kill switch during the rollout.
pub(crate) fn resolve_mcp_liveness_watchers(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("FUIGO_MCP_LIVENESS_WATCHERS")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Canonical resolver for `mcp.auto_restart`.
/// Stacks the full 7-step `BoolFlag` precedence:
///
/// `requirement > cli > env (FUIGO_MCP_AUTO_RESTART) > config > managed > feature_flag > default (true)`.
///
/// Mirrors [`resolve_mcp_liveness_watchers`].
/// `util::config::resolve_mcp_auto_restart` delegates here so the precedence is single-sourced.
///
/// Recovery is on by default; opt out via `FUIGO_MCP_AUTO_RESTART=false`, `[features] mcp_auto_restart`, or `requirements.toml`.
pub(crate) fn resolve_mcp_auto_restart(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("FUIGO_MCP_AUTO_RESTART")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Kill switch for the transient turn-resubmit arm.
/// Standard `BoolFlag` precedence; env `FUIGO_TURN_TRANSIENT_RETRY`; default on.
pub(crate) fn resolve_turn_transient_retry(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("FUIGO_TURN_TRANSIENT_RETRY")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Canonical resolver for `mcp.push_server_status`.
/// Stacks the same 7-step `BoolFlag` precedence as [`resolve_mcp_liveness_watchers`]:
///
/// `requirement > cli > env (FUIGO_MCP_PUSH_SERVER_STATUS) > config > managed > feature_flag > default (true)`.
///
/// `util::config::resolve_mcp_push_server_status` delegates here so the precedence is single-sourced.
///
/// The default is `true`: the pager's subscription to `fuigo/mcp/server_status` is wired on by default.
/// The flag exists primarily as a kill switch.
pub fn resolve_mcp_push_server_status(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("FUIGO_MCP_PUSH_SERVER_STATUS")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Canonical resolver for `mcp.recursive_config_watch`.
/// Stacks the same 7-step `BoolFlag` precedence as [`resolve_mcp_liveness_watchers`]:
///
/// `requirement > cli > env (FUIGO_MCP_RECURSIVE_CONFIG_WATCH) > config > managed > feature_flag > default (true)`.
///
/// `util::config::resolve_mcp_recursive_config_watch` delegates here so the precedence is single-sourced.
///
/// The default is `true`. It turns the two narrow non-recursive cwd watches on by default.
/// If FSEvents flakiness on macOS or an inotify-quota issue on Linux causes a regression, operators set `FUIGO_MCP_RECURSIVE_CONFIG_WATCH=0`.
/// The leader then falls back to the prior behavior: no cwd watches, and user-triggered refresh is the only project-config reload path.
///
/// The **name is a slight misnomer**: the watches themselves are non-recursive.
/// That is by design, to avoid blowing through `fs.inotify.max_user_watches` on large repos.
/// The flag name follows the rollout-gate naming convention.
pub(crate) fn resolve_mcp_recursive_config_watch(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("FUIGO_MCP_RECURSIVE_CONFIG_WATCH")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Sync analogue of [`BoolFlag`] for callers that run before the tokio runtime (e.g. `init_sentry`).
/// Loads from disk and env directly rather than from a pre-built `Config`.
///
/// Same convention as [`BoolFlag`]: `resolve()` returns the *enabled* value.
/// `disable_env` is sugar for "force-off if this env is truthy" and does not invert the convention.
///
/// Layer precedence:
/// 1. `requirements.toml`              (admin pin)
/// 2. `managed_settings.json` env      (Claude admin pin, force-off)
/// 3. process env via `disable_env`    (force-off)
/// 4. process env via `enable_env`     (either direction)
/// 5. merged config                    (user/managed defaults)
/// 6. `inherit`, then `default`
pub(crate) struct SyncBoolFlag {
    extract_toml: fn(&toml::Value) -> Option<bool>,
    disable_env: Option<&'static str>,
    enable_env: Option<fn() -> Option<bool>>,
    inherit: Option<fn() -> bool>,
    default: bool,
}
impl SyncBoolFlag {
    pub(crate) const fn new(extract_toml: fn(&toml::Value) -> Option<bool>) -> Self {
        Self {
            extract_toml,
            disable_env: None,
            enable_env: None,
            inherit: None,
            default: false,
        }
    }
    /// Force-off env name (e.g. `"DISABLE_TELEMETRY"`).
    /// Any non-empty value (including `0` and `false`) at this name in `managed_settings.json` or process env disables the flag.
    pub(crate) const fn disable_env(mut self, name: &'static str) -> Self {
        self.disable_env = Some(name);
        self
    }
    /// Either-direction env resolver (typically `FUIGO_*`).
    /// Returns `Some(enabled)` for an explicit signal, `None` to fall through.
    pub(crate) const fn enable_env(mut self, resolver: fn() -> Option<bool>) -> Self {
        self.enable_env = Some(resolver);
        self
    }
    /// Fallback when no source above fires.
    pub(crate) const fn inherit(mut self, resolver: fn() -> bool) -> Self {
        self.inherit = Some(resolver);
        self
    }
    pub(crate) const fn default(mut self, val: bool) -> Self {
        self.default = val;
        self
    }
    pub(crate) fn resolve(&self) -> bool {
        if let Some(enabled) = read_requirements_toml()
            .as_ref()
            .and_then(|r| (self.extract_toml)(r))
        {
            return enabled;
        }
        if let Some(name) = self.disable_env
            && managed_settings_env_flag(name) == Some(true)
        {
            return false;
        }
        if let Some(name) = self.disable_env
            && std::env::var_os(name).is_some_and(|v| !v.is_empty())
        {
            return false;
        }
        if let Some(resolver) = self.enable_env
            && let Some(enabled) = resolver()
        {
            return enabled;
        }
        if let Some(enabled) = crate::config::load_effective_config()
            .ok()
            .as_ref()
            .and_then(|r| (self.extract_toml)(r))
        {
            return enabled;
        }
        self.inherit.map_or(self.default, |f| f())
    }
}
/// Sync slice of [`Config::resolve_telemetry_mode`] for use before the tokio runtime (e.g. `init_sentry`).
/// `true` only when explicitly off.
pub(crate) fn is_telemetry_disabled_sync() -> bool {
    !SyncBoolFlag::new(telemetry_enabled_from_toml)
        .disable_env("DISABLE_TELEMETRY")
        .enable_env(fuigo_telemetry_env_enabled)
        .resolve()
}
/// Like [`is_telemetry_disabled_sync`] but only `true` when telemetry is *explicitly* off.
/// Absence is not disabled (`.default(true)`), so remote-only enablement still builds the OTLP exporter (the runtime gate then governs it).
pub(crate) fn is_telemetry_explicitly_disabled_sync() -> bool {
    !SyncBoolFlag::new(telemetry_enabled_from_toml)
        .disable_env("DISABLE_TELEMETRY")
        .enable_env(fuigo_telemetry_env_enabled)
        .default(true)
        .resolve()
}
/// Sync sibling of [`is_telemetry_disabled_sync`] scoped to Sentry.
/// Inherits from telemetry when no Sentry-specific signal is set.
pub fn is_error_reporting_disabled_sync() -> bool {
    !SyncBoolFlag::new(error_reporting_enabled_from_toml)
        .disable_env("DISABLE_ERROR_REPORTING")
        .enable_env(|| env_bool("FUIGO_ERROR_REPORTING"))
        .inherit(|| !is_telemetry_disabled_sync())
        .resolve()
}
/// `[features] telemetry` as enabled bool.
/// SessionMetrics counts as enabled.
/// `None` for absent or unparseable.
fn telemetry_enabled_from_toml(root: &toml::Value) -> Option<bool> {
    match root.get("features")?.as_table()?.get("telemetry")? {
        toml::Value::Boolean(b) => Some(*b),
        toml::Value::String(s) => TelemetryMode::parse(s).map(|m| !m.is_disabled()),
        _ => None,
    }
}
/// `[diagnostics] error_reporting` as enabled bool.
/// Bool-only; no `session_metrics` equivalent.
/// `None` falls through to inheritance.
fn error_reporting_enabled_from_toml(root: &toml::Value) -> Option<bool> {
    root.get("diagnostics")?
        .as_table()?
        .get("error_reporting")?
        .as_bool()
}
/// `FUIGO_TELEMETRY_ENABLED` resolved through `TelemetryMode::parse` so the extended string forms (e.g. `"session_metrics"`) are accepted.
fn fuigo_telemetry_env_enabled() -> Option<bool> {
    env_telemetry_mode("FUIGO_TELEMETRY_ENABLED").map(|m| !m.is_disabled())
}
/// The requirements layers merged (user, system, MDM; [`fuigo_config::load_merged_requirements`]), read standalone so the
/// admin pin can beat env vars. The merged config layer can't express that: last-merge-wins loses provenance.
/// This read only the user-home file, raw, so a system or MDM pin (`[diagnostics] error_reporting`,
/// the `features.mcp_*` pins) lost to an env var here, and a broken system file was not kept at its last good copy.
pub(crate) fn read_requirements_toml() -> Option<toml::Value> {
    fuigo_config::load_merged_requirements()
}
/// Resolve the external-OTEL master switch exactly the way the external stream's activation does.
/// **Requirement pin > `FUIGO_EXTERNAL_OTEL` env > `[telemetry].otel_enabled` config layer (managed config included) > off**.
///
/// The internal trace pipeline keys its "ignore `OTEL_EXPORTER_OTLP_*`" behavior off this value ([`EndpointsConfig::external_otel_master_switch`]).
/// So an org enable distributed via managed config / requirements (no env var) flips **both** sides together.
/// A desync here would leave the internally-authed firehose honoring legacy `OTEL_*` repointing.
/// Meanwhile `internal_pipeline_consumed_otel_vars` would block the external stream, exactly the split this design forbids.
pub(crate) fn external_otel_master_switch_resolved() -> bool {
    external_otel_master_switch_from(
        fuigo_config::load_merged_requirements().as_ref(),
        env_bool("FUIGO_EXTERNAL_OTEL"),
        crate::config::load_effective_config().ok().as_ref(),
    )
}
/// Testable core of [`external_otel_master_switch_resolved`].
pub(crate) fn external_otel_master_switch_from(
    requirements: Option<&toml::Value>,
    env_switch: Option<bool>,
    effective_config: Option<&toml::Value>,
) -> bool {
    let table_enabled = |v: Option<&toml::Value>| -> Option<bool> {
        v?.get("telemetry")?.get("otel_enabled")?.as_bool()
    };
    if let Some(pinned) = table_enabled(requirements) {
        return pinned;
    }
    if let Some(env) = env_switch {
        return env;
    }
    table_enabled(effective_config).unwrap_or(false)
}
/// Resolve the external OTEL stream configuration at process startup.
/// Env and local config only: remote settings are not yet available when tracing init runs.
///
/// Layering follows `resolve_telemetry_mode`: **requirement > env > config > remote > default**.
/// The `[telemetry]` `otel_*` keys from the effective config sit under the env vars.
/// That config already includes managed-config layers distributed by `fuigo setup`.
/// Requirements pins are applied on top, and the remote layer is restrictive-only and asynchronous ([`apply_external_otel_remote_policy`]).
pub fn resolve_external_otel_config(
    client: fuigo_telemetry::external::config::ExternalClientInfo,
) -> Option<fuigo_telemetry::external::ExternalOtelConfig> {
    resolve_external_otel_config_with(
        crate::config::load_effective_config().ok().as_ref(),
        fuigo_config::load_merged_requirements().as_ref(),
        |name| std::env::var(name).ok(),
        client,
        EndpointsConfig::default().internal_otlp_consumed_standard_vars(),
    )
}
/// Testable core of [`resolve_external_otel_config`]: all inputs injected so tests don't race on process env / disk.
pub(crate) fn resolve_external_otel_config_with(
    effective_config: Option<&toml::Value>,
    requirements: Option<&toml::Value>,
    getenv: impl Fn(&str) -> Option<String>,
    client: fuigo_telemetry::external::config::ExternalClientInfo,
    internal_pipeline_consumed_otel_vars: bool,
) -> Option<fuigo_telemetry::external::ExternalOtelConfig> {
    let file_cfg: Option<fuigo_telemetry::external::ExternalOtelFileConfig> = effective_config
        .and_then(|cfg| cfg.get("telemetry"))
        .map(|t| fuigo_telemetry::external::ExternalOtelFileConfig {
            enabled: t.get("otel_enabled").and_then(toml::Value::as_bool),
            metrics_exporter: t
                .get("otel_metrics_exporter")
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            logs_exporter: t
                .get("otel_logs_exporter")
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            endpoint: t
                .get("otel_endpoint")
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            protocol: t
                .get("otel_protocol")
                .or_else(|| t.get("otel_transport"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            certificate: t
                .get("otel_certificate")
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            client_certificate: t
                .get("otel_client_certificate")
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            client_key: t
                .get("otel_client_key")
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            log_user_prompts: t
                .get("otel_log_user_prompts")
                .and_then(toml::Value::as_bool),
            log_tool_details: t
                .get("otel_log_tool_details")
                .and_then(toml::Value::as_bool),
        });
    let req_get =
        |key: &str| -> Option<bool> { requirements?.get("telemetry")?.get(key)?.as_bool() };
    let req_enabled = req_get("otel_enabled");
    let req_prompts = req_get("otel_log_user_prompts");
    let req_details = req_get("otel_log_tool_details");
    let getenv_pinned = |name: &str| -> Option<String> {
        let pin = match name {
            fuigo_telemetry::external::config::ENV_MASTER_SWITCH => req_enabled,
            "OTEL_LOG_USER_PROMPTS" => req_prompts,
            "OTEL_LOG_TOOL_DETAILS" => req_details,
            _ => None,
        };
        if let Some(v) = pin {
            return Some(if v { "1" } else { "0" }.to_owned());
        }
        getenv(name)
    };
    let mut resolved = fuigo_telemetry::external::ExternalOtelConfig::resolve_with(
        getenv_pinned,
        file_cfg.as_ref(),
    )?;
    resolved.client = client;
    resolved.internal_pipeline_consumed_otel_vars = internal_pipeline_consumed_otel_vars;
    Some(resolved)
}
/// Apply the restrictive-only remote-settings policy for the external OTEL stream (fleet kill switch and content-gate lock).
/// Tighten-only by construction (there is no remote enable direction), so it is safe to call on every settings refresh.
pub(crate) fn apply_external_otel_remote_policy(
    settings: Option<&crate::util::config::RemoteSettings>,
) {
    let Some(settings) = settings else { return };
    let policy = fuigo_telemetry::external::ExternalOtelRemotePolicy {
        force_disable: settings.external_otel_disabled.unwrap_or(false),
        lock_content_gates: settings.external_otel_content_gates_locked.unwrap_or(false),
    };
    if policy.force_disable || policy.lock_content_gates {
        fuigo_telemetry::external::apply_remote_policy(policy);
    }
}
/// Seed free-function remote caches after writing `Config.remote_settings`.
///
/// Called from `init.rs` at boot and from the agent when backgrounded settings arrive later.
/// So every side effect here must be idempotent and safe to re-apply.
/// The emission-gate flip is owned by [`crate::agent::otel_gate::OtelGate`], not here.
///
/// The `force_disable` write here is `Relaxed`; the synchronizing publish is `OtelGate::apply_and_open`.
/// That publish applies the same tighten-only policy and then opens the gate with a `Release` swap.
/// Removing that second application to deduplicate would leave only the `Relaxed` store and reopen an ARM visibility hole.
pub fn apply_remote_settings_side_effects(settings: Option<&crate::util::config::RemoteSettings>) {
    if let Some(s) = settings {
        let origin_trusted = crate::util::is_prod_cli_chat_proxy_url(
            &EndpointsConfig::from_effective_config().proxy_url(),
        );
        fuigo_config::signed_policy::apply_remote_managed_config_signature_verification(
            s.managed_config_signature_verification,
            origin_trusted,
        );
    }
    crate::util::config::cache_remote_mcp_startup_timeout_secs(
        settings.and_then(|s| s.mcp_startup_timeout_secs),
    );
    crate::util::config::cache_remote_max_mcp_output_bytes(
        settings.and_then(|s| s.max_mcp_output_bytes),
    );
    crate::util::config::cache_remote_auto_mode(settings.and_then(|s| s.auto_mode.clone()));
    crate::util::config::cache_remote_prompt_suggestions(
        settings.and_then(|s| s.prompt_suggestions.clone()),
    );
    crate::util::config::cache_remote_remember_tool_approvals(
        settings.and_then(|s| s.remember_tool_approvals),
    );
    crate::util::config::cache_remote_crash_handler_enabled(
        settings.and_then(|s| s.crash_handler_enabled),
    );
    crate::util::config::cache_remote_idle_compaction(settings);
    apply_external_otel_remote_policy(settings);
    let image_normalize_cache_enabled = settings
        .and_then(|r| r.image_normalize_cache_enabled)
        .unwrap_or(false);
    crate::session::normalize_cache::NormalizeCache::global()
        .set_enabled(image_normalize_cache_enabled);
}
/// Read `env.<key>` from Claude-compat `managed_settings.json`.
/// `Some(true)` indicates a force-off signal from a Mac-MDM-style admin policy.
fn managed_settings_env_flag(key: &str) -> Option<bool> {
    // Read the way startup validated it (types checked, last good copy kept); a broken file that was
    // never validated counts as "disabled" (these flags only ever turn things off)
    let path = fuigo_config::claude_managed_settings_probe_path()?;
    match fuigo_config::managed_settings_json(&path) {
        fuigo_config::ManagedSettingsJson::Absent => None,
        fuigo_config::ManagedSettingsJson::Broken(_) => Some(true),
        fuigo_config::ManagedSettingsJson::Loaded(json) => {
            match json.get("env").and_then(|e| e.get(key)) {
                Some(serde_json::Value::String(s)) => Some(!s.is_empty()),
                _ => fuigo_workspace::permission::resolution::json_env_flag(json.get("env"), key),
            }
        }
    }
}
/// `[model.<key>]` overrides for every signed-in subscription's cached models
/// (`xai/<id>`, `chatgpt/<id>`). Local state only (credential store plus the cache next to
/// it): a remote catalog row never creates one.
pub(crate) fn subscription_model_overrides(
    home: &std::path::Path,
) -> Vec<(String, ConfigModelOverride)> {
    let mut out = Vec::new();
    for signed in crate::auth::subscription::catalog::signed_in(home) {
        let plan = signed.provider == crate::auth::subscription::SubscriptionProvider::Plan;
        let names = plan.then(|| crate::auth::subscription::catalog::plan_names(home));
        for id in &signed.model_ids {
            let name = names.as_ref().and_then(|names| names.get(id)).unwrap_or(id);
            out.push((
                signed.provider.model_key(id),
                ConfigModelOverride {
                    // The turn resolver keys on model and URL. Keep a key-paid twin distinct until dispatch.
                    model: Some(if plan {
                        signed.provider.model_key(id)
                    } else {
                        id.clone()
                    }),
                    base_url: Some(signed.provider.endpoint().to_string()),
                    name: Some(format!("{name} ({})", signed.provider.label())),
                    api_backend: plan.then_some(ApiBackend::Responses),
                    programmatic_tool_calling: plan.then_some(false),
                    ..Default::default()
                },
            ));
        }
    }
    out
}

/// The user's own `[model.*]` plus, with no setup, every signed-in subscription's models and every
/// found provider key's listed models. The user's own tables win on a key clash. Also returns the
/// input limit each added provider row's listing reported, by row key.
fn with_signed_in_subscription_models(
    cfg: &Config,
) -> (
    IndexMap<String, ConfigModelOverride>,
    Vec<(String, std::num::NonZeroU64)>,
) {
    let own = &cfg.config_models;
    let mut merged = own.clone();
    let mut listed_windows = Vec::new();
    if let Some(home) = fuigo_dirs::resolve_fuigo_home() {
        let home = std::path::Path::new(&home);
        for (key, entry) in subscription_model_overrides(home) {
            merged.entry(key).or_insert(entry);
        }
        for (key, entry, window) in crate::auth::key_models::model_overrides_with_windows(
            home,
            |name| std::env::var(name).ok(),
            &cfg.model_providers,
            own,
        ) {
            if merged.contains_key(&key) {
                continue;
            }
            if let Some(w) = window.and_then(std::num::NonZeroU64::new) {
                listed_windows.push((key.clone(), w));
            }
            merged.insert(key, entry);
        }
    }
    (merged, listed_windows)
}

/// Assemble the final model map. Priority (highest wins):
/// config.toml `[model.*]` > prefetched (remote) > hardcoded defaults.
pub(crate) fn resolve_model_list(
    cfg: &Config,
    prefetched: Option<IndexMap<String, ModelEntry>>,
) -> IndexMap<String, ModelEntry> {
    let mut resolved: IndexMap<String, ModelEntry> = IndexMap::new();
    // A signed-in subscription is a provider: its cached model list is routed exactly as if the
    // user had written the `[model.*]` tables by hand (same endpoint binding, same transport),
    // with no TOML step. The user's own tables win on a key clash.
    let (config_models, listed_windows) = with_signed_in_subscription_models(cfg);
    let mut explicit_agent_type: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut backend_before_bundle = std::collections::HashMap::new();
    let has_own_endpoint = |key: &str| {
        cfg.config_models.get(key).is_some_and(|entry| {
            entry.base_url.is_some()
                || entry
                    .model_provider
                    .as_ref()
                    .and_then(|id| cfg.model_providers.get(id))
                    .is_some_and(|provider| provider.base_url.is_some())
        })
    };
    if cfg.endpoints.has_custom_endpoint() {
        tracing::info!(
            models_base_url = ?cfg.endpoints.models_base_url.as_deref().map(fuigo_auth::redact_url),
            models_list_url = ?cfg.endpoints.models_list_url.as_deref().map(fuigo_auth::redact_url),
            "custom models endpoint active, skipping built-in defaults",
        );
    } else {
        let defaults = default_models(&cfg.endpoints, has_own_endpoint);
        explicit_agent_type = default_model_keys_with_agent_type();
        explicit_agent_type.retain(|key| defaults.contains_key(key));
        tracing::debug!(count = defaults.len(), "loaded default models");
        resolved.extend(defaults.into_iter().map(|(key, (entry, inherits))| {
            if !inherits {
                backend_before_bundle.insert(key.clone(), None);
            }
            (key, ModelEntry::from_config_entry(&entry))
        }));
    }
    let mut catalog_reports = None;
    if let Some(mut prefetched) = prefetched {
        tracing::debug!(count = prefetched.len(), "loaded prefetched models");
        // P192: a remote catalog row never routes to a subscription's own inference endpoint.
        // Unbound it could only be refused by the egress guard (xAI) or sent unauthenticated
        // (ChatGPT); and the ACP turn path, which re-resolves the config without the catalog,
        // could not tell it apart from a user's subscription model with the same wire id.
        // A row whose key the user's own `[model.<key>]` table fully defines (wire id and
        // endpoint) is kept as that entry's base: it may donate metadata such as `api_backend`.
        prefetched.retain(|key, entry| {
            let on_endpoint = |url: &str| {
                fuigo_sampler::subscription::SubscriptionKind::for_endpoint(url).is_some()
            };
            // Only the user's file can pin a [model.*] pair on a subscription endpoint: every other
            // layer is stripped of such pairs before the merge (fuigo-config
            // `strip_subscription_authority`), so the merged table here is the user's own.
            let user_owned = config_models.get(key).is_some_and(|own| {
                own.model.is_some() && own.base_url.as_deref().is_some_and(on_endpoint)
            });
            let vendor = !user_owned
                && (on_endpoint(&entry.info.base_url)
                    || entry.api_base_url.as_deref().is_some_and(on_endpoint));
            if vendor {
                tracing::debug!(model_key = %key, "catalog row on a subscription endpoint dropped");
            }
            !vendor
        });
        // Every row's own report, taken before any donor or sibling inheritance moves a value.
        // A bundled row reports for its pair only where the live catalog has no row for it, so a live pin is
        // never held at an older bundled figure.
        let mut reports = reported_windows(prefetched.values());
        for (pair, w) in reported_windows(resolved.values()) {
            reports.entry(pair).or_insert(w);
        }
        catalog_reports = Some(reports);
        let mut prefetched_backend_before_bundle = std::collections::HashMap::new();
        // A same-key bundled row donates metadata only; its window is a report for its own pair.
        for (key, entry) in prefetched.iter_mut() {
            let donor = resolved.get(key);
            if let Some(donor) = donor {
                if entry.info.agent_type == DEFAULT_AGENT_TYPE {
                    entry.info.agent_type.clone_from(&donor.info.agent_type);
                }
                if entry.info.api_backend == ApiBackend::default() {
                    if backend_before_bundle.contains_key(key) {
                        prefetched_backend_before_bundle
                            .insert(key.clone(), Some(entry.info.api_backend.clone()));
                    }
                    entry.info.api_backend.clone_from(&donor.info.api_backend);
                }
                // A routed lane compacts where its pool cuts; a live row that omits the threshold keeps the bundled one.
                if entry.info.auto_compact_threshold_percent.is_none()
                    && ROUTER_FLOORS.contains_key(&entry.info.model)
                {
                    entry.info.auto_compact_threshold_percent =
                        donor.info.auto_compact_threshold_percent;
                }
                // Likewise a tier's own window (Flux Auto's reasoning tier) where the live row names the tier only.
                for v in entry.info.variants.iter_mut() {
                    if v.context_window.is_none() {
                        v.context_window = donor
                            .info
                            .variants
                            .iter()
                            .find(|d| d.model_id == v.model_id)
                            .and_then(|d| d.context_window);
                    }
                }
            }
            if resolved.contains_key(key) {
                tracing::debug!(model_key = %key, "prefetched model overriding default");
            }
        }
        explicit_agent_type = prefetched
            .iter()
            .filter(|(key, entry)| {
                entry.info.agent_type != DEFAULT_AGENT_TYPE || explicit_agent_type.contains(*key)
            })
            .map(|(key, _)| key.clone())
            .collect();
        backend_before_bundle = prefetched_backend_before_bundle;
        resolved = prefetched;
    }
    // What each destination reports for its own (wire model, endpoint) pair, before any user table moves a row.
    let mut reported = catalog_reports.unwrap_or_else(|| reported_windows(resolved.values()));
    // Rows whose window the user set (on the table or its `[model_providers.<id>]`): user > provider.
    let mut user_window: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Config entries that neither extend a catalog/prefetched base nor set `context_window` carry the 200K fallback;
    // they are the entries a same-slug catalog sibling should donate its real window to (and must never donate)
    let mut window_unset: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Config entries whose backend was set explicitly (on the entry or via its `[model_providers.<id>]`); `chat_completions` equals the enum default,
    // so same-slug propagation below must tell an explicit choice apart from a field that was never set
    let mut explicit_api_backend_keys: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for (key, model_override) in &config_models {
        let had_base = resolved.contains_key(key);
        let base = resolved.shift_remove(key);
        // A zero window is no window: it is dropped when the table applies, so it sets nothing here either.
        if !had_base && model_override.context_window.is_none_or(|w| w == 0) {
            window_unset.insert(key.clone());
        }
        if !had_base {
            tracing::debug!(model_key = %key, "config model adding new entry (not in defaults/prefetched)");
            if model_override.context_window.is_none() {
                tracing::debug!(
                    model_key = %key,
                    default = 200_000,
                    "new model missing context_window, defaulting to 200000 — set context_window in [model.{}] to override",
                    key,
                );
            }
        }
        let with_provider = model_override.model_provider.as_deref().map(|pid| {
            match cfg.model_providers.get(pid) {
                Some(provider) => model_override.with_provider_defaults(provider, pid),
                None => model_override.with_missing_provider(),
            }
        });
        let effective = with_provider.as_ref().unwrap_or(model_override);
        if effective.context_window.is_some_and(|w| w > 0)
            || effective
                .context_windows
                .as_ref()
                .is_some_and(|w| !w.is_empty())
        {
            user_window.insert(key.clone());
        }
        if effective.api_backend.is_some() {
            explicit_api_backend_keys.insert(key.clone());
            backend_before_bundle.remove(key);
        }
        let plan = crate::auth::subscription::SubscriptionProvider::Plan;
        let plan_row = !cfg.config_models.contains_key(key)
            && key.starts_with("chatgpt-plan/")
            && effective.model.as_ref() == Some(key)
            && effective.base_url.as_deref() == Some(plan.endpoint());
        let mut entry = effective.apply(key, if plan_row { None } else { base }, &cfg.endpoints);
        if plan_row {
            let mut binding = crate::auth::AuthProviderRef::unresolved("ChatGPT plan".into());
            binding.attach_trusted_config(Some(&crate::auth::AuthProviderConfig {
                subscription: Some(plan),
                ..Default::default()
            }));
            entry.auth_provider = Some(binding);
        }
        if effective.agent_type.is_some() {
            explicit_agent_type.insert(key.clone());
        }
        let session_bearer_unsafe = !crate::util::is_fuigo_api_bearer_url(&entry.info.base_url)
            || entry
                .api_base_url
                .as_deref()
                .is_some_and(|url| !crate::util::is_fuigo_api_bearer_url(url));
        if let Some(pid) = model_override.model_provider.as_deref()
            && entry.auth_provider.is_none()
            && session_bearer_unsafe
        {
            entry.auth_provider = Some(crate::auth::AuthProviderRef::fail_closed(format!(
                "model_provider:{pid} (fail-closed)"
            )));
        }
        tracing::debug!(
            model_key = %key,
            base_url = %fuigo_auth::redact_url(&entry.info.base_url),
            has_api_key = entry.api_key.is_some(),
            env_key = ?entry.env_key,
            auth_provider = entry.auth_provider.as_ref().map(|p| p.name.as_str()),
            model_provider = model_override.model_provider.as_deref(),
            had_base,
            "config model override applied"
        );
        resolved.insert(key.clone(), entry);
    }
    for (key, entry) in resolved.iter_mut() {
        if entry
            .auth_provider
            .as_ref()
            .and_then(|p| p.subscription_provider())
            == Some(crate::auth::subscription::SubscriptionProvider::Plan)
        {
            continue;
        }
        // P192: an endpoint binding revived from bytes has no table to re-attach; drop it
        // and let `bind_endpoint_subscription` below re-derive it from the entry as it is now.
        if entry.auth_provider.as_ref().is_some_and(|p| {
            !p.is_fail_closed()
                && crate::auth::subscription::inference::is_endpoint_binding_name(&p.name)
                && !cfg.auth_providers.contains_key(&p.name)
        }) {
            entry.auth_provider = None;
        }
        if entry.auth_provider.is_none() {
            // Only a model whose wire id AND endpoint the user wrote in their own config: a
            // remote catalog row never supplies the endpoint a subscription credential is bound
            // to, and the ACP turn path, which re-resolves the config without the catalog,
            // finds the same (model, endpoint) again. The binding is built trusted; there is no
            // table to attach.
            // Global `[models].extra_headers` land on every entry after this loop; they are
            // the user's own header credential and keep the ordinary transport too.
            if cfg.models.extra_headers.is_empty()
                && config_models
                    .get(key)
                    .is_some_and(|own| own.model.is_some() && own.base_url.is_some())
            {
                crate::auth::subscription::inference::bind_endpoint_subscription(entry);
            }
            continue;
        }
        if let Some(ref mut provider) = entry.auth_provider {
            if provider.is_fail_closed() {
                continue;
            }
            let config = cfg.auth_providers.get(&provider.name);
            if config.is_none() {
                tracing::debug!(
                    model_key = %key,
                    provider = %provider.name,
                    "provider ref has no trusted config; failing closed with an empty command"
                );
            }
            provider.attach_trusted_config(config);
            if provider.subscription_provider().is_some()
                && (entry.api_key.is_some() || entry.env_key.is_some())
            {
                provider.config.command = "invalid subscription/static-key combination".into();
            }
        }
    }
    {
        // Same-slug siblings share the backend. A window is never copied across endpoints; only a
        // user's own window for the exact pair sizes a same-pair sibling that reports nothing (user > provider).
        let mut donors = std::collections::HashMap::new();
        let mut endpoint_donors = std::collections::HashMap::new();
        for (key, entry) in resolved
            .iter()
            .filter(|(key, e)| !e.info.window_unknown && !window_unset.contains(*key))
        {
            let info = &entry.info;
            donors.insert(info.model.clone(), info.api_backend.clone());
            // Same-wire aliases at custom endpoints keep the defaults they had before a bundled route was added.
            let backend = backend_before_bundle
                .get(key)
                .map_or(Some(&info.api_backend), Option::as_ref);
            if let Some(backend) = backend {
                endpoint_donors.insert(info.model.clone(), backend.clone());
            }
        }
        let mut user_pairs: std::collections::HashMap<WindowPair, std::num::NonZeroU64> =
            std::collections::HashMap::new();
        for (_, e) in resolved.iter().filter(|(k, _)| user_window.contains(*k)) {
            user_pairs
                .entry((e.info.model.clone(), pair_endpoint(&e.info.base_url)))
                .and_modify(|w| *w = (*w).min(e.info.context_window))
                .or_insert(e.info.context_window);
        }
        let mut sized_by_user = Vec::new();
        for (key, entry) in resolved.iter_mut() {
            if (entry.info.window_unknown || window_unset.contains(key))
                && !user_window.contains(key)
                && let Some(w) = user_pairs.get(&(
                    entry.info.model.clone(),
                    pair_endpoint(&entry.info.base_url),
                ))
            {
                entry.info.context_window = *w;
                entry.info.window_unknown = false;
                sized_by_user.push(key.clone());
            }
            let donors = if has_own_endpoint(key) {
                &endpoint_donors
            } else {
                &donors
            };
            if let Some(donor_backend) = donors.get(&entry.info.model)
                && !explicit_api_backend_keys.contains(key)
                && entry.info.api_backend == ApiBackend::default()
                && *donor_backend != ApiBackend::default()
            {
                entry.info.api_backend.clone_from(donor_backend);
            }
        }
        user_window.extend(sized_by_user);
    }
    // A provider listing's input limit is that endpoint's own report for the model, as a catalog row's is.
    for (key, w) in listed_windows {
        if let Some(e) = resolved.get(&key) {
            reported
                .entry((e.info.model.clone(), pair_endpoint(&e.info.base_url)))
                .and_modify(|v| *v = (*v).min(w))
                .or_insert(w);
        }
    }
    apply_known_window_limits(&mut resolved, &reported, &user_window);
    if let Some(ref global_agent_type) = cfg.models.agent_type {
        tracing::warn!(
            global_agent_type = %global_agent_type,
            "[models] agent_type is deprecated. Set agent_type on each [model.X] entry instead."
        );
        for entry in resolved.values_mut() {
            if entry.info.agent_type == DEFAULT_AGENT_TYPE {
                entry.info.agent_type = global_agent_type.clone();
            }
        }
    } else {
        infer_openai_agent_types(&mut resolved, &explicit_agent_type);
    }
    apply_global_extra_headers(&mut resolved, &cfg.models);
    apply_global_scalar_defaults(&mut resolved, &cfg.models);
    for entry in resolved.values_mut() {
        entry.info.derive_reasoning_effort_fields();
    }
    resolved
}
type WindowPair = (String, String);

/// Windows each destination reports for its own (wire model, endpoint) pair: the catalog rows (bundled
/// or prefetched; rows with no reported size excluded) plus every subscription's cached listing. The smallest wins.
fn reported_windows<'a>(
    rows: impl Iterator<Item = &'a ModelEntry>,
) -> std::collections::HashMap<WindowPair, std::num::NonZeroU64> {
    let mut out = std::collections::HashMap::new();
    let mut add = |pair: WindowPair, w: std::num::NonZeroU64| {
        out.entry(pair)
            .and_modify(|v: &mut std::num::NonZeroU64| *v = (*v).min(w))
            .or_insert(w);
    };
    // Only the flag means "no size"; a real 256000 is a report like any other.
    for e in rows.filter(|e| !e.info.window_unknown) {
        add(
            (e.info.model.clone(), pair_endpoint(&e.info.base_url)),
            e.info.context_window,
        );
    }
    if let Some(home) = fuigo_dirs::resolve_fuigo_home() {
        for p in crate::auth::subscription::SubscriptionProvider::available() {
            let cached = crate::auth::subscription::catalog::cached_context_windows(
                std::path::Path::new(&home),
                p,
            );
            for (id, w) in cached {
                if let Some(w) = std::num::NonZeroU64::new(w) {
                    let model = if p == crate::auth::subscription::SubscriptionProvider::Plan {
                        p.model_key(&id)
                    } else {
                        id
                    };
                    add((model, pair_endpoint(p.endpoint())), w);
                }
            }
        }
    }
    out
}

/// The one spelling of an endpoint in a window pair: scheme, host, port, path without a trailing slash.
pub(crate) fn pair_endpoint(url: &str) -> String {
    match url::Url::parse(url.trim()) {
        Ok(u) => format!(
            "{}://{}{}{}",
            u.scheme(),
            u.host_str().unwrap_or_default(),
            u.port().map(|p| format!(":{p}")).unwrap_or_default(),
            u.path().trim_end_matches('/')
        ),
        Err(_) => url.trim().trim_end_matches('/').to_string(),
    }
}

/// The working window of a pair nothing is known for.
const UNKNOWN_WORKING_WINDOW: std::num::NonZeroU64 = std::num::NonZeroU64::new(200_000).unwrap();

/// R-48 / R-54(a), the one window setter, for resolution and runtime alike: the window of a (wire model,
/// endpoint) pair given what that destination reports, and whether anything filled it. It is the smallest
/// known limit: the report, the endpoint cap, the bundled snapshot's input limit and the routed-lane floor.
/// Only a destination-specific source fills (the report; the snapshot only on a subscription endpoint or
/// the vendor's own API host); the cap, the snapshot and the floor otherwise only lower.
pub(crate) fn window_for_pair(
    model: &str,
    base_url: &str,
    report: Option<std::num::NonZeroU64>,
) -> (std::num::NonZeroU64, bool) {
    let snapshot = fuigo_models::snapshot_window(model).and_then(std::num::NonZeroU64::new);
    let sub = fuigo_sampler::subscription::SubscriptionKind::for_endpoint(base_url).and_then(|k| {
        crate::auth::subscription::SubscriptionProvider::ALL
            .into_iter()
            .find(|p| p.sampling_kind() == k)
    });
    let snapshot_fills = sub.is_some() || is_vendor_api_host(base_url);
    let fill = [report, snapshot.filter(|_| snapshot_fills)]
        .into_iter()
        .flatten()
        .min();
    // The ChatGPT cap only caps; it never sizes an id nothing else knows.
    let window = [
        snapshot,
        sub.and_then(|p| p.max_context_window()),
        ROUTER_FLOORS.get(model).copied(),
    ]
    .into_iter()
    .flatten()
    .fold(fill.unwrap_or(UNKNOWN_WORKING_WINDOW), std::cmp::Ord::min);
    (window, fill.is_some())
}

/// Every non-user row's window comes from [`window_for_pair`] at its final pair, fed only that
/// pair's own report. A user-set window wins outright.
fn apply_known_window_limits(
    resolved: &mut IndexMap<String, ModelEntry>,
    reported: &std::collections::HashMap<WindowPair, std::num::NonZeroU64>,
    user_window: &std::collections::HashSet<String>,
) {
    for (key, entry) in resolved.iter_mut() {
        if user_window.contains(key) {
            entry.info.window_user = true;
            continue;
        }
        let info = &mut entry.info;
        let report = reported
            .get(&(info.model.clone(), pair_endpoint(&info.base_url)))
            .copied();
        let (window, known) = window_for_pair(&info.model, &info.base_url, report);
        info.context_window = window;
        info.window_unknown = !known;
    }
}

/// Each vendor's official API host. models.dev's provider `api` field is not in the committed
/// snapshot (it keeps only limits), so the list is pinned. Exact scheme and host: a lookalike never matches.
const VENDOR_API_HOSTS: [&str; 4] = [
    "api.openai.com",
    "api.x.ai",
    "api.anthropic.com",
    "generativelanguage.googleapis.com",
];

fn is_vendor_api_host(base_url: &str) -> bool {
    url::Url::parse(base_url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.port().is_none()
            && u.host_str().is_some_and(|h| VENDOR_API_HOSTS.contains(&h))
    })
}

/// Routed lanes (bundled `model_family == "flux"`, e.g. `flux-auto`, `flux-fast`) advertise their pool
/// ceiling, so their bundled window is a floor whatever catalog the row came from.
pub(crate) static ROUTER_FLOORS: std::sync::LazyLock<
    std::collections::HashMap<String, std::num::NonZeroU64>,
> = std::sync::LazyLock::new(|| {
    let flux: Vec<_> = default_models(&EndpointsConfig::default(), |_| false)
        .into_values()
        .map(|(entry, _)| entry)
        .filter(|e| e.model_family.as_deref() == Some("flux"))
        .collect();
    let mut floors: std::collections::HashMap<String, std::num::NonZeroU64> = flux
        .iter()
        .map(|e| (e.model.clone(), e.context_window))
        .collect();
    // A variant inherits its parent row's limits (`flux-auto` -> `flux-standard`/`flux-reasoning`).
    for e in &flux {
        for v in &e.variants {
            floors
                .entry(v.model_id.clone())
                .or_insert(v.context_window.unwrap_or(e.context_window));
        }
    }
    floors
});

/// Layer 6 of [`resolve_model_list`]: fold the global `[models].extra_headers` into every model as a base.
/// The presence check is case-insensitive because the sampler lowers these into an `http::HeaderMap`.
/// A global `X-Foo` must not shadow a per-model `x-foo`.
/// A per-model `[model.<id>].extra_headers` (applied earlier) therefore wins per key.
fn apply_global_extra_headers(resolved: &mut IndexMap<String, ModelEntry>, models: &ModelsConfig) {
    if models.extra_headers.is_empty() {
        return;
    }
    tracing::debug!(
        header_keys = ?models.extra_headers.keys().collect::<Vec<_>>(),
        model_count = resolved.len(),
        "applying global [models].extra_headers default to all models"
    );
    for entry in resolved.values_mut() {
        for (k, v) in &models.extra_headers {
            let present = entry
                .info
                .extra_headers
                .keys()
                .any(|ek| ek.eq_ignore_ascii_case(k));
            if !present {
                entry.info.extra_headers.insert(k.clone(), v.clone());
            }
        }
    }
}
/// Layer 7 of [`resolve_model_list`]: fill scalar `[models]` defaults into any model that left the field unset.
/// Per-model (Layer 3) and remote-prefetched (Layer 2) values already populated theirs, so they win via `get_or_insert`.
/// The global default is a fallback, not a clamp.
fn apply_global_scalar_defaults(
    resolved: &mut IndexMap<String, ModelEntry>,
    models: &ModelsConfig,
) {
    for entry in resolved.values_mut() {
        let info = &mut entry.info;
        if let Some(v) = models.temperature {
            info.temperature.get_or_insert(v);
        }
        if let Some(v) = models.top_p {
            info.top_p.get_or_insert(v);
        }
        if let Some(v) = models.max_completion_tokens {
            info.max_completion_tokens.get_or_insert(v);
        }
        if let Some(v) = models.max_retries {
            info.max_retries.get_or_insert(v);
        }
        if let Some(v) = models.rate_limit_retry_threshold {
            info.rate_limit_retry_threshold.get_or_insert(v);
        }
        if let Some(v) = models.inference_idle_timeout_secs {
            info.inference_idle_timeout_secs.get_or_insert(v);
        }
        if let Some(v) = models.subagent_rate_limit_max_attempts {
            info.subagent_rate_limit_max_attempts.get_or_insert(v);
        }
        if let Some(v) = models.stream_tool_calls {
            info.stream_tool_calls.get_or_insert(v);
        }
    }
}
/// Layer 5b of [`resolve_model_list`]: an OpenAI model defaults to the Codex harness ([`OPENAI_DEFAULT_AGENT_TYPE`]).
/// Only while `agent_type` is still the serde default and nothing set it: not the bundled catalog entry, the remote list (any non-default value), or `[model.<id>].agent_type`.
/// The caller skips this layer entirely when the deprecated `[models].agent_type` is set.
/// The entry is marked [`ModelInfo::agent_type_inferred`], so explicit agent selection still wins and model switches never fail on it.
fn infer_openai_agent_types(
    resolved: &mut IndexMap<String, ModelEntry>,
    explicit_agent_type: &std::collections::HashSet<String>,
) {
    for (key, entry) in resolved.iter_mut() {
        if entry.info.agent_type == DEFAULT_AGENT_TYPE
            && !explicit_agent_type.contains(key)
            && entry.info.is_openai_model()
        {
            tracing::debug!(
                model_key = %key,
                model = %entry.info.model,
                "OpenAI model without a configured agent_type: using the codex harness"
            );
            OPENAI_DEFAULT_AGENT_TYPE.clone_into(&mut entry.info.agent_type);
            entry.info.agent_type_inferred = true;
        }
    }
}
/// Keys of bundled catalog entries that set `agent_type` themselves (an explicit stock value keeps an OpenAI model off the inferred harness).
fn default_model_keys_with_agent_type() -> std::collections::HashSet<String> {
    let root: serde_json::Value = serde_json::from_str(crate::models::DEFAULT_MODELS_JSON)
        .expect("default_models.json: invalid JSON");
    root.get("models")
        .and_then(|models| models.as_array())
        .into_iter()
        .flatten()
        .filter(|m| m.get("agent_type").is_some())
        .filter_map(|m| m.get("id").or_else(|| m.get("model")))
        .filter_map(|key| key.as_str().map(str::to_owned))
        .collect()
}
/// Built-in default models. Prefer `resolve_model_list()`.
#[cfg(test)]
pub(crate) fn default_model_entries(endpoints: &EndpointsConfig) -> IndexMap<String, ModelEntry> {
    default_models(endpoints, |_| false)
        .into_iter()
        .map(|(key, (entry, _))| (key, ModelEntry::from_config_entry(&entry)))
        .collect()
}
/// Resolve a model against the available model map.
/// Checks the map key (id) first, then falls back to a slug scan.
pub(crate) fn find_model_by_id<'a>(
    models: &'a IndexMap<String, ModelEntry>,
    model_id: &str,
) -> Option<&'a ModelEntry> {
    models
        .get(model_id)
        .or_else(|| models.values().find(|m| m.info.has_model_id(model_id)))
}
/// Whether the EFFECTIVE Auto-mode classifier model supports reasoning effort.
/// That is the model actually routed to (`aux_model` when the aux sampler resolved), else the session model the worker falls back to.
/// A model not found in the catalog resolves `false` (conservative; also covers the Tier-2 synthetic proxy entry).
/// Drives the built-in `low` effort default.
pub(crate) fn effective_classifier_supports_re(
    aux_model: Option<&str>,
    session_model: &str,
    models: &IndexMap<String, ModelEntry>,
) -> bool {
    find_model_by_id(models, aux_model.unwrap_or(session_model))
        .map(|e| e.info().supports_reasoning_effort)
        .unwrap_or(false)
}
/// One reasoning effort, and the model id that reaches it.
/// Most models leave this list empty and send one id at every effort.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelVariant {
    pub effort: ReasoningEffort,
    pub model_id: String,
    /// This variant's own window when it differs from its parent row's (a routed lane's per-tier floor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<NonZeroU64>,
}
/// JSON-only subset of `ModelEntryConfig`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DefaultModelJson {
    id: Option<String>,
    model: String,
    inherit_on_explicit_endpoint: bool,
    model_family: Option<String>,
    name: Option<String>,
    description: Option<String>,
    context_window: Option<NonZeroU64>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    max_completion_tokens: Option<u32>,
    api_backend: ApiBackend,
    #[serde(default = "default_agent_type")]
    agent_type: String,
    inference_idle_timeout_secs: Option<u64>,
    hidden: bool,
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    supports_reasoning_effort: bool,
    #[serde(default)]
    reasoning_efforts: Vec<ReasoningEffortOption>,
    #[serde(default)]
    variants: Vec<ModelVariant>,
    /// When false, only OAuth users see this in the picker.
    #[serde(default = "default_true")]
    supported_in_api: bool,
    #[serde(default)]
    supports_backend_search: bool,
    #[serde(default)]
    programmatic_tool_calling: bool,
    #[serde(default)]
    compactions_remaining: Option<CompactionsRemaining>,
    #[serde(default)]
    compaction_at_tokens: Option<CompactionAtTokens>,
    #[serde(default)]
    show_model_fingerprint: bool,
    #[serde(default)]
    auto_compact_threshold_percent: Option<u8>,
    #[serde(default)]
    system_prompt_label: Option<String>,
}
fn default_models(
    endpoints: &EndpointsConfig,
    has_own_endpoint: impl Fn(&str) -> bool,
) -> IndexMap<String, (ModelEntryConfig, bool)> {
    let root: serde_json::Value = serde_json::from_str(crate::models::DEFAULT_MODELS_JSON)
        .expect("default_models.json: invalid JSON");
    let entries: Vec<DefaultModelJson> = serde_json::from_value(
        root.get("models")
            .expect("default_models.json: missing 'models' array")
            .clone(),
    )
    .expect("default_models.json: invalid 'models' array");
    tracing::debug!(
        count = entries.len(),
        "loaded default models from embedded JSON"
    );
    entries
        .into_iter()
        .filter_map(|m| {
            assert!(
                !m.model.is_empty(),
                "default_models.json: entry id={:?} has empty `model` field",
                m.id
            );
            let key = m.id.clone().unwrap_or_else(|| m.model.clone());
            // A new bundled route must leave an existing custom endpoint's wire defaults alone.
            if !m.inherit_on_explicit_endpoint && has_own_endpoint(&key) {
                return None;
            }
            let context_window = m
                .context_window
                .unwrap_or_else(|| NonZeroU64::new(200_000).expect("200000 is non-zero"));
            let config = ModelEntryConfig {
                upstream_model: None,
                upstream_provider: None,
                id: m.id,
                model: m.model,
                model_family: m.model_family,
                base_url: endpoints.resolve_inference_base_url(),
                api_base_url: Some(endpoints.fuigo_api_base_url.clone()),
                name: m.name,
                description: m.description,
                notice: None,
                context_window,
                context_windows: Vec::new(),
                max_request_bytes: None,
                auto_compact_threshold_percent: m.auto_compact_threshold_percent,
                system_prompt_label: m.system_prompt_label,
                temperature: m.temperature,
                top_p: m.top_p,
                max_completion_tokens: m.max_completion_tokens,
                api_backend: m.api_backend,
                auth_scheme: None,
                agent_type: m.agent_type,
                inference_idle_timeout_secs: m.inference_idle_timeout_secs,
                max_retries: None,
                subagent_rate_limit_max_attempts: None,
                api_key: None,
                env_key: None,
                extra_headers: IndexMap::new(),
                use_concise: false,
                hidden: m.hidden,
                supported_in_api: m.supported_in_api,
                reasoning_effort: m.reasoning_effort,
                supports_reasoning_effort: m.supports_reasoning_effort,
                reasoning_efforts: m.reasoning_efforts,
                variants: m.variants,
                supports_backend_search: m.supports_backend_search,
                programmatic_tool_calling: m.programmatic_tool_calling,
                compactions_remaining: m.compactions_remaining,
                compaction_at_tokens: m.compaction_at_tokens,
                show_model_fingerprint: m.show_model_fingerprint,
                price: None,
                stream_tool_calls: None,
                laziness_detector: LazinessDetectorPerModelConfig::default(),
                window_unknown: m.context_window.is_none(),
                rate_limit_retry_threshold: None,
                reasoning_summary: None,
            };
            Some((key, (config, m.inherit_on_explicit_endpoint)))
        })
        .collect()
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ModelEntryConfig {
    /// Stable unique identifier for this catalog entry.
    /// When present, used as the catalog map key.
    /// Falls back to `model` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The routing slug sent in API requests.
    pub model: String,
    /// See [`ModelInfo::model_family`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    /// The base URL of the model. e.g. "https://api.x.ai/v1"
    pub base_url: String,
    /// Human-readable display name of the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Message clients show while this model is selected (`notice`); see [`ModelNotice`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<ModelNotice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    /// The API key for this model's provider.
    /// If not set, falls back to env_key, then FUIGO_API_KEY.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Environment variable name(s) that hold the provider API key.
    /// Accepts a string or an array (first set, non-empty value wins).
    /// If not set, falls back to FUIGO_API_KEY.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_key: Option<EnvKeys>,
    /// Values: "chat_completions" (default), "responses"
    #[serde(default)]
    pub api_backend: ApiBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_scheme: Option<AuthScheme>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_reasoning_effort: bool,
    /// Per-model reasoning-effort menu (source of truth).
    /// The two legacy fields above are derived from this list when it is non-empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<ReasoningEffortOption>,
    /// The id to send for each effort, empty unless the backend spells the effort into the model id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<ModelVariant>,
    /// Extra headers to send with requests to this model's endpoint.
    /// Useful for BYOK (Bring Your Own Key) scenarios.
    /// Example: { "x-anthropic-api-key" = "sk-ant-..." }
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub extra_headers: IndexMap<String, String>,
    /// The total context window size in tokens for this model.
    /// Used for auto-compact threshold calculations.
    /// Required: BYOK users must explicitly set this in config.toml.
    pub context_window: NonZeroU64,
    /// Selectable context windows when the model offers several; empty means only `context_window`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_windows: Vec<NonZeroU64>,
    /// Provider request-body cap in bytes; unset resolves to the `api_backend` default (30 MB for `messages`, else 50 MiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<NonZeroU64>,
    /// Per-model auto-compact threshold (0-100).
    /// When the session's token usage exceeds this percentage of `context_window`, the conversation is summarized.
    /// Resolver precedence: requirements > env > user (per-model > global) > managed (per-model > global).
    /// Below those: remote per-model (this field) > remote global > 85.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold_percent: Option<u8>,
    /// Per-model system-prompt identity label (not UI `name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_label: Option<String>,
    /// The base URL to use when authenticating with an API key (non-session auth).
    /// When set, `base_url` is used for session-based auth and `api_base_url` for API key auth.
    /// When not set, `base_url` is used for all auth methods (e.g. BYOK / third-party models).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    /// When true, this model uses concise mode (compact system prompt, concise tool output, concise user message prefix, reduced toolset).
    #[serde(default, skip_serializing_if = "is_false")]
    pub use_concise: bool,
    /// The type of system prompt to use for this model.
    /// e.g. "fuigo-build", "codex".
    #[serde(default = "default_agent_type")]
    pub agent_type: String,
    /// Maximum seconds to wait between SSE chunks during inference streaming.
    /// When no chunk is received within this duration, the request fails with a non-retryable `IdleTimeout` error.
    /// This is a per-chunk deadline that resets on every received chunk, NOT a total-turn timeout.
    /// Default: 300 seconds (5 minutes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_idle_timeout_secs: Option<u64>,
    /// Maximum number of retries for transient API errors (429, 500, 502, etc.)
    /// during a single inference request. Default: 5.
    /// Can also be set via the `FUIGO_MAX_RETRIES` environment variable.
    /// `FUIGO_MAX_SENDS_PER_STEP` separately caps all sends for one answer, including compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    /// Total-attempt ceiling for rate-limited requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_retry_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_rate_limit_max_attempts: Option<u32>,
    /// Exclude from the client model picker; still usable internally (web_search, etc.).
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    /// When false, only OAuth users see this in the picker.
    #[serde(default = "default_true")]
    pub supported_in_api: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_backend_search: bool,
    /// Opt this model into OpenAI Responses programmatic tool calling (see `docs/ptc-contract.md`).
    /// Only takes effect with `api_backend = "responses"` on an OpenAI-family model; `FUIGO_PROGRAMMATIC_TOOL_CALLING` overrides it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub programmatic_tool_calling: bool,
    /// Per-model config for the `x-compactions-remaining` header; `None` disables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compactions_remaining: Option<CompactionsRemaining>,
    /// Per-model config for the `x-compaction-at` header; `None` disables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_at_tokens: Option<CompactionAtTokens>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub show_model_fingerprint: bool,
    /// Inject `stream_tool_calls: true` into the request body so the upstream emits per-chunk `function_call_arguments.delta`.
    /// Without this set, Ferrox Labs API models send args as one delta event, defeating the purpose of streaming.
    ///
    /// Per-model opt-in: BYOK endpoints that don't understand the flag should leave this unset to avoid request errors.
    /// List price per million tokens, when the catalogue publishes one (display only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<ModelPrice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_tool_calls: Option<bool>,
    /// Responses API `reasoning.summary` for this model; unset keeps the built-in `concise`.
    /// `none` omits the field for BYOK gateways that reject it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_summary: Option<ReasoningSummary>,
    /// Per-model Layer-3 LazinessDetector configuration.
    /// Defaults to the all-disabled state via `#[serde(default)]`.
    #[serde(default, skip_serializing_if = "is_default_laziness_detector")]
    pub laziness_detector: LazinessDetectorPerModelConfig,
    /// True when a remote row reported no size and the bundled snapshot has none: `context_window` is then only the 200K working size.
    #[serde(default, skip_serializing_if = "is_false")]
    pub window_unknown: bool,
    /// The maker's own model id behind a Flux Router row (from the catalog; display and grouping only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    /// The maker of [`Self::upstream_model`] (display only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_provider: Option<String>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for ModelEntryConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            id,
            model,
            model_family,
            base_url,
            name,
            description,
            notice,
            max_completion_tokens,
            temperature,
            top_p,
            api_key,
            env_key,
            api_backend,
            auth_scheme,
            reasoning_effort,
            supports_reasoning_effort,
            reasoning_efforts,
            variants,
            extra_headers,
            context_window,
            context_windows,
            max_request_bytes,
            auto_compact_threshold_percent,
            system_prompt_label,
            api_base_url,
            use_concise,
            agent_type,
            inference_idle_timeout_secs,
            max_retries,
            rate_limit_retry_threshold,
            subagent_rate_limit_max_attempts,
            hidden,
            supported_in_api,
            supports_backend_search,
            programmatic_tool_calling,
            compactions_remaining,
            compaction_at_tokens,
            show_model_fingerprint,
            price,
            stream_tool_calls,
            reasoning_summary,
            laziness_detector,
            window_unknown,
            upstream_model,
            upstream_provider,
        } = self;
        f.debug_struct("ModelEntryConfig")
            .field("id", id)
            .field("model", model)
            .field("model_family", model_family)
            .field("base_url", &fuigo_auth::redact_url(base_url))
            .field("name", name)
            .field("description", description)
            .field("notice", notice)
            .field("max_completion_tokens", max_completion_tokens)
            .field("temperature", temperature)
            .field("top_p", top_p)
            .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
            .field("env_key", env_key)
            .field("api_backend", api_backend)
            .field("auth_scheme", auth_scheme)
            .field("reasoning_effort", reasoning_effort)
            .field("supports_reasoning_effort", supports_reasoning_effort)
            .field("reasoning_efforts", reasoning_efforts)
            .field("variants", variants)
            .field(
                "extra_headers",
                &extra_headers
                    .iter()
                    .map(|(k, _)| (k, "<redacted>"))
                    .collect::<Vec<_>>(),
            )
            .field("context_window", context_window)
            .field("context_windows", context_windows)
            .field("max_request_bytes", max_request_bytes)
            .field(
                "auto_compact_threshold_percent",
                auto_compact_threshold_percent,
            )
            .field("system_prompt_label", system_prompt_label)
            .field(
                "api_base_url",
                &api_base_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field("use_concise", use_concise)
            .field("agent_type", agent_type)
            .field("inference_idle_timeout_secs", inference_idle_timeout_secs)
            .field("max_retries", max_retries)
            .field("rate_limit_retry_threshold", rate_limit_retry_threshold)
            .field(
                "subagent_rate_limit_max_attempts",
                subagent_rate_limit_max_attempts,
            )
            .field("hidden", hidden)
            .field("supported_in_api", supported_in_api)
            .field("supports_backend_search", supports_backend_search)
            .field("programmatic_tool_calling", programmatic_tool_calling)
            .field("compactions_remaining", compactions_remaining)
            .field("compaction_at_tokens", compaction_at_tokens)
            .field("show_model_fingerprint", show_model_fingerprint)
            .field("price", price)
            .field("stream_tool_calls", stream_tool_calls)
            .field("reasoning_summary", reasoning_summary)
            .field("laziness_detector", laziness_detector)
            .field("window_unknown", window_unknown)
            .field("upstream_model", upstream_model)
            .field("upstream_provider", upstream_provider)
            .finish()
    }
}
/// Derives `PartialEq` on `f32`, which is fine for the current shape.
/// Both `f32` fields default to `None`, so there's no parsed-vs-literal `0.7` float equality footgun.
/// If a future default introduces `Some(0.7)`, this helper must be reworked (e.g. compare on tolerance, or switch to a bit-pattern compare).
/// Otherwise `skip_serializing_if` starts emitting `[laziness_detector]` blocks for every model in `config.toml`.
fn is_default_laziness_detector(cfg: &LazinessDetectorPerModelConfig) -> bool {
    cfg == &LazinessDetectorPerModelConfig::default()
}
/// Config text is shown in a terminal and sent to ACP clients, so it is scrubbed here and again where it is painted.
/// Control characters, escape sequences, bidi controls and line separators go (row breaks become spaces), runs of
/// whitespace collapse to one space, the text is capped by [`ModelNotice::normalized`] (160 characters), and a
/// notice left blank is dropped.
pub(crate) fn sanitize_model_notice(notice: ModelNotice) -> Option<ModelNotice> {
    fn scrub(text: &str) -> String {
        let clean = fuigo_tty_utils::scrub_unsafe_display(text, Some(' '));
        clean.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    ModelNotice {
        severity: notice.severity,
        text: scrub(&notice.text),
        label: notice.label.as_deref().map(scrub),
    }
    .normalized()
}
/// A `[model.foo]` entry from config.toml, parsed directly from raw TOML (bypassing deep merge).
/// Scalar fields are `Option` so absent means "inherit from defaults/prefetched".
/// The collection fields (`extra_headers`, `reasoning_efforts`) merge only when non-empty and so cannot express "override to empty."
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ConfigModelOverride {
    pub model: Option<String>,
    pub model_family: Option<String>,
    pub base_url: Option<String>,
    /// Directory containing this model's mTLS client certificate and private key.
    /// Requires one HTTPS `base_url`; an alternate `api_base_url` is rejected.
    pub mtls_cert_dir: Option<PathBuf>,
    /// How long the provider keeps this model's cached prompt: `5m` or `1h` (messages), `in_memory` or `24h` (responses).
    pub prompt_cache_ttl: Option<fuigo_sampling_types::PromptCacheTtl>,
    pub name: Option<String>,
    pub description: Option<String>,
    /// `notice = "text"` or `{ text, severity, label }`; blank text clears the inherited notice.
    pub notice: Option<ModelNotice>,
    pub api_key: Option<String>,
    /// Env var name(s) for the provider key: string or array in config.toml.
    pub env_key: Option<EnvKeys>,
    /// Name of a `[auth_provider.<name>]` credential helper that mints this model's bearer token.
    /// Static `api_key` / `env_key` win when both are set.
    pub auth_provider: Option<String>,
    pub model_provider: Option<String>,
    pub api_base_url: Option<String>,
    pub max_completion_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub api_backend: Option<ApiBackend>,
    /// How this model's credential is presented (`bearer` / `x_api_key`).
    ///
    /// Inherited from `[model_providers.<id>].auth_scheme` when unset here.
    /// Before this existed the field was reachable only from the remote model
    /// catalogue, so no user config could select `x-api-key`.
    pub auth_scheme: Option<AuthScheme>,
    #[serde(default)]
    pub extra_headers: IndexMap<String, String>,
    #[serde(default)]
    pub query_params: IndexMap<String, String>,
    #[serde(default)]
    pub env_http_headers: IndexMap<String, String>,
    pub context_window: Option<u64>,
    /// Selectable context windows for this model (`context_windows = [100000, 400000]`); see `context_window_choices`.
    pub context_windows: Option<Vec<NonZeroU64>>,
    /// Explicit request-body cap from `[model.<id>]`; overrides the provider's and the `api_backend` default.
    pub max_request_bytes: Option<NonZeroU64>,
    /// Per-model auto-compact threshold override (0-100) from `[model.<id>]`.
    /// Read directly by `resolve_auto_compact_threshold`.
    /// Intentionally NOT merged into `ModelInfo.auto_compact_threshold_percent` so the resolver can keep user-per-model distinct from GB-per-model.
    pub auto_compact_threshold_percent: Option<u8>,
    /// Per-model system-prompt identity; not merged into `ModelInfo` (tiered resolve).
    pub system_prompt_label: Option<String>,
    pub use_concise: Option<bool>,
    pub agent_type: Option<String>,
    pub inference_idle_timeout_secs: Option<u64>,
    pub max_retries: Option<u32>,
    pub rate_limit_retry_threshold: Option<u32>,
    pub subagent_rate_limit_max_attempts: Option<u32>,
    pub hidden: Option<bool>,
    pub supported_in_api: Option<bool>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub supports_reasoning_effort: Option<bool>,
    pub reasoning_efforts: Vec<ReasoningEffortOption>,
    pub supports_backend_search: Option<bool>,
    pub programmatic_tool_calling: Option<bool>,
    /// Aliases must be registered in `config_model_override_parse::ALIASES`; serde rejects a table that contains both spellings otherwise.
    #[serde(alias = "send_compactions_remaining")]
    pub compactions_remaining: Option<CompactionsRemaining>,
    pub compaction_at_tokens: Option<CompactionAtTokens>,
    pub show_model_fingerprint: Option<bool>,
    pub stream_tool_calls: Option<bool>,
    pub reasoning_summary: Option<ReasoningSummary>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for ConfigModelOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            model,
            model_family,
            base_url,
            mtls_cert_dir,
            prompt_cache_ttl,
            name,
            description,
            notice,
            api_key,
            env_key,
            auth_provider,
            model_provider,
            api_base_url,
            max_completion_tokens,
            temperature,
            top_p,
            api_backend,
            auth_scheme,
            extra_headers,
            query_params,
            env_http_headers,
            context_window,
            context_windows,
            max_request_bytes,
            auto_compact_threshold_percent,
            system_prompt_label,
            use_concise,
            agent_type,
            inference_idle_timeout_secs,
            max_retries,
            rate_limit_retry_threshold,
            subagent_rate_limit_max_attempts,
            hidden,
            supported_in_api,
            reasoning_effort,
            supports_reasoning_effort,
            reasoning_efforts,
            supports_backend_search,
            programmatic_tool_calling,
            compactions_remaining,
            compaction_at_tokens,
            show_model_fingerprint,
            stream_tool_calls,
            reasoning_summary,
        } = self;
        f.debug_struct("ConfigModelOverride")
            .field("model", model)
            .field("model_family", model_family)
            .field("base_url", &base_url.as_deref().map(fuigo_auth::redact_url))
            .field("mtls_cert_dir", mtls_cert_dir)
            .field("prompt_cache_ttl", prompt_cache_ttl)
            .field("name", name)
            .field("description", description)
            .field("notice", notice)
            .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
            .field("env_key", env_key)
            .field("auth_provider", auth_provider)
            .field("model_provider", model_provider)
            .field(
                "api_base_url",
                &api_base_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field("max_completion_tokens", max_completion_tokens)
            .field("temperature", temperature)
            .field("top_p", top_p)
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
            .field("context_window", context_window)
            .field("context_windows", context_windows)
            .field("max_request_bytes", max_request_bytes)
            .field(
                "auto_compact_threshold_percent",
                auto_compact_threshold_percent,
            )
            .field("system_prompt_label", system_prompt_label)
            .field("use_concise", use_concise)
            .field("agent_type", agent_type)
            .field("inference_idle_timeout_secs", inference_idle_timeout_secs)
            .field("max_retries", max_retries)
            .field("rate_limit_retry_threshold", rate_limit_retry_threshold)
            .field(
                "subagent_rate_limit_max_attempts",
                subagent_rate_limit_max_attempts,
            )
            .field("hidden", hidden)
            .field("supported_in_api", supported_in_api)
            .field("reasoning_effort", reasoning_effort)
            .field("supports_reasoning_effort", supports_reasoning_effort)
            .field("reasoning_efforts", reasoning_efforts)
            .field("supports_backend_search", supports_backend_search)
            .field("programmatic_tool_calling", programmatic_tool_calling)
            .field("compactions_remaining", compactions_remaining)
            .field("compaction_at_tokens", compaction_at_tokens)
            .field("show_model_fingerprint", show_model_fingerprint)
            .field("stream_tool_calls", stream_tool_calls)
            .field("reasoning_summary", reasoning_summary)
            .finish()
    }
}
impl ConfigModelOverride {
    pub(crate) fn apply(
        &self,
        key: &str,
        base: Option<ModelEntry>,
        endpoints: &EndpointsConfig,
    ) -> ModelEntry {
        let mut entry = base.unwrap_or_else(|| ModelEntry::fallback(key, endpoints));
        if let Some(ref v) = self.model {
            entry.info.model = v.clone();
        }
        if self.model_family.is_some() {
            entry.info.model_family.clone_from(&self.model_family);
        }
        if let Some(ref v) = self.base_url {
            entry.info.base_url = v.clone();
            if self.api_base_url.is_none() {
                entry.api_base_url = None;
            }
        }
        if self.mtls_cert_dir.is_some() {
            entry.mtls_cert_dir.clone_from(&self.mtls_cert_dir);
        }
        if self.prompt_cache_ttl.is_some() {
            entry.prompt_cache_ttl = self.prompt_cache_ttl;
        }
        if self.name.is_some() {
            entry.info.name.clone_from(&self.name);
        }
        if self.description.is_some() {
            entry.info.description.clone_from(&self.description);
        }
        if let Some(ref notice) = self.notice {
            // A blank notice clears the inherited one.
            entry.info.notice = sanitize_model_notice(notice.clone());
        }
        if self.max_completion_tokens.is_some() {
            entry.info.max_completion_tokens = self.max_completion_tokens;
        }
        if self.temperature.is_some() {
            entry.info.temperature = self.temperature;
        }
        if self.top_p.is_some() {
            entry.info.top_p = self.top_p;
        }
        if let Some(ref v) = self.api_backend {
            entry.info.api_backend = v.clone();
        }
        if let Some(v) = self.auth_scheme {
            entry.info.auth_scheme = v;
        }
        if !self.extra_headers.is_empty() {
            entry.info.extra_headers = self.extra_headers.clone();
        }
        if !self.query_params.is_empty() {
            entry.info.query_params = self.query_params.clone();
        }
        if !self.env_http_headers.is_empty() {
            entry.info.env_http_headers = self.env_http_headers.clone();
        }
        let scalar = self.context_window.and_then(NonZeroU64::new);
        let windows = match self
            .context_windows
            .as_deref()
            .filter(|listed| !listed.is_empty())
        {
            Some(listed) => context_window_choices(scalar, listed),
            None => {
                scalar.and_then(|cw| context_window_choices(Some(cw), &entry.info.context_windows))
            }
        };
        if let Some((cw, choices)) = windows {
            entry.info.context_window = cw;
            entry.info.context_windows = choices;
            entry.info.window_unknown = false;
        }
        if self.max_request_bytes.is_some() {
            entry.info.max_request_bytes = self.max_request_bytes;
        }
        if let Some(v) = self.use_concise {
            entry.info.use_concise = v;
        }
        if let Some(ref at) = self.agent_type {
            entry.info.agent_type.clone_from(at);
        }
        if self.inference_idle_timeout_secs.is_some() {
            entry.info.inference_idle_timeout_secs = self.inference_idle_timeout_secs;
        }
        if self.max_retries.is_some() {
            entry.info.max_retries = self.max_retries;
        }
        if self.rate_limit_retry_threshold.is_some() {
            entry.info.rate_limit_retry_threshold = self.rate_limit_retry_threshold;
        }
        if self.subagent_rate_limit_max_attempts.is_some() {
            entry.info.subagent_rate_limit_max_attempts = self.subagent_rate_limit_max_attempts;
        }
        if let Some(v) = self.hidden {
            entry.info.hidden = v;
        }
        if let Some(v) = self.supported_in_api {
            entry.info.supported_in_api = v;
        }
        if self.reasoning_effort.is_some() {
            entry.info.reasoning_effort = self.reasoning_effort;
        }
        if let Some(v) = self.supports_reasoning_effort {
            entry.info.supports_reasoning_effort = v;
        } else if !entry.info.supports_reasoning_effort
            && matches!(entry.info.api_backend, ApiBackend::Messages)
            && fuigo_sampling_types::thinking_generation(&entry.info.model)
                != fuigo_sampling_types::ThinkingGeneration::None
        {
            entry.info.supports_reasoning_effort = true;
        }
        if !self.reasoning_efforts.is_empty() {
            entry.info.reasoning_efforts = self.reasoning_efforts.clone();
        }
        if let Some(v) = self.supports_backend_search {
            entry.info.supports_backend_search = v;
        }
        if let Some(v) = self.programmatic_tool_calling {
            entry.info.programmatic_tool_calling = v;
        }
        if self.compactions_remaining.is_some() {
            entry.info.compactions_remaining = self.compactions_remaining;
        }
        if self.compaction_at_tokens.is_some() {
            entry.info.compaction_at_tokens = self.compaction_at_tokens;
        }
        if let Some(v) = self.show_model_fingerprint {
            entry.info.show_model_fingerprint = v;
        }
        if self.stream_tool_calls.is_some() {
            entry.info.stream_tool_calls = self.stream_tool_calls;
        }
        if self.reasoning_summary.is_some() {
            entry.info.reasoning_summary = self.reasoning_summary;
        }
        if self.api_key.is_some() {
            entry.api_key.clone_from(&self.api_key);
        }
        if self.env_key.is_some() {
            entry.env_key.clone_from(&self.env_key);
        }
        if let Some(ref name) = self.auth_provider {
            entry.auth_provider = Some(crate::auth::AuthProviderRef::unresolved(name.clone()));
        }
        if self.api_base_url.is_some() {
            entry.api_base_url.clone_from(&self.api_base_url);
        }
        if self.supported_in_api.is_none()
            && (self.api_key.is_some() || self.env_key.is_some() || self.auth_provider.is_some())
        {
            entry.info.supported_in_api = true;
        }
        entry
    }
}
/// US dollars per million tokens, as the model catalogue publishes them.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ModelPrice {
    pub input_per_million: f64,
    pub output_per_million: f64,
}

impl ModelPrice {
    /// `$2.5 in / $10 out per 1M tokens`.
    pub fn summary(&self) -> String {
        fn usd(v: f64) -> String {
            let s = format!("{v:.2}");
            let s = s.trim_end_matches('0').trim_end_matches('.');
            format!("${s}")
        }
        format!(
            "{} in / {} out per 1M tokens",
            usd(self.input_per_million),
            usd(self.output_per_million)
        )
    }
}

/// Shared model metadata: the common fields across all model sources.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    /// Stable unique identifier for this catalog entry.
    /// Falls back to `model` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The routing slug sent in API requests.
    pub model: String,
    /// Provider family that mints this model's conversation items (e.g. "fuigo"); `None` means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<String>,
    /// The base URL of the model (session endpoint). e.g. "https://cli-chat-proxy.grok.com/v1"
    pub base_url: String,
    /// Human-readable name of the model.
    /// Honored by both the picker (`/model`) and `/session-info`: when set, that's the label shown to users in either consumer.
    pub name: Option<String>,
    pub description: Option<String>,
    /// Message clients show while this model is selected; sent as ACP `_meta.notice`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<ModelNotice>,
    pub max_completion_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
    pub extra_headers: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub query_params: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub env_http_headers: IndexMap<String, String>,
    pub context_window: NonZeroU64,
    /// Selectable context windows when the model offers several (default first when listed); empty means the single `context_window`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_windows: Vec<NonZeroU64>,
    /// Explicit request-body cap only; `sampling_config_for_model` applies the `api_backend` default so the catalog never persists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<NonZeroU64>,
    /// Per-model auto-compact threshold (0-100).
    /// `None` defers to the global / default tiers in `resolve_auto_compact_threshold`.
    pub auto_compact_threshold_percent: Option<u8>,
    /// Per-model system-prompt identity (not UI picker `name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_label: Option<String>,
    /// When true, this model uses concise mode (compact system prompt, concise tool output, concise user message prefix, reduced toolset).
    pub use_concise: bool,
    /// Always has a value; defaults to `"fuigo-build-plan"` when the server or user config doesn't specify one.
    #[serde(default = "default_agent_type")]
    pub agent_type: String,
    /// True when `agent_type` was inferred from the model family (OpenAI models get `codex`) instead of being configured.
    /// An inferred harness yields to an explicit agent choice and never rejects a mid-session model switch.
    /// Set by `resolve_model_list`; never serialized.
    #[serde(skip)]
    pub agent_type_inferred: bool,
    /// Per-chunk idle timeout for inference streaming (see `ModelEntryConfig`).
    pub inference_idle_timeout_secs: Option<u64>,
    pub max_retries: Option<u32>,
    /// Total-attempt ceiling for rate-limited requests (see `ModelEntryConfig`).
    pub rate_limit_retry_threshold: Option<u32>,
    pub subagent_rate_limit_max_attempts: Option<u32>,
    /// Never show in picker (any auth). See also `supported_in_api`.
    pub hidden: bool,
    /// May the user select this model for normal chat?
    /// Derived from `allowed_models` in `resolve_model_catalog`; never persisted.
    #[serde(skip_serializing, default = "default_true")]
    pub user_selectable: bool,
    /// When false, only OAuth users see this in the picker.
    #[serde(default = "default_true")]
    pub supported_in_api: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// When true, the UI shows effort controls for this model.
    pub supports_reasoning_effort: bool,
    /// Per-model reasoning-effort menu (source of truth); legacy fields derived from it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<ReasoningEffortOption>,
    /// The id to send for each effort, empty unless the backend spells the effort into the model id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<ModelVariant>,
    pub supports_backend_search: bool,
    /// Per-model opt-in for OpenAI Responses programmatic tool calling; resolved by `crate::agent::programmatic_tools`.
    #[serde(default)]
    pub programmatic_tool_calling: bool,
    /// Per-model config for the `x-compactions-remaining` header; `None` disables it.
    pub compactions_remaining: Option<CompactionsRemaining>,
    /// Per-model config for the `x-compaction-at` header; `None` disables it.
    pub compaction_at_tokens: Option<CompactionAtTokens>,
    pub show_model_fingerprint: bool,
    /// List price per million tokens, when the model catalogue publishes one. Display only: the
    /// route reasons beside `/model <name> via ...` show it; nothing bills or limits by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<ModelPrice>,
    /// When `Some(true)`, the sampler injects `stream_tool_calls: true`
    pub stream_tool_calls: Option<bool>,
    /// Responses API `reasoning.summary` override (see `ModelEntryConfig`).
    pub reasoning_summary: Option<ReasoningSummary>,
    /// Per-model Layer-3 LazinessDetector configuration. Defaults to the all-disabled state.
    /// The feature is per-model opt-in, with a second-step `max_nudges_per_session > 0` opt-in for actually injecting nudges.
    /// See [`LazinessDetectorPerModelConfig`].
    #[serde(default)]
    pub laziness_detector: LazinessDetectorPerModelConfig,
    /// True when a remote row reported no size and the bundled snapshot has none: `context_window` is then only the 200K working size.
    #[serde(default, skip_serializing_if = "is_false")]
    pub window_unknown: bool,
    /// The maker's own model id behind a Flux Router row (from the catalog; display and grouping only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    /// The maker of [`Self::upstream_model`] (display only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_provider: Option<String>,
    /// `context_window` came from the user (`[model.x]` or its `[model_providers.*]`); no runtime report moves it.
    /// Set by `resolve_model_list`; never serialized.
    #[serde(skip)]
    pub window_user: bool,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for ModelInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            id,
            model,
            model_family,
            base_url,
            name,
            description,
            notice,
            max_completion_tokens,
            temperature,
            top_p,
            api_backend,
            auth_scheme,
            extra_headers,
            query_params,
            env_http_headers,
            context_window,
            context_windows,
            max_request_bytes,
            auto_compact_threshold_percent,
            system_prompt_label,
            use_concise,
            agent_type,
            agent_type_inferred,
            inference_idle_timeout_secs,
            max_retries,
            rate_limit_retry_threshold,
            subagent_rate_limit_max_attempts,
            hidden,
            user_selectable,
            supported_in_api,
            reasoning_effort,
            supports_reasoning_effort,
            reasoning_efforts,
            variants,
            supports_backend_search,
            programmatic_tool_calling,
            compactions_remaining,
            compaction_at_tokens,
            show_model_fingerprint,
            price,
            stream_tool_calls,
            reasoning_summary,
            laziness_detector,
            window_unknown,
            window_user,
            upstream_model,
            upstream_provider,
        } = self;
        f.debug_struct("ModelInfo")
            .field("id", id)
            .field("model", model)
            .field("model_family", model_family)
            .field("base_url", &fuigo_auth::redact_url(base_url))
            .field("name", name)
            .field("description", description)
            .field("notice", notice)
            .field("max_completion_tokens", max_completion_tokens)
            .field("temperature", temperature)
            .field("top_p", top_p)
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
            .field("context_window", context_window)
            .field("context_windows", context_windows)
            .field("max_request_bytes", max_request_bytes)
            .field(
                "auto_compact_threshold_percent",
                auto_compact_threshold_percent,
            )
            .field("system_prompt_label", system_prompt_label)
            .field("use_concise", use_concise)
            .field("agent_type", agent_type)
            .field("agent_type_inferred", agent_type_inferred)
            .field("inference_idle_timeout_secs", inference_idle_timeout_secs)
            .field("max_retries", max_retries)
            .field("rate_limit_retry_threshold", rate_limit_retry_threshold)
            .field(
                "subagent_rate_limit_max_attempts",
                subagent_rate_limit_max_attempts,
            )
            .field("hidden", hidden)
            .field("user_selectable", user_selectable)
            .field("supported_in_api", supported_in_api)
            .field("reasoning_effort", reasoning_effort)
            .field("supports_reasoning_effort", supports_reasoning_effort)
            .field("reasoning_efforts", reasoning_efforts)
            .field("variants", variants)
            .field("supports_backend_search", supports_backend_search)
            .field("programmatic_tool_calling", programmatic_tool_calling)
            .field("compactions_remaining", compactions_remaining)
            .field("compaction_at_tokens", compaction_at_tokens)
            .field("show_model_fingerprint", show_model_fingerprint)
            .field("price", price)
            .field("stream_tool_calls", stream_tool_calls)
            .field("reasoning_summary", reasoning_summary)
            .field("laziness_detector", laziness_detector)
            .field("window_unknown", window_unknown)
            .field("window_user", window_user)
            .field("upstream_model", upstream_model)
            .field("upstream_provider", upstream_provider)
            .finish()
    }
}
/// Whether `slug` names an OpenAI model: `gpt-*` (including `gpt-oss`), `chatgpt-*`, `codex-*`, or an `o<N>` reasoning model (`o3`, `o4-mini`).
/// Case-insensitive; a provider prefix such as `openai/` and the FluxRouter `flux-pinned-` lane prefix are ignored.
pub fn is_openai_model_slug(slug: &str) -> bool {
    let name = slug.rsplit('/').next().unwrap_or(slug).to_ascii_lowercase();
    let name = name.strip_prefix("flux-pinned-").unwrap_or(&name);
    if ["gpt-", "chatgpt-", "codex-"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        return true;
    }
    let Some(rest) = name.strip_prefix('o') else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && (digits == rest.len() || rest.as_bytes()[digits] == b'-')
}
impl ModelInfo {
    /// Whether this is an OpenAI model: catalog family `openai`, or a slug [`is_openai_model_slug`] recognizes.
    pub fn is_openai_model(&self) -> bool {
        self.model_family
            .as_deref()
            .is_some_and(|family| family.eq_ignore_ascii_case("openai"))
            || is_openai_model_slug(&self.model)
    }
    /// Minimal fallback descriptor for an unknown model slug.
    /// Used when a configured model ID isn't found in presets or remote models.
    pub fn fallback(slug: &str) -> Self {
        ModelInfo {
            upstream_model: None,
            upstream_provider: None,
            user_selectable: true,
            id: None,
            model: slug.to_owned(),
            model_family: None,
            base_url: String::new(),
            name: None,
            description: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend: ApiBackend::default(),
            auth_scheme: Default::default(),
            extra_headers: IndexMap::new(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: NonZeroU64::new(200_000).unwrap(),
            context_windows: Vec::new(),
            max_request_bytes: None,
            notice: None,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            use_concise: false,
            agent_type: default_agent_type(),
            agent_type_inferred: false,
            inference_idle_timeout_secs: None,
            max_retries: None,
            subagent_rate_limit_max_attempts: None,
            hidden: false,
            supported_in_api: true,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            variants: Vec::new(),
            supports_backend_search: false,
            programmatic_tool_calling: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            price: None,
            stream_tool_calls: None,
            laziness_detector: LazinessDetectorPerModelConfig::default(),
            window_unknown: false,
            window_user: false,
            rate_limit_retry_threshold: None,
            reasoning_summary: None,
        }
    }
    pub(crate) fn from_config(entry: &ModelEntryConfig) -> Self {
        ModelInfo {
            user_selectable: true,
            id: entry.id.clone(),
            model: entry.model.clone(),
            model_family: entry.model_family.clone(),
            base_url: entry.base_url.clone(),
            name: entry.name.clone(),
            description: entry.description.clone(),
            notice: entry.notice.clone(),
            max_completion_tokens: entry.max_completion_tokens,
            temperature: entry.temperature,
            top_p: entry.top_p,
            api_backend: entry.api_backend.clone(),
            auth_scheme: entry.auth_scheme.unwrap_or_default(),
            extra_headers: entry.extra_headers.clone(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: entry.context_window,
            context_windows: entry.context_windows.clone(),
            max_request_bytes: entry.max_request_bytes,
            auto_compact_threshold_percent: entry.auto_compact_threshold_percent,
            system_prompt_label: entry.system_prompt_label.clone(),
            use_concise: entry.use_concise,
            agent_type: entry.agent_type.clone(),
            agent_type_inferred: false,
            inference_idle_timeout_secs: entry.inference_idle_timeout_secs,
            max_retries: entry.max_retries,
            subagent_rate_limit_max_attempts: entry.subagent_rate_limit_max_attempts,
            hidden: entry.hidden,
            supported_in_api: entry.supported_in_api,
            reasoning_effort: entry.reasoning_effort,
            supports_reasoning_effort: entry.supports_reasoning_effort,
            reasoning_efforts: entry.reasoning_efforts.clone(),
            variants: entry.variants.clone(),
            supports_backend_search: entry.supports_backend_search,
            programmatic_tool_calling: entry.programmatic_tool_calling,
            compactions_remaining: entry.compactions_remaining,
            compaction_at_tokens: entry.compaction_at_tokens,
            show_model_fingerprint: entry.show_model_fingerprint,
            price: entry.price,
            stream_tool_calls: entry.stream_tool_calls,
            laziness_detector: entry.laziness_detector.clone(),
            window_unknown: entry.window_unknown,
            window_user: false,
            upstream_model: entry.upstream_model.clone(),
            upstream_provider: entry.upstream_provider.clone(),
            rate_limit_retry_threshold: entry.rate_limit_retry_threshold,
            reasoning_summary: entry.reasoning_summary,
        }
    }
    /// Whether `id` is one of the ids this model sends: its own, or the one it uses at some effort.
    pub(crate) fn has_model_id(&self, id: &str) -> bool {
        self.model == id || self.variants.iter().any(|variant| variant.model_id == id)
    }
    /// Whether `window` is this model's default window or an entry in its menu.
    pub(crate) fn supports_context_window(&self, window: NonZeroU64) -> bool {
        self.context_window == window || self.context_windows.contains(&window)
    }
    /// The id to send at this effort.
    ///
    /// Every variant must name an effort this model offers and a non-empty id, or it routes to something nobody can select.
    pub(crate) fn model_at(&self, effort: ReasoningEffort) -> &str {
        debug_assert!(
            self.variants.iter().all(|variant| {
                !variant.model_id.is_empty()
                    && (self.reasoning_efforts.is_empty()
                        || self
                            .reasoning_efforts
                            .iter()
                            .any(|option| option.value == variant.effort))
            }),
            "model {} has a variant with an empty id or an effort its menu does not offer",
            self.model
        );
        self.variants
            .iter()
            .find(|variant| variant.effort == effort)
            .map_or(self.model.as_str(), |variant| variant.model_id.as_str())
    }
    /// Derive the legacy effort gate/default from `reasoning_efforts`.
    /// The shell's internal reads (support gate, wire default, session modes) then treat a menu-only model as supported.
    /// The single derive site; `to_acp_model_info` then just reads these fields.
    /// Idempotent (the remote/CCP path already sets them); the empty-list path leaves both legacy fields untouched.
    fn derive_reasoning_effort_fields(&mut self) {
        if self.reasoning_efforts.is_empty() {
            return;
        }
        self.supports_reasoning_effort = true;
        if self.reasoning_effort.is_none() {
            let default = self
                .reasoning_efforts
                .iter()
                .find(|opt| opt.default)
                .or_else(|| self.reasoning_efforts.first())
                .map(|opt| opt.value);
            self.reasoning_effort = default;
        }
    }
    /// Whether this model appears in the picker for the given auth mode.
    ///
    /// | `hidden` | `supported_in_api` | OAuth user | API-key user |
    /// |----------|--------------------|------------|--------------|
    /// | true     | _                  | hidden     | hidden       |
    /// | false    | true               | visible    | visible      |
    /// | false    | false              | visible    | **hidden**   |
    pub(crate) fn visible_for_auth(&self, is_session_auth: bool) -> bool {
        !self.hidden && (is_session_auth || self.supported_in_api)
    }
}
/// Flat struct so credential and endpoint fields coexist after deep-merge.
/// Routing reads fields, not provenance.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelEntry {
    pub info: ModelInfo,
    /// Local mTLS client identity directory selected with an explicit model-level `base_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtls_cert_dir: Option<PathBuf>,
    /// Prompt-cache lifetime from `[model.<id>] prompt_cache_ttl`; config file only, the catalog never carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl: Option<fuigo_sampling_types::PromptCacheTtl>,
    pub api_key: Option<String>,
    pub env_key: Option<EnvKeys>,
    /// Named credential helper (`[model.<id>] auth_provider = "<name>"`), resolved against `[auth_provider.<name>]` by `resolve_model_list`.
    /// Config-file models only: the built-in catalog never carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_provider: Option<crate::auth::AuthProviderRef>,
    /// When set, `base_url` is used for session auth, `api_base_url` for API-key auth.
    pub api_base_url: Option<String>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for ModelEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            info,
            mtls_cert_dir,
            prompt_cache_ttl,
            api_key,
            env_key,
            auth_provider,
            api_base_url,
        } = self;
        f.debug_struct("ModelEntry")
            .field("info", info)
            .field("mtls_cert_dir", mtls_cert_dir)
            .field("prompt_cache_ttl", prompt_cache_ttl)
            .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
            .field("env_key", env_key)
            .field("auth_provider", auth_provider)
            .field(
                "api_base_url",
                &api_base_url.as_deref().map(fuigo_auth::redact_url),
            )
            .finish()
    }
}
impl ModelEntry {
    /// Minimal fallback entry for an unknown model slug.
    pub fn fallback(slug: &str, endpoints: &EndpointsConfig) -> Self {
        let mut info = ModelInfo::fallback(slug);
        info.base_url = endpoints.resolve_inference_base_url();
        Self {
            info,
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
            api_key: None,
            env_key: None,
            auth_provider: None,
            api_base_url: None,
        }
    }
    pub fn info(&self) -> &ModelInfo {
        &self.info
    }
    pub(crate) fn from_config_entry(entry: &ModelEntryConfig) -> Self {
        Self {
            info: ModelInfo::from_config(entry),
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
            api_key: entry.api_key.clone(),
            env_key: entry.env_key.clone(),
            auth_provider: None,
            api_base_url: entry.api_base_url.clone(),
        }
    }
    /// Non-empty `api_key`, else first non-empty resolved `env_key`.
    /// `None` falls through to the session / global key.
    /// Static only: never consults auth-provider tokens.
    pub(crate) fn own_credential(&self) -> Option<String> {
        first_own_credential(self.api_key.as_deref(), self.env_key.as_ref())
    }
    /// The provider governing this model's bearer: `None` when a static `api_key`/`env_key` resolves.
    /// The turn paths consult this, so a shadowed provider never runs.
    pub(crate) fn effective_auth_provider(&self) -> Option<&crate::auth::AuthProviderRef> {
        if self
            .auth_provider
            .as_ref()
            .is_some_and(|p| p.subscription_provider().is_some())
        {
            return self.auth_provider.as_ref();
        }
        if self.own_credential().is_some() {
            return None;
        }
        self.auth_provider.as_ref()
    }
    /// `true` when the model has a non-empty `api_key`, an `env_key` that resolves to a non-empty value, or a named auth provider.
    /// Probes `std::env::var` at call time: result is not stable across env changes.
    /// Never executes a provider command.
    pub(crate) fn has_own_credentials(&self) -> bool {
        self.own_credential().is_some() || self.auth_provider.is_some()
    }
    /// `true` when the model pays with a credential of its own: a literal key, another variable, or a provider.
    /// A reference to the Flux key (`env_key` or `${FUIGO_API_KEY}`) is that key, not one of the model's own.
    pub(crate) fn keeps_own_key(&self) -> bool {
        let flux_names = crate::agent::auth_method::FLUX_KEY_ENV_VARS;
        let written = self.api_key.as_deref().filter(|key| !key.trim().is_empty());
        let literal = written.is_some_and(|key| !flux_names.iter().any(|name| key.contains(name)));
        let names_flux = written.is_some()
            || self
                .env_key
                .as_ref()
                .is_some_and(|keys| keys.names().iter().any(|name| flux_names.contains(name)));
        self.auth_provider.is_some() || literal || (!names_flux && self.own_credential().is_some())
    }
}
impl std::ops::Deref for ModelEntry {
    type Target = ModelInfo;
    fn deref(&self) -> &ModelInfo {
        &self.info
    }
}
fn is_false(v: &bool) -> bool {
    !v
}
fn default_true() -> bool {
    true
}
/// Codebase indexing setting for `[features] codebase_indexing`.
///
/// Patterns are matched against the git root when available, otherwise the cwd, which allows explicitly indexing non-git directories.
///
/// ```toml
/// codebase_indexing = false                                          # disable
/// codebase_indexing = true                                           # any git repo (default)
/// codebase_indexing = ["/Users/*/fuigo*", "!/Users/*/old-*"]           # globs, ! to exclude
/// ```
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CodebaseIndexingSetting {
    Enabled(bool),
    Patterns(Vec<String>),
}
impl Default for CodebaseIndexingSetting {
    fn default() -> Self {
        Self::Enabled(true)
    }
}
impl CodebaseIndexingSetting {
    /// Should `path` be indexed? For `Enabled(true)`, always yes (caller gates on git-root).
    /// For `Patterns`, path must match an include and not match any `!exclude`.
    pub(crate) fn should_index(&self, path: &std::path::Path) -> bool {
        match self {
            Self::Enabled(b) => *b,
            Self::Patterns(patterns) => {
                let path_str = path.to_string_lossy();
                let matches_any = |pats: &[&str]| {
                    pats.iter()
                        .any(|p| glob::Pattern::new(p).is_ok_and(|pat| pat.matches(&path_str)))
                };
                let (excludes, includes): (Vec<_>, Vec<_>) =
                    patterns.iter().partition(|p| p.starts_with('!'));
                let excludes: Vec<&str> = excludes
                    .iter()
                    .map(|p| p.strip_prefix('!').unwrap_or(p.as_str()))
                    .collect();
                let includes: Vec<&str> = includes.iter().map(|p| p.as_str()).collect();
                let included = includes.is_empty() || matches_any(&includes);
                let excluded = matches_any(&excludes);
                included && !excluded
            }
        }
    }
}
/// Optional role pair that drops a malformed value to `None` (with a warn) instead of failing the whole config parse.
/// One typo must not wipe the config. Mirrors the remote tolerance in `util::config::remote`.
fn de_tolerant_goal_role_model<'de, D>(
    deserializer: D,
) -> Result<Option<crate::util::config::GoalRoleModel>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<toml::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| {
        v.try_into()
            .map_err(|e| tracing::warn!(error = %e, "[goal] role model: dropped malformed value"))
            .ok()
    }))
}
/// Skeptic pool variant of [`de_tolerant_goal_role_model`]: a non-array yields an empty pool.
/// Malformed entries are dropped, survivor order preserved (the skeptic round-robin depends on it).
fn de_tolerant_goal_role_models<'de, D>(
    deserializer: D,
) -> Result<Vec<crate::util::config::GoalRoleModel>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<toml::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(toml::Value::Array(arr)) => arr
            .into_iter()
            .filter_map(|v| {
                v.try_into()
                    .map_err(|e| {
                        tracing::warn!(error = %e, "[goal] skeptic model: dropped malformed entry");
                    })
                    .ok()
            })
            .collect(),
        _ => Vec::new(),
    })
}
/// `[goal]` section: the canonical home for `/goal` configuration.
/// Field names mirror the remote `goal_*` keys with the prefix dropped, so config and remote stay 1:1.
/// Per-key precedence is env > this config > remote > default.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GoalConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_current_model_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier_max_runs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategist_every: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverify_after: Option<u32>,
    #[serde(
        default,
        deserialize_with = "de_tolerant_goal_role_model",
        skip_serializing_if = "Option::is_none"
    )]
    pub planner_model: Option<crate::util::config::GoalRoleModel>,
    #[serde(
        default,
        deserialize_with = "de_tolerant_goal_role_model",
        skip_serializing_if = "Option::is_none"
    )]
    pub strategist_model: Option<crate::util::config::GoalRoleModel>,
    #[serde(
        default,
        deserialize_with = "de_tolerant_goal_role_models",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub skeptic_models: Vec<crate::util::config::GoalRoleModel>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LimitsConfig {
    pub failover_model: Option<String>,
    pub max_auto_wait_hours: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            failover_model: None,
            max_auto_wait_hours: 12,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkflowsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}
/// `[auto_mode]` section: server-side configuration for Auto permission mode.
/// ONE struct serves both the local `[auto_mode]` TOML table and the remote settings `auto_mode` JSON object, so the two stay 1:1.
/// The remote object is coerced via `serde_json::from_value`.
/// All fields are plain scalars/enums, so they deserialize cleanly from both formats (no custom tolerant deser needed).
/// Unset fields stay `None` here.
/// The wire fn applies the built-in defaults once auto mode is enabled (current model, `low` effort if the model supports it, `just_command` prompt).
/// Precedence: local config > remote > those built-in defaults.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoModeConfig {
    /// The Auto-mode gate.
    /// Lowest-precedence layer of the gate chain (env and local `[auto_mode] enabled` config win over this remote value).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// How much context the classifier prompt includes.
    /// `None` means the wire fn's built-in default (`just_command`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_type: Option<fuigo_workspace::permission::ClassifierPromptType>,
    /// Routing slug for a dedicated classifier model.
    /// `None` inherits the session model.
    /// Resolved via `resolve_aux_model_sampling_config`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier_model: Option<String>,
    /// Classifier side-query duration in milliseconds; resolved with bounded defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classify_timeout_ms: Option<u64>,
    /// Classifier reasoning effort. Applies on BOTH the routed-model path and the inherited session-model path.
    /// `None` means the wire fn's built-in default (`low` if the effective model supports reasoning effort, else unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Features {
    /// when set, the agent may ask permission for tool executions
    #[serde(default)]
    pub support_permission: bool,
    /// `None` defers to remote settings / default (off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetryMode>,
    /// Codebase graph indexing for go-to-definition/references.
    /// Accepts: true | false | ["glob", "!negative-glob", ...]
    /// Default: true (index any git repo). Patterns can explicitly match non-git directories.
    #[serde(default)]
    pub codebase_indexing: CodebaseIndexingSetting,
    /// Show a blocking warning when Fuigo starts outside a Git repository.
    /// Default: false.
    /// Used as the local fallback when the `non_git_warning` remote settings flag in `fuigo_build_settings` is absent.
    /// When the remote flag is present it takes precedence: `Some(false)` from remote settings overrides `true` here.
    #[serde(default)]
    pub non_git_warning: bool,
    /// Managed config fetching (managed_config.toml and requirements.toml).
    /// `None` defers to env / default (true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_config: Option<bool>,
    /// Early-session auto-title refresh. `None` defers to `resolve_title_refresh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_refresh: Option<bool>,
    /// `image_gen` / `/imagine`. `None` defers to env / remote / default (`true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_gen: Option<bool>,
    /// Video tools / `/imagine-video`. `None` defers to env / remote / default (`true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_gen: Option<bool>,
    /// `image_gen` Imagine model override.
    /// `None`/empty defers to remote settings (`image_gen_model_override`) / env / default (`grok-imagine-image-quality`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_gen_model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_edit_model_override: Option<String>,
    /// `summary` | `transcript` | `segments` (default).
    /// `None` defers to CLI / env (`FUIGO_COMPACTION_MODE`).
    /// Parsed via `CompactionMode::parse`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_mode: Option<String>,
    /// `none` | `minimal` | `balanced` | `verbose` (default).
    /// `None` defers to env (`FUIGO_COMPACTION_DETAIL`).
    /// The `segments` verbatim detail level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_tool_choice: Option<String>,
    /// Per-`Ready`-client transport-liveness pollers and the session-actor `StatusDispatcher`.
    ///
    /// When `true` (default), each successfully-handshaken MCP client gets a poller.
    /// The poller detects rmcp service-loop termination and pushes `fuigo/mcp/server_status` updates to the client.
    /// When `false`, neither watchers nor the dispatcher are spawned, useful as an emergency kill switch for the rollout.
    /// `None` defers to env / default (true).
    ///
    /// Not read through this struct: the live resolver re-reads the `[features]` key out-of-band from raw TOML in `util::config::resolve::mcp`.
    /// Declared so `serde_ignored` does not report it as an unrecognized key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_liveness_watchers: Option<bool>,
    /// Bounded stdio auto-restart task.
    ///
    /// When `true`, the session-actor `StatusDispatcher` reacts to `TransportClosed` / `HandshakeFailed` events on stdio MCP servers.
    /// It schedules up to 3 respawn attempts with `[1s, 4s, 16s]` backoff.
    /// HTTP / HttpAuth servers are NOT auto-restarted (their existing `reset_transport` path covers the recovery).
    /// `None` defers to env / default (recovery is on by default; set `false` here / via `FUIGO_MCP_AUTO_RESTART` to opt out).
    ///
    /// Not read through this struct: the live resolver re-reads the `[features]` key out-of-band from raw TOML in `util::config::resolve::mcp`.
    /// Declared so `serde_ignored` does not report it as an unrecognized key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_auto_restart: Option<bool>,
    /// Transient turn-retry kill switch (`None` means on).
    /// The resolver reads raw TOML; declared only so `serde_ignored` allows the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_transient_retry: Option<bool>,
    /// Pager-side subscription to the `fuigo/mcp/server_status` push.
    ///
    /// When `true` (default), the pager subscribes to the per-server status delta the shell emits via the dispatcher.
    /// It patches the MCP servers modal in-place (no re-fetch round trip).
    /// When `false`, the pager ignores the push and falls back to the legacy `fuigo/mcp/tools_changed` debounced refetch path.
    /// `None` defers to env / default (true).
    ///
    /// Not read through this struct.
    /// The pager-side gate (`acp_handler::push_server_status_enabled`) uses an **env-only** OnceLock cache.
    /// That cache is filled via [`crate::util::config::resolve_mcp_push_server_status(None, None, None)`].
    /// The resolver consults `BoolFlag::env` and the default `true`.
    /// The `[features]` key itself is honoured out-of-band, re-read from raw TOML in `util::config::resolve::mcp`.
    /// This field is declared so `serde_ignored` does not report the key as unrecognized.
    ///
    /// Practical consequence: setting `[features] mcp_push_server_status = false` in
    /// `~/.fuigo/config.toml` will NOT disable the pager's
    /// subscription on a freshly-launched process.
    /// To disable the pager subscription, set `FUIGO_MCP_PUSH_SERVER_STATUS=0` in the env before launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_push_server_status: Option<bool>,
    /// Whether the leader's `ConfigFileWatcher` adds the two narrow non-recursive watches for `<cwd>/` and `<cwd>/.fuigo/`.
    ///
    /// When `true` (default), the watcher sees edits to `<cwd>/.mcp.json`, `<cwd>/.fuigo/config.toml`, or `<cwd>/.claude.json`.
    /// The reloader turns them into `ConfigUpdate::ProjectMcpServersChanged { cwd }` for the `app.rs` ACP-injection pipeline.
    /// The affected sessions then reload their MCP servers within the debounce window (about 1 s).
    /// When `false`, the leader skips the cwd watches entirely.
    /// The only way to pick up a project-config edit is then the user-triggered refresh button.
    ///
    /// The watches are **always non-recursive**; the name follows the convention for the rollout-gate flag.
    /// See `crate::config::watcher::ConfigFileWatcher::watch_path` for the inotify-quota rationale.
    ///
    /// The name is a documented misnomer: it gates the existence of the **cwd** watches, NOT their recursion mode.
    ///
    /// Not read through this struct: the live resolver re-reads the `[features]` key out-of-band from raw TOML in `util::config::resolve::mcp`.
    /// Declared so `serde_ignored` does not report it as an unrecognized key.
    /// `None` defers to env / default (true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_recursive_config_watch: Option<bool>,
    /// Every remaining `[features]` key, typed.
    /// Private: a registry key must be read through [`Config::feature`], which resolves the other tiers too.
    #[serde(flatten)]
    entries: FeatureEntries,
}
/// The `[features]` entries no field claims.
/// Those are the registry rows, the keys the raw-layer resolvers read, and whatever a typo or a later release leaves behind.
/// Typing them here is what checks a key before anyone thinks to list it, which is the whole point.
/// A quoted `remote_fetch` once read as absent and left an egress gate open.
///
/// Deserialized by hand for two reasons serde cannot cover.
/// First, to name the key, which serde's message for a bad map value omits.
/// Second, to fail only on a value that reads as a boolean.
/// A key holding a later release's typed value is then ignored rather than fatal to a build that predates the field.
#[derive(Clone, Debug, Default)]
struct FeatureEntries {
    flags: BTreeMap<String, bool>,
    /// Keys holding neither a boolean nor a mistaken one, kept so the operator still hears about them.
    ignored: std::collections::BTreeSet<String>,
}
impl Serialize for FeatureEntries {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.flags.serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for FeatureEntries {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;
        impl<'de> serde::de::Visitor<'de> for EntriesVisitor {
            type Value = FeatureEntries;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a table of `[features]` booleans")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut flags = BTreeMap::new();
                let mut ignored = std::collections::BTreeSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value: toml::Value = map.next_value()?;
                    match value.as_bool() {
                        Some(flag) => {
                            flags.insert(key, flag);
                        }
                        None if reads_as_a_boolean(&value) => {
                            return Err(serde::de::Error::custom(non_boolean_feature_error(
                                &format!("features.{key}"),
                                &value,
                            )));
                        }
                        None => {
                            ignored.insert(key);
                        }
                    }
                }
                Ok(FeatureEntries { flags, ignored })
            }
        }
        deserializer.deserialize_map(EntriesVisitor)
    }
}
/// Resolved credentials for a model session.
pub(crate) struct ResolvedCredentials {
    pub api_key: Option<String>,
    pub base_url: String,
    pub auth_type: fuigo_chat_state::AuthType,
    pub auth_scheme: AuthScheme,
}
/// First usable BYOK credential: a non-empty (trimmed) api_key, else the first set, non-empty env_key value.
/// Single source of truth for has_own_credentials, resolve_credentials, and the JWT-reload path.
/// A model's own credential: its `api_key`, else the variable its `env_key` names. P70a: an `api_key` that says
/// `${FUIGO_API_KEY}` (left literal by config loading unless the key was exported) is resolved here, into the runtime
/// credential only, from the in-memory key store.
pub(crate) fn first_own_credential(
    api_key: Option<&str>,
    env_key: Option<&EnvKeys>,
) -> Option<String> {
    api_key
        .filter(|k| !k.trim().is_empty())
        .map(|k| fuigo_config::resolve_first_party_key_references(k).into_owned())
        .or_else(|| env_key.and_then(EnvKeys::resolve_value))
}
/// Whether the session bearer may be attached to `url`, saying so when not.
///
/// The refusal itself is `AuthBackend::may_receive_session`. This wrapper
/// exists for the log line: without it a model on a host that is not a
/// configured origin silently resolves with no credential, the request 401s,
/// and the user is told to re-run `fuigo login` — which cannot fix it. The
/// setups this affects (an `http://` or loopback gateway, or an inference host
/// that differs from every `[endpoints]` value) are legitimate and need to be
/// diagnosable.
fn session_may_be_sent_to(model: &str, url: &str) -> bool {
    if crate::auth::backend::AuthBackend::may_receive_session(
        &crate::auth::backend::ActiveAuthBackend::default(),
        url,
    ) {
        return true;
    }
    tracing::warn!(
        model = %model,
        base_url = %fuigo_auth::redact_url(url),
        "the session credential was not attached: this model's endpoint is not a \
         configured HTTPS API origin. Set `[endpoints].fuigo_api_base_url` \
         to it, or give the model its own `api_key`/`env_key`."
    );
    false
}

/// Whether `FUIGO_API_KEY` may be attached to `url`.
///
/// `FUIGO_API_KEY` is the credential for the endpoint the user configured, and
/// nothing else. Scoping the *session* token without scoping this one leaves
/// the same hole open with a different key: a prefetched catalogue model
/// carries its own `base_url`, never passes through the `[model.*]` fail-closed
/// guard in `resolve_model_list` (a prefetched map replaces `resolved`
/// wholesale), and would otherwise receive the user's own Fuigo API key at
/// whatever host the catalogue named.
///
/// This uses [`crate::util::is_configured_api_origin`], not the strict
/// `is_fuigo_api_bearer_url` that guards the session token, and not the broader
/// `is_fuigo_api_url`. The two credentials differ in what the user chose: a
/// session token is minted by a login the user never typed a destination for,
/// while `FUIGO_API_KEY` is exported by hand alongside
/// `[endpoints].fuigo_api_base_url`. Someone running a gateway on
/// `http://localhost:8080/v1` configured both, and refusing their own key at
/// their own endpoint would break them for no gain -- the threat is a
/// destination they did NOT choose.
///
/// `is_fuigo_api_url` is specifically wrong here because it grants every
/// loopback URL unconditionally, so a catalogue naming `http://localhost:9999`
/// would harvest the key from any local listener.
///
/// A model with a genuinely third-party `base_url` should carry its own
/// credential (`[model.<key>].env_key`, or a `[model_providers.<id>]` entry),
/// which is resolved earlier and is unaffected by this.
fn env_api_key_may_be_sent_to(model: &str, url: &str) -> bool {
    if crate::util::is_configured_api_origin(url) {
        return true;
    }
    tracing::warn!(
        model = %model,
        base_url = %fuigo_auth::redact_url(url),
        "FUIGO_API_KEY was not attached: this model's endpoint is not a configured \
         API origin. Give the model its own `env_key`, or add the host to \
         `[endpoints]`, if it should be reachable."
    );
    false
}

/// Priority: model api_key/env_key > cached auth-provider token > session token > FUIGO_API_KEY.
pub(crate) fn resolve_credentials(
    model: &ModelEntry,
    session_key: Option<&str>,
) -> ResolvedCredentials {
    let info = model.info();
    let (api_key, base_url, auth_type) = if model
        .auth_provider
        .as_ref()
        .is_some_and(|p| p.subscription_provider().is_some())
    {
        (
            None,
            info.base_url.clone(),
            fuigo_chat_state::AuthType::ApiKey,
        )
    } else if let Some(key) = model.own_credential() {
        (
            Some(key),
            info.base_url.clone(),
            fuigo_chat_state::AuthType::ApiKey,
        )
    } else if let Some(provider) = model.auth_provider.as_ref() {
        debug_assert!(model.effective_auth_provider().is_some());
        (
            provider.cached_token(),
            info.base_url.clone(),
            fuigo_chat_state::AuthType::ApiKey,
        )
    } else if let Some(key) = session_key
        && crate::auth::launch_credential().is_none_or(|launch| launch.api_key.is_none())
        && session_may_be_sent_to(&info.model, &info.base_url)
    {
        (
            Some(key.to_owned()),
            info.base_url.clone(),
            fuigo_chat_state::AuthType::SessionToken,
        )
    } else if let Ok(key) = crate::agent::auth_method::read_fuigo_api_key_env()
        && let url = model
            .api_base_url
            .clone()
            .unwrap_or_else(|| info.base_url.clone())
        && env_api_key_may_be_sent_to(&info.model, &url)
    {
        (Some(key), url, fuigo_chat_state::AuthType::ApiKey)
    } else {
        if let Some(ref env_keys) = model.env_key
            && !env_keys.is_empty()
        {
            tracing::warn!(
                model = %info.model,
                env_key = %env_keys,
                "model has env_key configured but none of the environment variables are set — \
                 requests will have no API key",
            );
        }
        (
            None,
            info.base_url.clone(),
            fuigo_chat_state::AuthType::ApiKey,
        )
    };
    let auth_scheme = info.auth_scheme;
    tracing::debug!(
        model = %info.model,
        auth_type = ?auth_type,
        "resolved credentials"
    );
    ResolvedCredentials {
        api_key,
        base_url,
        auth_type,
        auth_scheme,
    }
}
/// `disable_api_key_auth` at the credential seam: swap a first-party Ferrox Labs API key for the IdP session.
/// When no session is available the request fails and forces a login.
/// BYOK (non-Ferrox Labs `base_url`) is untouched; no-op when the switch is off.
///
/// Two decisions, two predicates (P42):
/// * **Refusing** the API key uses the broad `is_fuigo_api_url` (host only, any scheme or port, every
///   loopback URL). Broad is right for a refusal: it refuses the key in more places, never fewer.
/// * **Substituting** the session token is a delivery, so it asks the one session-delivery predicate,
///   `session_delivery::session_may_reach`. Where the key is refused but the session may not go
///   (`http://`, another port, an unconfigured loopback), the request carries no credential and 401s.
pub(crate) fn enforce_disable_api_key_auth(
    creds: &mut ResolvedCredentials,
    disable_api_key_auth: bool,
    session_key: Option<&str>,
) {
    if disable_api_key_auth
        && creds.auth_type == fuigo_chat_state::AuthType::ApiKey
        && crate::util::is_fuigo_api_url(&creds.base_url)
    {
        let session_may_reach = crate::auth::session_delivery::session_may_reach(&creds.base_url);
        creds.auth_type = fuigo_chat_state::AuthType::SessionToken;
        creds.api_key = session_key.filter(|_| session_may_reach).map(str::to_owned);
        fuigo_telemetry::unified_log::debug(
            "auth: kill switch blocked a first-party API key at the credential seam",
            None,
            Some(serde_json::json!({
                "replaced_with_session": creds.api_key.is_some(),
                "session_withheld_from_destination": session_key.is_some() && !session_may_reach,
                "base_url": creds.base_url,
            })),
        );
    }
}
/// Resolve credentials for an auxiliary sampling path (web search, image description) with the first-party API-key kill switch applied.
/// These paths then honor `disable_api_key_auth` exactly like the main chat path.
fn resolve_credentials_enforced(
    entry: &ModelEntry,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
) -> ResolvedCredentials {
    let mut credentials = resolve_credentials(entry, session_key);
    enforce_disable_api_key_auth(&mut credentials, disable_api_key_auth, session_key);
    credentials
}
pub use fuigo_telemetry::config::deployment_id_from_key;
/// Try to resolve credentials for a model by loading the effective config.
/// Returns `None` (with a warning) if config loading, parsing, or model lookup fails.
/// `session_key` should only be passed when `auth_type` is `SessionToken`; callers must guard this.
pub(crate) fn try_resolve_model_credentials(
    model_id: &str,
    session_key: Option<&str>,
) -> Option<ResolvedCredentials> {
    let raw = crate::config::load_effective_config()
        .map_err(|e| tracing::warn!(error = %e, "config load failed for credential resolution"))
        .ok()?;
    let cfg = Config::new_from_toml_cfg(&raw)
        .map_err(|e| tracing::warn!(error = %e, "config parse failed for credential resolution"))
        .ok()?;
    let models = resolve_model_list(&cfg, None);
    let entry = find_model_by_id(&models, model_id)?;
    let mut credentials = resolve_credentials(entry, session_key);
    enforce_disable_api_key_auth(
        &mut credentials,
        cfg.fuigo_com_config.api_key_auth_disabled(),
        session_key,
    );
    Some(credentials)
}
/// Per-model auth facts (BYOK status and auth scheme) from one effective-config load, memoized by the session actor.
#[derive(Clone, Copy)]
pub(crate) struct ModelAuthFacts {
    pub byok: ModelByok,
    pub auth_scheme: AuthScheme,
}
/// Resolve `model_id` to its auth facts and auth-provider reference from one effective-config load.
/// Both ride the same memo (see `SessionActor::model_auth_memo`).
/// A load/parse failure yields `byok = Unknown`; a model absent from the catalog yields `NotByok`.
/// An empty `model_id` (no sampling config yet) yields `Unknown`, not `NotByok`, so the gate isn't activated for an unidentified model.
pub(crate) fn resolve_model_auth_facts_and_provider(
    model_id: &str,
) -> (ModelAuthFacts, Option<crate::auth::AuthProviderRef>) {
    if model_id.is_empty() {
        return (
            ModelAuthFacts {
                byok: ModelByok::Unknown,
                auth_scheme: AuthScheme::default(),
            },
            None,
        );
    }
    with_resolved_model(model_id, |lookup| {
        let facts = ModelAuthFacts {
            byok: byok_from_lookup(&lookup),
            auth_scheme: match lookup {
                ModelLookup::Loaded(Some(e)) => e.info().auth_scheme,
                _ => AuthScheme::default(),
            },
        };
        let provider = match lookup {
            ModelLookup::Loaded(Some(e)) => e.effective_auth_provider().cloned(),
            _ => None,
        };
        (facts, provider)
    })
}
/// [`ModelEntry::keeps_own_key`] of `model_id` as the config on disk has it; `true` when the config cannot be read.
pub(crate) fn model_keeps_own_key(model_id: &str) -> bool {
    with_resolved_model(model_id, |lookup| match lookup {
        ModelLookup::ConfigUnavailable => true,
        ModelLookup::Loaded(entry) => entry.is_some_and(ModelEntry::keeps_own_key),
    })
}
fn byok_from_lookup(lookup: &ModelLookup) -> ModelByok {
    match lookup {
        ModelLookup::ConfigUnavailable => ModelByok::Unknown,
        ModelLookup::Loaded(Some(e)) if e.has_own_credentials() => ModelByok::Byok,
        ModelLookup::Loaded(_) => ModelByok::NotByok,
    }
}
enum ModelLookup<'a> {
    /// `None` if `model_id` is absent from the catalog.
    Loaded(Option<&'a ModelEntry>),
    ConfigUnavailable,
}
/// Load and parse the effective config and hand the `model_id` lookup to `f`.
/// Keeps "config unavailable" distinct from "model absent" so callers can stay conservative on a transient config failure.
fn with_resolved_model<T>(model_id: &str, f: impl FnOnce(ModelLookup) -> T) -> T {
    let Some(raw) = crate::config::load_effective_config()
        .map_err(|e| tracing::warn!(error = %e, "config load failed for model auth lookup"))
        .ok()
    else {
        return f(ModelLookup::ConfigUnavailable);
    };
    let Some(cfg) = Config::new_from_toml_cfg(&raw)
        .map_err(|e| tracing::warn!(error = %e, "config parse failed for model auth lookup"))
        .ok()
    else {
        return f(ModelLookup::ConfigUnavailable);
    };
    let models = resolve_model_list(&cfg, None);
    f(ModelLookup::Loaded(find_model_by_id(&models, model_id)))
}
/// Resolve a standalone `SamplerConfig` for an auxiliary model slug (image description, session summary, ...).
/// Resolved through the catalog so a `[model.*]` override redirects it to its own endpoint, credentials, and routing `model`.
/// On `None` the caller falls back to the active session's model. `allowlist` is required: a fleet pin binds helper
/// sampling (P169), so a caller cannot reach this without saying which allowlist is in force.
pub(crate) fn resolve_aux_model_sampling_config(
    model_id: &str,
    models: &IndexMap<String, ModelEntry>,
    endpoints: &EndpointsConfig,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    allowlist: &crate::agent::models::EffectiveAllowlist<'_>,
) -> Option<SamplerConfig> {
    resolve_aux_model_sampling_config_inner(
        model_id,
        models,
        endpoints,
        session_key,
        true,
        disable_api_key_auth,
        alpha_test_key,
        client_version,
        HelperModelChoice::Default,
        allowlist,
    )
}
/// [`resolve_aux_model_sampling_config`] for the credential the `AuthManager` holds.
/// P42: a held `AuthMode::ApiKey` credential is a static key, not a session token, so the session-delivery
/// predicate does not bound it on the fallback route (it keeps its pre-P42 behaviour there).
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_aux_model_sampling_config_for_held(
    model_id: &str,
    models: &IndexMap<String, ModelEntry>,
    endpoints: &EndpointsConfig,
    held: Option<&crate::auth::FuigoAuth>,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    choice: HelperModelChoice,
    allowlist: &crate::agent::models::EffectiveAllowlist<'_>,
) -> Option<SamplerConfig> {
    resolve_aux_model_sampling_config_inner(
        model_id,
        models,
        endpoints,
        held.map(|a| a.key.as_str()),
        held.is_none_or(crate::auth::session_delivery::is_session_credential),
        disable_api_key_auth,
        alpha_test_key,
        client_version,
        choice,
        allowlist,
    )
}
#[allow(clippy::too_many_arguments)]
fn resolve_aux_model_sampling_config_inner(
    model_id: &str,
    models: &IndexMap<String, ModelEntry>,
    endpoints: &EndpointsConfig,
    session_key: Option<&str>,
    session_key_is_session: bool,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    choice: HelperModelChoice,
    allowlist: &crate::agent::models::EffectiveAllowlist<'_>,
) -> Option<SamplerConfig> {
    // P169: a fleet `allowed_models` pin binds helper sampling too; `None` sends the caller to the session model.
    if !crate::agent::models::helper_model_admitted(allowlist, models, model_id) {
        tracing::warn!(
            model = %model_id,
            "helper model is outside the organization's allowed_models policy; not sampling it"
        );
        return None;
    }
    let catalog_entry = find_model_by_id(models, model_id).cloned();
    if let Some(entry) = &catalog_entry {
        let credentials = resolve_credentials_enforced(entry, session_key, disable_api_key_auth);
        let mut sampler = sampling_config_for_model(
            entry,
            credentials,
            alpha_test_key.clone(),
            client_version.clone(),
            None,
            None,
        );
        sampler.flux_base_url = Some(endpoints.fuigo_api_base_url.clone());
        if sampler.api_key.is_some() || sampler.subscription.is_some() {
            return Some(sampler);
        }
        if entry.effective_auth_provider().is_some() {
            tracing::warn!(
                model = %model_id,
                "aux model uses an auth provider with no cached token; the caller falls back to its session default"
            );
            return None;
        }
        // P90 F6: a helper the user chose whose endpoint takes no credential (a local model) is
        // used as configured, with no credential. Falling through would substitute the Ferrox
        // inference route and a session/`FUIGO_API_KEY`/deployment key the user never chose
        // for this helper (or, with none, the caller's session fallback). Only an endpoint the
        // Ferrox bearer may be sent to (HTTPS, a trusted Ferrox origin; never arbitrary
        // loopback) is excluded: it needs the bearer the fallthrough supplies.
        if choice == HelperModelChoice::Explicit
            && !crate::util::is_fuigo_api_bearer_url(&sampler.base_url)
        {
            return Some(sampler);
        }
    }
    // P42: this entry carries the bearer as its own `api_key`, which `resolve_credentials` attaches
    // without a destination check, so the session token must pass the one delivery predicate here.
    let inference_base_url = endpoints.resolve_inference_base_url();
    let fuigo_bearer = session_key
        .filter(|_| {
            !session_key_is_session
                || crate::auth::session_delivery::session_may_reach(&inference_base_url)
        })
        .map(|s| s.to_owned())
        .or_else(|| crate::agent::auth_method::read_fuigo_api_key_env().ok())
        .or_else(|| endpoints.deployment_key.clone());
    if let Some(bearer) = fuigo_bearer {
        let aux_model = catalog_entry
            .as_ref()
            .map_or_else(|| model_id.to_owned(), |e| e.info.model.clone());
        // The fallback window comes from the one rule, never a bare 200000 above a known limit.
        let aux_window = window_for_pair(&aux_model, &inference_base_url, None).0;
        let entry = ModelEntry {
            info: ModelInfo {
                upstream_model: None,
                upstream_provider: None,
                user_selectable: true,
                id: None,
                model_family: None,
                model: aux_model,
                base_url: inference_base_url,
                name: None,
                description: None,
                max_completion_tokens: None,
                temperature: None,
                top_p: None,
                api_backend: ApiBackend::Responses,
                auth_scheme: Default::default(),
                extra_headers: IndexMap::new(),
                query_params: IndexMap::new(),
                env_http_headers: IndexMap::new(),
                context_window: aux_window,
                context_windows: Vec::new(),
                max_request_bytes: None,
                notice: None,
                auto_compact_threshold_percent: None,
                system_prompt_label: None,
                use_concise: false,
                agent_type: default_agent_type(),
                agent_type_inferred: false,
                inference_idle_timeout_secs: None,
                max_retries: None,
                subagent_rate_limit_max_attempts: None,
                hidden: true,
                supported_in_api: true,
                reasoning_effort: None,
                supports_reasoning_effort: false,
                reasoning_efforts: Vec::new(),
                variants: Vec::new(),
                supports_backend_search: false,
                programmatic_tool_calling: false,
                compactions_remaining: None,
                compaction_at_tokens: None,
                show_model_fingerprint: false,
                price: None,
                stream_tool_calls: None,
                laziness_detector: LazinessDetectorPerModelConfig::default(),
                window_unknown: false,
                window_user: false,
                rate_limit_retry_threshold: None,
                reasoning_summary: None,
            },
            api_key: Some(bearer),
            env_key: None,
            auth_provider: None,
            api_base_url: None,
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
        };
        let credentials = resolve_credentials_enforced(&entry, session_key, disable_api_key_auth);
        let mut sampler = sampling_config_for_model(
            &entry,
            credentials,
            alpha_test_key,
            client_version,
            None,
            None,
        );
        sampler.flux_base_url = Some(endpoints.fuigo_api_base_url.clone());
        return Some(sampler);
    }
    tracing::warn!(
        aux_model = %model_id,
        "no credentials for auxiliary model; falling back to active model",
    );
    None
}
/// How a helper (auxiliary) model was chosen; see [`stamp_session_local_sampler_fields`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelperModelChoice {
    /// The compiled default or a remote-settings value.
    Default,
    /// Set by the user in a config file, an environment variable or a CLI flag.
    Explicit,
}
impl HelperModelChoice {
    /// `Explicit` exactly when `slug` is the value the user chose for this helper slot.
    pub(crate) fn of(explicit: Option<&str>, slug: &str) -> Self {
        if explicit == Some(slug) {
            Self::Explicit
        } else {
            Self::Default
        }
    }
}
/// Stamp the session-local fields (client id, attribution, bearer resolver, retries) from the active session onto a routed aux `SamplerConfig`.
/// A helper model then keeps the session's auth/attribution.
/// Shared by image-describe and the auto-mode classifier so the two can't drift.
///
/// The resolver gate is host-based, stricter than `session_token_auth_gate`.
/// A session-token deployment on a custom `models_base_url` loses aux-sampler refresh, rather than risk the session bearer on a third-party endpoint.
///
/// During a subscription session a [`HelperModelChoice::Default`] helper is replaced by the
/// subscription session's config: a default must not turn a selected subscription into a paid
/// API call, or into a call on another subscription provider or account (a resolver is bound
/// to its account, so even the same provider may be a different account). A
/// [`HelperModelChoice::Explicit`] helper keeps its own route
/// (P90 F6): the user chose it, possibly to keep images or commands away from the
/// subscription vendor.
pub(crate) fn stamp_session_local_sampler_fields(
    cfg: &mut SamplerConfig,
    active_session_config: &SamplerConfig,
    client_identifier: Option<String>,
    max_retries: Option<u32>,
    choice: HelperModelChoice,
) {
    if active_session_config.subscription.is_some() && choice == HelperModelChoice::Default {
        *cfg = active_session_config.clone();
    }
    cfg.client_identifier = client_identifier;
    cfg.attribution_callback = active_session_config.attribution_callback.clone();
    // Helper calls of a session inherit its park gate whichever route they resolved to.
    cfg.dispatch_gate = active_session_config.dispatch_gate.clone();
    if crate::util::is_fuigo_api_bearer_url(&cfg.base_url) {
        cfg.bearer_resolver = active_session_config.bearer_resolver.clone();
    }
    cfg.max_retries = max_retries;
}
/// Finalize the image-describe model and sampler config for user attachments.
/// Shared so the aux resolve happy path and the `None` fallback cannot diverge between those entry points.
///
/// On aux resolve `Some`, stamp session-local fields onto the helper config.
/// On `None`, fall back to the active session model and full config.
/// That avoids forcing `image_description_model` onto the agent endpoint, which 404s on BYOK / non-proxy routes for internal slugs like `fuigo-build`.
pub(crate) fn finalize_image_describe_sampler_config(
    resolved_aux: Option<SamplerConfig>,
    active_session_config: &SamplerConfig,
    client_identifier: Option<String>,
    max_retries: Option<u32>,
    choice: HelperModelChoice,
) -> (String, SamplerConfig) {
    match resolved_aux {
        Some(mut describe_cfg) => {
            stamp_session_local_sampler_fields(
                &mut describe_cfg,
                active_session_config,
                client_identifier,
                max_retries,
                choice,
            );
            let model = describe_cfg.model.clone();
            (model, describe_cfg)
        }
        None => {
            let model = active_session_config.model.clone();
            (model, active_session_config.clone())
        }
    }
}
/// P90 F6: during a subscription session an explicit helper is used only as the user's own
/// catalog model. A slug the catalog does not know (say a local entry removed by a reload)
/// would otherwise be resolved on the Ferrox inference route with whatever key is around, which
/// is neither the user's helper nor the subscription; it becomes unusable (`None`) instead.
pub(crate) fn explicit_helper_route(
    resolved: Option<SamplerConfig>,
    in_catalog: bool,
    active_session_config: &SamplerConfig,
    choice: HelperModelChoice,
) -> Option<SamplerConfig> {
    if choice == HelperModelChoice::Explicit
        && active_session_config.subscription.is_some()
        && !in_catalog
    {
        return None;
    }
    resolved
}
/// What to do with a helper route resolved earlier (the auto-mode classifier is wired once per
/// session) now that the session's model may have changed; see [`cached_helper_route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CachedHelperRoute {
    /// Use the cached helper route.
    Keep,
    /// Use the session's current model instead.
    UseSession,
    /// Use neither: the helper is the user's explicit choice and cannot be used.
    Refuse,
}
/// P90 F6, re-judged per request against the session's CURRENT config: in a subscription
/// session a default helper follows the session (a route cached before a switch to the
/// subscription may be a paid one), and an explicit helper is kept only while it is still a
/// catalog model ([`explicit_helper_route`]). Outside a subscription session nothing changes.
pub(crate) fn cached_helper_route(
    choice: HelperModelChoice,
    in_catalog: bool,
    active_session_config: &SamplerConfig,
) -> CachedHelperRoute {
    if active_session_config.subscription.is_none() {
        return CachedHelperRoute::Keep;
    }
    match choice {
        HelperModelChoice::Default => CachedHelperRoute::UseSession,
        HelperModelChoice::Explicit if !in_catalog => CachedHelperRoute::Refuse,
        HelperModelChoice::Explicit => CachedHelperRoute::Keep,
    }
}
/// P90 F6: whether a helper must fail instead of falling back to the active session. During a
/// subscription session an explicitly chosen helper that cannot be used is an error: falling
/// back would send its input to the subscription vendor the user chose a different helper to
/// avoid. Image description fails the turn; the auto-mode classifier answers "unavailable"
/// (which asks the user), since it also judges subagents that may run on other providers.
/// The session-summary client is the one exception: it is built during session setup, where a
/// failure would refuse the whole session, and it only ever summarises the session's own
/// conversation, which the session model already receives.
pub(crate) fn explicit_helper_fallback_refused(
    resolved_aux: Option<&SamplerConfig>,
    active_session_config: &SamplerConfig,
    choice: HelperModelChoice,
) -> bool {
    resolved_aux.is_none()
        && choice == HelperModelChoice::Explicit
        && active_session_config.subscription.is_some()
}
/// Re-derive `auth_type` from the model's own credentials so BYOK env-key models stay on `ApiKey` even when a session token is present.
/// Falls back to `fallback` when the model isn't in the on-disk catalog.
pub(crate) fn resolve_chat_state_auth_type(
    model_id: &str,
    session_key: Option<&str>,
    fallback: fuigo_chat_state::AuthType,
) -> fuigo_chat_state::AuthType {
    try_resolve_model_credentials(model_id, session_key)
        .map(|r| r.auth_type)
        .unwrap_or(fallback)
}
/// Selects Ferrox Labs-only Responses extensions for trusted backend-search routes.
///
/// Third-party Responses providers reject `no_inline_citations`.
/// So it must stay on a user-configured HTTPS API origin (or the compiled cli-chat-proxy route) and apply only to models
/// with backend search. P30: this follows configured trust, not the FluxRouter-operated host check. That is unchanged
/// behaviour and is recorded, not certified: the field is requested when the effective model entry says
/// `supports_backend_search`. That flag is model metadata (from a catalogue, possibly inherited, or a `[model.*]`
/// override) and is NOT bound to the current destination: an override can change `base_url` and keep the flag.
/// Nothing verifies that the destination accepts the field. It discloses no identity and no credential, so it is outside both
/// trust classes; contrast `fuigo_extra_ca::fluxrouter::is_fluxrouter_url`, which gates fields Fuigo adds unasked.
pub(crate) fn response_include_extensions(
    supports_backend_search: bool,
    api_backend: &ApiBackend,
    base_url: &str,
) -> Vec<String> {
    let is_trusted_route = crate::util::is_trusted_cli_chat_proxy_url(base_url)
        || crate::util::is_trusted_fuigo_https_url(base_url);
    if supports_backend_search && api_backend == &ApiBackend::Responses && is_trusted_route {
        vec![NO_INLINE_CITATIONS_RESPONSE_INCLUDE.to_owned()]
    } else {
        Vec::new()
    }
}
/// The default is `context_window`, else the first listed window; the choices keep list order and include it.
pub(crate) fn context_window_choices(
    context_window: Option<NonZeroU64>,
    listed: &[NonZeroU64],
) -> Option<(NonZeroU64, Vec<NonZeroU64>)> {
    let default = context_window.or_else(|| listed.first().copied())?;
    if listed.is_empty() {
        return Some((default, Vec::new()));
    }
    let mut choices = Vec::with_capacity(listed.len() + 1);
    if !listed.contains(&default) {
        choices.push(default);
    }
    for window in listed {
        if !choices.contains(window) {
            choices.push(*window);
        }
    }
    Some((default, choices))
}
pub(crate) fn sampling_config_for_model(
    model: &ModelEntry,
    credentials: ResolvedCredentials,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    deployment_id: Option<String>,
    user_id: Option<String>,
) -> SamplerConfig {
    let info = model.info();
    let model_name = info.model.clone();
    let max_completion_tokens = info.max_completion_tokens;
    let temperature = info.temperature;
    let top_p = info.top_p;
    // P70a: `extra_headers` are NOT resolved against the saved key (Astra f3 #1): besides user config they come from
    // the remote model catalogue and its disk cache (`models/cache.rs` keeps them as literal values), and resolving
    // `${FUIGO_API_KEY}` there would hand the key to a catalogue-named endpoint. `api_key` (user config only) and
    // `env_key` / `env_http_headers` are the spellings that see it.
    let mut extra_headers = info.extra_headers.clone();
    inject_url_derived_headers(
        &mut extra_headers,
        alpha_test_key.as_deref(),
        &credentials.base_url,
    );
    let api_backend = info.api_backend.clone();
    let extra_response_includes = response_include_extensions(
        info.supports_backend_search,
        &api_backend,
        &credentials.base_url,
    );
    let mut sampler = SamplerConfig {
        api_key: credentials.api_key,
        model: model_name,
        base_url: credentials.base_url,
        flux_base_url: None,
        max_completion_tokens,
        temperature,
        top_p,
        api_backend,
        auth_scheme: credentials.auth_scheme,
        extra_headers,
        extra_response_includes,
        query_params: info.query_params.clone(),
        env_http_headers: info.env_http_headers.clone(),
        context_window: info.context_window.get(),
        max_request_bytes: Some(
            info.max_request_bytes
                .unwrap_or_else(|| info.api_backend.default_max_request_bytes()),
        ),
        client_version,
        reasoning_effort: info.reasoning_effort,
        reasoning_summary: info.reasoning_summary,
        force_http1: false,
        max_retries: info.max_retries,
        rate_limit_retry_threshold: info.rate_limit_retry_threshold,
        stream_tool_calls: info.stream_tool_calls.unwrap_or(false),
        idle_timeout_secs: None,
        client_identifier: None,
        deployment_id,
        user_id,
        origin_client: None,
        attribution_callback: None,
        bearer_resolver: None,
        supports_backend_search: info.supports_backend_search,
        programmatic_tool_calling: crate::agent::programmatic_tools::enabled_for(info),
        compactions_remaining: info.compactions_remaining,
        compaction_at_tokens: info.compaction_at_tokens,
        doom_loop_recovery: None,
        subscription: None,
        subscription_resolver: None,
        header_injector: None,
        stated_wait_cap: None,
        dispatch_gate: None,
        mtls_cert_dir: model.mtls_cert_dir.clone(),
        prompt_cache_ttl: model.prompt_cache_ttl,
    };
    if let Some(provider) = model.effective_auth_provider() {
        crate::auth::subscription::inference::configure(
            &mut sampler,
            provider,
            model.api_key.is_some() || model.env_key.is_some(),
        );
    }
    sampler
}
/// Fold URL-derived headers into `extra_headers`.
///
/// The sampler crate is intentionally URL-agnostic: it does not inspect `base_url` to decide which auth or staging headers to add.
/// Replicate the URL-derived header logic at the shell boundary so callers downstream see a single homogenous header bag.
///
/// * cli-chat-proxy bases get `X-XAI-Token-Auth` and `x-authenticateresponse` headers.
///   This mirrors the inline match in the legacy `sampling::Client::new` on `is_cli_chat_proxy_url`.
/// * With the optional non-production feature, matching Ferrox-operated non-production hosts may get an extra access header from the corresponding key argument.
///
/// Existing entries are never overwritten so callers can pre-set a value.
pub(crate) fn inject_url_derived_headers(
    headers: &mut IndexMap<String, String>,
    alpha_test_key: Option<&str>,
    base_url: &str,
) {
    if crate::util::is_cli_chat_proxy_url(base_url) {
        headers
            .entry("X-XAI-Token-Auth".to_string())
            .or_insert_with(|| "xai-grok-cli".to_string());
        headers
            .entry("x-authenticateresponse".to_string())
            .or_insert_with(|| "authenticate-response".to_string());
    }
    // P15-R examined this line and left it UNGATED, deliberately. It is the one `x-fuigo-*`
    // name outside `fuigo-sampler` that reaches a BYOK destination, and P15's §4 deliverable
    // was to enumerate the namespace, so the decision is recorded here rather than left to be
    // rediscovered:
    //
    // * The value is two-valued — `"interactive"` or `"headless"` (`fuigo_http::CLIENT_MODE_HEADER`).
    //   It is a behavioural flag, not an identifier: it is identical for every user in the same
    //   mode, so it cannot correlate one user's traffic across providers. That is the property
    //   the P15 gate exists to protect, and this header does not have it.
    // * It discloses strictly LESS than what already reaches the same destination
    //   unconditionally: `fuigo_sampler`'s `SamplingClient::new` always sets
    //   `User-Agent: fuigo-shell/<version> (<os>; <arch>)`, on every request to every host, with
    //   no gate. Withholding `x-fuigo-client-mode` while announcing the product, version and
    //   platform in the UA would buy nothing.
    // * Gating it on `fuigo_extra_ca::fluxrouter::is_fluxrouter_operated_url` (a compiled
    //   `https://api.fluxrouter.ai` host check; `is_first_party_url` before P30) would strip it
    //   from self-hosted gateways and from the cli-chat-proxy this very function exists to
    //   serve. P30 resolved the "two definitions of first-party" collision by naming the two
    //   classes apart (FluxRouter-operated = identity disclosure; user-configured API origin =
    //   credential delivery, `docs/destination-trust-policy.md`). This header is neither: it
    //   carries no identity and no credential, so it is ungated.
    // * `config_tests::inject_url_derived_headers_skips_proxy_headers_for_external_url` pins the
    //   present behaviour on purpose: it asserts the proxy-auth pair IS withheld from
    //   `https://api.x.ai/v1` and that this header is NOT. Changing it is a contract change and
    //   belongs in its own packet, with that test rewritten deliberately.
    //
    // The `x-fuigo-*` names that DO carry identity are gated, and enumerated, in
    // `fuigo_sampler::client` (`CLIENT_IDENTITY_HEADERS`, `PER_REQUEST_IDENTITY_HEADERS`).
    headers
        .entry(crate::http::CLIENT_MODE_HEADER.to_string())
        .or_insert_with(|| crate::http::process_client_mode().to_string());
    let _ = (alpha_test_key, base_url);
}
fn resolve_hidden_default_web_search_sampling_config(
    model_id: &str,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    endpoints: &EndpointsConfig,
) -> SamplerConfig {
    let entry = ModelEntry {
        info: ModelInfo {
            upstream_model: None,
            upstream_provider: None,
            id: None,
            model_family: None,
            model: model_id.to_owned(),
            base_url: endpoints.resolve_inference_base_url(),
            name: None,
            description: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend: ApiBackend::Responses,
            auth_scheme: Default::default(),
            extra_headers: IndexMap::new(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: NonZeroU64::new(200_000).unwrap(),
            context_windows: Vec::new(),
            max_request_bytes: None,
            notice: None,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            use_concise: false,
            agent_type: default_agent_type(),
            agent_type_inferred: false,
            inference_idle_timeout_secs: None,
            max_retries: None,
            subagent_rate_limit_max_attempts: None,
            hidden: true,
            user_selectable: true,
            supported_in_api: true,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            variants: Vec::new(),
            supports_backend_search: false,
            programmatic_tool_calling: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            price: None,
            stream_tool_calls: None,
            laziness_detector: LazinessDetectorPerModelConfig::default(),
            window_unknown: false,
            window_user: false,
            rate_limit_retry_threshold: None,
            reasoning_summary: None,
        },
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    };
    let credentials = resolve_credentials_enforced(&entry, session_key, disable_api_key_auth);
    let mut sampler = sampling_config_for_model(
        &entry,
        credentials,
        alpha_test_key,
        client_version,
        None,
        None,
    );
    sampler.flux_base_url = Some(endpoints.fuigo_api_base_url.clone());
    sampler
}
pub(crate) fn resolve_web_search_sampling_config(
    model_id: &str,
    models: &IndexMap<String, ModelEntry>,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    endpoints: &EndpointsConfig,
    allowlist: &crate::agent::models::EffectiveAllowlist<'_>,
) -> Option<SamplerConfig> {
    if !crate::agent::models::helper_model_admitted(allowlist, models, model_id) {
        tracing::warn!(
            web_search_model = %model_id,
            "web search model is outside the organization's allowed_models policy; disabling web search"
        );
        return None;
    }
    let resolved = if let Some(entry) = find_model_by_id(models, model_id).cloned() {
        let credentials = resolve_credentials_enforced(&entry, session_key, disable_api_key_auth);
        if credentials.api_key.is_none()
            && entry
                .effective_auth_provider()
                .is_some_and(|p| p.subscription_provider().is_none())
        {
            tracing::warn!(
                web_search_model = %model_id,
                "web search model uses an auth provider with no cached token; disabling web search"
            );
            return None;
        }
        Some(sampling_config_for_model(
            &entry,
            credentials,
            alpha_test_key,
            client_version,
            None,
            None,
        ))
    } else if model_id == crate::models::default_web_search_model() {
        Some(resolve_hidden_default_web_search_sampling_config(
            model_id,
            session_key,
            disable_api_key_auth,
            alpha_test_key,
            client_version,
            endpoints,
        ))
    } else {
        None
    };
    if resolved.is_none() {
        tracing::warn!(
            web_search_model = %model_id,
            "configured web_search model not found; disabling web search"
        );
    }
    resolved.map(|mut sampler| {
        sampler.flux_base_url = Some(endpoints.fuigo_api_base_url.clone());
        crate::tools::config::web_search_sampling_config(sampler)
    })
}
/// Meta on a Flux Router row: `{model, provider}` the maker's own names for it.
pub const UPSTREAM_META_KEY: &str = "upstream";
/// Meta on a Flux-route row whose base URL is not the configured API origin.
pub const OFF_ORIGIN_META_KEY: &str = "offOrigin";
pub(crate) fn to_acp_model_info(
    models: &IndexMap<String, ModelEntry>,
) -> IndexMap<acp::ModelId, acp::ModelInfo> {
    models
        .iter()
        .map(|(key, model)| {
            let info = model.info();
            let model_id = acp::ModelId::new(Arc::from(key.clone()));
            let total_context_tokens = info.context_window.get();
            let meta = {
                let mut map = serde_json::Map::new();
                map.insert(
                    "totalContextTokens".to_string(),
                    serde_json::Value::Number(total_context_tokens.into()),
                );
                map.insert(
                    "agentType".to_string(),
                    serde_json::Value::String(info.agent_type.clone()),
                );
                if info.supports_reasoning_effort {
                    map.insert(
                        "supportsReasoningEffort".to_string(),
                        serde_json::Value::Bool(true),
                    );
                    if let Some(effort) = info.reasoning_effort {
                        map.insert(
                            REASONING_EFFORT_META_KEY.to_string(),
                            reasoning_effort_meta_value(effort),
                        );
                    }
                }
                if !info.reasoning_efforts.is_empty() {
                    map.insert(
                        REASONING_EFFORTS_META_KEY.to_string(),
                        reasoning_efforts_meta_value(&info.reasoning_efforts),
                    );
                }
                if info.context_windows.len() > 1 {
                    map.insert(
                        CONTEXT_WINDOWS_META_KEY.to_string(),
                        context_windows_meta_value(&info.context_windows),
                    );
                }
                if let Some(notice) = info.notice.clone().and_then(sanitize_model_notice) {
                    map.insert(MODEL_NOTICE_META_KEY.to_owned(), notice.to_meta_value());
                }
                // Flux Router is the default route and is what every client already assumes; the wire
                // shape pinned by the conformance golden is unchanged for it. Only a subscription or a
                // provider key says so.
                let route = model.route();
                if route.kind != crate::auth::provider_status::RouteKind::Flux {
                    map.insert(
                    ROUTE_META_KEY.to_owned(),
                    serde_json::json!({ "label": route.label, "badge": route.badge(), "kind": format!("{:?}", route.kind) }),
                    );
                } else if !crate::util::is_configured_api_origin(&info.base_url) {
                    // A catalog row pointing away from the configured API: it keeps its own route but never
                    // stands in for another model's Flux entry.
                    map.insert(OFF_ORIGIN_META_KEY.to_owned(), serde_json::Value::Bool(true));
                } else if let Some(upstream) = &info.upstream_model {
                    let mut value = serde_json::json!({ "model": upstream });
                    if let Some(provider) = &info.upstream_provider {
                        value["provider"] = serde_json::Value::String(provider.clone());
                    }
                    map.insert(UPSTREAM_META_KEY.to_owned(), value);
                }
                if map.is_empty() { None } else { Some(map) }
            };
            (
                model_id.clone(),
                acp::ModelInfo::new(
                    model_id,
                    info.name.clone().unwrap_or_else(|| info.model.clone()),
                )
                .description(info.description.clone())
                .meta(meta),
            )
        })
        .collect()
}
/// `ModelInfo.meta` key carrying the route Fuigo will use for the model: `{label, badge, kind}`.
pub const ROUTE_META_KEY: &str = "route";
pub const MODEL_SWITCH_INCOMPATIBLE_AGENT: &str = "MODEL_SWITCH_INCOMPATIBLE_AGENT";
/// Error code for model switch failure during the zero-turn full harness rebuild path.
/// Emitted when `RebuildAgentForDefinition` fails.
/// That covers a definition that could not be resolved at handler time, an `AgentBuilder::build()` error, or a turn racing the rebuild.
pub const MODEL_SWITCH_REBUILD_FAILED: &str = "MODEL_SWITCH_REBUILD_FAILED";
/// Structured error payload for model switch rejection due to agent type incompatibility.
/// Serialized into `acp::Error.data` by the shell and deserialized by the TUI for user-friendly error rendering.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelSwitchIncompatibleAgentError {
    /// Stable machine-readable error code (always `MODEL_SWITCH_INCOMPATIBLE_AGENT`).
    pub code: String,
    pub active_agent_type: String,
    /// The agent type required by the target model.
    pub required_agent_type: String,
    pub model_id: String,
    /// Remediation hint for the client.
    pub suggestion: String,
}
impl ModelSwitchIncompatibleAgentError {
    /// Build an `acp::Error` with this structured payload.
    pub(crate) fn into_acp_error(self) -> acp::Error {
        let message = format!(
            "Cannot switch to model '{}': it requires agent '{}' but the active agent is '{}'. \
             Start a new session to use this model.",
            self.model_id, self.required_agent_type, self.active_agent_type,
        );
        acp::Error::new(acp::ErrorCode::InvalidRequest.into(), message.clone()).data(
            crate::acp_error::error_data_with_fields(
                crate::acp_error::AcpErrorKind::InvalidRequest,
                message,
                serde_json::to_value(&self).unwrap_or_default(),
            ),
        )
    }
    /// Try to parse from an `acp::Error.data` field.
    pub fn from_acp_error(err: &acp::Error) -> Option<Self> {
        let data = err.data.as_ref()?;
        let code = data.get("code")?.as_str()?;
        if code != MODEL_SWITCH_INCOMPATIBLE_AGENT {
            return None;
        }
        serde_json::from_value(data.clone()).ok()
    }
    /// Render a user-friendly error message for the TUI.
    pub fn user_message(&self) -> String {
        format!(
            "Cannot switch to '{}' — it requires agent '{}' but the active agent is '{}'. \
             Start /new to use this model.",
            self.model_id, self.required_agent_type, self.active_agent_type,
        )
    }
}
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;

#[test]
fn user_presets_are_recognized_by_the_raw_config_reader() {
    let raw =
        toml::from_str::<toml::Value>("[presets.1]\nmodel = 'sample'\npermission_mode = 'ask'")
            .unwrap();
    let mut base = toml::Value::try_from(Config::default()).unwrap();
    crate::config::deep_merge_toml(&mut base, &raw);
    let (_, unused) = Config::deserialize_collecting_unrecognized(base, &raw).unwrap();
    assert!(unused.is_empty());
}
