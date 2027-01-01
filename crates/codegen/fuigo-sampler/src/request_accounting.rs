//! Constant-space, local-only per-attempt receipts. Uses the existing sampling
//! log sink; no extra inference, prompt text, credentials, or background queue.
use fuigo_sampling_types::{
    ApiBackend, ConversationRequest, ConversationResponse, RequestPurpose, TokenUsage, Usage,
    messages::MessagesUsage,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

tokio::task_local! {
    static CALL_USAGE: RefCell<CallUsage>;
    static CURRENT: Arc<Mutex<Receipt>>;
    static ON_LIABILITY: Box<dyn Fn(bool) + Send + Sync>;
}

type RecordUsage = Box<dyn Fn(&str, Option<&TokenUsage>, Option<i64>, bool) + Send>;

struct CallUsage {
    backend: ApiBackend,
    model: String,
    usage: Option<TokenUsage>,
    cost: Option<i64>,
    complete: bool,
    record: RecordUsage,
    live: bool,
}

impl Drop for CallUsage {
    fn drop(&mut self) {
        if !self.live {
            (self.record)(&self.model, self.usage.as_ref(), self.cost, self.complete);
        }
    }
}

impl crate::SamplingClient {
    // Reports are cumulative, and a timeout can drop the future after the last report.
    pub async fn conversation_collect_with_usage(
        &self,
        request: ConversationRequest,
        idle_timeout: std::time::Duration,
        record: impl Fn(String, Option<TokenUsage>, Option<i64>, bool) + Send + 'static,
    ) -> fuigo_sampling_types::Result<ConversationResponse> {
        self.scope_usage(
            request.model.clone().unwrap_or_default(),
            false,
            move |model, usage, cost, complete| {
                if usage.is_some() || cost.is_some() {
                    record(model.to_owned(), usage.cloned(), cost, complete);
                }
            },
            self.conversation_collect_with_idle_timeout(request, idle_timeout),
        )
        .await
    }

    pub async fn scope_usage<F: std::future::Future>(
        &self,
        model: String,
        live: bool,
        record: impl Fn(&str, Option<&TokenUsage>, Option<i64>, bool) + Send + 'static,
        future: F,
    ) -> F::Output {
        let call = CallUsage {
            backend: self.api_backend(),
            model,
            usage: None,
            cost: None,
            complete: false,
            record: Box::new(record),
            live,
        };
        CALL_USAGE.scope(RefCell::new(call), future).await
    }
}

pub(crate) fn observed_wire_accounting() -> bool {
    CALL_USAGE
        .try_with(|call| {
            let call = call.borrow();
            call.usage.is_some() || call.cost.is_some()
        })
        .unwrap_or(false)
}

pub(crate) fn observe(
    model: Option<&str>,
    usage: Option<&TokenUsage>,
    cost: Option<i64>,
    complete: bool,
) {
    let _ = CALL_USAGE.try_with(|call| {
        let mut call = call.borrow_mut();
        if let Some(model) = model.filter(|model| !model.is_empty()) {
            model.clone_into(&mut call.model);
        }
        if let Some(usage) = usage {
            call.usage = Some(usage.clone());
            call.complete = complete;
        }
        call.cost = fuigo_sampling_types::reported_cost_ticks(cost).or(call.cost);
        if call.live {
            (call.record)(&call.model, call.usage.as_ref(), call.cost, call.complete);
        }
    });
}

pub(crate) fn observe_message_usage(
    event: &fuigo_sampling_types::messages::MessageStreamEvent,
    usage: &mut MessagesUsage,
) {
    use fuigo_sampling_types::messages::MessageStreamEvent;
    let (model, complete) = match event {
        MessageStreamEvent::MessageStart { message } => {
            *usage = message.usage.clone();
            (Some(message.model.as_str()), false)
        }
        MessageStreamEvent::MessageDelta {
            delta: message,
            usage: delta,
            ..
        } => {
            usage.input_tokens = delta.input_tokens.unwrap_or(usage.input_tokens);
            usage.cache_read_input_tokens = delta
                .cache_read_input_tokens
                .unwrap_or(usage.cache_read_input_tokens);
            usage.cache_creation_input_tokens = delta
                .cache_creation_input_tokens
                .unwrap_or(usage.cache_creation_input_tokens);
            usage.output_tokens = delta.output_tokens;
            (None, message.stop_reason.is_some())
        }
        _ => return,
    };
    let tokens = crate::stream::messages::message_usage(
        usage.input_tokens,
        usage.cache_read_input_tokens,
        usage.cache_creation_input_tokens,
        usage.output_tokens,
    );
    observe(model, Some(&tokens), None, complete);
}

pub fn responses_usage(usage: &serde_json::Value) -> Option<TokenUsage> {
    let tokens = |path: &str| u32::try_from(usage.pointer(path)?.as_u64()?).ok();
    let prompt_tokens = tokens("/input_tokens")?;
    let completion_tokens = tokens("/output_tokens")?;
    Some(TokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
        cached_prompt_tokens: tokens("/input_tokens_details/cached_tokens").unwrap_or_default(),
        reasoning_tokens: tokens("/output_tokens_details/reasoning_tokens").unwrap_or_default(),
        cache_creation_prompt_tokens: 0,
    })
}

