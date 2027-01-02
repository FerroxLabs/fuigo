//! TODO: Move from fuigo-shell/src/sampling/error.rs

use std::fmt;
use std::sync::LazyLock;

use fuigo_circuit_breaker::RetryPolicy;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::provider_error::{parse_provider_error, parse_provider_error_str};

pub type Result<T> = std::result::Result<T, SamplingError>;

/// Why the model's response was classified as "empty" by [`ConversationResponse::empty_reason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyReason {
    /// The model emitted reasoning tokens but produced no visible content and no tool calls.
    /// The stream completed normally (has `finish_reason`).
    ReasoningOnly,
    /// The stream carried at least one `choice` but the final assistant message has empty `content` and no tool calls (and no reasoning).
    NoVisibleContent,
}

impl EmptyReason {
    pub fn as_str(self) -> &'static str {
        match self {
            EmptyReason::ReasoningOnly => "reasoning_only",
            EmptyReason::NoVisibleContent => "no_visible_content",
        }
    }
}

impl fmt::Display for EmptyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured context captured at L2 stream completion time when the response is classified as empty.
/// Carries everything needed to root-cause the issue from a single log line or error payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmptyResponseContext {
    pub reason: EmptyReason,
    /// Whether the response contained reasoning tokens.
    pub had_reasoning: bool,
    /// Byte length of the accumulated `content` string (0 for truly empty).
    pub content_len: usize,
    /// Number of tool calls in the final response.
    pub tool_call_count: usize,
    /// The `finish_reason` from the stream, if any.
    pub finish_reason: Option<String>,
    /// Token usage from the response (when available).
    pub completion_tokens: Option<u32>,
    pub reasoning_tokens: Option<u32>,
    pub prompt_tokens: Option<u32>,
    /// Model that produced the response.
    pub model: String,
    /// Whether at least one `choice` was seen in the stream.
    pub first_choice_seen: bool,
    /// Attempts (the original plus every resend) this request's shared empty-response budget
    /// had spent when the retry loop gave up on it. Stamped only on the terminal error, so it
    /// is `None` on the per-attempt context every empty reply builds, and `None` from a peer
    /// that predates the field. The shell reports it as `RetryState::Exhausted { attempts }`,
    /// so the user who watched "(1/3)" and "(2/3)" climb is told the cap was reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
}

impl EmptyResponseContext {
    pub fn finish_reason_str(&self) -> &str {
        self.finish_reason.as_deref().unwrap_or("none")
    }
}

/// Model metadata from response headers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResponseModelMetadata {
    pub context_window: Option<u64>,
    pub max_completion_tokens: Option<u32>,
    /// `x-models-etag`: triggers model catalog refresh when changed.
    pub models_etag: Option<String>,
}

/// Wire-credential provenance of a request that failed authentication.
///
/// A 401 for a request that went out with no credential header is not evidence against the credential itself.
/// Such a send is fail-closed: the bearer resolver had nothing wire-valid.
/// Retry policies use this to avoid charging credential-rejection budgets for such sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SentCredential {
    /// The request carried a credential; the server rejected it.
    Sent,
    /// The request went out with no credential header.
    Missing,
    /// Provenance unknown (synthesized or legacy errors).
    /// Retry policies treat this like [`SentCredential::Sent`]: fail closed toward terminating rather than retrying forever.
    #[default]
    Unknown,
}

/// Hand-written so an unrecognized value from a newer peer degrades to `Unknown` instead of failing the whole containing payload.
/// `#[serde(other)]` is not available on externally-tagged enums.
impl<'de> Deserialize<'de> for SentCredential {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Ok(
            match std::borrow::Cow::<str>::deserialize(deserializer)?.as_ref() {
                "sent" => Self::Sent,
                "missing" => Self::Missing,
                _ => Self::Unknown,
            },
        )
    }
}

impl SentCredential {
    /// Classify from the credential fragment captured when the request was built (`None` means no credential header was stamped on the wire).
    pub fn from_sent_fragment(fragment: Option<&str>) -> Self {
        if fragment.is_some() {
            Self::Sent
        } else {
            Self::Missing
        }
    }

    pub fn is_missing(self) -> bool {
        matches!(self, Self::Missing)
    }

    /// By reference so it can serve as a serde `skip_serializing_if`.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

/// Display prefix of [`SamplingError::Serialization`].
/// Shared with the variant's `#[error(...)]` template so [`SamplingError::serialization_from_rendered`] can never drift from what Display emits.
const SERIALIZATION_DISPLAY_PREFIX: &str = "serialization error: ";

/// Display text of [`SamplingError::MaxTokensTruncation`].
/// Public: the pager sniffs it to recover the kind from rails predating the typed `errorKind` field.
/// Sharing the const with the `#[error(...)]` template prevents drift.
pub const MAX_TOKENS_TRUNCATION_MESSAGE: &str = "response truncated by max_tokens";

pub const CHATGPT_ROUTE_CLOSED: &str = "OpenAI no longer accepts this ChatGPT sign-in. Choose a Flux Router model or a model with your own key: /model (add a key with /login).";
const CHATGPT_SIGN_IN_REFUSED: &str = "OpenAI also refused the new ChatGPT sign-in. Choose a Flux Router model or a model with your own key: /model (add a key with /login).";
pub const MODEL_CLI_HINT: &str =
    " From the command line, use `fuigo --model <model>` and `fuigo login --provider <provider>`.";

pub fn chatgpt_route_closed(code: Option<&str>) -> bool {
    const CLOSED_CODES: &[&str] = &["invalid_client"];
    code.is_some_and(|code| CLOSED_CODES.contains(&code))
}

#[derive(Debug, Error)]
pub enum SamplingError {
    #[error("{CHATGPT_ROUTE_CLOSED}{MODEL_CLI_HINT}")]
    ChatgptRouteClosed(Option<u16>),
    #[error("{CHATGPT_SIGN_IN_REFUSED}{MODEL_CLI_HINT}")]
    ChatgptSignInRefused(Option<u16>),
    #[error("{message}")]
    Auth {
        message: String,
        status: u16,
        upstream: UpstreamError,
        /// Whether the rejected request carried a credential.
        credential: SentCredential,
    },
    #[error("invalid client configuration: {0}")]
    InvalidConfiguration(&'static str),
    /// The model's mTLS endpoint or local client identity cannot be used safely.
    #[error("invalid mTLS client configuration: {0}")]
    MtlsConfiguration(String),
    #[error("request error: {0}")]
    Http(reqwest::Error),
    #[error("{prefix}{0}", prefix = SERIALIZATION_DISPLAY_PREFIX)]
    Serialization(serde_json::Error),
    #[error("API error (status {status}): {message}")]
    Api {
        status: StatusCode,
        message: String,
        model_metadata: Option<ResponseModelMetadata>,
        /// Parsed from the `Retry-After` response header (seconds).
        retry_after_secs: Option<u64>,
        /// Parsed from the `x-should-retry` response header.
        /// `Some(true)`: transient, retry may help.
        /// `Some(false)`: request-content error, don't retry.
        /// `None`: header absent (old server or non-proxy origin).
        should_retry: Option<bool>,
        /// The error envelope's `code` slot; `None` when the body has no envelope or carries no code.
        /// Dedicated code slots (nested envelopes, Responses-stream error events) pass through verbatim.
        /// The flat envelope's `code` slot is overloaded, so only semantic values surface from it.
        error_code: Option<ApiErrorCode>,
        upstream_state: Option<String>,
        upstream_type: Option<String>,
        upstream_details: UpstreamError,
    },
    #[error("reqwest error stream: {0}")]
    EventStreamError(String),
    /// Server-side stream error (sent as JSON within the SSE stream)
    #[error("stream error ({error_type}): {message}")]
    StreamError {
        upstream: UpstreamError,
        error_type: String,
        message: String,
        /// The stream error envelope's `code` slot, when present.
        code: Option<ApiErrorCode>,
    },
    /// Per-chunk idle timeout: no SSE chunk received from the model within the configured deadline.
    /// NOT retryable: the model (or network path) is stuck, and replaying the same request would likely stall again.
    #[error("inference idle timeout after {elapsed_secs}s with no chunks")]
    IdleTimeout { elapsed_secs: u64 },
    #[error(
        "empty response from model ({}){}",
        context.reason,
        if context.reason == EmptyReason::ReasoningOnly {
            " - think-only, the model reasoned but sent no reply or tool call"
        } else {
            ""
        }
    )]
    EmptyResponse { context: EmptyResponseContext },
    #[error("{text}", text = MAX_TOKENS_TRUNCATION_MESSAGE)]
    MaxTokensTruncation,
    /// A confident server-reported doom loop on the attempt (mid-stream or on the completed response).
    /// Retryable on the recovery loop's own budget, separate from the transport budget.
    /// Carries the raw trigger labels (never generation content) and, for telemetry only, the stream chunk index the mid-stream abort fired at.
    /// `aborted_at_chunk` is `None` when the signal was only seen on the completed response.
    #[error("doom loop detected: {}", triggers.join(", "))]
    DoomLoopDetected {
        triggers: Vec<String>,
        aborted_at_chunk: Option<u64>,
    },
    /// The request was cancelled client-side (turn cancel, rewind, a superseded request id, sampler shutdown) before it produced a result.
    /// Its own variant so nothing infers a cancel from message text: never retried, never an auth or API rejection.
    #[error("{text}", text = REQUEST_CANCELLED_MESSAGE)]
    Cancelled,
}

/// Display text of [`SamplingError::Cancelled`]; frozen, clients and logs match on it.
pub const REQUEST_CANCELLED_MESSAGE: &str = "request cancelled";

/// Semantic `error.code` the server stamps on invalid-image rejections, on both non-stream error bodies and mid-stream SSE error events.
pub const INVALID_IMAGE_ERROR_CODE: &str = "invalid_image";

/// Content path some upstream providers key codeless image rejections on (`.image.source.base64.data`/`.url`).
/// Those arrive as `invalid_request_error` with no `error.code`, so [`INVALID_IMAGE_ERROR_CODE`] misses them.
/// The fragment appears only when the request carried an image, so stripping is safe recovery.
/// Fragile to the provider renaming the wire path.
const IMAGE_CONTENT_PATH_MARKER: &str = ".image.source.";

/// True when a wire `code` slot means the request exceeded a size limit: the 413 status as a numeric string, or a provider size slug.
/// Structured counterpart of [`is_context_length_error`] for backends that stamp a code but an opaque message.
///
/// Size-error decision map for callers choosing a remedy:
/// - 413 status or byte-size code: strip inline images and retry once.
///   Detected by [`SamplingError::is_payload_too_large`] and [`SamplingError::is_byte_size_overflow_coded`].
/// - Token-tier code or token/size text: fail fast via [`SamplingError::is_retry_vetoed`].
///   Detected by [`SamplingError::is_context_length_error`]; the compaction host steps its input ladder down instead.
pub fn is_size_overflow_error_code(code: &str) -> bool {
    is_byte_size_overflow_error_code(code) || is_token_overflow_error_code(code)
}

/// Token-tier slugs: size overflows image stripping cannot remedy.
fn is_token_overflow_error_code(code: &str) -> bool {
    [
        "exceed_context_size_error",
        "context_length_exceeded",
        "context_window_exceeded",
        "ContextWindowExceededError",
    ]
    .iter()
    .any(|slug| code.eq_ignore_ascii_case(slug))
}

/// Flux's 413 for a model whose window it does not know: a smaller request gets the same answer.
pub const CONTEXT_WINDOW_UNKNOWN_CODE: &str = "context_window_unknown";

