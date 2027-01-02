use serde::{Deserialize, Serialize};

use fuigo_sampling_types::{
    ApiErrorCode, AttemptAccounting, ConversationResponse, EmptyResponseContext,
    ResponseModelMetadata, SamplingError, SentCredential,
};

use crate::metrics::InferenceLatencyStats;
use crate::types::RequestId;

/// Which content channel a token belongs to.
///
/// Extensible: adding a new channel (e.g., `Planning`) only requires a new variant here, not new [`SamplingEvent`] variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SamplingChannel {
    Text,
    Reasoning,
}

/// Why the in-flight request was stripped.
/// What to do about it (e.g. persist the strip to stored history) is the consumer's decision, not the sampler's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripReason {
    /// A 400 stamped with the invalid-image code: the server's deterministic verdict on this exact payload.
    ServerRejected,
    /// An image was identified in the sent payload, or the repaired payload succeeded.
    RefusedImage,
    /// A size/transport heuristic (413, connection reset on upload) or a non-deterministic rejection.
    /// Non-deterministic covers a proxy-wrapped 500, a legacy phrase match, or a mid-stream error.
    /// The failure may be transient and blames no particular image.
    PayloadHeuristic,
}

impl StripReason {
    /// snake_case label for telemetry.
    pub fn as_str(self) -> &'static str {
        match self {
            StripReason::ServerRejected => "server_rejected",
            StripReason::RefusedImage => "refused_image",
            StripReason::PayloadHeuristic => "payload_heuristic",
        }
    }
}

/// Events emitted by the sampler for a single in-flight request.
///
/// Events are sent on the shared event channel that callers subscribe to.
/// The session translates these into ACP notifications.
#[derive(Debug, Clone)]
#[allow(
    clippy::large_enum_variant,
    reason = "SamplingError inlines the upstream classification; boxing it touches every construction site and is a separate refactor"
)]
pub enum SamplingEvent {
    /// HTTP stream established, headers read. Emitted before any content.
    StreamStarted {
        request_id: RequestId,
        timestamp_ms: i64,
    },

    /// Latest known usage/cost snapshot, independent of accepted output.
    /// Backend transforms report the current attempt; the retry owner publishes
    /// cumulative request totals, including discarded attempts, before terminal events.
    AttemptAccounting {
        request_id: RequestId,
        accounting: AttemptAccounting,
    },

    /// First content token received for a request.
    FirstToken { request_id: RequestId },

    /// Content token in a named channel (text or reasoning).
    ChannelToken {
        request_id: RequestId,
        channel: SamplingChannel,
        text: String,
        chunk_index: u64,
    },

    /// Streaming delta carrying a fragment of a tool call.
    ///
    /// Emitted by the L2 transforms (Chat Completions, Responses, Messages) per-chunk as the model streams tool-call arguments.
    /// Any single `arguments_delta` is NOT necessarily valid JSON in isolation.
    ToolCallDelta {
        request_id: RequestId,
        tool_index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },

    /// The provider opened a response (Messages `message_start`).
    /// Carries the real message id, model, and input-side token counts exactly as they arrive on the wire, before any content.
    /// Emitted in order so partial-mode consumers can emit the real `message_start` id/usage instead of a synthesized placeholder.
    /// Emitted by the Messages L2 transform only; the Responses/Chat transforms lack these fields at stream open and emit nothing here.
    ///
    /// `input_tokens` is the uncached prompt portion.
    /// The Anthropic Messages API reports cache hits and writes in the separate `cache_read_input_tokens` and `cache_creation_input_tokens` buckets.
    /// Both are known at `message_start`.
    ResponseStarted {
        request_id: RequestId,
        message_id: String,
        model: String,
        input_tokens: u64,
        cache_read_input_tokens: u64,
        cache_creation_input_tokens: u64,
    },

