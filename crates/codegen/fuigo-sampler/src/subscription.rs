//! Subscription-only request adaptation. Auth is resolved immediately before
//! dispatch and can never be substituted by the ordinary API-key transport.
use fuigo_extra_ca::subscription::{Recipient, SubscriptionClient};
use fuigo_sampling_types::{Result, SamplingError};
use futures_util::future::BoxFuture;
use reqwest::{Request, Response};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionKind {
    Chatgpt,
    Xai,
}
impl SubscriptionKind {
    pub fn base_url(self) -> &'static str {
        match self {
            Self::Chatgpt => "https://chatgpt.com/backend-api/codex",
            Self::Xai => "https://api.x.ai/v1",
        }
    }
    /// The subscription whose own inference endpoint `base_url` names (P192), or `None`.
    ///
    /// Only spellings of exactly [`Self::base_url`] qualify: `https`, that host (ASCII case
    /// is normalized by the URL parser), the default port, that path with any trailing
    /// slashes, and no credentials, query or fragment. Any other URL, including a lookalike
    /// host or another path on the same host, is not a subscription endpoint.
    pub fn for_endpoint(base_url: &str) -> Option<Self> {
        let url = reqwest::Url::parse(base_url.trim()).ok()?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let path = url.path();
        // Every trailing slash, as the request URL join does (`EndpointTemplate::new`).
        let path = path.trim_end_matches('/');
        [Self::Chatgpt, Self::Xai].into_iter().find(|kind| {
            reqwest::Url::parse(kind.base_url())
                .is_ok_and(|own| own.host_str() == url.host_str() && own.path() == path)
        })
    }
    fn recipient(self) -> Recipient {
        match self {
            Self::Chatgpt => Recipient::ChatGptInference,
            Self::Xai => Recipient::XaiInference,
        }
    }
    fn accepts(self, request: &Request) -> bool {
        request.method() == reqwest::Method::POST
            && ["responses", "chat/completions"]
                .into_iter()
                .filter(|path| self == Self::Xai || *path == "responses")
                .any(|path| request.url().as_str() == format!("{}/{path}", self.base_url()))
    }
}

pub struct SubscriptionBearer {
    token: String,
    account: String,
    expires_at: u64,
}
impl std::fmt::Debug for SubscriptionBearer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubscriptionBearer([REDACTED])")
    }
}
impl SubscriptionBearer {
    pub fn new(token: String, account: String, expires_at: u64) -> Self {
        Self {
            token,
            account,
            expires_at,
        }
    }
}
pub trait SubscriptionResolver: Send + Sync + std::fmt::Debug {
    fn resolve(&self) -> BoxFuture<'_, Result<SubscriptionBearer>>;
    #[cfg(test)]
    fn test_endpoint(&self) -> Option<String> {
        None
    }
}
pub type SharedSubscriptionResolver = Arc<dyn SubscriptionResolver>;

pub(crate) fn adapt_body(kind: SubscriptionKind, body: &mut serde_json::Value) -> Result<()> {
    if kind == SubscriptionKind::Xai {
        return Ok(());
    }
    let body = body
        .as_object_mut()
        .ok_or(SamplingError::InvalidConfiguration(
            "invalid subscription request body",
        ))?;
    // The Codex backend is stateless/streaming. Keep encrypted reasoning and call IDs
    // already round-tripped by Fuigo; remove only unsupported top-level parameters.
    body.retain(|key, _| {
        [
            "model",
            "input",
            "instructions",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "include",
            "text",
            "stream",
            "store",
        ]
        .contains(&key.as_str())
    });
    // The ChatGPT Codex backend rejects system-role input messages. Keep their
    // content/order as developer instructions instead of dropping the system prompt.
    if let Some(input) = body
        .get_mut("input")
        .and_then(serde_json::Value::as_array_mut)
    {
        for item in input {
            if item.get("role").and_then(serde_json::Value::as_str) == Some("system") {
                item["role"] = "developer".into();
            }
        }
    }
    body.insert("stream".into(), true.into());
    body.insert("store".into(), false.into());
    if !body.get("instructions").is_some_and(|v| v.is_string()) {
        body.insert(
            "instructions".into(),
            "You are Fuigo, a coding assistant.".into(),
        );
    }
    Ok(())
}

/// The one namespace Fuigo's own tools are sent in on the public API's ChatGPT plan route.
const PLAN_NAMESPACE: &str = "fuigo";