/// `code`, or the context-window slug of `body` where the server put it in another field of its error: `type`, `error`
/// (all that Flux's Responses refusals have), the flat `error`, `provider_specific_fields.error` or the whole message
/// (Flux's Chat Completions refusals, whose `code` is only "413"), or LiteLLM's exception name in front of the message.
/// Any other message is prose and may echo the request. A rate-limit code wins.
fn with_window_code(body: &[u8], code: Option<ApiErrorCode>) -> Option<ApiErrorCode> {
    if matches!(&code, Some(c) if is_rate_limit_error_code(c.as_str())) {
        return code;
    }
    let error = &crate::selective_error::from_slice(body).unwrap_or_default()["error"];
    let message = error["message"].as_str().unwrap_or_default();
    let exceptions = message
        .split(": ")
        .map_while(|s| s.strip_prefix("litellm."));
    let provider = &error["provider_specific_fields"]["error"];
    let fields = ["code", "type", "error", "message"].map(|field| &error[field]);
    fields
        .into_iter()
        .chain([error, provider])
        .filter_map(serde_json::Value::as_str)
        .chain(exceptions)
        .find(|s| is_token_overflow_error_code(s) || *s == CONTEXT_WINDOW_UNKNOWN_CODE)
        .map(ApiErrorCode::parse)
        .or(code)
}

/// True when a wire `code` slot means the server refused for rate/quota reasons rather than request size.
///
/// Rate limits and size overflows are told apart by the `code`, never by the
/// message: a tokens-per-minute 429 arrives with a body that opens "Request too
/// large for <model> ... on tokens per min (TPM)", which is exactly the anchor
/// [`is_context_length_error`] matches. Retrying a rate limit works; retrying a
/// real overflow does not, so the two must not be confused.
///
/// Both spellings occur: the numeric HTTP status as a string (OpenAI-compatible
/// gateways) and a provider slug (Anthropic streams `rate_limit_error` as the
/// error *type*).
pub fn is_rate_limit_error_code(code: &str) -> bool {
    code.parse::<u16>() == Ok(StatusCode::TOO_MANY_REQUESTS.as_u16())
        || code.eq_ignore_ascii_case("rate_limit_error")
        || code.eq_ignore_ascii_case("rate_limit_exceeded")
        || code.eq_ignore_ascii_case("rate_limited")
        || code.eq_ignore_ascii_case("too_many_requests")
}

/// 413-style subset of [`is_size_overflow_error_code`]: byte-or-count caps where stripping inline images may shrink the request under the limit.
/// Token-tier codes are excluded: images barely move token counts.
fn is_byte_size_overflow_error_code(code: &str) -> bool {
    code.parse::<u16>() == Ok(StatusCode::PAYLOAD_TOO_LARGE.as_u16())
        || code.eq_ignore_ascii_case("payload_too_large")
        || code.eq_ignore_ascii_case("request_too_large")
}

/// A wire `error.code`, parsed once at the boundary so classification compares variants instead of strings.
/// `#[non_exhaustive]`: the next semantic code is a new variant, not another const and `||` chain.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApiErrorCode {
    /// The server rejected an image ([`INVALID_IMAGE_ERROR_CODE`]).
    InvalidImage,
    /// A size-overflow code ([`is_size_overflow_error_code`]).
    /// Carries the verbatim wire code so serialization stays byte-identical.
    ContextOverflow(String),
    /// Any other wire code, preserved verbatim (Responses-stream error events pass arbitrary codes through).
    Other(String),
}

impl ApiErrorCode {
    pub fn parse(code: &str) -> Self {
        match code {
            INVALID_IMAGE_ERROR_CODE => Self::InvalidImage,
            c if is_size_overflow_error_code(c) => Self::ContextOverflow(c.to_string()),
            _ => Self::Other(code.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::InvalidImage => INVALID_IMAGE_ERROR_CODE,
            Self::ContextOverflow(code) | Self::Other(code) => code,
        }
    }

    /// `true` for size-overflow codes; see [`is_size_overflow_error_code`].
    pub fn is_size_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow(_))
    }

    pub fn is_model_unavailable(&self) -> bool {
        matches!(self.as_str(), "model_unavailable" | "model_not_found")
    }

    /// `true` for the byte-size subset of size-overflow codes; see `is_byte_size_overflow_error_code`.
    pub fn is_byte_size_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow(code) if is_byte_size_overflow_error_code(code))
    }
}

/// Serializes as the plain wire string, so `Option<ApiErrorCode>` fields are byte-identical on the wire to the `Option<String>` they replaced.
impl Serialize for ApiErrorCode {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ApiErrorCode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Ok(Self::parse(&String::deserialize(d)?))
    }
}

impl SamplingError {
    /// Auth error of unknown wire provenance.
    /// Used by paths that never sent a request (config validation, cancellation, actor teardown) or that lost the provenance (legacy round trips).
    pub fn auth_unknown(message: impl Into<String>) -> Self {
        Self::Auth {
            message: message.into(),
            credential: SentCredential::Unknown,
            status: 0,
            upstream: Default::default(),
        }
    }

    pub fn upstream(&self) -> UpstreamError {
        match self {
            Self::Api {
                status,
                upstream_state,
                upstream_type,
                upstream_details,
                ..
            } => {
                let mut u = upstream_details.clone();
                u.http_status = Some(status.as_u16());
                u.state = u.state.or_else(|| upstream_state.clone());
                u.error_type = u.error_type.or_else(|| upstream_type.clone());
                u
            }
            Self::Auth {
                status, upstream, ..
            } => {
                let mut u = upstream.clone();
                u.http_status = (*status != 0).then_some(*status).or(u.http_status);
                u
            }
            Self::ChatgptRouteClosed(status) | Self::ChatgptSignInRefused(status) => {
                UpstreamError {
                    http_status: *status,
                    classification: Some(crate::refusal::Classification {
                        action: crate::refusal::Action::Stop,
                        reason: crate::refusal::CHATGPT_SIGN_IN.into(),
                        wait: "-".into(),
                    }),
                    ..Default::default()
                }
            }
            Self::StreamError { upstream, .. } => upstream.clone(),
            _ => UpstreamError::default(),
        }
    }
    /// Network boundaries must attach a decision before an error leaves the sampler.
    pub fn assert_boundary_classified(&self) {
        debug_assert!(
            self.upstream().classification.is_some(),
            "sampling error reached a consumer without boundary classification"
        );
    }

    pub fn is_terminal_refusal(&self) -> bool {
        self.upstream().classification().is_terminal()
    }

    /// Display plus the hidden source() chain.
    ///
    /// reqwest Error Display hides DNS/connect causes on source().
    pub fn detail_with_causes(&self) -> String {
        match self {
            Self::Http(err) => {
                let mut msg = self.to_string();
                let mut source = std::error::Error::source(err);
                while let Some(cause) = source {
                    msg.push_str(": ");
                    msg.push_str(&cause.to_string());
                    source = cause.source();
                }
                msg
            }
            _ => self.to_string(),
        }
    }

    /// Rebuild a `Serialization` error from a rendered message for non-`Clone` contexts; it must stay `Serialization` so it remains non-retryable.
    pub fn serialization_message(msg: impl fmt::Display) -> Self {
        Self::Serialization(serde::de::Error::custom(msg))
    }

    /// Rebuild from this variant's full rendered Display (e.g. a round-tripped `SamplingErrorInfo` message).
    /// Strips the Display prefix so the rebuilt error does not render it twice.
    pub fn serialization_from_rendered(rendered: &str) -> Self {
        Self::serialization_message(
            rendered
                .strip_prefix(SERIALIZATION_DISPLAY_PREFIX)
                .unwrap_or(rendered),
        )
    }

    pub fn is_auth_error(&self) -> bool {
        // Only 401 Unauthorized means the credentials themselves were rejected and warrant a token refresh / re-auth
        // 403 Forbidden means the request was authenticated but the action is not permitted
        // That covers content-safety blocks, ZDR-blocked operations, and other policy denials unrelated to credentials
        // Treating 403 as an auth error triggers a pointless OIDC refresh and then surfaces as acp::Error::auth_required on the client
        // In the desktop app that tears down the session and can race with invalid_grant_threshold to wipe auth.json
        matches!(
            self,
            SamplingError::Auth { .. }
                | SamplingError::Api {
                    status: StatusCode::UNAUTHORIZED,
                    ..
                }
        )
    }

    pub fn is_rate_limited(&self) -> bool {
        matches!(
            self,
            SamplingError::Api {
                status: StatusCode::TOO_MANY_REQUESTS,
                ..
            }
        )
    }

    pub fn is_payload_too_large(&self) -> bool {
        matches!(
            self,
            SamplingError::Api {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                error_code,
                ..
            } if error_code.as_ref().map(ApiErrorCode::as_str) != Some(CONTEXT_WINDOW_UNKNOWN_CODE)
        )
    }

    /// `true` when the error looks like a connection reset or broken pipe during request upload.
    /// That is the pattern nginx produces when it rejects an oversized payload by closing the connection instead of responding 413.
    /// Timeouts and connect failures are excluded: those are unrelated to payload size and stripping images on them would lose context for no reason.
    pub fn is_likely_body_rejected(&self) -> bool {
        match self {
            SamplingError::Http(err) => {
                // `is_request()` covers broken-pipe / connection-reset during body upload
                // `is_body()` covers stream-write failures
                // Timeouts and connect errors are excluded: those are unrelated
                (err.is_request() || err.is_body()) && !err.is_timeout() && !err.is_connect()
            }
            _ => false,
        }
    }

    /// The server rejected the request: the conversation history contains `encrypted_content` from a model family the current model cannot decrypt.
    /// Never retryable: the user must start a new session.
    pub fn is_encrypted_content_error(&self) -> bool {
        matches!(
            self,
            SamplingError::Api {
                status: StatusCode::BAD_REQUEST,
                message,
                ..
            } if message.contains("encrypted_content")
        )
    }

    pub fn has_image_rejection_code(&self) -> bool {
        matches!(self, Self::Api {
            status,
            error_code: Some(ApiErrorCode::InvalidImage),
            ..
        } if matches!(status.as_u16(), 400 | 403 | 422))
    }

    pub fn image_parameter(&self) -> Option<&str> {
        match self {
            Self::Api {
                upstream_details, ..
            } => upstream_details.image_parameter.as_deref(),
            _ => None,
        }
    }

    pub fn explicitly_rejects_image_in_message(&self) -> bool {
        matches!(self, Self::Api { status, message, .. }
            if matches!(status.as_u16(), 400 | 422 | 500)
                && message.contains("Could not process image"))
    }

    /// The server rejected the request because an image could not be processed.
    /// [`INVALID_IMAGE_ERROR_CODE`] is the signal.
    /// The legacy phrase match covers servers that predate the code and relayed provider messages carrying the same wording.
    /// Relayed messages arrive as `Api` errors, so the phrase arm applies to them too.
    /// Some provider passthroughs stamp neither, keying image rejections on the [`IMAGE_CONTENT_PATH_MARKER`] content path instead.
    pub fn is_image_processing_error(&self) -> bool {
        if self.has_image_rejection_code() || self.explicitly_rejects_image_in_message() {
            return true;
        }
        match self {
            SamplingError::Api {
                status,
                message,
                error_code,
                ..
            } if matches!(status.as_u16(), 400 | 422 | 500) => {
                *error_code == Some(ApiErrorCode::InvalidImage)
                    || message.contains(IMAGE_CONTENT_PATH_MARKER)
            }
            SamplingError::StreamError { code, .. } => *code == Some(ApiErrorCode::InvalidImage),
            // Explicit like `is_retryable`: a new variant must state its image classification instead of silently defaulting to false
            SamplingError::Api { .. }
            | SamplingError::Auth { .. }
            | SamplingError::InvalidConfiguration(_)
            | SamplingError::ChatgptRouteClosed(_)
            | SamplingError::ChatgptSignInRefused(_)
            | SamplingError::MtlsConfiguration(_)
            | SamplingError::Http(_)
            | SamplingError::Serialization(_)
            | SamplingError::EventStreamError(_)
            | SamplingError::IdleTimeout { .. }
            | SamplingError::EmptyResponse { .. }
            | SamplingError::MaxTokensTruncation
            | SamplingError::DoomLoopDetected { .. }
            | SamplingError::Cancelled => false,
        }
    }