    /// The reasoning (thinking) block finished and its encrypted signature is known (Messages thinking `content_block_stop`).
    /// Emitted in order so partial-mode consumers can emit `signature_delta` before the thinking block's `content_block_stop`.
    /// Emitted by the Messages L2 transform only.
    ReasoningCompleted {
        request_id: RequestId,
        signature: String,
    },

    /// A `redacted_thinking` block finished: the model's encrypted reasoning, opaque to the client, with its `data` blob.
    /// Emitted at the block's stop, in wire order with the `ReasoningCompleted` events around it, so a headless consumer keeps
    /// the block where the model put it. Emitted by the Messages L2 transform only; an empty blob is not forwarded.
    RedactedThinking { request_id: RequestId, data: String },

    /// Streaming completed successfully.
    Completed {
        request_id: RequestId,
        response: Box<ConversationResponse>,
        metrics: InferenceLatencyStats,
    },

    /// All server-reported doom-loop labels observed on an attempt that is being discarded before `Completed` can carry its response.
    /// Labels only; recovery policy remains encoded separately on `Retrying`.
    DoomLoopSignals {
        request_id: RequestId,
        triggers: Vec<String>,
    },

    /// Images were stripped from the in-flight request before a retry.
    /// Persist the strip on `ServerRejected`.
    ImagesStripped {
        request_id: RequestId,
        /// URLs actually stripped from this request.
        stripped_urls: Vec<std::sync::Arc<str>>,
        reason: StripReason,
    },

    /// Request is being retried.
    Retrying {
        upstream: fuigo_sampling_types::error::UpstreamError,
        request_id: RequestId,
        attempt: u32,
        max_retries: u32,
        /// Typed retry class so consumers never have to sniff `reason` (e.g. the shell's doom-loop recovery counter).
        kind: SamplingErrorKind,
        reason: String,
        /// Recovery-action payload when `kind == DoomLoopDetected`.
        /// The confident trigger labels plus the chunk index the mid-stream abort fired at (`None` for terminal-response detections).
        /// Labels only.
        doom_loop_triggers: Option<Vec<String>>,
        doom_loop_aborted_at_chunk: Option<u64>,
    },

    /// Request failed (after exhausting retries or non-retryable error).
    Failed {
        request_id: RequestId,
        error: SamplingErrorInfo,
    },

    /// Model metadata received from response headers.
    ModelMetadata {
        request_id: RequestId,
        metadata: ResponseModelMetadata,
    },

    /// A backend-hosted tool call has started execution on the server (e.g., web search is in progress).
    /// The client does NOT execute these; the backend's agentic sampler handles them.
    BackendToolCallStarted {
        request_id: RequestId,
        call_id: String,
        name: String,
    },

    /// A backend-hosted tool call has completed execution on the server.
    BackendToolCallCompleted {
        request_id: RequestId,
        call_id: String,
        name: String,
        /// Structured result data from the backend tool (tool-specific).
        /// For web search: `{"query": "...", "sources": [{"url": "..."}, ...]}`
        result: Option<serde_json::Value>,
    },
}

impl SamplingEvent {
    /// Sampler request that owns this event.
    pub fn request_id(&self) -> &RequestId {
        match self {
            Self::StreamStarted { request_id, .. }
            | Self::AttemptAccounting { request_id, .. }
            | Self::FirstToken { request_id }
            | Self::ChannelToken { request_id, .. }
            | Self::ToolCallDelta { request_id, .. }
            | Self::ResponseStarted { request_id, .. }
            | Self::ReasoningCompleted { request_id, .. }
            | Self::RedactedThinking { request_id, .. }
            | Self::Completed { request_id, .. }
            | Self::DoomLoopSignals { request_id, .. }
            | Self::ImagesStripped { request_id, .. }
            | Self::Retrying { request_id, .. }
            | Self::Failed { request_id, .. }
            | Self::ModelMetadata { request_id, .. }
            | Self::BackendToolCallStarted { request_id, .. }
            | Self::BackendToolCallCompleted { request_id, .. } => request_id,
        }
    }
}