pub(crate) fn observe_error_usage(body: &[u8]) {
    let Ok(backend) = CALL_USAGE.try_with(|call| call.borrow().backend.clone()) else {
        return;
    };
    let Ok(reply) = serde_json::from_slice::<serde_json::Value>(body) else {
        return;
    };
    let reply = reply.get("response").unwrap_or(&reply);
    let Some(usage) = reply.get("usage") else {
        return;
    };
    let tokens = match backend {
        ApiBackend::Responses => responses_usage(usage),
        ApiBackend::ChatCompletions => Usage::deserialize(usage).ok().map(TokenUsage::from),
        ApiBackend::Messages => MessagesUsage::deserialize(usage).ok().map(|u| {
            crate::stream::messages::message_usage(
                u.input_tokens,
                u.cache_read_input_tokens,
                u.cache_creation_input_tokens,
                u.output_tokens,
            )
        }),
    };
    let cost = usage["cost_in_usd_ticks"].as_i64();
    if tokens.is_some() || cost.is_some() {
        observe(reply["model"].as_str(), tokens.as_ref(), cost, true);
    }
}

/// Runs `call` and tells `on_change` whether its model request may be charged: `true` when the request is sent, `false`
/// when it turns out that it was refused (an HTTP error status) or never left (no connection). Not called for a call
/// that ends before it sends anything.
pub async fn watch_liability<F: std::future::Future>(
    on_change: impl Fn(bool) + Send + Sync + 'static,
    call: F,
) -> F::Output {
    ON_LIABILITY.scope(Box::new(on_change), call).await
}