    pub fn is_retryable(&self) -> bool {
        if self.is_terminal_refusal() {
            return false;
        }
        match self {
            SamplingError::Auth { .. } => false,
            SamplingError::InvalidConfiguration(_) => false,
            SamplingError::ChatgptRouteClosed(_) | SamplingError::ChatgptSignInRefused(_) => false,
            SamplingError::MtlsConfiguration(_) => false,
            SamplingError::Http(err) => is_retryable_reqwest(err),
            SamplingError::Serialization(_) => false,
            SamplingError::Api { status, .. } => is_retryable_api_status(*status),
            SamplingError::EventStreamError(_) => true,
            SamplingError::StreamError { .. } => true,
            SamplingError::IdleTimeout { .. } => false,
            // Retryable on a low cap the sampler applies (`fuigo_sampler::effective_max_retries`): every empty reply of one request shares one budget of 3 attempts, so at most two resends, 2 s apart, whatever shape each reply has
            SamplingError::EmptyResponse { .. } => true,
            SamplingError::MaxTokensTruncation => false,
            SamplingError::DoomLoopDetected { .. } => true,
            SamplingError::Cancelled => false,
        }
    }

    pub fn model_metadata(&self) -> Option<&ResponseModelMetadata> {
        match self {
            SamplingError::Api { model_metadata, .. } => model_metadata.as_ref(),
            _ => None,
        }
    }

    pub fn retry_after(&self) -> Option<u64> {
        match self {
            SamplingError::Api {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        }
    }

    /// Server hint on whether this error is worth retrying.
    pub fn should_retry_header(&self) -> Option<bool> {
        match self {
            SamplingError::Api { should_retry, .. } => *should_retry,
            SamplingError::Auth { upstream, .. } | SamplingError::StreamError { upstream, .. } => {
                upstream.stream_should_retry
            }
            _ => None,
        }
    }

    /// True when this error is a context-window/size overflow (deterministic; don't retry the same payload).
    /// Structured `code` slot first, message text fallback, so size codes with opaque messages still classify.
    ///
    /// Exception: a 429 carrying `Retry-After` with no structured size code does not classify.
    /// The server is promising capacity later, so size wording there is ambiguous (per-minute token budget vs a true per-request cap).
    /// Retry loops back off instead of fast-failing, and the compaction classifier stays transient instead of stepping the input ladder.
    /// A 429 without `Retry-After`, or with a size code, still classifies (the request exceeds the cap outright; retrying is futile).
    pub fn is_context_length_error(&self) -> bool {
        match self {
            SamplingError::Api {
                status,
                message,
                retry_after_secs,
                error_code,
                ..
            } => {
                let size_coded = error_code
                    .as_ref()
                    .is_some_and(ApiErrorCode::is_size_overflow);
                let rate_coded = error_code
                    .as_ref()
                    .is_some_and(|c| is_rate_limit_error_code(c.as_str()));
                let promised =
                    *status == StatusCode::TOO_MANY_REQUESTS && retry_after_secs.is_some();
                size_coded || !promised && !rate_coded && is_context_length_error(message)
            }
            SamplingError::StreamError {
                error_type,
                message,
                code,
                ..
            } => {
                let size_coded = code.as_ref().is_some_and(ApiErrorCode::is_size_overflow);
                // Same carve-out as the `Api` arm above, keyed on the parsed wire
                // type instead of a status: a Messages-backend TPM 429 arrives as
                // `rate_limit_error` with size wording, and the compaction loop
                // reads this predicate to decide between a retry and a permanent
                // step down the input ladder. `is_overloaded` already trusts
                // `error_type` alone for the same reason.
                if !size_coded
                    && (is_rate_limit_error_code(error_type)
                        || code
                            .as_ref()
                            .is_some_and(|c| is_rate_limit_error_code(c.as_str())))
                {
                    return false;
                }
                size_coded || is_context_length_error(message)
            }
            // Explicit so a new variant must state its size classification.
            SamplingError::Auth { .. }
            | SamplingError::InvalidConfiguration(_)
            | SamplingError::ChatgptRouteClosed(_)
            | SamplingError::ChatgptSignInRefused(_)
            | SamplingError::MtlsConfiguration(_)
            | SamplingError::Http(_)
            | SamplingError::Serialization(_)
            | SamplingError::EventStreamError(_)
            | SamplingError::IdleTimeout { .. }
            | SamplingError::EmptyResponse { .. }
            | SamplingError::MaxTokensTruncation
            | SamplingError::DoomLoopDetected { .. }
            | SamplingError::Cancelled => false,
        }
    }

    /// Structured 413-style rejection on the envelope or stream event: a byte-tier cap, so image stripping may fix it (unlike token overflows).
    pub fn is_byte_size_overflow_coded(&self) -> bool {
        match self {
            SamplingError::Api { error_code, .. } => error_code
                .as_ref()
                .is_some_and(ApiErrorCode::is_byte_size_overflow),
            SamplingError::StreamError { code, .. } => code
                .as_ref()
                .is_some_and(ApiErrorCode::is_byte_size_overflow),
            // Explicit so a new variant must state its size classification.
            SamplingError::Auth { .. }
            | SamplingError::InvalidConfiguration(_)
            | SamplingError::ChatgptRouteClosed(_)
            | SamplingError::ChatgptSignInRefused(_)
            | SamplingError::MtlsConfiguration(_)
            | SamplingError::Http(_)
            | SamplingError::Serialization(_)
            | SamplingError::EventStreamError(_)
            | SamplingError::IdleTimeout { .. }
            | SamplingError::EmptyResponse { .. }
            | SamplingError::MaxTokensTruncation
            | SamplingError::DoomLoopDetected { .. }
            | SamplingError::Cancelled => false,
        }
    }

    pub fn is_overloaded(&self) -> bool {
        match self {
            Self::Api { message, .. } => self.upstream().is_http_overload(message),
            Self::StreamError { .. } => self.is_overloaded_for_display(),
            _ => false,
        }
    }

    pub fn is_overloaded_for_display(&self) -> bool {
        if crate::refusal::named_code(&self.upstream()).is_some() {
            return false;
        }
        match self {
            Self::Api {
                status, message, ..
            } => {
                status.as_u16() == 529
                    || status.is_server_error()
                        && has_overload_wording(&message.to_ascii_lowercase())
            }
            Self::StreamError { error_type, .. } => {
                error_type.eq_ignore_ascii_case("overloaded_error")
                    || error_type.eq_ignore_ascii_case("service_unavailable_error")
            }
            _ => false,
        }
    }

    /// Retry vetoes shared by every retry loop: the sampler actor's `classify_error` and one-shot callers like `/btw`.
    /// One definition so a new veto lands everywhere at once:
    /// - `x-should-retry: false`: the server says the request content caused the failure, not something transient.
    /// - Context-length overflow: deterministic; re-sending the same payload always fails.
    pub fn is_retry_vetoed(&self) -> bool {
        self.is_terminal_refusal() || self.is_context_length_error() || self.forbids_resubmit()
    }

    /// The smaller request without pictures is not the one the provider refused, so its veto does not cover it.
    pub fn is_fixed_by_image_strip(&self) -> bool {
        self.is_payload_too_large()
            || self.is_byte_size_overflow_coded()
            || self.is_image_processing_error()
    }

    pub fn forbids_resubmit(&self) -> bool {
        let code = match self {
            Self::Api { error_code, .. } => error_code.as_ref(),
            Self::StreamError { code, .. } => code.as_ref(),
            _ => None,
        };
        provider_forbids_resubmit(self.should_retry_header(), code)
    }
}

/// A provider veto that applies even to a revised request for this answer.
pub fn provider_forbids_resubmit(should_retry: Option<bool>, code: Option<&ApiErrorCode>) -> bool {
    should_retry == Some(false) || code.is_some_and(ApiErrorCode::is_model_unavailable)
}

impl From<reqwest::Error> for SamplingError {
    fn from(value: reqwest::Error) -> Self {
        Self::Http(value)
    }
}

impl From<serde_json::Error> for SamplingError {
    fn from(value: serde_json::Error) -> Self {
        tracing::debug!("Serde deserialization error: {:?}", &value);
        Self::Serialization(value)
    }
}

/// OpenAI-standard provider error format: `{"error": {"message": "...", "type": "..."}}`.
#[derive(Debug, Deserialize)]
struct ErrorResponse {
    error: ErrorBody,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    #[serde(default, deserialize_with = "lenient_code")]
    state: Option<String>,
    message: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    /// Semantic code (e.g. [`INVALID_IMAGE_ERROR_CODE`]), distinct from the `type` slot.
    #[serde(default, deserialize_with = "lenient_code")]
    code: Option<String>,
}

/// Flat error from the Fuigo proxy/gateway: `{"code": "...", "error": "..."}`.
/// The `code` slot stays strict (`Option<String>`) on purpose.
/// Flat bodies with a non-string code (e.g. `{"code":429,"error":"... [WKE=...]"}`) must keep failing this parse so they reach the provider fallback.
/// The fallback strips `[WKE=...]` markers and lifts slugs; routing them through the rigid path would leak raw markers to users.
#[derive(Debug, Deserialize)]
struct FlatErrorResponse {
    error: String,
    #[serde(default)]
    code: Option<String>,
}

/// Some provider dialects put non-strings in the nested `code` slot (e.g. `"code": 429`).
/// A strict `Option<String>` would fail the whole envelope parse and demote a retryable stream error to a fatal `Serialization` error.
/// Swallow non-string codes instead of rejecting the envelope.
pub(crate) fn lenient_code<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    struct StringOnly;
    impl<'de> serde::de::Visitor<'de> for StringOnly {
        type Value = Option<String>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an optional string")
        }
        fn visit_str<E: serde::de::Error>(self, s: &str) -> std::result::Result<Self::Value, E> {
            Ok(Some(s.to_owned()))
        }
        fn visit_string<E: serde::de::Error>(
            self,
            s: String,
        ) -> std::result::Result<Self::Value, E> {
            Ok(Some(s))
        }
        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut a: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while a.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut a: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while a
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }
    d.deserialize_any(StringOnly)
}

/// Fields extracted from an error payload by [`try_parse_error`].
struct ParsedError {
    state: Option<String>,
    error_type: String,
    message: String,
    /// The envelope's `code` slot: nested envelopes pass through verbatim.
    /// The flat envelope's slot is overloaded (gRPC kebab codes, type slots), so only semantic values surface from it.
    code: Option<ApiErrorCode>,
}

/// Extract the error fields from either error format.
fn try_parse_error(data: &str) -> Option<ParsedError> {
    if let Ok(resp) = serde_json::from_str::<ErrorResponse>(data) {
        return Some(ParsedError {
            state: resp.error.state.filter(|s| is_upstream_slug(s)),
            error_type: resp.error.kind.unwrap_or_else(|| "unknown".to_string()),
            message: resp
                .error
                .message
                .unwrap_or_else(|| "unknown error".to_string()),
            code: resp.error.code.as_deref().map(ApiErrorCode::parse),
        });
    }
    if let Ok(flat) = serde_json::from_str::<FlatErrorResponse>(data) {
        let code = flat
            .code
            .as_deref()
            .map(ApiErrorCode::parse)
            .filter(|c| !matches!(c, ApiErrorCode::Other(_)) || c.is_model_unavailable());
        return Some(ParsedError {
            state: None,
            code,
            error_type: flat.code.unwrap_or_else(|| "server_error".to_string()),
            message: flat.error,
        });
    }
    None
}

/// Semantic `error.code` from a raw error body. Nested envelopes yield their code verbatim.
/// The flat envelope overloads its `code` slot with gRPC kebab codes and type slots, so only exact semantic values surface from it.
pub fn parse_error_code(bytes: &[u8]) -> Option<ApiErrorCode> {
    let code = std::str::from_utf8(bytes)
        .ok()
        .and_then(try_parse_error)
        .and_then(|parsed| parsed.code);
    with_window_code(bytes, code)
}

/// The frozen upstream wire vocabulary accepts code words, never free text.
pub fn is_upstream_slug(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_:-".contains(&b))
}

/// Lenient at serialized boundaries too: old peers and malformed values cannot inject prose.
pub fn deserialize_upstream_slug<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(lenient_code(d)?.filter(|s| is_upstream_slug(s)))
}