/// Turns a body [`adapt_body`] made for the Codex backend into the form `api.openai.com/v1/responses` takes with a
/// ChatGPT plan token: function and custom tools only inside a namespace, and past calls naming that namespace as the
/// provider returned them. Hosted tools (web search) stay where they are. Tool names do not change.
// shortcut: not wired to a provider yet, add when the plan sign-in lands
#[cfg_attr(not(test), allow(dead_code))]
fn group_tools_for_plan(body: &mut serde_json::Value) {
    let kind = |item: &serde_json::Value| {
        item.get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    if let Some(tools) = body
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
    {
        let (own, mut rest): (Vec<_>, Vec<_>) = std::mem::take(tools)
            .into_iter()
            .partition(|tool| matches!(kind(tool).as_str(), "function" | "custom"));
        if !own.is_empty() {
            rest.insert(
                0,
                serde_json::json!({
                    "type": "namespace",
                    "name": PLAN_NAMESPACE,
                    "description": "Fuigo's tools for working on the user's computer.",
                    "tools": own,
                }),
            );
        }
        *tools = rest;
    }
    if let Some(input) = body
        .get_mut("input")
        .and_then(serde_json::Value::as_array_mut)
    {
        for item in input {
            if matches!(kind(item).as_str(), "function_call" | "custom_tool_call") {
                item["namespace"] = PLAN_NAMESPACE.into();
            }
        }
    }
}

fn authorize_request(
    request: &mut Request,
    bearer: SubscriptionBearer,
    kind: SubscriptionKind,
) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if bearer.expires_at <= now || bearer.token.is_empty() || bearer.account.is_empty() {
        return Err(SamplingError::InvalidConfiguration(
            "subscription login required; credential expired or missing",
        ));
    }
    let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", bearer.token))
        .map_err(|_| SamplingError::InvalidConfiguration("invalid subscription credential"))?;
    auth.set_sensitive(true);
    // Rebuild the header set rather than forwarding Fuigo identity, correlation or auxiliary headers.
    *request.headers_mut() = reqwest::header::HeaderMap::new();
    request
        .headers_mut()
        .insert(reqwest::header::AUTHORIZATION, auth);
    request.headers_mut().insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    request.headers_mut().insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("text/event-stream"),
    );
    request.headers_mut().insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static("Fuigo/subscription"),
    );
    if kind == SubscriptionKind::Chatgpt {
        request.headers_mut().insert(
            "originator",
            reqwest::header::HeaderValue::from_static("fuigo"),
        );
        let account = reqwest::header::HeaderValue::from_str(&bearer.account).map_err(|_| {
            SamplingError::InvalidConfiguration("invalid subscription account metadata")
        })?;
        request.headers_mut().insert("chatgpt-account-id", account);
    }
    Ok(())
}

/// Bounds the wait for response headers; `None` leaves it unbounded (non-streaming calls).
pub(crate) async fn within<T>(
    limit: Option<std::time::Duration>,
    send: impl std::future::Future<Output = T>,
) -> Result<T> {
    let Some(limit) = limit else {
        return Ok(send.await);
    };
    tokio::time::timeout(limit, send)
        .await
        .map_err(|_| SamplingError::IdleTimeout {
            elapsed_secs: limit.as_secs(),
        })
}

