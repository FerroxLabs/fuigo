//! Actor-based sampling layer for Ferrox Labs fuigo.
//!
//! This crate holds the HTTP streaming and retry logic extracted from `fuigo-shell`'s session actor.
//! It is built on the same actor pattern as `fuigo-hunk-tracker`.
//!
//! ## Layered API
//!
//! - **Layer 1**: [`client::SamplingClient`] returns raw chunk streams.
//! - **Layer 2**: [`stream`] transforms raw streams into [`SamplingEvent`]s.
//! - **Layer 3**: [`SamplerHandle`] manages concurrent requests with retry, cancellation, and event-based coordination via the actor.

#![allow(
    clippy::result_large_err,
    reason = "SamplingError inlines the upstream classification; boxing it touches every construction site and is a separate refactor"
)]

pub mod actor;
pub mod attribution;
pub mod client;
pub mod commands;
pub mod config;
pub mod doom_loop;
mod doom_loop_recovery;
pub mod events;
pub mod execution_budget;
pub mod handle;
pub mod metrics;
mod prewarm;
pub(crate) mod request_accounting;
pub mod retry;
pub mod sampling_log;
pub(crate) mod sent_credentials;
mod shared_http;
pub mod stream;
pub mod subscription;
pub mod types;

// Public re-exports: the API consumers see
pub use actor::SamplerActor;
pub use actor::request_task::{AccountingLedger, CompletionResult};
pub use attribution::{
    Auth401AttributionCallback, BearerFingerprint, SamplingConsumer, SharedAttributionCallback,
};
pub use client::{ApiBackend, SamplingClient, user_agent_string_for, with_retry_veto};
pub use config::{
    AuthScheme, BearerResolver, HeaderInjector, OriginClientInfo, RetryPolicy, SamplerConfig,
    SharedBearerResolver, SharedHeaderInjector,
};
pub use doom_loop::DoomLoopSignalCollector;
pub use events::{
    SamplingChannel, SamplingErrorInfo, SamplingErrorKind, SamplingEvent, StripReason,
};
pub use handle::{CollectedSamplingResult, DoomLoopRecoveryAttempt, SamplerHandle};
pub use metrics::{InferenceLatencyStats, compute_percentiles};
pub use prewarm::{PrewarmOutcome, PrewarmReport, prewarm_transport};
pub use request_accounting::{responses_usage, watch_liability};
pub use retry::{
    DEFAULT_MAX_RETRIES, EMPTY_RESPONSE_MAX_ATTEMPTS, EMPTY_RESPONSE_RETRY_BACKOFF,
    MAX_RETRY_BACKOFF, RATE_LIMIT_RETRY_DISABLED, RATE_LIMIT_RETRY_THRESHOLD, RetryDecision,
    classify_error, effective_max_retries, empty_response_announced_attempts,
    format_sampling_error, jitter_backoff, resolve_max_retries, retry_after_or_backoff,
    retry_backoff_with_jitter,
};
pub use sampling_log::AuthInfo;
pub use stream::{collect_response, stream_chat_completions, stream_messages, stream_responses};
pub use types::RequestId;