/// Serializable mirror of [`SamplingError`].
///
/// The rich `SamplingError` carries non-serializable inner values (`reqwest::Error`, `serde_json::Error`) so it cannot cross a network boundary.
/// `SamplingErrorInfo` extracts the bits that downstream consumers (UIs, gRPC adapters) actually need.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamplingErrorInfo {
    pub kind: SamplingErrorKind,
    pub status_code: Option<u16>,
    pub message: String,
    pub is_retryable: bool,
    pub retry_after_secs: Option<u64>,
    /// Parsed `x-should-retry` response header.
    /// `Some(false)` means the server blames the request content; never retry.
    /// `None` means the header was absent, or the payload came from an older peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub should_retry: Option<bool>,
    /// The server error envelope's `code` slot (e.g. `invalid_image`).
    /// Serializes as the plain wire string; `None` when absent or from an older peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ApiErrorCode>,
    #[serde(
        default,
        deserialize_with = "fuigo_sampling_types::upstream_vocab::deserialize_optional",
        serialize_with = "fuigo_sampling_types::upstream_vocab::serialize_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub upstream_state: Option<String>,
    #[serde(
        default,
        deserialize_with = "fuigo_sampling_types::upstream_vocab::deserialize_optional",
        serialize_with = "fuigo_sampling_types::upstream_vocab::serialize_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub upstream_type: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "fuigo_sampling_types::error::UpstreamError::is_empty",
        serialize_with = "fuigo_sampling_types::upstream_vocab::serialize_internal",
        deserialize_with = "fuigo_sampling_types::upstream_vocab::deserialize_internal"
    )]
    pub upstream_details: fuigo_sampling_types::error::UpstreamError,
    pub model_metadata: Option<ResponseModelMetadata>,
    /// Present only when `kind == EmptyResponse`.
    /// Carries the structured context from the L2 stream so downstream consumers can distinguish reasoning-only completions from transport failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_response_context: Option<EmptyResponseContext>,
    /// Present only when `kind == DoomLoopDetected`.
    /// Raw trigger labels (never generation content) so the retry loop can reconstruct the rich error from a synthesized L2 failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doom_loop_triggers: Option<Vec<String>>,
    /// Stream chunk index the mid-stream doom-loop abort fired at.
    /// Telemetry only; `None` for terminal-response detections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doom_loop_aborted_at_chunk: Option<u64>,
    /// Meaningful only when `kind == Auth`: whether the rejected request actually carried a credential on the wire.
    /// Defaults to `Unknown` (charge-the-budget behavior) for payloads from older peers.
    #[serde(default, skip_serializing_if = "SentCredential::is_unknown")]
    pub credential: SentCredential,
}

impl SamplingErrorInfo {
    pub fn upstream(&self) -> fuigo_sampling_types::error::UpstreamError {
        let mut u = self.upstream_details.clone();
        u.http_status = self.status_code.or(u.http_status);
        u.state = u.state.or_else(|| {
            self.upstream_state
                .clone()
                .filter(|s| fuigo_sampling_types::error::is_upstream_slug(s))
        });
        u.error_type = u.error_type.or_else(|| {
            self.upstream_type
                .clone()
                .filter(|s| fuigo_sampling_types::error::is_upstream_slug(s))
        });
        u
    }
}

/// Coarse-grained classification of a sampling failure.
///
/// Intentionally narrow: context-window-exceeded has NO variant because the sampler lacks the tracked token counts to detect it reliably.
/// Context-window errors arrive as `Api { status: 400, .. }` with model metadata; the session inspects the metadata and decides whether to compact.
///
/// The derived serde form (PascalCase, in `SamplingErrorInfo`) is frozen wire format and differs from [`Self::as_str`]'s snake_case tags.
/// Do not "clean up" with `rename_all`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SamplingErrorKind {
    Auth,
    ChatgptRouteClosed,
    ChatgptSignInRefused,
    Http,
    Api,
    Serialization,
    IdleTimeout,
    RateLimited,
    EmptyResponse,
    MaxTokensTruncation,
    DoomLoopDetected,
    /// The request was cancelled client-side (turn cancel, rewind, a superseded request id, sampler shutdown) before it produced a result.
    /// Not an upstream failure: no status, never retried, and the wire tag is `cancelled`.
    Cancelled,
}