/// Frozen ACP `data.upstream` and RetryState `upstream` object.
/// Absent facts are omitted; present unknown strings are projected as `other`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamError {
    /// Local request routing provenance, never accepted from the upstream body.
    #[serde(skip)]
    pub flux_routed: bool,
    /// Boundary decision; internal persistence retains it, ACP upstream omits it.
    #[serde(skip)]
    pub classification: Option<crate::refusal::Classification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(
        rename = "type",
        default,
        deserialize_with = "crate::upstream_vocab::deserialize_optional",
        serialize_with = "crate::upstream_vocab::serialize_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub error_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::upstream_vocab::deserialize_optional",
        serialize_with = "crate::upstream_vocab::serialize_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub state: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::upstream_vocab::deserialize_optional",
        serialize_with = "crate::upstream_vocab::serialize_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub code: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_upstream_codes",
        serialize_with = "crate::upstream_vocab::serialize_codes",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub codes: Vec<String>,
    #[serde(
        default,
        deserialize_with = "crate::upstream_vocab::deserialize_optional",
        serialize_with = "crate::upstream_vocab::serialize_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub hold_reason: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::upstream_vocab::deserialize_optional",
        serialize_with = "crate::upstream_vocab::serialize_optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_upstream_wait",
        skip_serializing_if = "Option::is_none"
    )]
    pub retry_after_s: Option<u64>,
    /// Retain long Retry-After deadlines locally without changing the bounded refusal or ACP fields.
    #[serde(skip)]
    pub limit_retry_after_s: Option<u64>,
    #[serde(skip)]
    pub stream_should_retry: Option<bool>,
    #[serde(skip)]
    pub image_parameter: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_reset",
        skip_serializing_if = "Option::is_none"
    )]
    pub resets_at: Option<String>,
    /// Over-cap facts handed to the client as `data.response_headers` / `data.body`; kept out of `data.upstream`.
    #[serde(skip)]
    pub client_hold: Box<ClientHold>,
}

/// The hold header and bounded provider fields sent separately from the typed `upstream` object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientHold {
    pub hold_reason: Option<String>,
    /// Also used by retry policy. A numeric or otherwise unrecognized flat code is for the client only.
    pub code: Option<String>,
    pub body_code: Option<serde_json::Value>,
    pub reason: Option<serde_json::Value>,
    pub retry_after_seconds: Option<serde_json::Value>,
    pub available_at: Option<serde_json::Value>,
    pub resets_at: Option<serde_json::Value>,
}

impl ClientHold {
    const MAX_CHARS: usize = 128;

    /// `s` without control characters; `None` when empty or longer than [`Self::MAX_CHARS`].
    pub fn bounded(s: &str) -> Option<String> {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        (!s.is_empty() && s.chars().count() <= Self::MAX_CHARS).then_some(s)
    }

    fn scalar(value: &serde_json::Value) -> Option<serde_json::Value> {
        match value {
            serde_json::Value::String(s) => Self::bounded(s).map(serde_json::Value::String),
            serde_json::Value::Number(_) => Some(value.clone()),
            _ => None,
        }
    }

    pub(crate) fn provider_fields(body: &serde_json::Value) -> &serde_json::Value {
        if body["error"]["provider_specific_fields"].is_object() {
            &body["error"]["provider_specific_fields"]
        } else {
            &body["provider_specific_fields"]
        }
    }

    pub fn from_body(self, body: &serde_json::Value) -> Self {
        let p = Self::provider_fields(body);
        Self {
            hold_reason: self.hold_reason,
            code: p["code"].as_str().and_then(Self::bounded),
            resets_at: Self::scalar(&p["resets_at"]),
            ..Default::default()
        }
    }

    /// The statuses whose limit details go to the client: a daily limit is a 403, most others a 429.
    pub fn has_limit_fields(status: u16) -> bool {
        matches!(status, 403 | 429)
    }

    /// Keep client fields separate from the code and wait used for retries.
    pub fn with_limit_fields(mut self, body: &serde_json::Value) -> Self {
        let error = &body["error"];
        let field = |key: &str| {
            Self::scalar(&error["provider_specific_fields"][key])
                .or_else(|| Self::scalar(&error["provider_specific_fields"]["error"][key]))
                .or_else(|| Self::scalar(&body["provider_specific_fields"][key]))
                .or_else(|| {
                    Self::scalar(&error[key])
                        // Chat puts the HTTP status here; that is not a code.
                        .filter(|v| {
                            key != "code"
                                || !matches!(v.to_string().trim_matches('"'), "403" | "429")
                        })
                })
                .or_else(|| Self::scalar(&body[key]))
        };
        self.reason = field("reason");
        // Flux names the wait `retry_after` on most limits; clients always get it as `retry_after_seconds`.
        self.retry_after_seconds = field("retry_after").or_else(|| field("retry_after_seconds"));
        self.available_at = field("available_at");
        self.resets_at = field("resets_at");
        self.body_code = field("code");
        self
    }

    pub fn from_data(data: &serde_json::Value) -> Self {
        let hold = Self {
            hold_reason: data["response_headers"]["x-flux-hold-reason"]
                .as_str()
                .and_then(Self::bounded),
            ..Default::default()
        }
        .from_body(&data["body"]);
        let limited = |status: &serde_json::Value| {
            status
                .as_u64()
                .is_some_and(|s| u16::try_from(s).is_ok_and(Self::has_limit_fields))
        };
        if limited(&data["upstream"]["http_status"]) || limited(&data["http_status"]) {
            hold.with_limit_fields(&data["body"])
        } else {
            hold
        }
    }

    /// `{"x-flux-hold-reason": ..}` when the header was present.
    pub fn response_headers(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({"x-flux-hold-reason": self.hold_reason.as_ref()?}))
    }

    /// Omit the body entirely if the provider sent no usable hold fields.
    pub fn body(&self) -> Option<serde_json::Value> {
        let mut p = serde_json::Map::new();
        for (key, value) in [
            ("code", &self.body_code),
            ("reason", &self.reason),
            ("retry_after_seconds", &self.retry_after_seconds),
            ("available_at", &self.available_at),
            ("resets_at", &self.resets_at),
        ] {
            if let Some(value) = value {
                p.insert(key.into(), value.clone());
            }
        }
        if self.body_code.is_none()
            && let Some(code) = &self.code
        {
            p.insert("code".into(), code.clone().into());
        }
        (!p.is_empty()).then(|| serde_json::json!({"provider_specific_fields": p}))
    }
}

fn deserialize_upstream_codes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<String>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    let mut codes = Vec::new();
    if let Some(values) = value.as_array() {
        for v in values {
            if let Some(c) = v
                .as_str()
                .map(|s| crate::upstream_vocab::vocab(s).to_owned())
                && !codes.contains(&c)
            {
                codes.push(c);
            }
        }
    }
    Ok(codes)
}
impl UpstreamError {
    pub fn is_http_overload(&self, message: &str) -> bool {
        crate::refusal::named_code(self).is_none()
            && match self.http_status {
                Some(503 | 529) => true,
                Some(500..=599) => {
                    let message = message.to_ascii_lowercase();
                    has_overload_wording(&message) || message.contains("at capacity")
                }
                _ => false,
            }
    }

    pub fn project(&mut self) {
        for value in [
            &mut self.state,
            &mut self.error_type,
            &mut self.code,
            &mut self.hold_reason,
            &mut self.limit,
        ]
        .into_iter()
        .flatten()
        {
            *value = crate::upstream_vocab::vocab(value).to_owned();
        }
        for s in &mut self.codes {
            *s = crate::upstream_vocab::vocab(s).to_owned();
        }
    }

    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
    pub fn classification(&self) -> crate::refusal::Classification {
        // Legacy records have no boundary decision. Do not guess from their display text.
        self.classification.clone().unwrap_or_else(|| {
            if self.flux_routed {
                crate::refusal::decide_for_request(
                    &crate::refusal::from_upstream(self, "", chrono::Utc::now()),
                    true,
                )
            } else {
                crate::refusal::Classification::pass()
            }
        })
    }
    pub fn classify(&self, _display: &str) -> crate::refusal::Classification {
        self.classification()
    }
    /// Preserve the A1 bounded envelope walker for encoded/wrapped provider bodies.
    pub fn with_body(mut self, status: u16, bytes: &[u8]) -> Self {
        let mut headers = serde_json::Map::new();
        if let Some(h) = &self.hold_reason {
            headers.insert("x-flux-hold-reason".into(), h.clone().into());
        }
        if let Some(w) = self.retry_after_s {
            headers.insert("retry-after".into(), w.to_string().into());
        }
        let body = crate::selective_error::from_slice(bytes).unwrap_or(serde_json::Value::Null);
        // flat_body keeps only classification inputs when it wraps a flat 429.
        let flat_hold = (status == 429 && !body["error"].is_object())
            .then(|| ClientHold::default().with_limit_fields(&body));
        let body = if status == 429 {
            crate::refusal::flat_body(body, bytes)
        } else {
            body
        };
        let headers = serde_json::Value::Object(headers);
        let mut u = crate::refusal::fuigo_upstream(status, &headers, &body);
        let flux_routed = self.flux_routed;
        let named = u.client_hold.code.take();
        if status != 429 {
            let hold = self.client_hold.from_body(&body);
            u.client_hold = Box::new(if ClientHold::has_limit_fields(status) {
                hold.with_limit_fields(&body)
            } else {
                hold
            });
        } else {
            if let Some(hold) = flat_hold {
                u.client_hold = Box::new(hold);
            }
            u.client_hold.hold_reason = self.client_hold.hold_reason;
            u.client_hold.code = ClientHold::provider_fields(&body)["code"]
                .as_str()
                .and_then(ClientHold::bounded);
        }
        // Messages and Responses carry Flux's code in `error.code`; chat's holds the HTTP status there.
        if flux_routed {
            u.client_hold.code = u.client_hold.code.or(named);
        }
        let long_wait = self.limit_retry_after_s;
        let should_retry = self.stream_should_retry;
        self = u;
        self.limit_retry_after_s = long_wait.or(self.limit_retry_after_s);
        self.stream_should_retry = should_retry;
        if matches!(status, 400 | 403 | 422) {
            self.image_parameter = image_parameter(&body);
        }
        self.flux_routed = flux_routed;
        self.state = self.state.or_else(|| parse_error_state(bytes));
        self.error_type = self.error_type.or_else(|| parse_error_type(bytes));
        // Present strings outside the slug grammar are still projected, never
        // silently changed into absence. Keep the public slug readers strict.
        if let Ok(text) = std::str::from_utf8(bytes) {
            let projected = |field: &str| {
                upstream_value(text, 0, &|e| {
                    let value = e.get(field)?.as_str()?;
                    // The binding Flux chat capture uses the Python sentinel "None"
                    // for an absent type (FA1); it is not an upstream fact.
                    if value == "None" {
                        return None;
                    }
                    Some(crate::upstream_vocab::vocab(value).to_owned())
                })
            };
            self.state = self.state.or_else(|| projected("state"));
            self.error_type = self.error_type.or_else(|| projected("type"));
        }

        if self.flux_routed && status == 401 && self.error_type.is_none() {
            self.error_type = Some("authentication_error".into());
        }
        self.code = self.code.or_else(|| parse_upstream_code(bytes));
        self.retry_after_s = self
            .retry_after_s
            .or_else(|| parse_upstream_retry_after(bytes));
        self.classification = Some(if self.flux_routed {
            let mut signals =
                crate::refusal::extract("resp", status, &headers, &body, chrono::Utc::now());
            // The bounded envelope walker also recognizes encoded provider envelopes.
            // Keep those code slots while using the raw combined message, never Display.
            for code in [&self.state, &self.code, &self.error_type]
                .into_iter()
                .flatten()
            {
                if !signals.codes.contains(code) && !crate::refusal::is_code_only(code) {
                    signals.codes.push(code.clone());
                }
            }
            crate::refusal::decide_for_request(&signals, true)
        } else {
            crate::refusal::Classification::pass()
        });
        self
    }
}
fn image_parameter(body: &serde_json::Value) -> Option<String> {
    static IMAGE_PARAMETER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^(input|messages)(?:\[|\.\[?)([0-9]{1,9})\]?\.(content|output)(?:\[|\.\[?)([0-9]{1,9})\]?(?:\.content(?:\[|\.\[?)([0-9]{1,9})\]?)?(?:\.(?:image_url(?:\.url)?|image\.source(?:\.base64)?\.(?:data|url)|source\.(?:data|url)))?$",
        )
        .expect("image parameter")
    });
    let error = &body["error"];
    let parameter = error["param"]
        .as_str()
        .or_else(|| error["field"].as_str())
        .or_else(|| body["param"].as_str())
        .or_else(|| {
            error["message"]
                .as_str()?
                .split_once(": ")
                .map(|(field, _)| field)
        })?;
    let fields = IMAGE_PARAMETER.captures(parameter)?;
    let mut path = format!(
        "/{}/{}/{}/{}",
        &fields[1], &fields[2], &fields[3], &fields[4],
    );
    if let Some(part) = fields.get(5) {
        path.push_str("/content/");
        path.push_str(part.as_str());
    }
    Some(path)
}