/// The request sent last was refused, or never reached the provider: nothing to charge.
pub(crate) fn not_charged() {
    let _ = ON_LIABILITY.try_with(|on_change| on_change(false));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Completed,
    Failed,
    Cancelled,
    Denied,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Receipt {
    #[serde(skip)]
    execution_admission: Option<Arc<dyn fuigo_sampling_types::ExecutionAdmission>>,
    logical_call_id: String,
    attempt_id: String,
    attempt: u32,
    purpose: RequestPurpose,
    session_id: Option<String>,
    turn: Option<u64>,
    dispatched: bool,
    outcome: Option<Outcome>,
    usage: Option<TokenUsage>,
    usage_complete: bool,
    cost_usd_ticks: Option<i64>,
    #[serde(skip)]
    settled: bool,
}

/// Unknown/non-UUID identifiers are omitted rather than logging arbitrary input.
fn safe_id(id: Option<&str>) -> Option<String> {
    id.and_then(|id| uuid::Uuid::parse_str(id).ok())
        .map(|id| id.to_string())
}

pub(crate) struct Attempt {
    state: Arc<Mutex<Receipt>>,
}

impl Attempt {
    pub(crate) fn new(request: &ConversationRequest, logical_id: &str, attempt: u32) -> Self {
        Self {
            state: Arc::new(Mutex::new(Receipt {
                execution_admission: request.execution_admission.clone(),
                logical_call_id: safe_id(Some(logical_id))
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                attempt_id: uuid::Uuid::new_v4().to_string(),
                attempt,
                purpose: request.purpose,
                session_id: safe_id(request.x_fuigo_session_id.as_deref()),
                turn: request
                    .x_fuigo_turn_idx
                    .as_deref()
                    .and_then(|s| s.parse().ok()),
                dispatched: false,
                outcome: None,
                usage: None,
                usage_complete: false,
                cost_usd_ticks: None,
                settled: false,
            })),
        }
    }

    pub(crate) async fn scope<F: std::future::Future>(&self, future: F) -> F::Output {
        CURRENT.scope(Arc::clone(&self.state), future).await
    }

    /// Settle only a definitive provider completion. A failure to persist keeps
    /// the debit conservative and is surfaced separately from provider usage.
    pub(crate) async fn settle_execution(&self) -> Result<(), String> {
        let (admission, id, dispatched, usage) = self.execution_settlement();
        if dispatched && let Some(admission) = admission {
            admission.settle(id, usage).await?;
        }
        Ok(())
    }

    /// Settle an attempt its own resend takes over. The retry continues the same
    /// logical call, so the attempt is finished work: leaving it unresolved makes an
    /// execution that recovered on the retry report a partial terminal receipt, and
    /// the turn then fails with `-32603` even though the model answered.
    pub(crate) async fn supersede_execution(&self) -> Result<(), String> {
        let (admission, id, dispatched, usage) = self.execution_settlement();
        if dispatched && let Some(admission) = admission {
            admission.supersede(id, usage).await?;
        }
        Ok(())
    }

    /// Mark an attempt no resend of this request takes over. It stays unresolved work
    /// unless the caller resubmits the same logical call (the shell's transient, auth
    /// and rate-limit resubmits), which supersedes it then.
    pub(crate) async fn abandon_execution(&self) -> Result<(), String> {
        let (admission, id, dispatched, _) = self.execution_settlement();
        if dispatched && let Some(admission) = admission {
            admission.abandon(id).await?;
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn execution_settlement(
        &self,
    ) -> (
        Option<Arc<dyn fuigo_sampling_types::ExecutionAdmission>>,
        String,
        bool,
        Option<TokenUsage>,
    ) {
        let receipt = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            receipt.execution_admission.clone(),
            receipt.attempt_id.clone(),
            receipt.dispatched,
            receipt.usage.clone(),
        )
    }

    pub(crate) fn finish(&self, outcome: Outcome, usage: Option<TokenUsage>, cost: Option<i64>) {
        let mut receipt = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if receipt.settled {
            return;
        }
        receipt.settled = true;
        receipt.outcome = Some(if !receipt.dispatched && outcome == Outcome::Failed {
            Outcome::Denied
        } else {
            outcome
        });
        receipt.usage_complete = outcome == Outcome::Completed && usage.is_some();
        receipt.usage = usage;
        receipt.cost_usd_ticks = cost;
        if tracing::enabled!(target: crate::sampling_log::TARGET, tracing::Level::INFO) {
            match serde_json::to_string(&*receipt) {
                Ok(json) => tracing::info!(target: crate::sampling_log::TARGET,
                    event = "request_attempt_receipt", receipt = %json),
                Err(_) => tracing::warn!(target: crate::sampling_log::TARGET,
                    event = "request_attempt_receipt_unavailable"),
            }
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.finish(Outcome::Cancelled, None, None);
    }
}

/// Called only after admission succeeds, immediately before the transport dispatch.
/// This counts transport attempts, not proof of provider receipt or invoice liability.
pub(crate) fn dispatched() {
    let _ = CURRENT.try_with(|state| {
        state.lock().unwrap_or_else(|e| e.into_inner()).dispatched = true;
    });
    let _ = ON_LIABILITY.try_with(|on_change| on_change(true));
}

pub(crate) fn is_scoped() -> bool {
    CURRENT.try_with(|_| ()).is_ok()
}

pub(crate) fn current_policy() -> (RequestPurpose, Option<String>) {
    CURRENT
        .try_with(|state| {
            let receipt = state.lock().unwrap_or_else(|e| e.into_inner());
            (
                receipt.purpose,
                receipt
                    .execution_admission
                    .as_ref()
                    .map(|a| a.scope_id().to_owned()),
            )
        })
        .unwrap_or((RequestPurpose::Unknown, None))
}

/// An admitted, not yet dispatched attempt. Dropping it without `dispatch` (the request was cancelled between
/// admission and the send) gives the call slot back; the refund runs on a spawned task.
pub(crate) struct Admitted {
    armed: Option<(
        Arc<dyn fuigo_sampling_types::ExecutionAdmission>,
        RequestPurpose,
        String,
    )>,
}

impl Admitted {
    pub(crate) fn dispatch(mut self) -> fuigo_sampling_types::Result<()> {
        crate::retry::StepSends::charge(current_policy().0)?;
        self.armed = None;
        dispatched();
        Ok(())
    }
}

impl Drop for Admitted {
    fn drop(&mut self) {
        if let Some((admission, purpose, id)) = self.armed.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = admission.refund(purpose, id).await;
            });
        }
    }
}