impl SamplingErrorKind {
    /// Stable, lowercase string form suitable for telemetry tags (e.g., analytics `error_type` columns and signals histograms).
    /// Mirrors the strings used in the shell's `stream_conversation_with_retries` error classifier so both emit the same tags.
    pub fn as_str(self) -> &'static str {
        match self {
            SamplingErrorKind::Auth => "auth",
            SamplingErrorKind::ChatgptRouteClosed => "chatgpt_route_closed",
            SamplingErrorKind::ChatgptSignInRefused => "chatgpt_sign_in_refused",
            SamplingErrorKind::Http => "http",
            SamplingErrorKind::Api => "api",
            SamplingErrorKind::Serialization => "serialization",
            SamplingErrorKind::IdleTimeout => "idle_timeout",
            SamplingErrorKind::RateLimited => "rate_limited",
            SamplingErrorKind::EmptyResponse => "empty_response",
            SamplingErrorKind::MaxTokensTruncation => "max_tokens_truncation",
            SamplingErrorKind::DoomLoopDetected => "doom_loop_detected",
            SamplingErrorKind::Cancelled => "cancelled",
        }
    }
}

/// [`SamplingErrorKind::from_str`] error: the wire string matched no known kind (a newer peer's kind); callers degrade to untyped via `.ok()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownSamplingErrorKind;

/// Inverse of [`SamplingErrorKind::as_str`]; the round-trip test exercises both maps for every listed variant.
impl std::str::FromStr for SamplingErrorKind {
    type Err = UnknownSamplingErrorKind;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "auth" => Self::Auth,
            "chatgpt_route_closed" => Self::ChatgptRouteClosed,
            "chatgpt_sign_in_refused" => Self::ChatgptSignInRefused,
            "http" => Self::Http,
            "api" => Self::Api,
            "serialization" => Self::Serialization,
            "idle_timeout" => Self::IdleTimeout,
            "rate_limited" => Self::RateLimited,
            "empty_response" => Self::EmptyResponse,
            "max_tokens_truncation" => Self::MaxTokensTruncation,
            "doom_loop_detected" => Self::DoomLoopDetected,
            "cancelled" => Self::Cancelled,
            _ => return Err(UnknownSamplingErrorKind),
        })
    }
}

/// Message of the completion error a cancelled request resolves with (see [`request_cancelled_error`]).
pub use fuigo_sampling_types::error::REQUEST_CANCELLED_MESSAGE;

/// The completion error a cancelled request resolves with: [`SamplingError::Cancelled`], classified [`SamplingErrorKind::Cancelled`].
pub fn request_cancelled_error() -> SamplingError {
    SamplingError::Cancelled
}