pub(crate) async fn dispatch(
    kind: SubscriptionKind,
    resolver: Option<&SharedSubscriptionResolver>,
    gate: Option<&crate::config::SharedDispatchGate>,
    admitted: crate::request_accounting::Admitted,
    header_timeout: Option<std::time::Duration>,
    mut request: Request,
) -> Result<Response> {
    // Reject a changed recipient before reading/refreshing credentials.
    if !kind.accepts(&request) {
        return Err(SamplingError::InvalidConfiguration(
            "subscription endpoint or protocol mismatch",
        ));
    }
    let flux_routed = fuigo_sampling_types::refusal::is_flux_routed(request.url(), None);
    let bytes =
        request
            .body()
            .and_then(|b| b.as_bytes())
            .ok_or(SamplingError::InvalidConfiguration(
                "subscription requires a JSON request",
            ))?;
    let mut body: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| SamplingError::InvalidConfiguration("invalid subscription request JSON"))?;
    adapt_body(kind, &mut body)?;
    *request.body_mut() = Some(
        serde_json::to_vec(&body)
            .map_err(SamplingError::Serialization)?
            .into(),
    );
    let resolver = resolver.ok_or(SamplingError::InvalidConfiguration(
        "subscription auth must be reattached after loading config",
    ))?;
    let bearer = if let Some(remaining) = crate::request_accounting::remaining_time()? {
        tokio::time::timeout(remaining, resolver.resolve())
            .await
            .map_err(|_| {
                SamplingError::InvalidConfiguration(
                    "execution deadline exhausted during subscription authentication",
                )
            })??
    } else {
        resolver.resolve().await?
    };
    authorize_request(&mut request, bearer, kind)?;
    crate::sent_credentials::record_request(&request, &[]);
    crate::request_accounting::clamp_deadline(&mut request)?;
    let client = subscription_client(kind.recipient())?;
    #[cfg(test)]
    let local = resolver.test_endpoint();
    #[cfg(test)]
    if let Some(endpoint) = local {
        let url = reqwest::Url::parse(&endpoint).unwrap();
        assert!(matches!(url.host_str(), Some("127.0.0.1" | "[::1]")));
        *request.url_mut() = url;
        let client =
            fuigo_extra_ca::build_reqwest_client(|b| b.redirect(reqwest::redirect::Policy::none()))
                .unwrap();
        if let Some(gate) = gate {
            gate.wait_open().await;
            gate.check_open()?;
        }
        admitted.disarm();
        crate::request_accounting::dispatched();
        let response = within(
            header_timeout,
            fuigo_extra_ca::dispatch::execute(&client, request),
        )
        .await?
        .map_err(|error| crate::client::dispatch_error(error, header_timeout.is_some()))?;
        return classify(response, flux_routed).await;
    }
    // The resolver awaits above may have outlasted a park: re-check right before the send.
    if let Some(gate) = gate {
        gate.wait_open().await;
        gate.check_open()?;
    }
    admitted.disarm();
    crate::request_accounting::dispatched();
    // A transport failure is a retryable network error, as on the API-key path; a refused recipient stays fatal
    let sent = within(header_timeout, client.execute(request))
        .await
        .and_then(|sent| {
            sent.map_err(|error| crate::client::dispatch_error(error, header_timeout.is_some()))
        });
    if sent.is_err() {
        // The pooled connection may be the cause: the resend gets a fresh pool, as a client rebuild would give it
        forget_subscription_client(kind.recipient());
    }
    let response = sent?;
    match classify(response, flux_routed).await {
        Err(mut error) => {
            error.assert_boundary_classified();
            if gate.is_some_and(|g| g.on_refusal(&error))
                && !error.is_terminal_refusal()
                && let SamplingError::Api { should_retry, .. } = &mut error
            {
                *should_retry = Some(false);
            }
            Err(error)
        }
        ok => ok,
    }
}
/// Bytes of a non-2xx subscription error body read before the rest is discarded.
/// Same cap the token-exchange reader uses (`fuigo-shell` `auth::subscription::flow`).
/// Oversized bodies are TRUNCATED rather than rejected; a truncated envelope stops
/// parsing as JSON, so `user_facing_api_error_message` falls back to its status copy
/// instead of surfacing a half-read one.
const MAX_ERROR_BODY_BYTES: usize = 65_536;

/// A hung error-body read must not outlive the turn. The old code returned without
/// reading at all, so any wait here is new; whatever arrived by the deadline is used.
const ERROR_BODY_READ_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// The one fact the provider's own body can never carry, kept as an ADDITION to it.
const NO_API_KEY_FALLBACK_ADVICE: &str =
    "Check login, model access and subscription limits. No API-key fallback was attempted.";

/// Turn a subscription response into the same error envelope the API-key transport builds.
///
/// Before 1.0.21 this path hardcoded `should_retry: Some(false)`, which
/// [`SamplingError::is_retry_vetoed`] reads as "the server says the request content caused
/// this" — a shared veto that made every transient subscription 503 lose the turn, while an
/// API-key user on the identical status backed off and retried. The veto is now reserved for
/// what the header actually means, and retryability comes from the status, through the same
/// `is_retryable_api_status` every other caller uses: 429 and 5xx retry, 4xx does not, 401
/// stays fatal via `is_auth_error`.
///
/// Retrying here cannot double-charge. `classify` only ever sees a response HEAD: a non-2xx
/// status line is the provider refusing before any completion was produced, which is a
/// different thing from P14's ambiguous exchange (a read that failed *after* a 2xx, where the
/// reply may have been generated and lost). Nothing in this function can reach a 2xx body.
async fn classify(mut response: Response, flux_routed: bool) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    crate::request_accounting::not_charged();
    // Read the headers before the body: `chunk()` borrows the response mutably.
    let mut upstream_headers = crate::client::upstream_headers(response.headers());
    upstream_headers.flux_routed = flux_routed;
    let retry_after_secs = crate::client::extract_retry_after(status, response.headers());
    let should_retry = crate::client::extract_should_retry(response.headers());
    let model_metadata = crate::client::extract_model_metadata(response.headers());
    let (body, _) = read_bounded_error_body(&mut response).await;
    // Only structured JSON envelopes survive `user_facing_api_error_message`; HTML edge pages
    // and plain-text dumps become status copy, so a raw body can never reach a log or the user.
    let provider = fuigo_sampling_types::user_facing_api_error_message(status, &body);
    Err(SamplingError::Api {
        status,
        message: format!("{provider} {NO_API_KEY_FALLBACK_ADVICE}"),
        model_metadata,
        retry_after_secs,
        should_retry,
        error_code: fuigo_sampling_types::parse_error_code(&body),
        upstream_state: fuigo_sampling_types::error::parse_error_state(&body),
        upstream_type: fuigo_sampling_types::error::parse_error_type(&body),
        upstream_details: upstream_headers.with_body(status.as_u16(), &body),
    })
}