fn deserialize_upstream_wait<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<u64>, D::Error> {
    Ok(serde_json::Value::deserialize(d)?
        .as_u64()
        .filter(|n| *n <= 7200))
}
static RESET_DATE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$").unwrap());
fn deserialize_reset<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(serde_json::Value::deserialize(d)?
        .as_str()
        .filter(|s| RESET_DATE.is_match(s))
        .map(str::to_owned))
}

// Only inspect error envelopes / their message wrappers, with a bounded unwrap depth.
// Streaming deserialization permits LiteLLM's non-JSON suffix after the embedded envelope.
fn upstream_value<T>(
    text: &str,
    depth: usize,
    pick: &impl Fn(&serde_json::Map<String, serde_json::Value>) -> Option<T>,
) -> Option<T> {
    if depth == 8 {
        return None;
    }
    let value = serde_json::from_str::<crate::selective_error::Envelope>(text)
        .ok()
        .or_else(|| {
            let start = text.find('{')?;
            serde_json::Deserializer::from_str(&text[start..])
                .into_iter::<crate::selective_error::Envelope>()
                .next()?
                .ok()
        })
        .or_else(|| {
            // A JSON string containing the first envelope may follow a prefix that
            // itself contains quotes (for example a quoted model name).
            let start = text[..text.find('{')?].rfind('"')?;
            serde_json::Deserializer::from_str(&text[start..])
                .into_iter::<crate::selective_error::Envelope>()
                .next()?
                .ok()
        })?
        .0;
    if let Some(inner) = value.as_str() {
        return upstream_value(inner, depth + 1, pick);
    }
    let error = value.get("error")?.as_object()?;
    pick(error).or_else(|| upstream_value(error.get("message")?.as_str()?, depth + 1, pick))
}

fn upstream_field(text: &str, field: &str, depth: usize) -> Option<String> {
    upstream_value(text, depth, &|e| crate::refusal::slug(e.get(field)?))
}
pub fn parse_upstream_code(bytes: &[u8]) -> Option<String> {
    upstream_value(std::str::from_utf8(bytes).ok()?, 0, &|e| {
        crate::refusal::fuigo_upstream(0, &serde_json::Value::Null, &serde_json::json!({"error":e}))
            .code
    })
}
pub fn parse_upstream_retry_after(bytes: &[u8]) -> Option<u64> {
    upstream_value(std::str::from_utf8(bytes).ok()?, 0, &|e| {
        crate::refusal::fuigo_upstream(0, &serde_json::Value::Null, &serde_json::json!({"error":e}))
            .retry_after_s
    })
}
/// Slug-only `error.state`, including double-encoded and LiteLLM-wrapped envelopes.
pub fn parse_error_state(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    try_parse_error(text)
        .and_then(|p| p.state)
        .or_else(|| upstream_field(text, "state", 0))
}

/// Slug-only `error.type`, independently of the capped human message.
pub fn parse_error_type(bytes: &[u8]) -> Option<String> {
    upstream_field(std::str::from_utf8(bytes).ok()?, "type", 0)
}

/// Max chars of a structured (JSON) error message shown to users.
pub const MAX_USER_ERROR_BODY_CHARS: usize = 280;

/// Short status-based copy when the body is not a structured JSON error.
///
/// Edge proxies (Cloudflare 52x, 502/503/504) return HTML pages; we never sniff body text, so only the HTTP status drives this fallback.
pub fn status_user_message(status: StatusCode) -> String {
    match status.as_u16() {
        code @ 502..=504 => {
            format!(
                "Fuigo is temporarily unavailable. Please try again in a moment. (HTTP {code})."
            )
        }
        // Upstream capacity, not an edge failure; see [`SamplingError::is_overloaded`]
        code @ 529 => {
            format!("Fuigo is temporarily overloaded. Please try again in a moment. (HTTP {code}).")
        }
        // Cloudflare edge: origin unreachable or timed out (520-524), or an edge-side 1xxx failure (530)
        code @ 520..=524 | code @ 530 => {
            format!(
                "Connection to Fuigo timed out or was interrupted. Please try again. (HTTP {code})."
            )
        }
        // Cloudflare origin TLS (handshake / invalid certificate); not transient
        code @ 525 | code @ 526 => {
            format!("Secure connection to Fuigo failed. (HTTP {code}).")
        }
        code if status.is_server_error() => {
            format!("Something went wrong on the server (HTTP {code}).")
        }
        code => format!("Request failed (HTTP {code})."),
    }
}

fn truncate_user_error(s: &str) -> String {
    let s = s.trim();
    let count = s.chars().count();
    if count <= MAX_USER_ERROR_BODY_CHARS {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(MAX_USER_ERROR_BODY_CHARS).collect();
    out.push('\u{2026}');
    out
}

/// Format a known JSON error envelope; `None` if the body is not structured.
fn structured_error_message(bytes: &[u8]) -> Option<String> {
    let rigid = std::str::from_utf8(bytes).ok().and_then(try_parse_error);
    if let Some(ParsedError {
        error_type,
        message,
        ..
    }) = &rigid
        && message != "unknown error"
    {
        if let Some(inner) = parse_provider_error_str(message)
            && inner.message != *message
            && !inner.message_is_markup()
        {
            return Some(inner.display_message());
        }
        let msg = if error_type == "unknown" || error_type == "server_error" {
            message.clone()
        } else {
            format!("{error_type}: {message}")
        };
        return Some(truncate_user_error(&msg));
    }
    if let Some(parsed) = parse_provider_error(bytes)
        && !parsed.message_is_markup()
    {
        return Some(parsed.display_message());
    }
    rigid.map(|parsed| truncate_user_error(&parsed.message))
}

/// Parse an API error body into a short string.
///
/// Only structured JSON error envelopes are surfaced.
/// Non-JSON bodies (HTML edge pages, plain text dumps) return a fixed placeholder, never the raw bytes.
/// Prefer [`user_facing_api_error_message`] when a status code is available.
pub fn parse_error_bytes(bytes: &[u8]) -> String {
    structured_error_message(bytes).unwrap_or_else(|| "upstream error".into())
}

/// User-facing message for a failed API call.
///
/// Structured JSON error envelopes keep their message.
/// Everything else (including Cloudflare HTML) maps to a status-based string, with no body content matching.
pub fn user_facing_api_error_message(status: StatusCode, bytes: &[u8]) -> String {
    structured_error_message(bytes).unwrap_or_else(|| status_user_message(status))
}

pub fn try_parse_stream_error(data: &str) -> Option<SamplingError> {
    try_parse_stream_error_for_request(data, false)
}

pub fn try_parse_stream_error_for_request(data: &str, flux_routed: bool) -> Option<SamplingError> {
    try_parse_stream_error_for_route(data, flux_routed, false)
}

pub fn try_parse_stream_error_for_route(
    data: &str,
    flux_routed: bool,
    chatgpt: bool,
) -> Option<SamplingError> {
    // Responses errors can be top-level events or nested under response.error.
    // Intercept before the typed backend drops provider_specific_fields.
    let envelope = crate::selective_error::from_slice(data.as_bytes())?;
    let event_type = envelope["type"].as_str().unwrap_or_default();
    if chatgpt {
        let code = match event_type {
            "response.failed" => envelope["response"]["error"]["code"].as_str(),
            "response.error" | "error" => envelope["error"]["code"]
                .as_str()
                .or_else(|| envelope["code"].as_str()),
            "" => envelope["error"]["code"].as_str(),
            _ => None,
        };
        if chatgpt_route_closed(code) {
            return Some(SamplingError::ChatgptRouteClosed(None));
        }
    }
    if flux_routed
        && (event_type == "response.failed"
            || event_type == "response.error"
            || (event_type == "error" && envelope.get("error").is_none()))
    {
        let error = if event_type == "response.failed" {
            &envelope["response"]["error"]
        } else {
            &envelope
        };
        let code = error["code"].as_str();
        let message = match error["message"].as_str() {
            Some(message) => format!("{}: {message}", code.unwrap_or("error")),
            None => "Response failed with unknown error".into(),
        };
        let body = serde_json::json!({"error": error});
        return Some(SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message,
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: code.map(ApiErrorCode::parse),
            upstream_state: None,
            upstream_type: None,
            upstream_details: crate::refusal::end_mid_reply(
                UpstreamError {
                    flux_routed,
                    ..Default::default()
                }
                .with_body(
                    500,
                    &serde_json::to_vec(&body).expect("error envelope serialization"),
                ),
            ),
        });
    }
    let ParsedError {
        error_type,
        message,
        code,
        ..
    } = try_parse_error(data)?;
    tracing::warn!(error_type, message, "Server-side stream error");
    let mut upstream = crate::refusal::end_mid_reply(
        UpstreamError {
            flux_routed,
            ..Default::default()
        }
        .with_body(0, data.as_bytes()),
    );
    upstream.http_status = None;
    Some(SamplingError::StreamError {
        upstream,
        error_type,
        message,
        code: with_window_code(data.as_bytes(), code),
    })
}

/// Shared size-overflow text detector: a single definition (in the compaction engine) so the turn path and compaction loops can't drift.
pub use fuigo_compaction::is_context_length_error;

/// Whether an HTTP status is worth retrying: the rule CCP publishes in `x-should-retry` (429 and any 5xx), minus Cloudflare's origin-TLS 525/526.
/// Requests reach CCP through the Cloudflare edge, which answers with its own 52x pages when the origin is unreachable.
pub fn is_retryable_api_status(status: StatusCode) -> bool {
    RetryPolicy::edge_client().should_retry(status.as_u16())
}

/// Decide whether a [`reqwest::Error`] is worth retrying.
pub fn is_retryable_reqwest(err: &reqwest::Error) -> bool {
    if err.is_timeout() || err.is_connect() {
        return true;
    }

    if err.is_status() {
        return err.status().is_some_and(is_retryable_api_status);
    }

    if err.is_request() || err.is_body() {
        return true;
    }

    false
}