impl From<&SamplingError> for SamplingErrorInfo {
    fn from(err: &SamplingError) -> Self {
        let is_retryable = err.is_retryable();
        let message = err.to_string();

        let (kind, status_code, retry_after_secs, model_metadata) = match err {
            SamplingError::Auth { .. } => (SamplingErrorKind::Auth, None, None, None),
            // Keep the status in upstream only. A top-level 401 asks clients to sign in again.
            SamplingError::ChatgptRouteClosed(_) => {
                (SamplingErrorKind::ChatgptRouteClosed, None, None, None)
            }
            SamplingError::ChatgptSignInRefused(_) => {
                (SamplingErrorKind::ChatgptSignInRefused, None, None, None)
            }
            SamplingError::InvalidConfiguration(_) | SamplingError::MtlsConfiguration(_) => {
                (SamplingErrorKind::Api, None, None, None)
            }
            SamplingError::Http(_) => (SamplingErrorKind::Http, None, None, None),
            SamplingError::Serialization(_) => (SamplingErrorKind::Serialization, None, None, None),
            SamplingError::Api {
                status,
                model_metadata,
                retry_after_secs,
                ..
            } => {
                let kind = if err.is_rate_limited() {
                    SamplingErrorKind::RateLimited
                } else {
                    SamplingErrorKind::Api
                };
                (
                    kind,
                    Some(status.as_u16()),
                    *retry_after_secs,
                    model_metadata.clone(),
                )
            }
            SamplingError::EventStreamError(_) => (SamplingErrorKind::Http, None, None, None),
            SamplingError::StreamError { .. } => (SamplingErrorKind::Api, None, None, None),
            SamplingError::IdleTimeout { .. } => (SamplingErrorKind::IdleTimeout, None, None, None),
            SamplingError::EmptyResponse { .. } => {
                (SamplingErrorKind::EmptyResponse, None, None, None)
            }
            SamplingError::MaxTokensTruncation => {
                (SamplingErrorKind::MaxTokensTruncation, None, None, None)
            }
            SamplingError::DoomLoopDetected { .. } => {
                (SamplingErrorKind::DoomLoopDetected, None, None, None)
            }
            SamplingError::Cancelled => (SamplingErrorKind::Cancelled, None, None, None),
        };

        let empty_response_context = match err {
            SamplingError::EmptyResponse { context } => Some(context.clone()),
            _ => None,
        };
        let (doom_loop_triggers, doom_loop_aborted_at_chunk) = match err {
            SamplingError::DoomLoopDetected {
                triggers,
                aborted_at_chunk,
            } => (Some(triggers.clone()), *aborted_at_chunk),
            _ => (None, None),
        };
        let credential = match err {
            SamplingError::Auth { credential, .. } => *credential,
            _ => SentCredential::Unknown,
        };
        let error_code = match err {
            SamplingError::Api { error_code, .. } => error_code.clone(),
            SamplingError::StreamError { code, .. } => code.clone(),
            _ => None,
        };

        Self {
            upstream_details: err.upstream(),
            kind,
            status_code,
            message,
            should_retry: err.should_retry_header(),
            error_code,
            upstream_state: match err {
                SamplingError::Api { upstream_state, .. } => upstream_state
                    .clone()
                    .filter(|s| fuigo_sampling_types::error::is_upstream_slug(s)),
                _ => None,
            },
            upstream_type: match err {
                SamplingError::Api { upstream_type, .. } => upstream_type.clone(),
                SamplingError::StreamError { error_type, .. } => Some(error_type.clone()),
                _ => None,
            }
            .filter(|s| fuigo_sampling_types::error::is_upstream_slug(s)),
            is_retryable,
            retry_after_secs,
            model_metadata,
            empty_response_context,
            doom_loop_triggers,
            doom_loop_aborted_at_chunk,
            credential,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_sampling_types::ApiErrorCode;
    use reqwest::StatusCode;

    #[test]
    fn from_sampling_error_carries_should_retry_header() {
        let err = SamplingError::Api {
            status: StatusCode::from_u16(529).expect("valid status"),
            message: "Overloaded".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.should_retry, Some(false));

        // Non-Api variants have no header
        let stream_err = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "overloaded_error".into(),
            message: "Overloaded".into(),
            code: None,
        };
        assert_eq!(SamplingErrorInfo::from(&stream_err).should_retry, None);
    }

    #[test]
    fn from_sampling_error_carries_error_code() {
        let api = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "bad image".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::InvalidImage),
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert_eq!(
            SamplingErrorInfo::from(&api).error_code,
            Some(ApiErrorCode::InvalidImage)
        );

        let stream = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "invalid_request_error".into(),
            message: "bad image".into(),
            code: Some(ApiErrorCode::InvalidImage),
        };
        assert_eq!(
            SamplingErrorInfo::from(&stream).error_code,
            Some(ApiErrorCode::InvalidImage)
        );