/// Bounded, best-effort read of an error body. A read that fails or times out partway yields
/// what arrived: the status already decided retryability, and a failed read of an error body
/// is not evidence the request was never delivered — the provider had already answered.
/// The flag is false when the read was cut by an error or the deadline rather than reaching the end or the cap.
pub(crate) async fn read_bounded_error_body(response: &mut Response) -> (Vec<u8>, bool) {
    let mut body = Vec::new();
    let complete = tokio::time::timeout(ERROR_BODY_READ_BUDGET, async {
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let room = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
                    if room == 0 {
                        return true;
                    }
                    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                }
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    (body, complete)
}

/// One pooled client per recipient, so later turns reuse the open TCP+TLS connection instead of a new handshake each.
static SUBSCRIPTION_CLIENTS: std::sync::Mutex<Vec<(Recipient, Arc<SubscriptionClient>)>> =
    std::sync::Mutex::new(Vec::new());

fn subscription_clients()
-> std::sync::MutexGuard<'static, Vec<(Recipient, Arc<SubscriptionClient>)>> {
    SUBSCRIPTION_CLIENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn forget_subscription_client(recipient: Recipient) {
    subscription_clients().retain(|(r, _)| *r != recipient);
}

fn subscription_client(recipient: Recipient) -> Result<Arc<SubscriptionClient>> {
    let mut clients = subscription_clients();
    if let Some((_, client)) = clients.iter().find(|(r, _)| *r == recipient) {
        return Ok(client.clone());
    }
    let client = Arc::new(SubscriptionClient::new(recipient).map_err(|_| {
        SamplingError::InvalidConfiguration("subscription HTTP client unavailable")
    })?);
    clients.push((recipient, client.clone()));
    Ok(client)
}

/// Reasoning siblings precede the assistant item carrying their emitting model.
/// Request-local filtering keeps visible messages/tool associations and leaves
/// persisted history intact, while preventing foreign opaque reasoning replay.
pub(crate) fn retain_reasoning_for_model(
    items: &mut Vec<fuigo_sampling_types::ConversationItem>,
    model: &str,
) {
    use fuigo_sampling_types::ConversationItem;
    let mut keep = vec![true; items.len()];
    let mut same_model = false;
    for (index, item) in items.iter().enumerate().rev() {
        match item {
            ConversationItem::Assistant(assistant) => {
                same_model = assistant.model_id.as_deref() == Some(model)
            }
            ConversationItem::Reasoning(_) => keep[index] = same_model,
            ConversationItem::User(_) | ConversationItem::System(_) => same_model = false,
            _ => {}
        }
    }
    let mut index = 0;
    items.retain(|_| {
        let retain = keep[index];
        index += 1;
        retain
    });
}

/// Codex may send full output only in item.done events and an empty terminal
/// output array. Preserve those items, including encrypted reasoning and call IDs.
#[derive(Default)]
pub(crate) struct CodexOutput {
    items: std::collections::BTreeMap<u32, fuigo_sampling_types::rs::OutputItem>,
}
impl CodexOutput {
    pub(crate) fn observe(&mut self, event: &mut fuigo_sampling_types::rs::ResponseStreamEvent) {
        use fuigo_sampling_types::rs::ResponseStreamEvent as Event;
        let response = match event {
            Event::ResponseOutputItemDone(done) => {
                self.items.insert(done.output_index, done.item.clone());
                return;
            }
            Event::ResponseCompleted(done) => &mut done.response,
            Event::ResponseIncomplete(done) => &mut done.response,
            Event::ResponseFailed(done) => &mut done.response,
            _ => return,
        };
        if response.output.is_empty() {
            response.output = std::mem::take(&mut self.items).into_values().collect();
        } else {
            self.items.clear(); // A populated terminal response remains authoritative.
        }
    }
}

#[cfg(test)]
mod tests;
