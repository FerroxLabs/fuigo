use super::types::WebSearchConfig;
use crate::attribution::{SharedAttributionCallback, ToolConsumer};
use crate::types::SharedApiKeyProvider;
use crate::types::api_key_provider::{CredentialPurpose, CredentialRequest};
use async_openai::types::responses as rs;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
/// The owning session's veto over model requests, consulted immediately before
/// the web search request leaves the process. `fuigo-tools` cannot depend on
/// the sampling crate, so the host adapts its dispatch gate to this trait.
pub trait ModelDispatchGate: Send + Sync {
    /// `Err(reason)` when no further model request may be dispatched.
    fn check_open(&self) -> Result<(), String>;
}

/// Shared handle to a session's dispatch veto.
pub type SharedModelDispatchGate = std::sync::Arc<dyn ModelDispatchGate>;

type UsageRecorder = std::sync::Arc<dyn Fn(&str, &serde_json::Value) + Send + Sync>;

/// A minimal, purpose-built HTTP client for calling the Responses API
/// with web search capability.
#[derive(Clone)]
pub struct WebSearchClient {
    http: reqwest::Client,
    base_url: String,
    model: String,
    /// Authoritative domain allowlist from `[toolset.web_search] allowed_domains`.
    /// When set it governs the search and the model's per-call `allowed_domains`
    /// is ignored (see [`Self::resolve_filters`]). Mutually exclusive with
    /// `default_excluded_domains`.
    default_allowed_domains: Option<Vec<String>>,
    /// Authoritative domain blocklist from `[toolset.web_search] excluded_domains`.
    /// The model cannot un-set it by naming a blocked domain in its own
    /// `allowed_domains`. Mutually exclusive with `default_allowed_domains`.
    default_excluded_domains: Option<Vec<String>>,
    api_key_provider: Option<SharedApiKeyProvider>,
    configured_api_key: Option<String>,
    /// Optional 401-attribution hook. Callers can wire this so a 401
    /// from the Responses API emits an `auth_401_attribution` event
    /// with `consumer == "WebSearch"`.
    attribution_callback: Option<SharedAttributionCallback>,
    /// The session's veto; `None` for callers outside a session.
    dispatch_gate: Option<SharedModelDispatchGate>,
    usage_recorder: Option<UsageRecorder>,
}
impl WebSearchClient {
    /// Create a new web search client from `WebSearchConfig::Enabled`.
    ///
    /// Returns `Err` if the config is `Disabled` or if header values are invalid.
    pub fn new(
        config: &WebSearchConfig,
        api_key_provider: Option<SharedApiKeyProvider>,
    ) -> Result<Self, fuigo_tool_runtime::ToolError> {
        let WebSearchConfig::Enabled {
            api_key,
            base_url,
            model,
            extra_headers,
            alpha_test_key,
            allowed_domains,
            excluded_domains,
        } = config
        else {
            return Err(fuigo_tool_runtime::ToolError::execution(
                fuigo_tool_protocol::ToolId::new("web_search").expect("valid"),
                "Cannot create WebSearchClient from disabled config".to_string(),
            ));
        };
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let configured_api_key = (!api_key.trim().is_empty()).then(|| api_key.trim().to_owned());
        for (key, value) in extra_headers {
            let header_name = HeaderName::from_bytes(key.as_bytes()).map_err(|e| {
                fuigo_tool_runtime::ToolError::execution(
                    fuigo_tool_protocol::ToolId::new("web_search").expect("valid"),
                    format!("Invalid header name '{key}': {e}"),
                )
            })?;
            let header_value = HeaderValue::from_str(value).map_err(|e| {
                fuigo_tool_runtime::ToolError::execution(
                    fuigo_tool_protocol::ToolId::new("web_search").expect("valid"),
                    format!("Invalid header value for '{key}': {e}"),
                )
            })?;
            if api_key_provider.is_none() || header_name != AUTHORIZATION {
                headers.insert(header_name, header_value);
            }
        }
        let _ = alpha_test_key;
        let key = crate::util::shared_http::cache_key("web_search", &headers);
        let http = crate::util::shared_http::cached_client(key, || {
            fuigo_extra_ca::build_reqwest_client(|builder| {
                builder
                    .default_headers(headers.clone())
                    // A search that never connects must not hold the turn. The total bound is wide: nothing arrives
                    // until the model has finished searching and writing, which a reasoning model can take minutes on.
                    .connect_timeout(std::time::Duration::from_secs(10))
                    .timeout(std::time::Duration::from_secs(300))
            })
        })
        .map_err(|e| {
            fuigo_tool_runtime::ToolError::execution(
                fuigo_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Failed to build HTTP client: {e}"),
            )
        })?;
        Ok(Self {
            http,
            base_url: base_url.clone(),
            model: model.clone(),
            default_allowed_domains: allowed_domains.clone(),
            default_excluded_domains: excluded_domains.clone(),
            api_key_provider,
            configured_api_key,
            attribution_callback: None,
            dispatch_gate: None,
            usage_recorder: None,
        })
    }
    /// Resolve the effective domain filters for a request.
    ///
    /// A configured `[toolset.web_search]` policy is **authoritative**: when the
    /// user sets `allowed_domains` or `excluded_domains`, it governs and the
    /// model's per-call `allowed_domains` is ignored. This is required for
    /// `excluded_domains` to be a real block. Otherwise the model could bypass
    /// the user's blocklist simply by naming the blocked domain in its own
    /// `allowed_domains`. Only when no config policy is set does the model's
    /// per-call allowlist apply. The two lists are mutually exclusive, so at
    /// most one of the returned options is `Some`.
    ///
    /// The config source guarantees at most one list is set (the resolver drops
    /// one, and deserialize rejects both), but should both ever be present the
    /// allowlist wins, matching the resolver's tiebreak so the two paths agree.
    fn resolve_filters(
        &self,
        model_allowed: Option<Vec<String>>,
    ) -> (Option<Vec<String>>, Option<Vec<String>>) {
        if let Some(allowed) = self
            .default_allowed_domains
            .clone()
            .filter(|d| !d.is_empty())
        {
            return (Some(allowed), None);
        }
        if let Some(excluded) = self
            .default_excluded_domains
            .clone()
            .filter(|d| !d.is_empty())
        {
            return (None, Some(excluded));
        }
        (model_allowed.filter(|d| !d.is_empty()), None)
    }
    /// Build the serialized `/responses` request body for a single web search.
    ///
    /// async_openai's `WebSearchToolFilters` models only `allowed_domains`, so
    /// `excluded_domains` is injected into the tool's `filters` after
    /// serialization (the backend Responses API accepts it). The request always
    /// carries exactly one tool (`web_search`) at index 0.
    fn build_request_json(
        &self,
        query: &str,
        allowed_domains: Option<Vec<String>>,
        excluded_domains: Option<Vec<String>>,
    ) -> Result<serde_json::Value, fuigo_tool_runtime::ToolError> {
        let err = |msg: String| {
            fuigo_tool_runtime::ToolError::execution(
                fuigo_tool_protocol::ToolId::new("web_search").expect("valid"),
                msg,
            )
        };
        let web_search = rs::WebSearchToolArgs::default()
            .filters(rs::WebSearchToolFilters { allowed_domains })
            .build()
            .map_err(|e| err(format!("Failed to build web search tool: {e}")))?;
        let request = rs::CreateResponseArgs::default()
            .model(self.model.clone())
            .input(query.to_string())
            .tools(vec![rs::Tool::WebSearch(web_search)])
            .store(false)
            .temperature(0.1)
            .top_p(0.95)
            .max_output_tokens(8192u32)
            .build()
            .map_err(|e| err(format!("Failed to build request: {e}")))?;
        let mut body = serde_json::to_value(&request)
            .map_err(|e| err(format!("Failed to serialize request: {e}")))?;
        if let Some(excluded) = excluded_domains.filter(|d| !d.is_empty()) {
            let tool = body
                .get_mut("tools")
                .and_then(|t| t.as_array_mut())
                .and_then(|arr| arr.first_mut())
                .and_then(|t| t.as_object_mut());
            if let Some(tool) = tool {
                let filters = tool
                    .entry("filters")
                    .or_insert_with(|| serde_json::json!({}));
                filters["excluded_domains"] = serde_json::json!(excluded);
            }
        }
        // FluxRouter only: opt out of its exact-match response cache (see `fuigo_extra_ca::fluxrouter`).
        // Strict providers reject the unknown field with a 400.
        if fuigo_extra_ca::fluxrouter::is_fluxrouter_url(&self.base_url) {
            body["cache"] = serde_json::json!({"no-cache": true, "no-store": true});
        }
        Ok(body)
    }
    /// Wire a 401-attribution callback into this client. Idempotent;
    /// safe to call before or after the first request.
    pub fn with_attribution_callback(
        mut self,
        callback: Option<SharedAttributionCallback>,
    ) -> Self {
        self.attribution_callback = callback;
        self
    }
    /// Wire the owning session's dispatch veto into this client.
    pub fn with_dispatch_gate(mut self, gate: Option<SharedModelDispatchGate>) -> Self {
        self.dispatch_gate = gate;
        self
    }
    pub fn set_usage_recorder(&mut self, recorder: UsageRecorder) {
        self.usage_recorder = Some(recorder);
    }
    // Even an error or an unusable search result can carry a provider bill.
    fn read_reply(&self, bytes: &[u8]) -> Result<serde_json::Value, serde_json::Error> {
        let reply: serde_json::Value = serde_json::from_slice(bytes)?;
        if let Some(record) = &self.usage_recorder
            && let Some(usage) = reply.get("usage")
        {
            let model = reply["model"]
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or(&self.model);
            record(model, usage);
        }
        Ok(reply)
    }
    /// Called immediately before the request is sent, after the credential await.
    fn check_open_before_send(&self) -> Result<(), fuigo_tool_runtime::ToolError> {
        match &self.dispatch_gate {
            Some(gate) => gate.check_open().map_err(|reason| {
                fuigo_tool_runtime::ToolError::execution(
                    fuigo_tool_protocol::ToolId::new("web_search").expect("valid"),
                    format!("Web search request was not sent: {reason}"),
                )
            }),
            None => Ok(()),
        }
    }
    async fn current_bearer(&self, recipient: &str) -> Option<String> {
        crate::types::api_key_provider::resolve_bearer(
            self.api_key_provider.as_ref(),
            CredentialRequest {
                purpose: CredentialPurpose::WebSearch,
                recipient,
                model: Some(&self.model),
            },
            self.configured_api_key.as_deref(),
        )
        .await
    }
    fn record_401_attribution(&self, sent_bearer: Option<&str>) {
        crate::attribution::emit_401(
            self.attribution_callback.as_ref(),
            ToolConsumer::WebSearch,
            sent_bearer,
        );
    }
    /// One search on the wire: at most [`MAX_CONCURRENT_SEARCHES`] at once in this process, the rest wait their turn;
    /// a busy host (429/503) is asked again after its `retry-after` (or a short backoff), at most
    /// [`MAX_BUSY_RETRIES`] more times, and the wait does not hold a slot.
    async fn fetch(
        &self,
        query: &str,
        allowed_domains: Option<Vec<String>>,
    ) -> Result<rs::Response, fuigo_tool_runtime::ToolError> {
        let (allowed, excluded) = self.resolve_filters(allowed_domains);
        let request = self.build_request_json(query, allowed, excluded)?;
        let url = format!("{}/responses", self.base_url.trim_end_matches('/'));
        let exec_err = |msg: String| {
            fuigo_tool_runtime::ToolError::execution(
                fuigo_tool_protocol::ToolId::new("web_search").expect("valid"),
                msg,
            )
        };
        let mut retries = 0;
        loop {
            let pause = {
                let _slot = SEARCH_SLOTS
                    .acquire()
                    .await
                    .expect("the gate is never closed");
                let sent_bearer = self.current_bearer(&url).await.ok_or_else(|| {
                    fuigo_tool_runtime::ToolError::unauthorized(
                        "No credential is available for the configured web search endpoint",
                    )
                })?;
                self.check_open_before_send()?;
                let req = self
                    .http
                    .post(&url)
                    .json(&request)
                    .header(AUTHORIZATION, format!("Bearer {sent_bearer}"));
                let response = fuigo_extra_ca::dispatch::send(req)
                    .await
                    .map_err(|e| exec_err(format!("HTTP request failed: {e}")))?;
                let status = response.status();
                if status.is_success() {
                    let bytes = response
                        .bytes()
                        .await
                        .map_err(|e| exec_err(format!("Failed to read response body: {e}")))?;
                    return self
                        .read_reply(&bytes)
                        .and_then(parse_response)
                        .map_err(|e| exec_err(format!("Failed to parse response: {e}")));
                }
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    self.record_401_attribution(Some(&sent_bearer));
                }
                let busy = matches!(status.as_u16(), 429 | 503) && retries < MAX_BUSY_RETRIES;
                let wait = busy.then(|| busy_wait(response.headers(), retries));
                let body = response
                    .text()
                    .await
                    .unwrap_or_else(|_| "Failed to read error body".to_string());
                let _ = self.read_reply(body.as_bytes());
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    return Err(fuigo_tool_runtime::ToolError::unauthorized(format!(
                        "Responses API returned 401 Unauthorized: {body}"
                    ))
                    .with_details(serde_json::json!({
                        "tool_id": "web_search",
                        "status": 401,
                    })));
                }
                match wait {
                    Some(wait) => wait,
                    None => {
                        return Err(exec_err(format!("Responses API returned {status}: {body}")));
                    }
                }
            };
            retries += 1;
            tokio::time::sleep(pause).await;
        }
    }
    /// Perform a web search query using the Responses API.
    ///
    /// Returns `(content, citations)` where content is the assistant's text
    /// and citations are unique URLs found in the response annotations.
    pub async fn search(
        &self,
        query: &str,
        allowed_domains: Option<Vec<String>>,
    ) -> Result<(String, Vec<String>), fuigo_tool_runtime::ToolError> {
        let response_obj = self.fetch(query, allowed_domains).await?;
        let content = content_of(&response_obj);
        let citations = extract_citations(&response_obj);
        Ok((content, citations))
    }
    /// Same as [`Self::search`] but also extracts per-citation titles when
    /// the Responses API surfaces them. Returns `(content, citations_with_titles)`
    /// where each citation is `(title, url)`. Empty `title` strings indicate
    /// the upstream didn't supply one for that URL.
    ///
    /// Used by the cursor-compat `WebSearch` adapter to render a
    /// `Links:\n1. [title](url)` list instead of the LLM synthesis text.
    pub async fn search_with_titles(
        &self,
        query: &str,
        allowed_domains: Option<Vec<String>>,
    ) -> Result<(String, Vec<(String, String)>), fuigo_tool_runtime::ToolError> {
        let response_obj = self.fetch(query, allowed_domains).await?;
        let content = content_of(&response_obj);
        let pairs = extract_citation_pairs(&response_obj);
        Ok((content, pairs))
    }
}
/// How many searches may be on the wire at once in this process.
const MAX_CONCURRENT_SEARCHES: usize = 3;
static SEARCH_SLOTS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_SEARCHES);
/// How many times a busy host (429/503) is asked again.
const MAX_BUSY_RETRIES: u32 = 3;
/// The longest a single wait before asking again may be, whatever `retry-after` says.
const MAX_BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// `retry-after` in seconds when the host gave it, else 1 s, 2 s, 4 s; never more than [`MAX_BUSY_WAIT`].
fn busy_wait(headers: &reqwest::header::HeaderMap, retries: u32) -> std::time::Duration {
    let seconds = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1 << retries);
    std::time::Duration::from_secs(seconds).min(MAX_BUSY_WAIT)
}
/// Parse a reply. A search entry some hosts send without an `action` gets an empty search one, which the typed
/// response requires; nothing else about the entry changes.
fn parse_response(mut value: serde_json::Value) -> Result<rs::Response, serde_json::Error> {
    if let Some(output) = value.get_mut("output").and_then(|o| o.as_array_mut()) {
        for item in output {
            if item.get("type").and_then(|t| t.as_str()) == Some("web_search_call")
                && let Some(call) = item.as_object_mut()
            {
                call.entry("action")
                    .or_insert_with(|| serde_json::json!({"type": "search", "query": ""}));
            }
        }
    }
    serde_json::from_value(value)
}
/// The reply's text. A host that reports search calls and no completed one answered without searching, and the model
/// must not take that text for search results.
fn content_of(response: &rs::Response) -> String {
    let searched = |status: rs::WebSearchToolCallStatus| {
        response.output.iter().any(
            |item| matches!(item, rs::OutputItem::WebSearchCall(call) if call.status == status),
        )
    };
    let text = response.output_text();
    let any_call = response
        .output
        .iter()
        .any(|item| matches!(item, rs::OutputItem::WebSearchCall(_)));
    if any_call && !searched(rs::WebSearchToolCallStatus::Completed) {
        let note = "No web search took place.";
        return match text {
            Some(text) => {
                format!("{note} The following text was written without a search:\n\n{text}")
            }
            None => note.to_string(),
        };
    }
    text.unwrap_or_else(|| "No search results found.".to_string())
}
/// Extract citation URLs from the Response output items.
/// The async-openai crate doesn't provide a helper for this, and the `url` field
/// in `UrlCitationBody` is private, so we serialize to JSON to extract it.
fn extract_citations(response: &rs::Response) -> Vec<String> {
    let mut citations = Vec::new();
    for output_item in &response.output {
        if let rs::OutputItem::Message(output_message) = output_item {
            for message_content in &output_message.content {
                if let rs::OutputMessageContent::OutputText(text_content) = message_content {
                    for annotation in &text_content.annotations {
                        if let rs::Annotation::UrlCitation(url_citation) = annotation
                            && let Ok(json) = serde_json::to_value(url_citation)
                            && let Some(url) = json.get("url").and_then(|v| v.as_str())
                        {
                            citations.push(url.to_string());
                        }
                    }
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    citations.retain(|url| seen.insert(url.clone()));
    citations
}
/// Extract `(title, url)` pairs from the Responses API annotations.
///
/// `title` may be an empty string when upstream doesn't supply one. URLs
/// are deduplicated while preserving the first-seen order so the rendered
/// `Links:` list is stable and free of duplicates.
fn extract_citation_pairs(response: &rs::Response) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for output_item in &response.output {
        if let rs::OutputItem::Message(output_message) = output_item {
            for message_content in &output_message.content {
                if let rs::OutputMessageContent::OutputText(text_content) = message_content {
                    for annotation in &text_content.annotations {
                        if let rs::Annotation::UrlCitation(url_citation) = annotation
                            && let Ok(json) = serde_json::to_value(url_citation)
                        {
                            let url = json.get("url").and_then(|v| v.as_str()).unwrap_or("");
                            if url.is_empty() {
                                continue;
                            }
                            let title = json
                                .get("title")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            pairs.push((title, url.to_string()));
                        }
                    }
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    pairs.retain(|(_t, url)| seen.insert(url.clone()));
    pairs
}
#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    /// Helper to create a Response from JSON for testing.
    fn response_from_json(json: serde_json::Value) -> rs::Response {
        serde_json::from_value(json).expect("Failed to parse test Response JSON")
    }
    #[test]
    fn text_written_without_a_search_says_so() {
        let content = |calls: &[&str], text: Option<&str>| {
            let mut output: Vec<_> = calls
                .iter()
                .map(|status| {
                    serde_json::json!({"type": "web_search_call", "id": "ws", "status": status,
                        "action": {"type": "search", "query": ""}})
                })
                .collect();
            output.extend(text.map(|text| {
                serde_json::json!({"type": "message", "id": "m", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": text, "annotations": []}]})
            }));
            content_of(&response_from_json(serde_json::json!({
                "id": "r", "object": "response", "created_at": 1, "model": "m", "status": "completed", "output": output
            })))
        };
        assert_eq!(content(&[], Some("A")), "A");
        assert_eq!(content(&["completed"], Some("A")), "A");
        assert_eq!(content(&["failed", "completed"], Some("A")), "A");
        assert_eq!(
            content(&["failed"], Some("A")),
            "No web search took place. The following text was written without a search:\n\nA"
        );
        assert_eq!(content(&["failed"], None), "No web search took place.");
        assert_eq!(content(&[], None), "No search results found.");
    }
    /// Build a client with the given configured domain defaults.
    fn client_with_defaults(
        allowed: Option<Vec<String>>,
        excluded: Option<Vec<String>>,
    ) -> WebSearchClient {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "test-model".to_string(),
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: allowed,
            excluded_domains: excluded,
        };
        WebSearchClient::new(&config, None).expect("client should build")
    }
    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn resolve_filters_config_allowlist_wins_over_model() {
        let client = client_with_defaults(Some(v(&["config.com"])), None);
        let (allowed, excluded) = client.resolve_filters(Some(v(&["model.com"])));
        assert_eq!(allowed, Some(v(&["config.com"])));
        assert!(excluded.is_none());
    }
    #[test]
    fn resolve_filters_uses_config_allowlist_when_model_silent() {
        let client = client_with_defaults(Some(v(&["config.com"])), None);
        let (allowed, excluded) = client.resolve_filters(None);
        assert_eq!(allowed, Some(v(&["config.com"])));
        assert!(excluded.is_none());
    }
    #[test]
    fn resolve_filters_config_blocklist_applies_when_no_allowlist() {
        let client = client_with_defaults(None, Some(v(&["reddit.com"])));
        let (allowed, excluded) = client.resolve_filters(None);
        assert!(allowed.is_none());
        assert_eq!(excluded, Some(v(&["reddit.com"])));
    }
    #[test]
    fn resolve_filters_config_blocklist_cannot_be_bypassed_by_model() {
        let client = client_with_defaults(None, Some(v(&["github.com"])));
        let (allowed, excluded) = client.resolve_filters(Some(v(&["github.com"])));
        assert!(
            allowed.is_none(),
            "model allowlist must not override the block"
        );
        assert_eq!(excluded, Some(v(&["github.com"])));
    }
    #[test]
    fn resolve_filters_no_config_honors_model_allowlist() {
        let client = client_with_defaults(None, None);
        let (allowed, excluded) = client.resolve_filters(Some(v(&["model.com"])));
        assert_eq!(allowed, Some(v(&["model.com"])));
        assert!(excluded.is_none());
    }
    #[test]
    fn build_request_json_injects_excluded_domains() {
        let client = client_with_defaults(None, None);
        let body = client
            .build_request_json("q", None, Some(v(&["reddit.com"])))
            .expect("request json builds");
        let filters = &body["tools"][0]["filters"];
        assert_eq!(
            filters["excluded_domains"],
            serde_json::json!(["reddit.com"])
        );
        assert!(filters.get("allowed_domains").is_none());
    }
    #[test]
    fn build_request_json_allowlist_only_has_no_excluded_key() {
        let client = client_with_defaults(None, None);
        let body = client
            .build_request_json("q", Some(v(&["docs.x.ai"])), None)
            .expect("request json builds");
        let filters = &body["tools"][0]["filters"];
        assert_eq!(filters["allowed_domains"], serde_json::json!(["docs.x.ai"]));
        assert!(filters.get("excluded_domains").is_none());
    }
    /// A client whose only variable is the configured endpoint.
    fn client_for_base(base_url: &str) -> WebSearchClient {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: base_url.to_string(),
            model: "test-model".to_string(),
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        WebSearchClient::new(&config, None).expect("client should build")
    }
    /// FluxRouter replays byte-identical requests from its response cache;
    /// the body opt-out must ride every search sent to it, however the host is spelled.
    #[test]
    fn fluxrouter_web_search_requests_carry_the_cache_bypass() {
        for base in [
            "https://api.fluxrouter.ai/v1",
            "https://api.fluxrouter.ai./v1",
            "HTTPS://API.FLUXROUTER.AI/v1",
            "https://api.fluxrouter.ai:443/v1",
        ] {
            let body = client_for_base(base)
                .build_request_json("q", None, Some(v(&["reddit.com"])))
                .expect("request json builds");
            assert_eq!(
                body.get("cache"),
                Some(&serde_json::json!({"no-cache": true, "no-store": true})),
                "{base} must receive FluxRouter's cache bypass"
            );
        }
    }
    /// Strict providers 400 on unknown body fields, so no other endpoint may see it.
    #[test]
    fn other_web_search_endpoints_never_receive_the_cache_bypass() {
        for base in [
            "https://api.x.ai/v1",
            "https://api.openai.com/v1",
            "https://api.anthropic.com/v1",
            "https://gateway.example.com/v1",
            "http://127.0.0.1:8080/v1",
            "http://localhost:8080/v1",
            "https://fluxrouter.ai/v1",
            "https://api.fluxrouter.ai.evil.example/v1",
            "https://evil.example/api.fluxrouter.ai/v1",
            "not a url",
        ] {
            let body = client_for_base(base)
                .build_request_json("q", None, None)
                .expect("request json builds");
            assert!(
                body.get("cache").is_none(),
                "{base} must not receive FluxRouter's cache bypass: {body}"
            );
        }
    }
    #[test]
    fn test_new_client_uses_configured_model() {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "custom-enterprise-model".to_string(),
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, None).expect("client should build");
        assert_eq!(client.model, "custom-enterprise-model");
    }
    /// Counts attribution callback invocations for the test below.
    #[derive(Default, Debug)]
    struct CountingCallback {
        invocations: std::sync::Mutex<Vec<(ToolConsumer, Option<String>)>>,
    }
    impl crate::attribution::Auth401AttributionCallback for CountingCallback {
        fn record_401(
            &self,
            consumer: ToolConsumer,
            sent_bearer: Option<&crate::attribution::BearerFingerprint>,
        ) {
            self.invocations
                .lock()
                .unwrap()
                .push((consumer, sent_bearer.map(|s| s.as_str().to_string())));
        }
    }
    /// `record_401_attribution` invokes the wired callback with
    /// `ToolConsumer::WebSearch` and the bearer's fingerprint.
    /// Neither the bearer nor any fragment of it crosses the trait boundary.
    #[test]
    fn record_401_attribution_passes_fingerprint_to_callback() {
        let cb = std::sync::Arc::new(CountingCallback::default());
        let cb_dyn: crate::attribution::SharedAttributionCallback = cb.clone();
        let config = WebSearchConfig::Enabled {
            api_key: "ignored".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "test-model".to_string(),
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, None)
            .expect("client should build")
            .with_attribution_callback(Some(cb_dyn));
        let bearer = "bearer-with-long-tail-aaaadistinct-FAKE";
        client.record_401_attribution(Some(bearer));
        let calls = cb.invocations.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, ToolConsumer::WebSearch);
        assert_eq!(
            calls[0].1.as_deref(),
            Some(fuigo_auth::bearer_fingerprint(bearer).as_str())
        );
        assert!(
            !calls[0]
                .1
                .as_deref()
                .unwrap_or_default()
                .contains("distinct")
        );
    }
    /// `record_401_attribution` is a no-op when no callback is wired
    /// -- the BYOK / standalone case must not panic or allocate.
    #[test]
    fn record_401_attribution_is_noop_without_callback() {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "test-model".to_string(),
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, None).expect("client should build");
        client.record_401_attribution(Some("any-bearer"));
        client.record_401_attribution(None);
    }
    #[test]
    fn test_extract_citations_empty_response() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "output": [],
            "model": "test-model"
        }));
        let citations = extract_citations(&response);
        assert!(citations.is_empty());
    }
    #[test]
    fn test_extract_citations_with_url_citations() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Here is some info about Rust.",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://www.rust-lang.org/",
                                    "title": "Rust Programming Language",
                                    "start_index": 0,
                                    "end_index": 10
                                },
                                {
                                    "type": "url_citation",
                                    "url": "https://docs.rs/",
                                    "title": "Docs.rs",
                                    "start_index": 11,
                                    "end_index": 20
                                }
                            ]
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert_eq!(citations.len(), 2);
        assert_eq!(citations[0], "https://www.rust-lang.org/");
        assert_eq!(citations[1], "https://docs.rs/");
    }
    #[test]
    fn test_extract_citations_deduplicates() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Info with duplicate citations.",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://example.com/page1",
                                    "title": "Page 1",
                                    "start_index": 0,
                                    "end_index": 5
                                },
                                {
                                    "type": "url_citation",
                                    "url": "https://example.com/page2",
                                    "title": "Page 2",
                                    "start_index": 6,
                                    "end_index": 10
                                },
                                {
                                    "type": "url_citation",
                                    "url": "https://example.com/page1",
                                    "title": "Page 1 Again",
                                    "start_index": 11,
                                    "end_index": 15
                                }
                            ]
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert_eq!(citations.len(), 2);
        assert_eq!(citations[0], "https://example.com/page1");
        assert_eq!(citations[1], "https://example.com/page2");
    }
    #[test]
    fn test_extract_citations_multiple_messages() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "First message",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://first.com/",
                                    "title": "First",
                                    "start_index": 0,
                                    "end_index": 5
                                }
                            ]
                        }
                    ]
                },
                {
                    "type": "message",
                    "id": "msg_2",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Second message",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://second.com/",
                                    "title": "Second",
                                    "start_index": 0,
                                    "end_index": 6
                                }
                            ]
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert_eq!(citations.len(), 2);
        assert_eq!(citations[0], "https://first.com/");
        assert_eq!(citations[1], "https://second.com/");
    }
    #[test]
    fn test_extract_citations_ignores_non_url_annotations() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Some text",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://valid.com/",
                                    "title": "Valid",
                                    "start_index": 0,
                                    "end_index": 4
                                }
                            ]
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert_eq!(citations.len(), 1);
        assert_eq!(citations[0], "https://valid.com/");
    }
    /// The process-cached client keeps idle connections across tests, and each test has its own runtime and its own
    /// mock server. A pooled connection to an earlier test's (dropped, port-reusable) server makes the next POST
    /// fail with a send error under load, so mock-server tests send on an unpooled client with the same TLS policy
    /// (all test clients have empty default headers).
    fn unpooled(mut client: WebSearchClient) -> WebSearchClient {
        client.http = fuigo_extra_ca::build_reqwest_client(|b| b.pool_max_idle_per_host(0))
            .expect("unpooled test client");
        client
    }
    /// A provider that always returns `None`, simulating an API-key user
    /// whose token has aged past the client-side TTL.
    struct NoneProvider;
    impl crate::types::ApiKeyProvider for NoneProvider {
        fn current_api_key(&self) -> Option<String> {
            None
        }
    }

    struct DeniedProvider;

    impl crate::types::ApiKeyProvider for DeniedProvider {
        fn current_api_key(&self) -> Option<String> {
            Some("generic-process-key".into())
        }

        fn credential_for(
            &self,
            _request: CredentialRequest<'_>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = crate::types::api_key_provider::CredentialResolution,
                    > + Send
                    + '_,
            >,
        > {
            Box::pin(std::future::ready(
                crate::types::api_key_provider::CredentialResolution::Denied,
            ))
        }
    }

    #[tokio::test]
    async fn t04_denied_live_search_credential_cannot_use_configured_snapshot() {
        let mut extra_headers = IndexMap::new();
        extra_headers.insert("authorization".into(), "Bearer stale-extra-header".into());
        let config = WebSearchConfig::Enabled {
            api_key: "stale-configured-key".into(),
            base_url: "https://search-owner.example/v1".into(),
            model: "paired-search".into(),
            extra_headers,
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let provider: SharedApiKeyProvider = std::sync::Arc::new(DeniedProvider);
        let client = WebSearchClient::new(&config, Some(provider)).unwrap();
        let url = "https://search-owner.example/v1/responses";
        assert_eq!(client.current_bearer(url).await, None);
        let request = client
            .http
            .post(url)
            .json(&serde_json::json!({}))
            .build()
            .unwrap();
        assert!(request.headers().get(AUTHORIZATION).is_none());
    }
    /// When the dynamic provider returns `None`, the static `api_key`
    /// from config must still be sent as the Authorization header.
    /// This is a regression scenario: API-key users
    /// past the 30-day client TTL saw 401 because no auth was sent.
    #[tokio::test]
    async fn t04_explicit_static_search_pair_reaches_matching_receiver() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(header("Authorization", "Bearer static-key-from-config"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "resp_test",
                "object": "response",
                "created_at": 1234567890,
                "status": "completed",
                "model": "test-model",
                "output": [{
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": "search result",
                        "annotations": []
                    }]
                }]
            })))
            .mount(&server)
            .await;
        let config = WebSearchConfig::Enabled {
            api_key: "static-key-from-config".to_string(),
            base_url: server.uri(),
            model: "test-model".to_string(),
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let provider: SharedApiKeyProvider = std::sync::Arc::new(NoneProvider);
        let client =
            unpooled(WebSearchClient::new(&config, Some(provider)).expect("client should build"));
        let (content, _citations) = client
            .search("test query", None)
            .await
            .expect("search must succeed with static key fallback");
        assert_eq!(content, "search result");
    }
    /// When the provider returns a fresh key, it overrides the static one.
    #[tokio::test]
    async fn provider_key_overrides_static_key() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        struct FreshProvider;
        impl crate::types::ApiKeyProvider for FreshProvider {
            fn current_api_key(&self) -> Option<String> {
                Some("fresh-key-from-provider".to_string())
            }
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(header("Authorization", "Bearer fresh-key-from-provider"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "resp_test",
                "object": "response",
                "created_at": 1234567890,
                "status": "completed",
                "model": "test-model",
                "output": [{
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": "fresh result",
                        "annotations": []
                    }]
                }]
            })))
            .mount(&server)
            .await;
        let config = WebSearchConfig::Enabled {
            api_key: "stale-static-key".to_string(),
            base_url: server.uri(),
            model: "test-model".to_string(),
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let provider: SharedApiKeyProvider = std::sync::Arc::new(FreshProvider);
        let client =
            unpooled(WebSearchClient::new(&config, Some(provider)).expect("client should build"));
        let (content, _citations) = client
            .search("test query", None)
            .await
            .expect("search must succeed with provider key");
        assert_eq!(content, "fresh result");
    }
    /// Gate that reports a fixed state and counts consultations.
    struct FlagGate(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl ModelDispatchGate for FlagGate {
        fn check_open(&self) -> Result<(), String> {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                Err("session dispatch is closed".into())
            } else {
                Ok(())
            }
        }
    }
    /// Provider that closes the gate while the credential lookup is awaited.
    struct ClosesGateDuringLookup(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl crate::types::ApiKeyProvider for ClosesGateDuringLookup {
        fn current_api_key(&self) -> Option<String> {
            Some("lookup-key".into())
        }
        fn credential_for(
            &self,
            _request: CredentialRequest<'_>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = crate::types::api_key_provider::CredentialResolution,
                    > + Send
                    + '_,
            >,
        > {
            let flag = self.0.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                crate::types::api_key_provider::CredentialResolution::Resolved("lookup-key".into())
            })
        }
    }
    async fn gate_mock() -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "resp_test",
                "object": "response",
                "created_at": 1234567890,
                "status": "completed",
                "model": "test-model",
                "output": [{
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "gated result", "annotations": []}]
                }]
            })))
            .mount(&server)
            .await;
        server
    }
    fn gate_client(
        base_url: &str,
        provider: Option<SharedApiKeyProvider>,
        gate: Option<SharedModelDispatchGate>,
    ) -> WebSearchClient {
        let config = WebSearchConfig::Enabled {
            api_key: "static-key".to_string(),
            base_url: base_url.to_string(),
            model: "test-model".to_string(),
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        unpooled(WebSearchClient::new(&config, provider).expect("client should build"))
            .with_dispatch_gate(gate)
    }
    /// A closed gate means no POST leaves, on both entry points.
    #[tokio::test]
    async fn f1_closed_gate_sends_nothing() {
        let server = gate_mock().await;
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gate: SharedModelDispatchGate = std::sync::Arc::new(FlagGate(closed));
        let client = gate_client(&server.uri(), None, Some(gate));
        let err = client
            .search("q", None)
            .await
            .expect_err("closed gate must refuse");
        assert!(err.to_string().contains("not sent"), "{err}");
        client
            .search_with_titles("q", None)
            .await
            .expect_err("closed gate must refuse");
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }
    /// The gate is read after the credential await, not before it.
    #[tokio::test]
    async fn f1_gate_closing_during_credential_lookup_sends_nothing() {
        let server = gate_mock().await;
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate: SharedModelDispatchGate = std::sync::Arc::new(FlagGate(closed.clone()));
        let provider: SharedApiKeyProvider = std::sync::Arc::new(ClosesGateDuringLookup(closed));
        let client = gate_client(&server.uri(), Some(provider), Some(gate.clone()));
        client
            .search("q", None)
            .await
            .expect_err("gate closed mid-lookup");
        client
            .search_with_titles("q", None)
            .await
            .expect_err("gate closed mid-lookup");
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }
    /// An open gate, and no gate at all, behave exactly as before.
    #[tokio::test]
    async fn f1_open_gate_and_no_gate_send_one_request() {
        for with_gate in [true, false] {
            let server = gate_mock().await;
            let open = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let gate: Option<SharedModelDispatchGate> =
                with_gate.then(|| std::sync::Arc::new(FlagGate(open)) as _);
            let client = gate_client(&server.uri(), None, gate);
            let (content, _) = client.search("q", None).await.expect("open gate sends");
            assert_eq!(content, "gated result");
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }
    #[test]
    fn test_extract_citations_no_annotations() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Plain text with no annotations",
                            "annotations": []
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert!(citations.is_empty());
    }
    /// A model that searches for two minutes before its first byte still gets to answer. (The clock is paused once the
    /// request has arrived, so the wait is virtual.)
    #[tokio::test]
    async fn a_search_answered_after_two_minutes_is_received() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            assert!(stream.read(&mut buf).await.unwrap() > 0);
            tokio::time::pause();
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
            tokio::time::resume();
            let _ = stream
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 11\r\nconnection: close\r\n\r\nslow answer")
                .await;
        });
        let client = WebSearchClient::new(
            &WebSearchConfig::Enabled {
                api_key: "test-key".to_string(),
                base_url,
                model: "test-model".to_string(),
                extra_headers: IndexMap::new(),
                alpha_test_key: None,
                allowed_domains: None,
                excluded_domains: None,
            },
            None,
        )
        .expect("client should build");
        let error = client.search("q", None).await.unwrap_err().to_string();
        assert!(error.contains("slow answer"), "{error}");
        server.await.unwrap();
    }

    fn mock_client(base_url: &str) -> WebSearchClient {
        gate_client(base_url, None, None)
    }
    fn text_reply(text: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "r", "object": "response", "created_at": 1, "status": "completed", "model": "m",
            "output": [{"type": "message", "id": "m1", "status": "completed", "role": "assistant",
                "content": [{"type": "output_text", "text": text, "annotations": []}]}]
        })
    }
    /// A busy host (429 with a `retry-after`) is asked again, and the second answer is the result.
    #[tokio::test]
    async fn a_busy_search_host_is_asked_again() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(text_reply("found")))
            .mount(&server)
            .await;
        let (content, _) = mock_client(&server.uri())
            .search("q", None)
            .await
            .expect("the retry succeeds");
        assert_eq!(content, "found");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
    /// A host that stays busy is given up on after a bounded number of tries, with its own status in the error.
    #[tokio::test]
    async fn a_host_that_stays_busy_ends_in_an_error() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
            .mount(&server)
            .await;
        let error = mock_client(&server.uri())
            .search("q", None)
            .await
            .expect_err("never succeeds")
            .to_string();
        assert!(error.contains("503"), "{error}");
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1 + MAX_BUSY_RETRIES as usize
        );
    }
    /// A search entry the host sends without an `action` still lets the answer through.
    #[tokio::test]
    async fn a_search_entry_without_an_action_is_tolerated() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let mut body = text_reply("found");
        body["output"].as_array_mut().unwrap().insert(
            0,
            serde_json::json!({"type": "web_search_call", "id": "ws", "status": "completed"}),
        );
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let (content, _) = client.search("q", None).await.expect("parses");
        assert_eq!(content, "found");
        client.search_with_titles("q", None).await.expect("parses");
    }
    /// A search that never got as far as completing is not reported as a search result.
    #[test]
    fn text_after_a_search_that_did_not_complete_says_so() {
        let response = response_from_json(serde_json::json!({
            "id": "r", "object": "response", "created_at": 1, "model": "m", "status": "completed",
            "output": [
                {"type": "web_search_call", "id": "ws", "status": "in_progress",
                    "action": {"type": "search", "query": ""}},
                {"type": "message", "id": "m", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": "A", "annotations": []}]}
            ]
        }));
        assert_eq!(
            content_of(&response),
            "No web search took place. The following text was written without a search:\n\nA"
        );
    }
    /// Six searches at once: no more than three are on the wire together, and all six are answered.
    #[tokio::test]
    async fn no_more_than_three_searches_run_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (now, peak) = (
            std::sync::Arc::new(AtomicUsize::new(0)),
            std::sync::Arc::new(AtomicUsize::new(0)),
        );
        let (n, p) = (now.clone(), peak.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (n, p) = (n.clone(), p.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let _ = stream.read(&mut buf).await;
                    p.fetch_max(n.fetch_add(1, SeqCst) + 1, SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    n.fetch_sub(1, SeqCst);
                    let body = text_reply("ok").to_string();
                    let _ = stream
                        .write_all(
                            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                                .as_bytes(),
                        )
                        .await;
                });
            }
        });
        let client = mock_client(&base_url);
        let results = futures::future::join_all((0..6).map(|_| client.search("q", None))).await;
        assert!(results.iter().all(|r| r.is_ok()), "{results:?}");
        assert!(peak.load(SeqCst) <= 3, "peak {}", peak.load(SeqCst));
    }
}