pub(crate) async fn admit_current() -> Result<Admitted, String> {
    let admission = CURRENT
        .try_with(|state| {
            let receipt = state.lock().unwrap_or_else(|e| e.into_inner());
            receipt
                .execution_admission
                .clone()
                .map(|admission| (admission, receipt.purpose, receipt.attempt_id.clone()))
        })
        .ok()
        .flatten();
    if let Some((admission, purpose, id)) = admission {
        admission.admit(purpose, id.clone()).await?;
        return Ok(Admitted {
            armed: Some((admission, purpose, id)),
        });
    }
    Ok(Admitted { armed: None })
}

pub(crate) fn remaining_time() -> fuigo_sampling_types::Result<Option<std::time::Duration>> {
    let scoped = CURRENT
        .try_with(|state| {
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .execution_admission
                .clone()
        })
        .ok()
        .flatten()
        .and_then(|scope| scope.remaining_time());
    let process = crate::execution_budget::process_budget()
        .map_err(fuigo_sampling_types::SamplingError::InvalidConfiguration)?
        .and_then(|budget| budget.remaining());
    Ok(match (scoped, process) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    })
}

/// Clamp immediately before transport, including after subscription refresh.
pub(crate) fn clamp_deadline(request: &mut reqwest::Request) -> fuigo_sampling_types::Result<()> {
    if let Some(remaining) = remaining_time()? {
        if remaining.is_zero() {
            return Err(fuigo_sampling_types::SamplingError::InvalidConfiguration(
                "execution deadline exhausted before transport",
            ));
        }
        let timeout = request
            .timeout()
            .copied()
            .map_or(remaining, |existing| existing.min(remaining));
        *request.timeout_mut() = Some(timeout);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct FixedRemaining(std::time::Duration);
    impl fuigo_sampling_types::ExecutionAdmission for FixedRemaining {
        fn scope_id(&self) -> &str {
            "deadline-test"
        }
        fn remaining_time(&self) -> Option<std::time::Duration> {
            Some(self.0)
        }
        fn admit(&self, _: RequestPurpose, _: String) -> fuigo_sampling_types::AdmissionFuture<'_> {
            Box::pin(async { Ok(()) })
        }
        fn settle(
            &self,
            _: String,
            _: Option<TokenUsage>,
        ) -> fuigo_sampling_types::AdmissionFuture<'_> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn durable_deadline_clamps_transport_without_renewing_existing_timeout() {
        use std::time::Duration;
        for (remaining, timeout, expected) in [
            (
                Duration::from_secs(2),
                Duration::from_secs(30),
                Duration::from_secs(2),
            ),
            (
                Duration::from_secs(30),
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
        ] {
            let mut input = ConversationRequest::new();
            input.execution_admission = Some(Arc::new(FixedRemaining(remaining)));
            let attempt = Attempt::new(&input, &uuid::Uuid::new_v4().to_string(), 1);
            attempt
                .scope(async {
                    let mut request = reqwest::Request::new(
                        reqwest::Method::POST,
                        "https://example.test".parse().unwrap(),
                    );
                    *request.timeout_mut() = Some(timeout);
                    clamp_deadline(&mut request).unwrap();
                    assert_eq!(request.timeout().copied(), Some(expected));
                })
                .await;
        }
        let mut input = ConversationRequest::new();
        input.execution_admission = Some(Arc::new(FixedRemaining(Duration::ZERO)));
        Attempt::new(&input, &uuid::Uuid::new_v4().to_string(), 1)
            .scope(async {
                let mut request = reqwest::Request::new(
                    reqwest::Method::POST,
                    "https://example.test".parse().unwrap(),
                );
                assert!(clamp_deadline(&mut request).is_err());
            })
            .await;
    }

    #[derive(Debug)]
    struct RejectAdmission;

    impl fuigo_sampling_types::ExecutionAdmission for RejectAdmission {
        fn scope_id(&self) -> &str {
            "test-scope"
        }
        fn admit(&self, _: RequestPurpose, _: String) -> fuigo_sampling_types::AdmissionFuture<'_> {
            Box::pin(async { Err("not durable".into()) })
        }
        fn settle(
            &self,
            _: String,
            _: Option<TokenUsage>,
        ) -> fuigo_sampling_types::AdmissionFuture<'_> {
            Box::pin(async { panic!("denied request must not settle") })
        }
    }

    #[tokio::test]
    async fn rejected_durable_admission_never_reaches_transport() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = crate::SamplingClient::new(crate::SamplerConfig {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            model: "local-test".into(),
            ..Default::default()
        })
        .unwrap();
        let mut request =
            ConversationRequest::from_items(vec![fuigo_sampling_types::ConversationItem::user(
                "test",
            )]);
        request.execution_admission = Some(Arc::new(RejectAdmission));
        assert!(matches!(
            client.conversation_collect(request).await,
            Err(fuigo_sampling_types::SamplingError::InvalidConfiguration(_))
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn purposes_outcomes_and_denied_admissions_are_separate() {
        let id = uuid::Uuid::new_v4().to_string();
        let title = Attempt::new(
            &ConversationRequest::new().with_purpose(RequestPurpose::Title),
            &id,
            1,
        );
        title
            .scope(async {
                dispatched();
            })
            .await;
        title.finish(Outcome::Failed, None, None);
        title.finish(Outcome::Completed, Some(TokenUsage::default()), Some(1));
        let r = title.state.lock().unwrap().clone();
        assert!(r.dispatched);
        assert_eq!(r.purpose, RequestPurpose::Title);
        assert_eq!(r.outcome, Some(Outcome::Failed));
        assert!(!r.usage_complete);
        let denied = Attempt::new(&ConversationRequest::new(), &id, 2);
        denied.finish(Outcome::Failed, None, None);
        let r = denied.state.lock().unwrap();
        assert!(!r.dispatched);
        assert_eq!(r.outcome, Some(Outcome::Denied));
    }

    #[tokio::test]
    async fn retry_identity_and_cancelled_liability_are_retained() {
        let id = uuid::Uuid::new_v4().to_string();
        let request = ConversationRequest::new().with_purpose(RequestPurpose::Work);
        let first = Attempt::new(&request, &id, 1);
        let second = Attempt::new(&request, &id, 2);
        assert_eq!(
            first.state.lock().unwrap().logical_call_id,
            second.state.lock().unwrap().logical_call_id
        );
        assert_ne!(
            first.state.lock().unwrap().attempt_id,
            second.state.lock().unwrap().attempt_id
        );
        let state = Arc::clone(&second.state);
        second
            .scope(async {
                dispatched();
            })
            .await;
        drop(second);
        assert_eq!(state.lock().unwrap().outcome, Some(Outcome::Cancelled));
        assert!(!state.lock().unwrap().usage_complete);
    }

    #[tokio::test]
    async fn scopes_do_not_mix_and_identifiers_cannot_log_secrets() {
        let mut request = ConversationRequest::new();
        request.x_fuigo_session_id = Some("sk\x2dsecret-must-not-appear".into());
        request.x_fuigo_turn_idx = Some("secret".into());
        let a = Attempt::new(&request, "also-secret", 1);
        let b = Attempt::new(&ConversationRequest::new(), "", 1);
        a.scope(async {
            b.scope(async {
                dispatched();
            })
            .await;
        })
        .await;
        assert!(!a.state.lock().unwrap().dispatched);
        assert!(b.state.lock().unwrap().dispatched);
        assert!(
            !serde_json::to_string(&*a.state.lock().unwrap())
                .unwrap()
                .contains("secret")
        );
    }
}
