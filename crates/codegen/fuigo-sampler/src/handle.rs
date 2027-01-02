use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};

use fuigo_sampling_types::{ConversationRequest, ConversationResponse, SamplingError};

use crate::actor::request_task::CompletionResult;
use crate::commands::SamplerCommand;
use crate::config::SamplerConfig;
use crate::metrics::InferenceLatencyStats;
use crate::types::RequestId;

/// One doom-loop recovery action performed during a request.
pub struct DoomLoopRecoveryAttempt {
    pub triggers: Vec<String>,
    pub aborted_at_chunk: Option<u64>,
}

/// Awaited sampling result plus request-level detector metadata.
pub struct CollectedSamplingResult {
    /// Terminal response and metrics, or the rich sampling error.
    pub result: Result<(ConversationResponse, InferenceLatencyStats), SamplingError>,
    /// Whether a terminal event was successfully queued on the event rail.
    pub terminal_event_queued: bool,
    /// Deduplicated raw labels observed across every attempt in the request.
    pub doom_loop_signals: Vec<String>,
    /// Doom-loop recovery actions performed for this request.
    pub doom_loop_recovery_attempts: Vec<DoomLoopRecoveryAttempt>,
    /// Calls made for this request so far, resends and doom-loop resamples included.
    pub attempts: u32,
    /// A response header ruled out resending the same payload.
    pub provider_veto: bool,
    /// Usage and cost of every attempt; `unknown_liability` when one was sent, not refused, and ended without a usage report.
    pub accounting: fuigo_sampling_types::AttemptAccounting,
}

/// Cheaply-cloneable handle to the sampler actor.
///
/// Internally just an `mpsc::UnboundedSender<SamplerCommand>`.
/// All methods are non-blocking (fire-and-forget) except for the `*_async` queries which return a future awaiting an `oneshot::Receiver`.
#[derive(Clone)]
pub struct SamplerHandle {
    cmd_tx: mpsc::UnboundedSender<SamplerCommand>,
}

impl SamplerHandle {
    /// `pub(crate)` because only [`SamplerActor::spawn`](crate::actor::SamplerActor::spawn) produces one of these.
    pub(crate) fn new(cmd_tx: mpsc::UnboundedSender<SamplerCommand>) -> Self {
        Self { cmd_tx }
    }

    /// Create a no-op handle that discards all commands.
    ///
    /// Useful for tests and callers that need a `SamplerHandle` field before the actor is wired up.
    pub fn noop() -> Self {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        // Receiver is dropped immediately; sends will fail but every send-site uses `let _ = ...` so that is fine
        Self { cmd_tx }
    }

    /// Test seam: `notify` fires when the first command is submitted.
    #[cfg(any(test, feature = "test-support"))]
    pub fn notify_on_submit(notify: std::sync::Arc<tokio::sync::Notify>) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            if cmd_rx.recv().await.is_some() {
                notify.notify_one();
            }
            while cmd_rx.recv().await.is_some() {}
        });
        Self { cmd_tx }
    }

    /// Fire-and-forget: results arrive via the shared event channel.
    pub fn submit(&self, request_id: RequestId, request: ConversationRequest) {
        let _ = self.cmd_tx.send(SamplerCommand::Submit {
            request_id,
            step: crate::retry::StepSends::submission(request.prior_sends),
            request: Box::new(request),
            config: None,
            completion_tx: None,
            accounting: None,
        });
    }

    /// Submit a sampling request with an explicit per-request config override (e.g., a different model than the actor's default).
    pub fn submit_with_config(
        &self,
        request_id: RequestId,
        request: ConversationRequest,
        config: SamplerConfig,
    ) {
        let _ = self.cmd_tx.send(SamplerCommand::Submit {
            request_id,
            step: crate::retry::StepSends::submission(request.prior_sends),
            request: Box::new(request),
            config: Some(Box::new(config)),
            completion_tx: None,
            accounting: None,
        });
    }

    /// No-op if the request id is unknown (already finished or never submitted).
    pub fn cancel(&self, request_id: RequestId) {
        let _ = self.cmd_tx.send(SamplerCommand::Cancel { request_id });
    }

    /// Update the default sampling config (e.g., after model switch or auth refresh).
    /// The next request submitted without an override will use it.
    pub fn update_config(&self, config: SamplerConfig) {
        let _ = self.cmd_tx.send(SamplerCommand::UpdateConfig {
            config: Box::new(config),
        });
    }

    /// Query whether a request is still in flight.
    /// Returns `false` for unknown / finished / cancelled ids.
    pub async fn is_active(&self, request_id: RequestId) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = self.cmd_tx.send(SamplerCommand::IsActive {
            request_id,
            reply: reply_tx,
        });
        reply_rx.await.unwrap_or(false)
    }

    /// Query the number of in-flight requests.
    /// Returns 0 if the actor has been shut down.
    pub async fn active_count(&self) -> usize {
        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = self
            .cmd_tx
            .send(SamplerCommand::ActiveCount { reply: reply_tx });
        reply_rx.await.unwrap_or(0)
    }

    /// Submit a request and await its completion. Events still flow to the shared channel for live UI updates.
    /// This method also awaits the per-request completion oneshot so the caller gets a clean `Result` without filtering events.
    /// Sequential callers (compaction, summary, `/btw` side questions) use this.
    pub async fn submit_and_collect(
        &self,
        request_id: RequestId,
        request: ConversationRequest,
    ) -> CompletionResult {
        self.submit_and_collect_with_metadata(request_id, request)
            .await
            .result
    }

    /// Submit and also return detector labels observed on discarded attempts.
    pub async fn submit_and_collect_with_metadata(
        &self,
        request_id: RequestId,
        request: ConversationRequest,
    ) -> CollectedSamplingResult {
        self.submit_and_collect_with_accounting(request_id, request, None)
            .await
    }

    /// Shares the request's latest receipt even when the caller stops awaiting completion.
    pub async fn submit_and_collect_with_accounting(
        &self,
        request_id: RequestId,
        request: ConversationRequest,
        accounting: Option<Arc<Mutex<crate::AccountingLedger>>>,
    ) -> CollectedSamplingResult {
        let (completion_tx, completion_rx) = oneshot::channel();
        let step = crate::retry::StepSends::submission(request.prior_sends);
        // Cancel even a queued request without waiting for another actor command.
        let guard = step.cancel.clone().drop_guard();
        let _ = self.cmd_tx.send(SamplerCommand::Submit {
            request_id,
            step,
            request: Box::new(request),
            config: None,
            completion_tx: Some(completion_tx),
            accounting,
        });
        let result = completion_rx.await;
        let _ = guard.disarm();
        result.unwrap_or_else(|_| CollectedSamplingResult {
            result: Err(SamplingError::auth_unknown(
                "sampler actor dropped before completion",
            )),
            terminal_event_queued: false,
            doom_loop_signals: Vec::new(),
            doom_loop_recovery_attempts: Vec::new(),
            attempts: 0,
            provider_veto: false,
            accounting: Default::default(),
        })
    }
}