fn has_overload_wording(lowercase_message: &str) -> bool {
    lowercase_message.contains("overloaded")
        || lowercase_message.contains("service_unavailable_error")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overloaded_detects_stream_and_api_shapes() {
        assert!(
            SamplingError::StreamError {
                upstream: Default::default(),
                error_type: "overloaded_error".into(),
                message: "Overloaded".into(),
                code: None,
            }
            .is_overloaded()
        );
        assert!(
            SamplingError::Api {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: "stream error (overloaded_error): Overloaded".into(),
                model_metadata: None,
                retry_after_secs: None,
                should_retry: None,
                error_code: None,
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
            }
            .is_overloaded()
        );
        assert!(
            SamplingError::Api {
                status: StatusCode::from_u16(529).unwrap(),
                message: "capacity".into(),
                model_metadata: None,
                retry_after_secs: None,
                should_retry: None,
                error_code: None,
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
            }
            .is_overloaded()
        );
        assert!(
            SamplingError::Api {
                status: StatusCode::from_u16(529).unwrap(),
                message: "capacity".into(),
                model_metadata: None,
                retry_after_secs: None,
                should_retry: None,
                error_code: None,
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
            }
            .is_retryable()
        );
        assert!(!SamplingError::auth_unknown("nope").is_overloaded());
        assert!(
            !SamplingError::Api {
                status: StatusCode::BAD_REQUEST,
                message: "invalid json".into(),
                model_metadata: None,
                retry_after_secs: None,
                should_retry: None,
                error_code: None,
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
            }
            .is_overloaded()
        );
        // Only server errors classify on message text; a 4xx that merely mentions "overloaded" is a request error, not capacity
        assert!(
            !SamplingError::Api {
                status: StatusCode::BAD_REQUEST,
                message: "field `overloaded` is not a valid parameter".into(),
                model_metadata: None,
                retry_after_secs: None,
                should_retry: None,
                error_code: None,
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
            }
            .is_overloaded()
        );
        // Stream errors classify on the parsed error_type only; a request-shaped stream error mentioning "overloaded" is not capacity
        assert!(
            !SamplingError::StreamError {
                upstream: Default::default(),
                error_type: "invalid_request_error".into(),
                message: "tool result mentions overloaded".into(),
                code: None,
            }
            .is_overloaded()
        );
        assert!(
            SamplingError::StreamError {
                upstream: Default::default(),
                error_type: "service_unavailable_error".into(),
                message: "upstream capacity".into(),
                code: None,
            }
            .is_overloaded()
        );
    }

    #[test]
    fn overloaded_message_matches_backend_variants() {
        // 5xx messages that classify as capacity.
        for msg in [
            "Overloaded",
            "stream error (overloaded_error): Overloaded",
            "overloaded_error",
            "service_unavailable_error: try again",
        ] {
            assert!(
                SamplingError::Api {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: msg.into(),
                    model_metadata: None,
                    retry_after_secs: None,
                    should_retry: None,
                    error_code: None,
                    upstream_state: None,
                    upstream_type: None,
                    upstream_details: Default::default(),
                }
                .is_overloaded(),
                "expected overloaded for message: {msg}"
            );
        }
        // 5xx messages that do not.
        for msg in ["upstream connect timeout", "internal error"] {
            assert!(
                !SamplingError::Api {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: msg.into(),
                    model_metadata: None,
                    retry_after_secs: None,
                    should_retry: None,
                    error_code: None,
                    upstream_state: None,
                    upstream_type: None,
                    upstream_details: Default::default(),
                }
                .is_overloaded(),
                "expected not overloaded for message: {msg}"
            );
        }
    }

    #[test]
    fn retry_veto_covers_header_and_context_length() {
        let vetoed_by_header = SamplingError::Api {
            status: StatusCode::from_u16(529).unwrap(),
            message: "capacity".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(vetoed_by_header.is_retry_vetoed());

        let vetoed_by_context = SamplingError::Api {
            status: StatusCode::from_u16(529).unwrap(),
            message: "prompt is too long: 300000 tokens > 200000 maximum".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(vetoed_by_context.is_retry_vetoed());

        let not_vetoed = SamplingError::Api {
            status: StatusCode::from_u16(529).unwrap(),
            message: "capacity".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(!not_vetoed.is_retry_vetoed());
    }

    #[test]
    fn tpm_429_with_retry_after_escapes_the_size_text_veto() {
        let tpm =
            |retry_after_secs: Option<u64>, error_code: Option<ApiErrorCode>| SamplingError::Api {
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
                status: StatusCode::TOO_MANY_REQUESTS,
                message: "Request too large for model: Limit 30000, Requested 50000 \
                          tokens per min"
                    .into(),
                model_metadata: None,
                retry_after_secs,
                should_retry: None,
                error_code,
            };
        // Retry-After promises capacity later; size wording alone must not fast-fail the backoff path
        let backs_off = tpm(Some(7), None);
        assert!(!backs_off.is_context_length_error());
        assert!(!backs_off.is_retry_vetoed());
        // No Retry-After: the request exceeds the cap outright, so fail fast
        let no_retry_after = tpm(None, None);
        assert!(no_retry_after.is_context_length_error());
        assert!(no_retry_after.is_retry_vetoed());
        // A structured size code cannot be an echo, so it is vetoed even with Retry-After
        let coded = tpm(Some(7), Some(ApiErrorCode::parse("request_too_large")));
        assert!(coded.is_context_length_error());
        assert!(coded.is_retry_vetoed());
    }

    // The canonical wording table lives beside the detector in fuigo-compaction; tests here pin only crate-local couplings
    #[test]
    fn context_length_error_method_delegates_to_shared_detector() {
        let api = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "none: The prompt is too long for this model's context window.".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(api.is_context_length_error());
        assert!(
            SamplingError::StreamError {
                upstream: Default::default(),
                error_type: "overloaded_error".into(),
                message: "prompt is too long".into(),
                code: None,
            }
            .is_context_length_error()
        );
        assert!(!SamplingError::auth_unknown("nope").is_context_length_error());
    }

    #[test]
    fn size_overflow_error_codes_parse_structurally() {
        for code in [
            "413",
            "payload_too_large",
            "exceed_context_size_error",
            "request_too_large",
            "context_length_exceeded",
        ] {
            assert!(is_size_overflow_error_code(code), "should match: {code}");
            let parsed = ApiErrorCode::parse(code);
            assert!(parsed.is_size_overflow(), "should be overflow: {code}");
            // Verbatim round-trip keeps wire serialization byte-identical.
            assert_eq!(parsed.as_str(), code);
        }
        for code in ["400", "429", "invalid_request_error", "overloaded_error"] {
            assert!(
                !is_size_overflow_error_code(code),
                "should not match: {code}"
            );
            assert!(!ApiErrorCode::parse(code).is_size_overflow());
        }
        // Byte-size subset: image stripping is a remedy for byte caps only.
        for code in ["413", "payload_too_large", "request_too_large"] {
            assert!(is_byte_size_overflow_error_code(code), "byte-size: {code}");
            assert!(ApiErrorCode::parse(code).is_byte_size_overflow());
        }
        for code in ["exceed_context_size_error", "context_length_exceeded"] {
            assert!(
                !is_byte_size_overflow_error_code(code),
                "token slug must not be byte-size: {code}"
            );
            assert!(!ApiErrorCode::parse(code).is_byte_size_overflow());
        }
    }

    #[test]
    fn flat_envelope_size_slug_survives_semantic_code_filter() {
        // Size slugs are semantic and must survive the flat envelope's semantic-value filter so downstream classification sees them
        assert_eq!(
            parse_error_code(
                br#"{"code":"payload_too_large","error":"Chat history exceeds the limit"}"#
            ),
            Some(ApiErrorCode::ContextOverflow("payload_too_large".into())),
        );
        // Non-semantic flat codes are still filtered out.
        assert_eq!(
            parse_error_code(br#"{"code":"invalid-argument","error":"boom"}"#),
            None,
        );
    }

    #[test]
    fn structured_size_code_with_opaque_message_is_context_length_error() {
        // The code slot alone must classify when the text matches nothing.
        let stream = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "BAD_REQUEST".into(),
            message: "request rejected".into(),
            code: Some(ApiErrorCode::parse("request_too_large")),
        };
        assert!(stream.is_context_length_error());

        let api = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "request rejected".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::parse("413")),
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(api.is_context_length_error());

        // An opaque error with a non-size code stays non-size.
        let opaque = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "server_error".into(),
            message: "internal error".into(),
            code: Some(ApiErrorCode::parse("overloaded_error")),
        };
        assert!(!opaque.is_context_length_error());
    }

    #[test]
    fn serialization_message_stays_serialization_and_non_retryable() {
        let err = SamplingError::serialization_message("bad payload at line 1 column 7");
        assert!(matches!(err, SamplingError::Serialization(_)));
        assert!(!err.is_retryable());
        assert!(err.to_string().contains("bad payload at line 1 column 7"));
    }

    #[test]
    fn serialization_from_rendered_round_trips_display() {
        // Derived from a REAL error's Display so a template rewording cannot silently desynchronize the strip from the prefix it mirrors
        let original =
            SamplingError::Serialization(serde_json::from_str::<i32>("not a number").unwrap_err());
        let rendered = original.to_string();
        let rebuilt = SamplingError::serialization_from_rendered(&rendered);
        assert!(matches!(rebuilt, SamplingError::Serialization(_)));
        assert!(!rebuilt.is_retryable());
        assert_eq!(
            rebuilt.to_string(),
            rendered,
            "rendered Display must round-trip without double-prefixing"
        );
        // Bare (non-rendered) input gains the prefix exactly once.
        assert_eq!(
            SamplingError::serialization_from_rendered("bare message").to_string(),
            format!("{SERIALIZATION_DISPLAY_PREFIX}bare message"),
        );
    }

    #[test]
    fn idle_timeout_is_not_retryable() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 300 };
        assert!(
            !err.is_retryable(),
            "IdleTimeout must not be retried — would cause 3× amplification"
        );
    }

    #[test]
    fn event_stream_error_is_retryable() {
        let err = SamplingError::EventStreamError("connection reset".into());
        assert!(err.is_retryable());
    }

    #[test]
    fn idle_timeout_display() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 120 };
        let msg = err.to_string();
        assert!(
            msg.contains("120s"),
            "Display should include elapsed_secs: {msg}"
        );
    }

    #[test]
    fn try_parse_stream_error_flat_format() {
        let data = r#"{"code":"The service is currently unavailable","error":"Service temporarily unavailable. The model did not respond to this request."}"#;
        let err = try_parse_stream_error(data).expect("should parse flat error");
        match err {
            SamplingError::StreamError {
                error_type,
                message,
                code,
                ..
            } => {
                assert_eq!(error_type, "The service is currently unavailable");
                assert_eq!(
                    message,
                    "Service temporarily unavailable. The model did not respond to this request."
                );
                assert_eq!(
                    code, None,
                    "flat-format code is a type slot, not this contract"
                );
            }
            other => panic!("expected StreamError, got {other:?}"),
        }
    }

    #[test]
    fn try_parse_stream_error_valid_chunk_returns_none() {
        let data = r#"{"id":"abc","object":"chat.completion.chunk","created":0,"model":"test","choices":[]}"#;
        assert!(
            try_parse_stream_error(data).is_none(),
            "valid chunk should not be parsed as error"
        );
    }

    #[test]
    fn parse_error_bytes_flat_format() {
        let bytes =
            br#"{"code":"The service is currently unavailable","error":"Service temporarily unavailable."}"#;
        let msg = parse_error_bytes(bytes);
        assert_eq!(
            msg,
            "The service is currently unavailable: Service temporarily unavailable."
        );
    }

    #[test]
    fn parse_error_bytes_rejects_non_json_body() {
        let html = br#"<!DOCTYPE html>
<html lang="en-US">
<head><title>grok.com | 524: A timeout occurred</title></head>
<body><h1>A timeout occurred Error code 524</h1></body>
</html>"#;
        let msg = parse_error_bytes(html);
        assert_eq!(msg, "upstream error");
        // Plain non-JSON text is also rejected (no body sniffing).
        assert_eq!(
            parse_error_bytes(b"some random gateway text"),
            "upstream error"
        );
    }

    #[test]
    fn user_facing_api_error_message_maps_non_json_by_status() {
        let html = br#"<!DOCTYPE html><html><body>timeout</body></html>"#;
        let msg = user_facing_api_error_message(StatusCode::from_u16(524).unwrap(), html);
        assert_eq!(msg, status_user_message(StatusCode::from_u16(524).unwrap()));

        let msg_503 =
            user_facing_api_error_message(StatusCode::SERVICE_UNAVAILABLE, b"not json either");
        assert_eq!(
            msg_503,
            status_user_message(StatusCode::SERVICE_UNAVAILABLE)
        );
    }

    #[test]
    fn user_facing_keeps_json_error_message() {
        let bytes = br#"{"error":{"message":"rate limit exceeded","type":"rate_limit_error"}}"#;
        let msg = user_facing_api_error_message(StatusCode::TOO_MANY_REQUESTS, bytes);
        assert_eq!(msg, "rate_limit_error: rate limit exceeded");
    }

    /// Non-string `code` slots (numeric HTTP codes from provider dialects) must not fail the envelope parse.
    /// Mid-stream, a failed parse falls through to the chunk parse and surfaces a `Serialization` error where a retryable `StreamError` is correct.
    #[test]
    fn numeric_code_dialects_still_parse_as_envelopes() {
        // Nested envelope: the code is swallowed, the message surfaces.
        let bytes = br#"{"error":{"message":"Provider returned error","code":429}}"#;
        let msg = user_facing_api_error_message(StatusCode::TOO_MANY_REQUESTS, bytes);
        assert_eq!(msg, "Provider returned error");
        assert_eq!(parse_error_code(bytes), None);

        // Mid-stream: still a retryable StreamError.
        let data =
            r#"{"error":{"message":"upstream overloaded","type":"overloaded_error","code":503}}"#;
        let err = try_parse_stream_error(data).expect("numeric-code envelope must still parse");
        assert!(err.is_retryable(), "stream errors must stay retryable");
        match err {
            SamplingError::StreamError {
                error_type, code, ..
            } => {
                assert_eq!(error_type, "overloaded_error");
                assert_eq!(code, None);
            }
            other => panic!("expected StreamError, got {other:?}"),
        }

        // Flat envelope with a non-string code: stays STRICT
        // It must keep failing the rigid parse so the provider fallback runs
        // That path strips `[WKE=...]` machine markers; the rigid path would leak them
        let bytes =
            br#"{"code":429,"error":"You ran out of credits. [WKE=personal-team-blocked:spending-limit]"}"#;
        assert_eq!(parse_error_code(bytes), None);
        let msg = user_facing_api_error_message(StatusCode::TOO_MANY_REQUESTS, bytes);
        assert!(
            !msg.contains("[WKE="),
            "flat numeric-code bodies must reach the WKE-stripping fallback, got: {msg}"
        );
    }

    #[test]
    fn user_facing_surfaces_dialects_the_rigid_parse_rejects() {
        let bytes = br#"{"message":"The model is not ready for inference"}"#;
        let msg = user_facing_api_error_message(StatusCode::TOO_MANY_REQUESTS, bytes);
        assert_eq!(msg, "The model is not ready for inference");

        let bytes =
            br#"[{"error":{"code":429,"message":"Quota exceeded","status":"RESOURCE_EXHAUSTED"}}]"#;
        let msg = user_facing_api_error_message(StatusCode::TOO_MANY_REQUESTS, bytes);
        assert_eq!(msg, "Quota exceeded");

        let bytes = br#""A request may either be streaming or deferred, but not both.""#;
        let msg = user_facing_api_error_message(StatusCode::BAD_REQUEST, bytes);
        assert_eq!(
            msg,
            "A request may either be streaming or deferred, but not both."
        );
    }

    #[test]
    fn user_facing_unwraps_double_encoded_relay_bodies() {
        let bytes = br#"{"error":"{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"Values detected in request that violate rules: JWT Token\"}}"}"#;
        let msg = user_facing_api_error_message(StatusCode::BAD_REQUEST, bytes);
        assert_eq!(
            msg,
            "invalid_request_error: Values detected in request that violate rules: JWT Token"
        );
    }

    #[test]
    fn user_facing_never_surfaces_double_encoded_html() {
        let bytes = br#"{"error":"<html><body>502 Bad Gateway</body></html>"}"#;
        let msg = user_facing_api_error_message(StatusCode::BAD_GATEWAY, bytes);
        assert_eq!(msg, "<html><body>502 Bad Gateway</body></html>");
    }

    #[test]
    fn user_facing_rigid_shapes_are_unchanged_by_the_fallback() {
        for (body, expected) in [
            (
                r#"{"error":{"message":"rate limit exceeded","type":"rate_limit_error"}}"#,
                "rate_limit_error: rate limit exceeded",
            ),
            (
                r#"{"code":"The service is currently unavailable","error":"Service temporarily unavailable."}"#,
                "The service is currently unavailable: Service temporarily unavailable.",
            ),
            (
                r#"{"error":{"message":"Overloaded","type":"overloaded_error"}}"#,
                "overloaded_error: Overloaded",
            ),
            (r#"{"error":{"message":"boom","type":"unknown"}}"#, "boom"),
        ] {
            assert_eq!(
                user_facing_api_error_message(StatusCode::INTERNAL_SERVER_ERROR, body.as_bytes()),
                expected,
                "body: {body}"
            );
        }
    }

    #[test]
    fn structured_error_message_is_length_capped() {
        let long_msg = "x".repeat(MAX_USER_ERROR_BODY_CHARS + 50);
        let bytes = format!(r#"{{"error":{{"message":"{long_msg}","type":"server_error"}}}}"#);
        let msg = parse_error_bytes(bytes.as_bytes());
        assert!(msg.chars().count() <= MAX_USER_ERROR_BODY_CHARS + 1);
        assert!(msg.ends_with('\u{2026}'));
    }

    /// P70b: the cap is NOT credential-aware. The capped text is what the error is classified on, so it stays
    /// byte-for-byte what it was; a credential the cap cut through is recognised at the display and log sinks by its
    /// beginning followed by the truncation mark (`fuigo_secrets::sent_credentials`).
    #[test]
    fn the_length_cap_is_unchanged_and_the_sink_scrub_removes_a_credential_it_cut_through() {
        let cred = "p70b-stypes-cred-0123456789";
        fuigo_secrets::sent_credentials::record(cred);
        let head = "x".repeat(MAX_USER_ERROR_BODY_CHARS - 12);
        let long_msg = format!("{head}{cred} and more text after it");
        let bytes = format!(r#"{{"error":{{"message":"{long_msg}","type":"server_error"}}}}"#);
        let msg = parse_error_bytes(bytes.as_bytes());
        assert_eq!(msg.chars().count(), MAX_USER_ERROR_BODY_CHARS + 1, "{msg}");
        assert!(msg.ends_with("xp70b-stypes-\u{2026}"), "{msg}");
        let shown = fuigo_secrets::sent_credentials::scrub(&msg);
        assert!(!shown.contains("p70b"), "{shown}");
        assert!(shown.ends_with("x<redacted>\u{2026}"), "{shown}");
    }

    /// Regression test: 403 Forbidden must NOT be classified as an auth error.
    /// The proxy returns 403 for policy denials unrelated to the caller's credentials.
    /// Those cover content-safety blocks, ZDR-gated operations, and other usage-policy blocks.
    /// Misclassifying these as auth errors triggers a pointless OIDC refresh and surfaces as acp::Error::auth_required on the client.
    /// That tears down the session and risks an `invalid_grant_threshold`-triggered wipe of auth.json.
    #[test]
    fn forbidden_is_not_auth_error() {
        let err = SamplingError::Api {
            status: StatusCode::FORBIDDEN,
            message: "Content violates usage guidelines.".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(
            !err.is_auth_error(),
            "403 Forbidden must not be treated as an auth error"
        );
    }

    #[test]
    fn unauthorized_is_auth_error() {
        let err = SamplingError::Api {
            status: StatusCode::UNAUTHORIZED,
            message: "Invalid or expired credentials".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(
            err.is_auth_error(),
            "401 Unauthorized must be an auth error"
        );
    }

    #[test]
    fn auth_variant_is_auth_error() {
        let err = SamplingError::auth_unknown("bad key");
        assert!(err.is_auth_error());
    }

    /// Known values round-trip; an unrecognized value from a newer peer degrades to `Unknown` instead of failing the containing payload.
    #[test]
    fn sent_credential_wire_compat() {
        for (json, expected) in [
            ("\"sent\"", SentCredential::Sent),
            ("\"missing\"", SentCredential::Missing),
            ("\"unknown\"", SentCredential::Unknown),
            ("\"some-future-variant\"", SentCredential::Unknown),
        ] {
            assert_eq!(
                serde_json::from_str::<SentCredential>(json).unwrap(),
                expected
            );
        }
        assert_eq!(
            serde_json::to_string(&SentCredential::Missing).unwrap(),
            "\"missing\""
        );
    }

    #[test]
    fn rate_limited_api_error_is_detected() {
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "Rate limit exceeded".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(err.is_rate_limited());
        assert!(err.is_retryable(), "429 should be retryable");
        assert!(!err.is_auth_error());
        assert!(!err.is_payload_too_large());
    }

    #[test]
    fn non_rate_limit_errors_are_not_rate_limited() {
        let server_error = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "internal".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(!server_error.is_rate_limited());

        let auth_error = SamplingError::auth_unknown("bad key");
        assert!(!auth_error.is_rate_limited());

        let timeout = SamplingError::IdleTimeout { elapsed_secs: 30 };
        assert!(!timeout.is_rate_limited());
    }

    #[test]
    fn is_likely_body_rejected_is_http_only() {
        // Coded 413 / invalid_image are ServerRejected, not this heuristic.
        let payload_too_large = SamplingError::Api {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            message: "too large".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(!payload_too_large.is_likely_body_rejected());
        assert!(payload_too_large.is_payload_too_large());
        // Pins the coupling between the Display template and the detector: the rendered status phrase makes any rendered 413 text-detectable
        assert!(is_context_length_error(&payload_too_large.to_string()));

        let invalid_image = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "nope".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::InvalidImage),
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(!invalid_image.is_likely_body_rejected());
        assert!(invalid_image.is_image_processing_error());

        assert!(
            !SamplingError::EventStreamError("connection reset".into()).is_likely_body_rejected()
        );
        assert!(!SamplingError::IdleTimeout { elapsed_secs: 5 }.is_likely_body_rejected());
    }

    #[test]
    fn retry_after_returns_header_value() {
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "slow down".into(),
            model_metadata: None,
            retry_after_secs: Some(42),
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert_eq!(err.retry_after(), Some(42));
    }

    #[test]
    fn retry_after_returns_none_when_absent() {
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "slow down".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert_eq!(err.retry_after(), None);
    }

    #[test]
    fn retry_after_returns_none_for_non_api_errors() {
        assert_eq!(SamplingError::auth_unknown("x").retry_after(), None);
        assert_eq!(
            SamplingError::IdleTimeout { elapsed_secs: 10 }.retry_after(),
            None
        );
    }

    #[test]
    fn encrypted_content_400_is_detected() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "Could not decrypt the provided encrypted_content. Ensure the value is the unmodified encrypted_content from a previous response.".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(err.is_encrypted_content_error());
        assert!(
            !err.is_retryable(),
            "encrypted_content errors must not be retried"
        );
    }

    #[test]
    fn encrypted_content_wrong_status_not_detected() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "encrypted_content decryption failed".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(
            !err.is_encrypted_content_error(),
            "only 400 should match, not 500"
        );
    }

    #[test]
    fn encrypted_content_unrelated_400_not_detected() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "Invalid model parameter".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(
            !err.is_encrypted_content_error(),
            "unrelated 400 errors must not match"
        );
    }

    #[test]
    fn image_processing_error_direct_400_detected() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "Could not process image: unsupported format".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(err.is_image_processing_error());
        assert!(!err.is_encrypted_content_error());
    }

    #[test]
    fn image_processing_error_500_wrapped_detected() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "upstream error: 400 Bad Request: Could not process image".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(err.is_image_processing_error());
    }

    #[test]
    fn image_processing_error_unrelated_400_not_detected() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "Invalid model parameter".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(!err.is_image_processing_error());
    }

    #[test]
    fn image_processing_error_unrelated_500_not_detected() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "internal server error".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(!err.is_image_processing_error());
    }

    #[test]
    fn image_processing_error_wrong_status_not_detected() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_GATEWAY,
            message: "Could not process image".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(
            !err.is_image_processing_error(),
            "only 400 and 500 should match"
        );
    }

    #[test]
    fn image_processing_error_400_is_not_retryable_standalone() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "Could not process image".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(
            !err.is_retryable(),
            "direct 400 must not be retryable by is_retryable()"
        );
    }

    fn api_400(message: &str) -> SamplingError {
        SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        }
    }

    fn api_400_with_code(message: &str, code: &str) -> SamplingError {
        SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::parse(code)),
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        }
    }

    /// The semantic code classifies on its own, whatever the message says; a different code with the same wording never does.
    #[test]
    fn image_processing_error_code_is_the_signal() {
        let unknown_wording = "some future wording without the legacy phrase";
        assert!(
            api_400_with_code(unknown_wording, INVALID_IMAGE_ERROR_CODE)
                .is_image_processing_error()
        );
        // A 500 with a code: the shape every synthesized mid-stream failure takes (Responses-stream events and info round trips land on 500)
        // The status gate must admit it or mid-stream recovery silently dies
        assert!(
            SamplingError::Api {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: unknown_wording.into(),
                model_metadata: None,
                retry_after_secs: None,
                should_retry: None,
                error_code: Some(ApiErrorCode::InvalidImage),
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
            }
            .is_image_processing_error()
        );
        assert!(
            !api_400_with_code(unknown_wording, "context_length_exceeded")
                .is_image_processing_error()
        );
        // Deliberate: server prose without the code does not strip
        // Any server new enough to emit these rejections stamps the code
        assert!(!api_400("Invalid base64-encoded image.").is_image_processing_error());
    }

    #[test]
    fn image_processing_error_image_content_path_detected() {
        let err = api_400(
            "invalid_request_error: messages.0.content.4.image.source.base64.data: \
             At least one of the image dimensions exceed max allowed size for \
             many-image requests: 2000 pixels",
        );
        assert!(err.is_image_processing_error());
    }

    #[test]
    fn image_processing_error_non_image_invalid_request_not_detected() {
        let err = api_400("invalid_request_error: messages.1.content.0.text: field required");
        assert!(!err.is_image_processing_error());
    }

    /// Mid-stream rejections strip only on the code: the server stamps stream errors too, and there is no legacy phrase to honor there.
    #[test]
    fn image_processing_error_stream_requires_code() {
        let stream = |code: Option<&str>, message: &str| SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "invalid_request_error".into(),
            message: message.into(),
            code: code.map(ApiErrorCode::parse),
        };
        assert!(stream(Some(INVALID_IMAGE_ERROR_CODE), "anything").is_image_processing_error());
        assert!(!stream(Some("context_length_exceeded"), "anything").is_image_processing_error());
        // Deliberate: message text alone must not trigger a destructive strip
        assert!(
            !stream(None, "Base64 string of provided image cannot be decoded.")
                .is_image_processing_error()
        );
    }

    #[test]
    fn parse_error_code_extracts_semantic_codes() {
        // Nested envelope with a code.
        assert_eq!(
            parse_error_code(
                br#"{"error":{"message":"bad image","type":"invalid_request_error","code":"invalid_image"}}"#
            ),
            Some(ApiErrorCode::InvalidImage)
        );
        // Nested envelope without a code.
        assert_eq!(
            parse_error_code(br#"{"error":{"message":"boom","type":"server_error"}}"#),
            None
        );
        // Flat envelope: the server's non-stream image rejections arrive in this shape; only the exact semantic code is surfaced
        assert_eq!(
            parse_error_code(br#"{"code":"invalid_image","error":"Invalid PNG image."}"#),
            Some(ApiErrorCode::InvalidImage)
        );
        // Flat envelope's usual occupants (gRPC kebab codes, type slots) never surface
        assert_eq!(
            parse_error_code(br#"{"code":"invalid-argument","error":"bad request"}"#),
            None
        );
        assert_eq!(
            parse_error_code(br#"{"code":"server_error","error":"Service unavailable."}"#),
            None
        );
        // Unstructured bodies.
        assert_eq!(parse_error_code(b"<html>502</html>"), None);
    }

    /// The wording an Anthropic/Messages gateway puts on a tokens-per-minute 429.
    /// It opens with "Request too large", the exact anchor `is_context_length_error`
    /// matches, so the size text and the wire type disagree about what this is.
    const TPM_RATE_LIMIT_BODY: &str = "Request too large for claude-sonnet-4 in organization org-x on tokens per min (TPM): Limit 30000, Requested 51000.";

    #[test]
    fn stream_rate_limit_type_is_not_a_size_overflow() {
        // The Messages backend is Fuigo's Anthropic path and delivers its errors
        // as stream events, so this predicate -- not the `Api` status -- is what
        // the compaction loop reads. Classifying a TPM 429 as an overflow costs a
        // wasted full-context summarization call AND a permanent step down the
        // Verbatim -> VerbatimFitted -> Lossy ladder.
        for error_type in [
            "rate_limit_error",
            "rate_limit_exceeded",
            "too_many_requests",
            "429",
        ] {
            let err = SamplingError::StreamError {
                upstream: Default::default(),
                error_type: error_type.into(),
                message: TPM_RATE_LIMIT_BODY.into(),
                code: None,
            };
            assert!(
                !err.is_context_length_error(),
                "a {error_type} stream error must retry, not ladder",
            );
        }
    }

    #[test]
    fn stream_rate_limit_code_is_not_a_size_overflow() {
        let err = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "invalid_request_error".into(),
            message: TPM_RATE_LIMIT_BODY.into(),
            code: Some(ApiErrorCode::parse("rate_limit_error")),
        };
        assert!(!err.is_context_length_error());
    }

    #[test]
    fn a_size_coded_rate_limit_still_classifies_as_overflow() {
        // The carve-out must never outrank a structured size code: a server that
        // stamps both is telling us the request itself is too big.
        let err = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "rate_limit_error".into(),
            message: TPM_RATE_LIMIT_BODY.into(),
            code: Some(ApiErrorCode::parse("request_too_large")),
        };
        assert!(err.is_context_length_error());
    }

    #[test]
    fn a_genuine_stream_overflow_still_classifies() {
        // Regression guard for the carve-out: a real overflow carries no
        // rate-limit type and must keep reaching the input ladder.
        let err = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "invalid_request_error".into(),
            message: "prompt is too long: 300000 tokens > 200000 maximum".into(),
            code: None,
        };
        assert!(err.is_context_length_error());
    }

    #[test]
    fn rate_limit_error_codes_cover_numeric_and_slug_spellings() {
        for code in [
            "429",
            "rate_limit_error",
            "RATE_LIMIT_ERROR",
            "rate_limit_exceeded",
            "rate_limited",
            "too_many_requests",
        ] {
            assert!(is_rate_limit_error_code(code), "should match: {code}");
        }
        for code in [
            "413",
            "400",
            "request_too_large",
            "context_length_exceeded",
            "invalid_request_error",
            "overloaded_error",
        ] {
            assert!(!is_rate_limit_error_code(code), "should not match: {code}");
        }
    }

    /// The verbatim SSE frame an Anthropic-style backend sends for a
    /// tokens-per-minute 429: `event: error` with this `data:` payload.
    const ANTHROPIC_TPM_429_FRAME: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Request too large for claude-sonnet-4 in organization org-x on tokens per min (TPM): Limit 30000, Requested 51000."}}"#;

    #[test]
    fn an_anthropic_tpm_429_frame_is_retryable_not_an_overflow() {
        // The PRODUCTION path for a Messages-backend rate limit, end to end:
        // the raw SSE mapping in `Client::conversation_stream_messages` runs
        // `try_parse_stream_error` over every `data:` payload BEFORE trying to
        // deserialize a `MessageStreamEvent`, so this frame becomes an `Err`
        // item on the raw stream. `tee_errors` captures it and `drive_l2` hands
        // that exact value to the retry classifier and to
        // `classify_sampling_error` on the compaction loop's own Messages arm.
        // Nothing synthesizes a status in between, so this predicate is what
        // decides retry-vs-ladder.
        let err = try_parse_stream_error(ANTHROPIC_TPM_429_FRAME)
            .expect("an Anthropic error frame must parse as a stream error");
        assert!(
            matches!(&err, SamplingError::StreamError { error_type, .. } if error_type == "rate_limit_error"),
            "the wire type must reach the classifier: {err:?}",
        );
        assert!(
            !err.is_context_length_error(),
            "a TPM 429 must retry, not step the compaction input ladder: {err}",
        );
        assert!(err.is_retryable(), "a rate limit is retryable: {err}");
    }

    #[test]
    fn the_error_envelope_parser_claims_the_frame_before_the_event_type_can() {
        // Why the `MessageStreamEvent::Error` arm in `stream::messages` is not
        // the place to fix this: `messages::StreamError` requires `type` and
        // `message` as strings, and any payload satisfying that also satisfies
        // `ErrorResponse` (whose fields are optional), which
        // `try_parse_stream_error` tries first. The typed event arm is
        // therefore unreachable for every frame that could carry a rate limit.
        assert!(try_parse_stream_error(ANTHROPIC_TPM_429_FRAME).is_some());
        assert!(
            serde_json::from_str::<crate::messages::MessageStreamEvent>(ANTHROPIC_TPM_429_FRAME)
                .is_ok(),
            "the same frame also deserializes as the typed event; the parser above runs first",
        );
    }

    #[test]
    fn try_parse_stream_error_captures_code() {
        let data = r#"{"error":{"message":"bad image","type":"invalid_request_error","code":"invalid_image"}}"#;
        match try_parse_stream_error(data) {
            Some(SamplingError::StreamError { code, .. }) => {
                assert_eq!(code, Some(ApiErrorCode::InvalidImage));
            }
            other => panic!("expected StreamError, got {other:?}"),
        }
    }

    fn api_status_err(code: u16) -> SamplingError {
        SamplingError::Api {
            status: StatusCode::from_u16(code).unwrap(),
            message: status_user_message(StatusCode::from_u16(code).unwrap()),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        }
    }

    #[test]
    fn transient_5xx_is_retryable_but_origin_tls_is_not() {
        // Cloudflare edge pages (520-524, 530), upstream overload (529), and non-CF 5xx like 501/507; the rule is any 5xx, not a code list
        for code in [501u16, 507, 520, 521, 522, 523, 524, 529, 530] {
            assert!(
                api_status_err(code).is_retryable(),
                "{code} must be retried"
            );
        }
        // Origin TLS: a broken certificate never clears on its own.
        for code in [525u16, 526] {
            assert!(
                !api_status_err(code).is_retryable(),
                "origin-TLS {code} must not be retried"
            );
        }
    }
}