        // Non-wire variants carry none.
        assert_eq!(
            SamplingErrorInfo::from(&SamplingError::auth_unknown("x")).error_code,
            None
        );
    }

    #[test]
    fn auth_variant_classified_as_auth() {
        let err = SamplingError::auth_unknown("bad token");
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Auth);
        assert_eq!(info.status_code, None);
        assert!(!info.is_retryable);
        assert_eq!(info.retry_after_secs, None);
        assert!(info.model_metadata.is_none());
        assert!(info.message.contains("bad token"));
    }

    /// A payload from a peer that predates `credential` must still parse, defaulting to `Unknown` (charge-the-budget behavior).
    #[test]
    fn info_without_credential_field_deserializes_to_unknown() {
        let info: SamplingErrorInfo = serde_json::from_str(
            r#"{"kind":"Auth","status_code":401,"message":"x","is_retryable":false,
                "retry_after_secs":null,"model_metadata":null}"#,
        )
        .unwrap();
        assert_eq!(info.credential, SentCredential::Unknown);
    }

    #[test]
    fn invalid_configuration_classified_as_api() {
        let err = SamplingError::InvalidConfiguration("missing model");
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Api);
        assert_eq!(info.status_code, None);
        assert!(!info.is_retryable);
    }

    #[test]
    fn serialization_variant_classified_as_serialization() {
        let json_err = serde_json::from_str::<i32>("not a number").unwrap_err();
        let err: SamplingError = json_err.into();
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Serialization);
        assert!(!info.is_retryable);
    }

    #[test]
    fn api_500_classified_as_api_and_retryable() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "boom".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Api);
        assert_eq!(info.status_code, Some(500));
        assert!(info.is_retryable, "5xx should be retryable");
    }

    #[test]
    fn api_429_classified_as_rate_limited_and_extracts_retry_after() {
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "slow down".into(),
            model_metadata: None,
            retry_after_secs: Some(15),
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::RateLimited);
        assert_eq!(info.status_code, Some(429));
        assert_eq!(info.retry_after_secs, Some(15));
        assert!(info.is_retryable, "429 should be retryable");
    }

    #[test]
    fn api_400_classified_as_api_and_not_retryable() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "context window exceeded".into(),
            model_metadata: Some(ResponseModelMetadata {
                context_window: Some(8000),
                ..Default::default()
            }),
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Api);
        assert_eq!(info.status_code, Some(400));
        assert!(!info.is_retryable, "4xx (non-429) should not be retryable");
        let metadata = info.model_metadata.expect("metadata preserved");
        assert_eq!(metadata.context_window, Some(8000));
    }

    #[test]
    fn event_stream_error_classified_as_http_and_retryable() {
        let err = SamplingError::EventStreamError("conn reset".into());
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Http);
        assert!(info.is_retryable);
    }

    #[test]
    fn stream_error_classified_as_api_and_retryable() {
        let err = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "server_error".into(),
            message: "transient".into(),
            code: None,
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Api);
        assert_eq!(info.status_code, None);
        assert!(info.is_retryable, "stream errors should be retryable");
    }

    #[test]
    fn idle_timeout_classified_as_idle_timeout_and_not_retryable() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 300 };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::IdleTimeout);
        assert!(!info.is_retryable);
        assert!(info.message.contains("300s"));
    }

    /// A cancelled request's completion error must classify as `Cancelled`, not `Auth`.
    /// As `Auth` it would reach the client as an auth failure (and could drive auth recovery) for a request nobody rejected.
    #[test]
    fn request_cancelled_completion_classifies_as_cancelled() {
        let info = SamplingErrorInfo::from(&request_cancelled_error());
        assert_eq!(info.kind, SamplingErrorKind::Cancelled);
        assert_eq!(info.kind.as_str(), "cancelled");
        assert_eq!(info.status_code, None);
        assert!(!info.is_retryable);
        assert_eq!(info.message, REQUEST_CANCELLED_MESSAGE);
        // A real auth rejection that happens to carry a different message stays Auth
        let auth = SamplingErrorInfo::from(&SamplingError::auth_unknown("token expired"));
        assert_eq!(auth.kind, SamplingErrorKind::Auth);
    }

    /// Cancellation is its own variant, never inferred from text: a provider auth rejection whose body reads "request cancelled" is still an auth failure.
    #[test]
    fn auth_error_whose_message_reads_request_cancelled_stays_auth() {
        let info = SamplingErrorInfo::from(&SamplingError::auth_unknown(REQUEST_CANCELLED_MESSAGE));
        assert_eq!(info.kind, SamplingErrorKind::Auth);
    }

    #[test]
    fn error_kind_wire_string_round_trips_for_every_variant() {
        use SamplingErrorKind::*;
        let all = [
            Auth,
            ChatgptRouteClosed,
            ChatgptSignInRefused,
            Http,
            Api,
            Serialization,
            IdleTimeout,
            RateLimited,
            EmptyResponse,
            MaxTokensTruncation,
            DoomLoopDetected,
            Cancelled,
        ];
        for kind in all {
            // Exhaustive match, no `_` arm: a new variant refuses to compile this test until an arm is added
            // That failure is the reminder to also extend `all` and `from_str`
            // Only variants listed in `all` are round-trip-checked; the compiler cannot force those two edits
            match kind {
                Auth | ChatgptRouteClosed | ChatgptSignInRefused | Http | Api | Serialization
                | IdleTimeout | RateLimited | EmptyResponse | MaxTokensTruncation
                | DoomLoopDetected | Cancelled => {}
            }
            assert_eq!(kind.as_str().parse(), Ok(kind));
        }
        assert_eq!(
            "nope".parse::<SamplingErrorKind>(),
            Err(UnknownSamplingErrorKind)
        );
    }
}

#[cfg(test)]
mod upstream_contract_tests {
    use super::*;

    #[test]
    fn upstream_facts_survive_clone_and_serialized_info() {
        let err = SamplingError::Api {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            message: "capped detail".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: Some("free_cap_reached".into()),
            upstream_type: Some("rate_limit_exceeded".into()),
            upstream_details: Default::default(),
        };
        let info = SamplingErrorInfo::from(&crate::retry::clone_error(&err));
        let wire = serde_json::to_value(info).unwrap();
        let restored: SamplingErrorInfo = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(restored.upstream()).unwrap(),
            serde_json::json!({
                "http_status":429,"type":"rate_limit_exceeded","state":"free_cap_reached"
            })
        );
        for invalid in [
            serde_json::json!("not a slug"),
            serde_json::json!(17),
            serde_json::json!(["hold"]),
        ] {
            let invalid_wire_string_expected = invalid.is_string().then_some("other");
            let mut invalid_wire = wire.clone();
            invalid_wire["upstream_type"] = invalid.clone();
            invalid_wire["upstream_state"] = invalid;
            let restored: SamplingErrorInfo = serde_json::from_value(invalid_wire).unwrap();
            assert_eq!(
                restored.upstream_type.as_deref(),
                invalid_wire_string_expected
            );
            assert_eq!(
                restored.upstream_state.as_deref(),
                invalid_wire_string_expected
            );
        }
        let mut legacy = wire;
        legacy.as_object_mut().unwrap().remove("upstream_state");
        legacy.as_object_mut().unwrap().remove("upstream_type");
        let restored: SamplingErrorInfo = serde_json::from_value(legacy).unwrap();
        assert!(restored.upstream_state.is_none());
        assert!(restored.upstream_type.is_none());
    }
}