#[cfg(test)]
mod upstream_contract_tests {
    use super::*;

    #[test]
    fn direct_flux_state() {
        let body = br#"{"error":{"type":"rate_limit_exceeded","state":"free_cap_reached","message":"monthly allowance exhausted"}}"#;
        assert_eq!(parse_error_state(body).as_deref(), Some("free_cap_reached"));
        assert_eq!(
            parse_error_type(body).as_deref(),
            Some("rate_limit_exceeded")
        );
    }

    #[test]
    fn litellm_state_survives_prefix_double_encoding_and_message_cap() {
        let inner = serde_json::json!({"error":{"type":"rate_limit_exceeded","state":"free_cap_reached","message":"monthly allowance exhausted"}});
        for payload in [
            inner.to_string(),
            serde_json::to_string(&inner.to_string()).unwrap(),
        ] {
            let body = serde_json::json!({"error":{"message":format!("litellm.RateLimitError: model=\"flux-auto\": {}{} trailing proxy detail", "prefix ".repeat(50), payload),"code":"429"}}).to_string();
            assert!(body.len() > 280);
            assert!(!parse_error_bytes(body.as_bytes()).contains("free_cap_reached"));
            assert_eq!(
                parse_error_state(body.as_bytes()).as_deref(),
                Some("free_cap_reached")
            );
            assert_eq!(
                parse_error_type(body.as_bytes()).as_deref(),
                Some("rate_limit_exceeded")
            );
        }
    }

    #[test]
    fn flat_gateway_and_non_slug_state_are_ignored() {
        assert_eq!(parse_error_state(br#"{"code":"429","error":"busy"}"#), None);
        for state in [
            serde_json::json!("free cap reached"),
            serde_json::json!("x".repeat(65)),
            serde_json::json!("CAP"),
            serde_json::json!(""),
            serde_json::json!("secret\nvalue"),
            serde_json::json!(42),
            serde_json::json!({"state":"hold"}),
        ] {
            let body = serde_json::json!({"error":{"state":state,"message":"busy"}}).to_string();
            assert_eq!(parse_error_state(body.as_bytes()), None, "{body}");
        }
    }
}
