use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::num::NonZeroU64;

mod model_notice;
pub use self::model_notice::{
    MODEL_NOTICE_MAX_TEXT_CHARS, MODEL_NOTICE_META_KEY, ModelNotice, ModelNoticeSeverity,
    parse_model_notice_meta,
};

// ============================================================================
// TraceContext — cloneable, type-erased context for request tracing
// ============================================================================

/// Object-safe trait for opaque tracing context attached to requests.
///
/// `Clone` is not object-safe, so we use a `clone_box` method instead.
/// Any concrete type that is `Clone + Send + Sync + Debug + 'static` gets a blanket impl, so callers just do:
///
/// ```ignore
/// request.trace = Some(Box::new(my_concrete_trace));
/// ```
pub trait TraceContext: std::any::Any + Send + Sync + std::fmt::Debug {
    fn clone_box(&self) -> Box<dyn TraceContext>;

    /// Upcast to `&dyn Any` for downcasting back to the concrete type.
    fn as_any(&self) -> &dyn std::any::Any;
}

impl<T> TraceContext for T
where
    T: Clone + Send + Sync + std::fmt::Debug + 'static,
{
    fn clone_box(&self) -> Box<dyn TraceContext> {
        Box::new(self.clone())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Clone for Box<dyn TraceContext> {
    fn clone(&self) -> Self {
        // Explicitly dereference to `&dyn TraceContext` so `clone_box()` dispatches through the vtable to the concrete type's implementation
        //
        // Without the deref, `self.clone_box()` resolves via auto-deref to the blanket impl on `Box<dyn TraceContext>` itself
        // That impl calls `self.clone()`, which calls `clone_box()` again, recursing forever
        let inner: &dyn TraceContext = &**self;
        inner.clone_box()
    }
}

/// `null` deserializes to the default value, so a `null` `Vec<T>` field becomes `vec![]`.
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(|opt| opt.unwrap_or_default())
}

/// A string keeps its value; `null` or any other shape becomes `None` instead of failing the chunk.
fn string_or_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::String(s) => Some(s),
        _ => None,
    })
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatCompletionRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub messages: Vec<ChatRequestMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_parameters: Option<SearchParameters>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<crate::rs::ResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Set by the sampler, which knows the destination: strict providers refuse the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,

    /// custom headers
    #[serde(skip)]
    pub x_fuigo_conv_id: Option<String>,
    #[serde(skip)]
    pub x_fuigo_req_id: Option<String>,
    #[serde(skip)]
    pub x_fuigo_session_id: Option<String>,
    #[serde(skip)]
    pub x_fuigo_turn_idx: Option<String>,
    #[serde(skip)]
    pub x_fuigo_transient_retry: Option<String>,
    #[serde(skip)]
    pub x_fuigo_agent_id: Option<String>,
    #[serde(skip)]
    pub x_fuigo_deployment_id: Option<String>,
    #[serde(skip)]
    pub x_fuigo_user_id: Option<String>,

    /// Optional opaque tracing context (e.g., where to persist the finalized request payload).
    /// Consumers downcast via `trace.as_ref().unwrap().as_any().downcast_ref::<T>()`.
    #[serde(skip)]
    pub trace: Option<Box<dyn TraceContext>>,
}

impl ChatCompletionRequest {
    pub fn new(model: impl Into<String>, messages: Vec<ChatRequestMessage>) -> Self {
        Self {
            model: Some(model.into()),
            messages,
            temperature: None,
            max_tokens: None,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
            search_parameters: None,
            response_format: None,
            reasoning_effort: None,
            prompt_cache_key: None,
            x_fuigo_conv_id: None,
            x_fuigo_req_id: None,
            x_fuigo_session_id: None,
            x_fuigo_turn_idx: None,
            x_fuigo_transient_retry: None,
            x_fuigo_agent_id: None,
            x_fuigo_deployment_id: None,
            x_fuigo_user_id: None,
            trace: None,
        }
    }

    pub fn from_messages(messages: Vec<ChatRequestMessage>) -> Self {
        Self {
            model: None,
            messages,
            temperature: None,
            max_tokens: None,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
            search_parameters: None,
            response_format: None,
            reasoning_effort: None,
            prompt_cache_key: None,
            x_fuigo_conv_id: None,
            x_fuigo_req_id: None,
            x_fuigo_session_id: None,
            x_fuigo_turn_idx: None,
            x_fuigo_transient_retry: None,
            x_fuigo_agent_id: None,
            x_fuigo_deployment_id: None,
            x_fuigo_user_id: None,
            trace: None,
        }
    }

    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn with_tool_choice(mut self, tool_choice: ToolChoice) -> Self {
        self.tool_choice = Some(tool_choice);
        self
    }

    pub fn set_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_top_p(mut self, top_p: f32) -> Self {
        self.top_p = Some(top_p);
        self
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct ImageUrl {
    pub url: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "type")]
pub enum ChatContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<ChatContentBlock>),
}

impl MessageContent {
    pub fn is_empty(&self) -> bool {
        match self {
            MessageContent::Blocks(blocks) => blocks.is_empty(),
            MessageContent::Text(text) => text.is_empty(),
        }
    }

    pub fn blocks(&self) -> Vec<ChatContentBlock> {
        match self {
            MessageContent::Blocks(blocks) => blocks.clone(),
            MessageContent::Text(text) => vec![ChatContentBlock::Text { text: text.clone() }],
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatRequestMessage {
    pub role: Role,
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The model used for this message (typically set on assistant responses)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// The reasoning/thinking content from the model (for models that support extended thinking)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl ChatRequestMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: MessageContent::Text(content.into()),
            name: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            model_id: None,
            reasoning_content: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: MessageContent::Text(content.into()),
            name: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            model_id: None,
            reasoning_content: None,
        }
    }

    pub fn assistant(
        content: impl Into<String>,
        model_id: impl Into<String>,
        reasoning_content: Option<String>,
    ) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Text(content.into()),
            name: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            model_id: Some(model_id.into()),
            reasoning_content,
        }
    }

    pub fn assistant_tool_call(tool_call: ToolCallRequest) -> Self {
        Self {
            role: Role::Assistant,
            content: MessageContent::Text("".into()),
            name: None,
            tool_calls: vec![tool_call],
            tool_call_id: None,
            model_id: None,
            reasoning_content: None,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: MessageContent::Text(content.into()),
            name: None,
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            model_id: None,
            reasoning_content: None,
        }
    }

    pub fn is_system_message(&self) -> bool {
        self.role == Role::System
    }

    pub fn text_content(&self) -> String {
        self.content
            .blocks()
            .iter()
            .filter_map(|block| match block {
                ChatContentBlock::Text { text } => Some(text.clone()),
                ChatContentBlock::ImageUrl { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Set text content, replacing all existing content blocks
    pub fn set_text_content(&mut self, text: impl Into<String>) {
        self.content = MessageContent::Text(text.into());
    }

    pub fn append_text_content(&mut self, text: impl Into<String>) {
        if self.content.is_empty() {
            self.set_text_content(text);
            return;
        }

        let new_content = match &self.content {
            MessageContent::Text(prev) => MessageContent::Text(format!("{}{}", prev, text.into())),
            MessageContent::Blocks(blocks) => {
                let mut blocks = blocks.clone();
                blocks.push(ChatContentBlock::Text { text: text.into() });
                MessageContent::Blocks(blocks)
            }
        };

        self.content = new_content;
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Calculate how many chat messages to keep for a given target prompt index (0-based, inclusive).
pub fn chat_truncate_for_prompt(
    chat_history: &[ChatRequestMessage],
    target_prompt_index: usize,
) -> usize {
    let mut user_count = 0;
    let mut keep_count = 0;

    for (i, msg) in chat_history.iter().enumerate() {
        if matches!(msg.role, Role::User) {
            user_count += 1;
            if user_count > target_prompt_index + 1 {
                keep_count = i;
                break;
            }
        }
        keep_count = i + 1;
    }

    keep_count
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum ToolType {
    Function,
}

// The canonical definitions live in fuigo-tools; the re-export keeps existing `crate::sampling::types::ToolDefinition` imports working
pub use fuigo_tools::types::definition::{FunctionTool, ToolDefinition};

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum ToolChoice {
    Preset(String),
    Function {
        #[serde(rename = "type")]
        kind: ToolType,
        function: ToolChoiceFunction,
    },
}

impl ToolChoice {
    pub fn auto() -> Self {
        Self::Preset("auto".to_string())
    }

    pub fn none() -> Self {
        Self::Preset("none".to_string())
    }

    pub fn required() -> Self {
        Self::Preset("required".to_string())
    }

    pub fn function(name: impl Into<String>) -> Self {
        Self::Function {
            kind: ToolType::Function,
            function: ToolChoiceFunction { name: name.into() },
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolChoiceFunction {
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolCallRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub kind: ToolType,
    pub function: ToolCallFunction,
}

impl ToolCallRequest {
    pub fn function(name: impl Into<String>, arguments: impl Into<String>) -> Self {
        Self {
            id: None,
            kind: ToolType::Function,
            function: ToolCallFunction::new(name, arguments),
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatCompletionResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChatChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatChoice {
    pub index: u32,
    pub message: ChatResponseMessage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<FinishReason>,
}

/// Why an OpenAI-compatible completion stopped.
///
/// OpenAI-compatible is not OpenAI: gateways and self-hosted servers emit their own values
/// (`eos`, `error`, `guardrail_intervened`, …) and OpenAI itself adds them. A closed enum here
/// aborts the terminal chunk and discards a response that has already streamed and already been
/// billed, so the vocabulary stays open, using the same idiom as `messages::StopReason`.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    FunctionCall,
    /// Catch-all preserving the wire string for logging and faithful re-serialization.
    /// Must stay the LAST variant: serde tries the named variants above first.
    #[serde(untagged)]
    Unknown(String),
}

/// True when an unmodelled provider stop value means "the output hit a token limit".
///
/// Tolerating an unknown vocabulary value must not turn a *loud* wrong answer into a *silent* one.
/// The normalized `Length` class is what drives truncation handling and compaction: read a length
/// stop as a clean completion and the turn is reported finished, with a truncated tail presented as
/// the model's final answer and nothing asking for the rest. That is a worse outcome than the
/// pre-`Open` abort, so the length family is recognized by value before anything falls back to
/// `Stop`.
///
/// Matching is case-insensitive and trims, because the *same* stop arrives spelled several ways:
/// `max_tokens` from Anthropic Messages and from every OpenAI-compatible shim that proxies it
/// verbatim (Bedrock, LiteLLM), `MAX_TOKENS` / `MAX_OUTPUT_TOKENS` SHOUTED from Vertex AI and
/// Gemini, `length` from an OpenAI-style gateway fronting a Messages backend, and `length_limit`
/// from gateways that name the limit rather than the cause.
///
/// This is deliberately a *recognizer*, not a parser: a value it does not know still normalizes to
/// `Stop`, which is the tolerant behaviour the open vocabulary exists for.
pub fn is_length_stop_alias(raw: &str) -> bool {
    const LENGTH_ALIASES: &[&str] = &[
        // Anthropic Messages, and OpenAI-compatible shims that pass its value through.
        "max_tokens",
        // Vertex AI / Gemini.
        "max_output_tokens",
        // OpenAI's own spelling, reaching a backend whose modelled set does not contain it.
        "length",
        // Gateways that name the limit rather than the cause.
        "length_limit",
        // Anthropic's mid-generation context overflow, for backends that lack the modelled variant.
        "model_context_window_exceeded",
    ];
    let raw = raw.trim();
    LENGTH_ALIASES
        .iter()
        .any(|alias| raw.eq_ignore_ascii_case(alias))
}

impl FinishReason {
    /// The verbatim wire string, derived from the serde `snake_case` renames so it cannot drift
    /// from the wire contract. `Unknown` yields its inner string unchanged.
    pub fn wire_str(&self) -> String {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::String(s)) => s,
            other => {
                debug_assert!(
                    false,
                    "FinishReason must serialize to a string, got {other:?}"
                );
                "stop".to_owned()
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatResponseMessage {
    #[serde(deserialize_with = "crate::serde_helpers::response_role")]
    pub role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolCallResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolCallFunction,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ToolCallFunction {
    pub name: String,
    pub arguments: String,
}

impl ToolCallFunction {
    pub fn new(name: impl Into<String>, arguments: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    pub fn from_json(name: impl Into<String>, arguments: &Value) -> Self {
        Self {
            name: name.into(),
            arguments: arguments.to_string(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens_details: Option<CompletionTokensDetails>,
    /// Ferrox Labs extension: request price in USD ticks (1 USD = 1e10 ticks).
    /// The REST mapper backfills `0` for unbilled requests; capture sites normalize `0` to "unreported" (see `stream/chat_completions.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_in_usd_ticks: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct PromptTokensDetails {
    #[serde(default)]
    pub cached_tokens: u32,
    #[serde(default)]
    pub audio_tokens: u32,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct CompletionTokensDetails {
    #[serde(default)]
    pub reasoning_tokens: u32,
    #[serde(default)]
    pub audio_tokens: u32,
    #[serde(default)]
    pub accepted_prediction_tokens: u32,
    #[serde(default)]
    pub rejected_prediction_tokens: u32,
}
// ============ Streaming types ============

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatCompletionChunk {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChatChunkChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::serde_helpers::empty_string_as_none"
    )]
    pub system_fingerprint: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatChunkChoice {
    pub index: u32,
    pub delta: ChatChunkDelta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<FinishReason>,
}

/// In OpenAI-compatible streaming, tool calls arrive across multiple chunks:
/// - The first chunk carries `id`, `type`, `index`, `function.name`, and the start of `arguments`.
/// - Subsequent chunks only carry `index` and a `function.arguments` fragment (no `id`, no `name`).
///
/// All fields except `index` are therefore optional so we can deserialize every chunk.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ToolCallDelta {
    /// The positional index that correlates delta chunks of the same tool call.
    #[serde(default)]
    pub index: u32,
    /// Only present in the first chunk for this tool call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Only present in the first chunk (usually "function").
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The function name and/or argument fragment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<ToolCallFunctionDelta>,
}

/// `name` is only present in the first chunk; `arguments` may arrive across many chunks.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ToolCallFunctionDelta {
    /// Only present in the first chunk for this tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Argument fragment (may be empty or partial JSON).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ChatChunkDelta {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::serde_helpers::optional_response_role"
    )]
    pub role: Option<Role>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    /// Ollama's (and OpenRouter's) name for `reasoning_content`; read only when that is absent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "string_or_none"
    )]
    pub reasoning: Option<String>,
    /// A JSON `null` deserializes as an empty vec.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
    pub tool_calls: Vec<ToolCallDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// Parameters to control realtime data.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SearchParameters {
    /// Choose the mode to query realtime data:
    /// * `off`: no search performed and no external sources will be considered.
    /// * `on` (default): the model will search in every source for relevant data.
    /// * `auto`: the model chooses whether to search data or not and where to search the data.
    pub mode: Option<String>,
    /// List of sources to search in. If no sources are specified, the model will look over the web and X by default.
    pub sources: Option<Vec<SearchSource>>,
    /// Date from which to consider the results in ISO-8601 YYYY-MM-DD.
    pub from_date: Option<String>,
    /// Date up to which to consider the results in ISO-8601 YYYY-MM-DD.
    pub to_date: Option<String>,
    /// Whether to return citations in the response or not.
    pub return_citations: Option<bool>,
    /// Maximum number of search results to use.
    pub max_search_results: Option<i32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type")]
pub enum SearchSource {
    #[serde(rename = "x")]
    X {
        /// X Handles of the users from whom to consider the posts.
        included_x_handles: Option<Vec<String>>,
        /// DEPRECATED in favor of `included_x_handles`.
        x_handles: Option<Vec<String>>,
        /// List of X handles to exclude from the search results.
        excluded_x_handles: Option<Vec<String>>,
        /// The minimum favorite count of the X posts to consider.
        post_favorite_count: Option<i32>,
        /// The minimum view count of the X posts to consider.
        post_view_count: Option<i32>,
    },
    #[serde(rename = "web")]
    Web {
        /// List of website to exclude from the search results.
        excluded_websites: Option<Vec<String>>,
        /// List of website to allow in the search results.
        allowed_websites: Option<Vec<String>>,
        /// ISO alpha-2 code of the country.
        country: Option<String>,
        /// If set to true, mature content won't be considered during the search.
        safe_search: Option<bool>,
    },
    #[serde(rename = "news")]
    News {
        /// List of website to exclude from the search results.
        excluded_websites: Option<Vec<String>>,
        /// ISO alpha-2 code of the country.
        country: Option<String>,
        /// If set to true, mature content won't be considered during the search.
        safe_search: Option<bool>,
    },
    #[serde(rename = "rss")]
    Rss {
        /// Links of the RSS feeds.
        links: Vec<String>,
    },
}

/// Per-model config for the `x-compaction-at` request header (a token count).
///
/// The remote-config value is polymorphic: `true` enables the header with the value `context_window * auto_compact_threshold_percent / 100`.
/// `false` (or absent) disables it; an integer `N` sends the constant `N`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum CompactionAtTokens {
    Enabled(bool),
    Fixed(u64),
}

impl CompactionAtTokens {
    /// Resolve the absolute token count to send, or `None` when disabled.
    pub fn resolve(self, context_window: u64, threshold_percent: u8) -> Option<u64> {
        match self {
            CompactionAtTokens::Enabled(false) => None,
            CompactionAtTokens::Enabled(true) => {
                Some(context_window * u64::from(threshold_percent) / 100)
            }
            CompactionAtTokens::Fixed(n) => Some(n),
        }
    }
}

/// Per-model config for the `x-compactions-remaining` request header.
///
/// `true` sends the dynamic value (1 on the uncompacted prefix, 0 once the session compacts).
/// `false`/absent disables the header; an integer `N` sends the constant `N`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum CompactionsRemaining {
    Dynamic(bool),
    Fixed(u8),
}

impl CompactionsRemaining {
    /// Resolve the header value to send, or `None` when disabled.
    pub fn resolve(self, has_compaction_summary: bool) -> Option<u8> {
        match self {
            CompactionsRemaining::Dynamic(false) => None,
            CompactionsRemaining::Dynamic(true) => Some(u8::from(!has_compaction_summary)),
            CompactionsRemaining::Fixed(n) => Some(n),
        }
    }
}

/// `None`/`Minimal` are omitted on the Anthropic Messages API.
///
/// Serializes lowercase; deserializes through [`FromStr`](std::str::FromStr), so `High` and `XHIGH` are accepted
/// wherever `high` and `xhigh` are (a hand-edited config, a custom-model definition).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

/// `text.verbosity` for the Responses API (GPT-5 family).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextVerbosity {
    Low,
    Medium,
    High,
}

impl TextVerbosity {
    pub fn to_responses_api(self) -> crate::rs::Verbosity {
        match self {
            Self::Low => crate::rs::Verbosity::Low,
            Self::Medium => crate::rs::Verbosity::Medium,
            Self::High => crate::rs::Verbosity::High,
        }
    }
}

impl ReasoningEffort {
    pub fn to_responses_api(self) -> crate::rs::ReasoningEffort {
        match self {
            Self::None => crate::rs::ReasoningEffort::None,
            Self::Minimal => crate::rs::ReasoningEffort::Minimal,
            Self::Low => crate::rs::ReasoningEffort::Low,
            Self::Medium => crate::rs::ReasoningEffort::Medium,
            Self::High => crate::rs::ReasoningEffort::High,
            Self::Xhigh => crate::rs::ReasoningEffort::Xhigh,
            Self::Max => crate::rs::ReasoningEffort::Max,
        }
    }

    /// Inverse of [`to_responses_api`](Self::to_responses_api): the effort the Responses API echoes back on `response.reasoning.effort`.
    pub fn from_responses_api(effort: crate::rs::ReasoningEffort) -> Self {
        match effort {
            crate::rs::ReasoningEffort::None => Self::None,
            crate::rs::ReasoningEffort::Minimal => Self::Minimal,
            crate::rs::ReasoningEffort::Low => Self::Low,
            crate::rs::ReasoningEffort::Medium => Self::Medium,
            crate::rs::ReasoningEffort::High => Self::High,
            crate::rs::ReasoningEffort::Xhigh => Self::Xhigh,
            crate::rs::ReasoningEffort::Max => Self::Max,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn to_messages_api(self) -> Option<&'static str> {
        match self {
            Self::None | Self::Minimal => None,
            _ => Some(self.as_str()),
        }
    }
}

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReasoningEffort {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "none" => Ok(Self::None),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            _ => Err(format!(
                "invalid reasoning effort: {s:?} (expected one of: none, minimal, low, medium, high, xhigh, max)"
            )),
        }
    }
}

impl<'de> serde::Deserialize<'de> for ReasoningEffort {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

pub fn parse_canonical_effort_token(token: &str) -> Option<ReasoningEffort> {
    token.parse().ok()
}

/// The `reasoning.summary` requested on the Responses API.
/// `None` omits the field, for gateways that reject it (AWS Bedrock Mantle returns 400 for it as of 2026-09).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningSummary {
    None,
    Auto,
    #[default]
    Concise,
    Detailed,
}

impl ReasoningSummary {
    pub fn to_responses_api(self) -> Option<crate::rs::ReasoningSummary> {
        match self {
            Self::None => None,
            Self::Auto => Some(crate::rs::ReasoningSummary::Auto),
            Self::Concise => Some(crate::rs::ReasoningSummary::Concise),
            Self::Detailed => Some(crate::rs::ReasoningSummary::Detailed),
        }
    }
}

pub const REASONING_EFFORT_META_KEY: &str = "reasoningEffort";
pub const SUPPORTS_REASONING_EFFORT_META_KEY: &str = "supportsReasoningEffort";

pub fn supports_reasoning_effort_meta(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> bool {
    meta.and_then(|m| m.get(SUPPORTS_REASONING_EFFORT_META_KEY))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Returns `None` on type-mismatch or unknown variant (logs a warn so we don't overwrite the user's persisted pref on the next save).
pub fn parse_reasoning_effort_meta(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<ReasoningEffort> {
    let raw = meta?.get(REASONING_EFFORT_META_KEY)?;
    let s = match raw.as_str() {
        Some(s) => s,
        None => {
            tracing::warn!(value = %raw, "meta.reasoningEffort: expected string, ignoring");
            return None;
        }
    };
    match s.parse() {
        Ok(eff) => Some(eff),
        Err(err) => {
            tracing::warn!(value = %s, error = %err, "meta.reasoningEffort: parse failed, ignoring");
            None
        }
    }
}

pub fn reasoning_effort_meta_value(effort: ReasoningEffort) -> serde_json::Value {
    serde_json::Value::String(effort.as_str().to_string())
}

pub const REASONING_EFFORTS_META_KEY: &str = "reasoningEfforts";

/// A single selectable reasoning-effort option for a model.
/// `id`/`label` are presentation and input; `value` is the canonical value sent on the wire.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ReasoningEffortOption {
    pub id: String,
    pub value: ReasoningEffort,
    pub label: String,
    pub description: Option<String>,
    pub default: bool,
}

/// Deserialization shape accepting either a bare canonical value string (`"xhigh"`) or a table with `value` required and everything else optional.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum RawReasoningEffortOption {
    Bare(String),
    Full {
        value: ReasoningEffort,
        id: Option<String>,
        label: Option<String>,
        description: Option<String>,
        #[serde(default)]
        default: bool,
    },
}

/// Uppercase the first character of an id for a default label; `"xhigh"` becomes `"Xhigh"`, `"deep"` becomes `"Deep"`.
fn humanize_effort_id(id: &str) -> String {
    let mut chars = id.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

impl<'de> serde::Deserialize<'de> for ReasoningEffortOption {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(match RawReasoningEffortOption::deserialize(deserializer)? {
            RawReasoningEffortOption::Bare(s) => {
                let value = s
                    .parse::<ReasoningEffort>()
                    .map_err(serde::de::Error::custom)?;
                let id = value.as_str().to_string();
                let label = humanize_effort_id(&id);
                ReasoningEffortOption {
                    id,
                    value,
                    label,
                    description: None,
                    default: false,
                }
            }
            RawReasoningEffortOption::Full {
                value,
                id,
                label,
                description,
                default,
            } => {
                let id = id.unwrap_or_else(|| value.as_str().to_string());
                let label = label.unwrap_or_else(|| humanize_effort_id(&id));
                ReasoningEffortOption {
                    id,
                    value,
                    label,
                    description,
                    default,
                }
            }
        })
    }
}

/// Parse a JSON array of reasoning-effort options element-by-element, skipping and warning on any entry whose `value` fails to parse.
/// That keeps tiers a newer server introduces from breaking the whole list.
/// The meta reader and the remote `/models` parser both call this, so the skip rule lives in one place.
pub fn parse_reasoning_effort_options(arr: &[serde_json::Value]) -> Vec<ReasoningEffortOption> {
    arr.iter()
        .filter_map(
            |el| match serde_json::from_value::<ReasoningEffortOption>(el.clone()) {
                Ok(opt) => Some(opt),
                Err(err) => {
                    tracing::warn!(value = %el, error = %err, "reasoningEfforts: skipping invalid entry");
                    None
                }
            },
        )
        .collect()
}

/// Parse the per-model reasoning-effort menu from a model's ACP `meta`.
/// Returns `None` when the key is absent, is not an array, or yields no usable options.
/// An absent key and an unusable one therefore collapse to the same fallback path in every consumer.
pub fn parse_reasoning_efforts_meta(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<Vec<ReasoningEffortOption>> {
    let raw = meta?.get(REASONING_EFFORTS_META_KEY)?;
    let arr = match raw.as_array() {
        Some(arr) => arr,
        None => {
            tracing::warn!(value = %raw, "meta.reasoningEfforts: expected array, ignoring");
            return None;
        }
    };
    let options = parse_reasoning_effort_options(arr);
    (!options.is_empty()).then_some(options)
}

pub fn reasoning_efforts_meta_value(opts: &[ReasoningEffortOption]) -> serde_json::Value {
    serde_json::to_value(opts).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()))
}

/// The `session/set_model` `_meta` key for the context window size, in tokens, that the client selected.
pub const CONTEXT_WINDOW_META_KEY: &str = "contextWindow";
/// The model `meta` key that lists the context window sizes a client can select.
pub const CONTEXT_WINDOWS_META_KEY: &str = "contextWindows";
/// Largest context window, in tokens, a configuration may list. Larger values are dropped at config parse.
pub const MAX_CONTEXT_WINDOW_TOKENS: u64 = 16_000_000;
/// Most windows one model may list. Extra entries are dropped at config parse.
pub const MAX_CONTEXT_WINDOW_CHOICES: usize = 16;

/// Returns the selected context window, or `None` with a warning when the value is not a positive integer.
pub fn parse_context_window_meta(
    meta: Option<&serde_json::Map<String, Value>>,
) -> Option<NonZeroU64> {
    let raw = meta?.get(CONTEXT_WINDOW_META_KEY)?;
    match parse_context_window_value(raw) {
        Some(window) => Some(window),
        None => {
            tracing::warn!(value = %raw, "meta.contextWindow: expected a positive integer, ignoring");
            None
        }
    }
}

/// Returns the context windows a client can select from a model's ACP `meta`, or `None` when there are none.
pub fn parse_context_windows_meta(
    meta: Option<&serde_json::Map<String, Value>>,
) -> Option<Vec<NonZeroU64>> {
    let raw = meta?.get(CONTEXT_WINDOWS_META_KEY)?;
    let arr = match raw.as_array() {
        Some(arr) => arr,
        None => {
            tracing::warn!(value = %raw, "meta.contextWindows: expected array, ignoring");
            return None;
        }
    };
    let windows: Vec<NonZeroU64> = arr.iter().filter_map(parse_context_window_value).collect();
    (!windows.is_empty()).then_some(windows)
}

fn parse_context_window_value(value: &Value) -> Option<NonZeroU64> {
    value.as_u64().and_then(NonZeroU64::new)
}

pub fn context_windows_meta_value(windows: &[NonZeroU64]) -> Value {
    Value::Array(
        windows
            .iter()
            .map(|w| context_window_meta_value(*w))
            .collect(),
    )
}

pub fn context_window_meta_value(window: NonZeroU64) -> Value {
    Value::Number(window.get().into())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiBackend {
    /// Use the Chat Completions API (/v1/chat/completions)
    #[default]
    ChatCompletions,
    /// Use the Responses API (/v1/responses)
    Responses,
    /// Use the Anthropic Messages API (/v1/messages)
    Messages,
}

impl ApiBackend {
    /// Whether the backend enforces a response JSON schema natively alongside tool calls.
    /// The Messages API does not (a schema there blocks tool use), so structured output there goes through the StructuredOutput tool.
    pub fn supports_native_schema(&self) -> bool {
        matches!(self, Self::ChatCompletions | Self::Responses)
    }

    /// Whether [`ConversationRequest::prompt_cache_key`] reaches the wire at every host. Only the Responses mapping sends it.
    /// On Chat Completions the sampler sends the conversation id under that name to the hosts that take it.
    ///
    /// [`ConversationRequest::prompt_cache_key`]: crate::conversation::ConversationRequest::prompt_cache_key
    pub fn forwards_prompt_cache_key(&self) -> bool {
        matches!(self, Self::Responses)
    }

    /// Request-body cap the hosts speaking this protocol enforce; the budget when a model sets no `max_request_bytes`.
    /// Chat Completions and Responses endpoints are held to 50 MiB; Messages API hosts reject bodies over 30 MB.
    pub const fn default_max_request_bytes(&self) -> NonZeroU64 {
        match self {
            Self::ChatCompletions | Self::Responses => NonZeroU64::new(50 * 1024 * 1024).unwrap(),
            Self::Messages => NonZeroU64::new(30_000_000).unwrap(),
        }
    }
}

/// How long a provider keeps a cached prompt prefix (`[model.<id>] prompt_cache_ttl`). Unset sends no field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PromptCacheTtl {
    #[serde(rename = "5m")]
    M5,
    #[serde(rename = "1h")]
    H1,
    #[serde(rename = "in_memory")]
    InMemory,
    #[serde(rename = "24h")]
    H24,
}

impl PromptCacheTtl {
    /// `cache_control.ttl` on the Messages API; `None` for a value that API does not take.
    pub fn to_messages_api(self) -> Option<&'static str> {
        match self {
            Self::M5 => Some("5m"),
            Self::H1 => Some("1h"),
            Self::InMemory | Self::H24 => None,
        }
    }

    /// `prompt_cache_retention` on the Responses API; `None` for a value that API does not take.
    pub fn to_responses_api(self) -> Option<crate::rs::PromptCacheRetention> {
        match self {
            Self::InMemory => Some(crate::rs::PromptCacheRetention::InMemory),
            Self::H24 => Some(crate::rs::PromptCacheRetention::Hours24),
            Self::M5 | Self::H1 => None,
        }
    }

    /// Why this value has no effect on `backend`, naming what it does take; `None` when it is sent.
    pub fn unsupported_reason(self, backend: &ApiBackend) -> Option<&'static str> {
        match backend {
            ApiBackend::Messages if self.to_messages_api().is_none() => {
                Some("the messages backend accepts \"5m\" or \"1h\"; no cache lifetime is sent")
            }
            ApiBackend::Responses if self.to_responses_api().is_none() => Some(
                "the responses backend accepts \"in_memory\" or \"24h\"; no cache lifetime is sent",
            ),
            ApiBackend::ChatCompletions => {
                Some("the chat_completions backend has no cache lifetime; nothing is sent")
            }
            ApiBackend::Messages | ApiBackend::Responses => None,
        }
    }
}

/// Sampling client configuration (API key excluded; that stays in the client).
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SamplingConfig {
    pub base_url: String,
    /// Local directory containing the mTLS client identity for this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtls_cert_dir: Option<std::path::PathBuf>,
    /// Prompt-cache lifetime of this model entry; a model switch replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl: Option<PromptCacheTtl>,
    pub model: String,
    pub max_completion_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    /// Model-resolved general retry budget paired with the rate-limit ceiling below; a spawned subagent inherits it from the parent's live config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    /// Model-resolved total-attempt ceiling for rate-limited requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_retry_threshold: Option<u32>,
    /// Which API backend to use for this model
    #[serde(default)]
    pub api_backend: ApiBackend,
    /// Extra headers to send with requests (e.g., for bring-your-own-key (BYOK) scenarios).
    #[serde(default, skip_serializing_if = "indexmap::IndexMap::is_empty")]
    pub extra_headers: indexmap::IndexMap<String, String>,
    /// Query parameters folded into every request URL (percent-encoded).
    #[serde(default, skip_serializing_if = "indexmap::IndexMap::is_empty")]
    pub query_params: indexmap::IndexMap<String, String>,
    /// Header name to environment variable; only the mapping persists, not the resolved secret.
    #[serde(default, skip_serializing_if = "indexmap::IndexMap::is_empty")]
    pub env_http_headers: indexmap::IndexMap<String, String>,
    /// Total context window size in tokens; auto-compact thresholds derive from it.
    pub context_window: NonZeroU64,
    /// Provider request-body cap, already defaulted from `api_backend` by model resolution; `None` budgets to 50 MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<NonZeroU64>,
    /// Reasoning effort level for reasoning models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Responses API `reasoning.summary`; `None` keeps the request builder's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_summary: Option<ReasoningSummary>,
    /// When true, inject `stream_tool_calls: true` into the Responses API request body so the upstream emits per-chunk argument deltas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_tool_calls: Option<bool>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for SamplingConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            base_url,
            mtls_cert_dir,
            prompt_cache_ttl,
            model,
            max_completion_tokens,
            temperature,
            top_p,
            max_retries,
            rate_limit_retry_threshold,
            api_backend,
            extra_headers,
            query_params,
            env_http_headers,
            context_window,
            max_request_bytes,
            reasoning_effort,
            reasoning_summary,
            stream_tool_calls,
        } = self;
        f.debug_struct("SamplingConfig")
            .field("base_url", &fuigo_auth::redact_url(base_url))
            .field("mtls_cert_dir", mtls_cert_dir)
            .field("prompt_cache_ttl", prompt_cache_ttl)
            .field("model", model)
            .field("max_completion_tokens", max_completion_tokens)
            .field("temperature", temperature)
            .field("top_p", top_p)
            .field("max_retries", max_retries)
            .field("rate_limit_retry_threshold", rate_limit_retry_threshold)
            .field("api_backend", api_backend)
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
            .field("max_request_bytes", max_request_bytes)
            .field("reasoning_effort", reasoning_effort)
            .field("reasoning_summary", reasoning_summary)
            .field("stream_tool_calls", stream_tool_calls)
            .finish()
    }
}

impl Default for SamplingConfig {
    /// Empty defaults so construction sites (tests especially) can use `..Default::default()` and new fields don't ripple through every literal.
    /// `context_window` defaults to the inert minimum; real configs must set it.
    fn default() -> Self {
        Self {
            base_url: String::new(),
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
            model: String::new(),
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            max_retries: None,
            rate_limit_retry_threshold: None,
            api_backend: ApiBackend::default(),
            extra_headers: indexmap::IndexMap::new(),
            query_params: indexmap::IndexMap::new(),
            env_http_headers: indexmap::IndexMap::new(),
            context_window: NonZeroU64::MIN,
            max_request_bytes: None,
            reasoning_effort: None,
            reasoning_summary: None,
            stream_tool_calls: None,
        }
    }
}

// ============ Responses API wrapper ============

/// Wrapper around `async_openai::types::responses::CreateResponse` that adds custom header fields for Ferrox Labs request tracking.
/// It mirrors the header fields on `ChatCompletionRequest`.
#[derive(Debug, Clone, Default)]
pub struct CreateResponseWrapper {
    /// Carried from the caller's estimate, never serialized.
    pub input_estimate_and_window: Option<(u64, u64)>,
    /// The inner Responses API request.
    pub inner: crate::rs::CreateResponse,

    /// Custom header: conversation ID for tracking.
    pub x_fuigo_conv_id: Option<String>,

    /// Custom header: request ID for tracking.
    pub x_fuigo_req_id: Option<String>,

    pub x_fuigo_session_id: Option<String>,
    pub x_fuigo_turn_idx: Option<String>,
    pub x_fuigo_transient_retry: Option<String>,
    pub x_fuigo_agent_id: Option<String>,
    pub x_fuigo_deployment_id: Option<String>,
    pub x_fuigo_user_id: Option<String>,

    /// Optional tracing context (e.g., where to persist the finalized request payload).
    pub trace: Option<Box<dyn TraceContext>>,

    /// Ferrox Labs-specific tool definitions that can't be expressed via `async_openai`'s `rs::Tool` enum (e.g., `x_search`).
    /// They are injected as raw JSON into the serialized request body's `tools` array.
    pub extra_tool_entries: Vec<serde_json::Value>,

    /// Carried from [`ConversationRequest::suppress_reasoning_summary`]: a non-interactive session never sends
    /// `reasoning.summary`, so a per-model `reasoning_summary` override must not re-add it.
    pub suppress_reasoning_summary: bool,
}

impl CreateResponseWrapper {
    pub fn new(inner: crate::rs::CreateResponse) -> Self {
        Self {
            inner,
            input_estimate_and_window: None,
            x_fuigo_conv_id: None,
            x_fuigo_req_id: None,
            x_fuigo_session_id: None,
            x_fuigo_turn_idx: None,
            x_fuigo_transient_retry: None,
            x_fuigo_agent_id: None,
            x_fuigo_deployment_id: None,
            x_fuigo_user_id: None,
            trace: None,
            extra_tool_entries: vec![],
            suppress_reasoning_summary: false,
        }
    }

    pub fn with_conv_id(mut self, conv_id: impl Into<String>) -> Self {
        self.x_fuigo_conv_id = Some(conv_id.into());
        self
    }

    pub fn with_req_id(mut self, req_id: impl Into<String>) -> Self {
        self.x_fuigo_req_id = Some(req_id.into());
        self
    }

    pub fn with_trace(mut self, trace: impl TraceContext + 'static) -> Self {
        self.trace = Some(Box::new(trace));
        self
    }
}

impl From<crate::rs::CreateResponse> for CreateResponseWrapper {
    fn from(inner: crate::rs::CreateResponse) -> Self {
        Self::new(inner)
    }
}

// ============ Messages API wrapper ============

/// Wrapper around `MessagesRequest` that adds custom header fields for Ferrox Labs request tracking, analogous to `CreateResponseWrapper`.
#[derive(Debug, Clone, Default)]
pub struct MessagesRequestWrapper {
    /// The inner Messages API request.
    pub inner: crate::messages::MessagesRequest,

    /// Custom header: conversation ID for tracking.
    pub x_fuigo_conv_id: Option<String>,

    /// Custom header: request ID for tracking.
    pub x_fuigo_req_id: Option<String>,

    pub x_fuigo_session_id: Option<String>,
    pub x_fuigo_turn_idx: Option<String>,
    pub x_fuigo_transient_retry: Option<String>,
    pub x_fuigo_agent_id: Option<String>,
    pub x_fuigo_deployment_id: Option<String>,
    pub x_fuigo_user_id: Option<String>,

    /// Optional tracing context (e.g., where to persist the finalized request payload).
    pub trace: Option<Box<dyn TraceContext>>,
}

impl MessagesRequestWrapper {
    pub fn new(inner: crate::messages::MessagesRequest) -> Self {
        Self {
            inner,
            x_fuigo_conv_id: None,
            x_fuigo_req_id: None,
            x_fuigo_session_id: None,
            x_fuigo_turn_idx: None,
            x_fuigo_transient_retry: None,
            x_fuigo_agent_id: None,
            x_fuigo_deployment_id: None,
            x_fuigo_user_id: None,
            trace: None,
        }
    }

    pub fn with_conv_id(mut self, conv_id: impl Into<String>) -> Self {
        self.x_fuigo_conv_id = Some(conv_id.into());
        self
    }

    pub fn with_req_id(mut self, req_id: impl Into<String>) -> Self {
        self.x_fuigo_req_id = Some(req_id.into());
        self
    }

    pub fn with_trace(mut self, trace: impl TraceContext + 'static) -> Self {
        self.trace = Some(Box::new(trace));
        self
    }
}

impl From<crate::messages::MessagesRequest> for MessagesRequestWrapper {
    fn from(inner: crate::messages::MessagesRequest) -> Self {
        Self::new(inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reasoning_effort_serde_lowercase_round_trip() {
        for v in [
            ReasoningEffort::None,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Xhigh,
            ReasoningEffort::Max,
        ] {
            let json = serde_json::to_string(&v).unwrap();
            assert_eq!(json, format!("\"{}\"", v.as_str()), "serialize {v:?}");
            let back: ReasoningEffort = serde_json::from_str(&json).unwrap();
            assert_eq!(back, v, "round-trip {v:?}");
        }
        assert!(serde_json::from_str::<ReasoningEffort>("\"BOGUS\"").is_err());
    }

    /// A hand-edited `config.toml` or a custom-model JSON may spell an effort `High` or `XHIGH`;
    /// `FromStr` always accepted that, and deserialization must agree with it.
    #[test]
    fn reasoning_effort_deserialize_is_case_insensitive() {
        for (raw, want) in [
            ("High", ReasoningEffort::High),
            ("XHIGH", ReasoningEffort::Xhigh),
            ("Max", ReasoningEffort::Max),
            ("mEdIuM", ReasoningEffort::Medium),
            ("NONE", ReasoningEffort::None),
        ] {
            let json = serde_json::to_string(raw).unwrap();
            assert_eq!(
                serde_json::from_str::<ReasoningEffort>(&json).unwrap(),
                want,
                "json {raw}"
            );
        }
        let err = serde_json::from_str::<ReasoningEffort>("\"loud\"").unwrap_err();
        assert!(
            err.to_string().contains("invalid reasoning effort"),
            "{err}"
        );
        assert!(serde_json::from_str::<ReasoningEffort>("7").is_err());
    }

    #[test]
    fn reasoning_effort_from_str_parses_max_and_xhigh_as_distinct_tiers() {
        assert_eq!(
            "max".parse::<ReasoningEffort>().unwrap(),
            ReasoningEffort::Max
        );
        assert_eq!(
            "xhigh".parse::<ReasoningEffort>().unwrap(),
            ReasoningEffort::Xhigh
        );
    }

    #[test]
    fn parse_canonical_effort_token_helper() {
        assert_eq!(
            parse_canonical_effort_token("max"),
            Some(ReasoningEffort::Max)
        );
        assert_eq!(
            parse_canonical_effort_token("high"),
            Some(ReasoningEffort::High)
        );
        assert!(parse_canonical_effort_token("deep").is_none());
        assert!(parse_canonical_effort_token("bogus").is_none());
    }

    #[test]
    fn reasoning_effort_option_deserializes_bare_string() {
        let opt: ReasoningEffortOption = serde_json::from_value(json!("xhigh")).unwrap();
        assert_eq!(
            opt,
            ReasoningEffortOption {
                id: "xhigh".to_string(),
                value: ReasoningEffort::Xhigh,
                label: "Xhigh".to_string(),
                description: None,
                default: false,
            }
        );
    }

    #[test]
    fn reasoning_effort_option_table_defaults_id_and_label_from_value() {
        let opt: ReasoningEffortOption =
            serde_json::from_value(json!({ "value": "high" })).unwrap();
        assert_eq!(opt.id, "high");
        assert_eq!(opt.label, "High");
        assert_eq!(opt.value, ReasoningEffort::High);
        assert!(!opt.default);
    }

    #[test]
    fn reasoning_effort_option_table_honors_explicit_fields() {
        let opt: ReasoningEffortOption = serde_json::from_value(json!({
            "id": "deep",
            "value": "xhigh",
            "label": "Deep",
            "description": "Maximum reasoning",
            "default": true,
        }))
        .unwrap();
        assert_eq!(opt.id, "deep");
        assert_eq!(opt.value, ReasoningEffort::Xhigh);
        assert_eq!(opt.label, "Deep");
        assert_eq!(opt.description.as_deref(), Some("Maximum reasoning"));
        assert!(opt.default);
    }

    #[test]
    fn parse_reasoning_efforts_meta_absent_is_none() {
        assert!(parse_reasoning_efforts_meta(None).is_none());
        assert!(
            parse_reasoning_efforts_meta(Some(
                json!({ "agentType": "fuigo" }).as_object().unwrap()
            ))
            .is_none()
        );
    }

    #[test]
    fn parse_reasoning_efforts_meta_skips_invalid_value() {
        let meta = json!({
            REASONING_EFFORTS_META_KEY: [
                { "value": "high" },
                { "value": "quantum" },
                "low",
            ]
        })
        .as_object()
        .cloned()
        .unwrap();
        let parsed = parse_reasoning_efforts_meta(Some(&meta)).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].value, ReasoningEffort::High);
        assert_eq!(parsed[1].value, ReasoningEffort::Low);
    }

    #[test]
    fn parse_reasoning_efforts_meta_present_but_unusable_is_none() {
        // An empty array, a non-array, and an array whose every entry fails to parse all collapse to `None`
        // Consumers then fall back exactly as they do for an absent key
        for meta in [
            json!({ REASONING_EFFORTS_META_KEY: [] }),
            json!({ REASONING_EFFORTS_META_KEY: "nope" }),
            json!({ REASONING_EFFORTS_META_KEY: [{ "value": "quantum" }] }),
        ] {
            let meta = meta.as_object().cloned().unwrap();
            assert!(
                parse_reasoning_efforts_meta(Some(&meta)).is_none(),
                "expected None for {meta:?}"
            );
        }
    }

    #[test]
    fn reasoning_efforts_meta_value_round_trips() {
        let opts = vec![
            ReasoningEffortOption {
                id: "deep".to_string(),
                value: ReasoningEffort::Xhigh,
                label: "Deep".to_string(),
                description: Some("Maximum reasoning".to_string()),
                default: true,
            },
            ReasoningEffortOption {
                id: "balanced".to_string(),
                value: ReasoningEffort::Medium,
                label: "Balanced".to_string(),
                description: None,
                default: false,
            },
        ];
        let meta = json!({ REASONING_EFFORTS_META_KEY: reasoning_efforts_meta_value(&opts) })
            .as_object()
            .cloned()
            .unwrap();
        assert_eq!(parse_reasoning_efforts_meta(Some(&meta)).unwrap(), opts);
    }

    #[test]
    fn compactions_remaining_resolve_covers_all_variants() {
        assert_eq!(CompactionsRemaining::Dynamic(false).resolve(false), None);
        assert_eq!(CompactionsRemaining::Dynamic(false).resolve(true), None);
        assert_eq!(CompactionsRemaining::Dynamic(true).resolve(false), Some(1));
        assert_eq!(CompactionsRemaining::Dynamic(true).resolve(true), Some(0));
        assert_eq!(CompactionsRemaining::Fixed(1).resolve(false), Some(1));
        assert_eq!(CompactionsRemaining::Fixed(1).resolve(true), Some(1));
    }

    #[test]
    fn compactions_remaining_untagged_serde_prefers_dynamic_for_bools() {
        assert_eq!(
            serde_json::from_str::<CompactionsRemaining>("true").unwrap(),
            CompactionsRemaining::Dynamic(true)
        );
        assert_eq!(
            serde_json::from_str::<CompactionsRemaining>("false").unwrap(),
            CompactionsRemaining::Dynamic(false)
        );
        assert_eq!(
            serde_json::from_str::<CompactionsRemaining>("1").unwrap(),
            CompactionsRemaining::Fixed(1)
        );
    }

    #[test]
    fn parse_reasoning_effort_meta_handles_all_inputs() {
        let as_map = |v: serde_json::Value| v.as_object().cloned().unwrap();
        assert_eq!(parse_reasoning_effort_meta(None), None);
        let empty = as_map(serde_json::json!({}));
        assert_eq!(parse_reasoning_effort_meta(Some(&empty)), None);
        let ok = as_map(serde_json::json!({"reasoningEffort": "xhigh"}));
        assert_eq!(
            parse_reasoning_effort_meta(Some(&ok)),
            Some(ReasoningEffort::Xhigh)
        );
        let bad_type = as_map(serde_json::json!({"reasoningEffort": 3}));
        assert_eq!(parse_reasoning_effort_meta(Some(&bad_type)), None);
        let unknown = as_map(serde_json::json!({"reasoningEffort": "ULTRA"}));
        assert_eq!(parse_reasoning_effort_meta(Some(&unknown)), None);
    }

    #[test]
    fn test_chat_text_content_serialization() {
        let test = vec![ChatContentBlock::Text {
            text: "Hello World!".to_string(),
        }];

        let json = serde_json::to_string(&test).unwrap();
        assert_eq!(json, r#"[{"type":"text","text":"Hello World!"}]"#);
    }

    #[test]
    fn test_chat_all_content_serialization() {
        let test = vec![
            ChatContentBlock::ImageUrl {
                image_url: ImageUrl {
                    url: "https://www.test.com".to_string(),
                },
            },
            ChatContentBlock::Text {
                text: "Hello".to_string(),
            },
        ];

        let json = serde_json::to_string(&test).unwrap();
        assert_eq!(
            json,
            r#"[{"type":"image_url","image_url":{"url":"https://www.test.com"}},{"type":"text","text":"Hello"}]"#
        );
    }

    #[test]
    fn test_content_string_deserialization() {
        let expected_contents = vec!["", "Hello world!"];

        for expected_content in expected_contents {
            let json = format!(r#"{{"content":"{}","role":"assistant"}}"#, expected_content);

            let msg: ChatRequestMessage = serde_json::from_str(&json)
                .unwrap_or_else(|_| panic!("Should deserialize {}", expected_content));

            let blocks = msg.content.blocks();
            assert_eq!(blocks.len(), 1);
            match &blocks[0] {
                ChatContentBlock::Text { text } => assert_eq!(text, expected_content),
                _ => panic!("Expected empty Text block"),
            }
        }
    }

    #[test]
    fn test_chat_chunk_delta_deserialize_with_null_tool_calls() {
        let delta_json = r#"{
            "reasoning": null,
            "reasoning_details": [],
            "content": "",
            "function_call": null,
            "refusal": null,
            "role": "assistant",
            "tool_calls": null
        }"#;

        let result = serde_json::from_str::<ChatChunkDelta>(delta_json);
        assert!(result.is_ok(), "Failed to deserialize: {:?}", result.err());

        let delta = result.unwrap();
        assert_eq!(delta.role, Some(Role::Assistant));
        assert_eq!(delta.content, Some("".to_string()));
        assert!(delta.tool_calls.is_empty());
        assert_eq!(delta.reasoning, None);
    }

    /// Ollama streams reasoning as `reasoning`; it parses, and a non-string value never fails the chunk.
    #[test]
    fn chat_chunk_delta_parses_ollama_reasoning_field() {
        let ollama = r#"{"role":"assistant","content":"","reasoning":"Okay"}"#;
        let delta: ChatChunkDelta = serde_json::from_str(ollama).unwrap();
        assert_eq!(delta.reasoning.as_deref(), Some("Okay"));
        assert_eq!(delta.reasoning_content, None);

        let both = r#"{"reasoning_content":"rc","reasoning":"r"}"#;
        let delta: ChatChunkDelta = serde_json::from_str(both).unwrap();
        assert_eq!(delta.reasoning_content.as_deref(), Some("rc"));
        assert_eq!(delta.reasoning.as_deref(), Some("r"));

        let object = r#"{"content":"hi","reasoning":{"effort":"low"}}"#;
        let delta: ChatChunkDelta = serde_json::from_str(object).unwrap();
        assert_eq!(delta.reasoning, None);
        assert_eq!(delta.content.as_deref(), Some("hi"));
    }

    /// Regression test: cloning `Box<dyn TraceContext>` must not infinitely recurse.
    ///
    /// The blanket `impl<T: Clone + ...> TraceContext for T` applies to `Box<dyn TraceContext>` itself.
    /// Without the dereference in `Clone for Box<dyn TraceContext>`, `self.clone_box()` resolves to the blanket impl's method via auto-deref.
    /// That skips vtable dispatch, so `clone()` calls `clone_box()` calls `clone()` until the stack overflows.
    #[test]
    fn clone_box_dyn_trace_context_does_not_recurse() {
        #[derive(Debug, Clone)]
        struct TestTrace(String);

        let trace: Box<dyn TraceContext> = Box::new(TestTrace("hello".into()));
        let cloned = trace.clone();

        // Verify the clone produced a valid TraceContext with the same data.
        // `as_any()` must be called through `&dyn TraceContext` (not on the Box directly) to use vtable dispatch rather than the blanket impl
        let inner: &dyn TraceContext = &*trace;
        let original = inner.as_any().downcast_ref::<TestTrace>().unwrap();

        let cloned_inner_ref: &dyn TraceContext = &*cloned;
        let cloned_inner = cloned_inner_ref
            .as_any()
            .downcast_ref::<TestTrace>()
            .unwrap();
        assert_eq!(original.0, cloned_inner.0);
    }

    /// Verify that cloning a `ChatCompletionRequest` with a trace does not recurse.
    #[test]
    fn clone_chat_completion_request_with_trace() {
        #[derive(Debug, Clone)]
        struct TestTrace(String);

        let mut request = ChatCompletionRequest::new("test-model", vec![]);
        request.trace = Some(Box::new(TestTrace("trace-data".into())));

        let cloned = request.clone();
        assert!(cloned.trace.is_some());

        let cloned_trace = cloned.trace.unwrap();
        let inner: &dyn TraceContext = &*cloned_trace;
        let downcast = inner.as_any().downcast_ref::<TestTrace>().unwrap();
        assert_eq!(downcast.0, "trace-data");
    }
}

#[cfg(test)]
mod finish_reason_tests {
    use super::*;

    /// `finish_reason` is the provider's vocabulary, not ours: OpenAI-compatible gateways emit
    /// values OpenAI never defined. An unmodelled one must not discard an already-billed response,
    /// and the wire string must survive so the next incident is diagnosable from logs alone.
    #[test]
    fn finish_reason_deserializes_all_known_values_and_catches_unknown() {
        let parse = |raw: &str| -> FinishReason {
            serde_json::from_str(&format!("\"{raw}\""))
                .unwrap_or_else(|e| panic!("finish_reason {raw:?} must parse: {e}"))
        };
        assert!(matches!(parse("stop"), FinishReason::Stop));
        assert!(matches!(parse("length"), FinishReason::Length));
        assert!(matches!(parse("tool_calls"), FinishReason::ToolCalls));
        assert!(matches!(
            parse("content_filter"),
            FinishReason::ContentFilter
        ));
        assert!(matches!(parse("function_call"), FinishReason::FunctionCall));
        match parse("guardrail_intervened") {
            FinishReason::Unknown(s) => assert_eq!(s, "guardrail_intervened"),
            other => panic!("unknown value must preserve the wire string, got {other:?}"),
        }
        assert_eq!(FinishReason::ToolCalls.wire_str(), "tool_calls");
        assert_eq!(FinishReason::Unknown("eos".to_owned()).wire_str(), "eos");
        assert_eq!(
            serde_json::to_string(&FinishReason::Unknown("eos".to_owned())).unwrap(),
            "\"eos\"",
            "the catch-all must re-serialize the wire string faithfully"
        );
        // And through the `Option<FinishReason>` field it is parsed from in production.
        let choice: ChatChunkChoice =
            serde_json::from_str(r#"{"index":0,"delta":{},"finish_reason":"mystery"}"#)
                .expect("chunk choice must parse");
        assert_eq!(choice.finish_reason.expect("present").wire_str(), "mystery");
        // A non-string finish_reason is malformed, not a new variant.
        assert!(
            serde_json::from_str::<ChatChunkChoice>(r#"{"index":0,"delta":{},"finish_reason":7}"#)
                .is_err()
        );
    }

    #[test]
    fn context_window_meta_helpers_parse_and_round_trip() {
        let windows = [
            NonZeroU64::new(100_000).unwrap(),
            NonZeroU64::new(400_000).unwrap(),
        ];
        let meta = serde_json::json!({
            CONTEXT_WINDOWS_META_KEY: context_windows_meta_value(&windows),
            CONTEXT_WINDOW_META_KEY: context_window_meta_value(windows[1]),
        })
        .as_object()
        .cloned();
        assert_eq!(
            parse_context_windows_meta(meta.as_ref()),
            Some(windows.to_vec())
        );
        assert_eq!(parse_context_window_meta(meta.as_ref()), Some(windows[1]));
    }

    #[test]
    fn context_window_meta_helpers_ignore_unusable_values() {
        for bad in [
            serde_json::json!({ CONTEXT_WINDOWS_META_KEY: "nope" }),
            serde_json::json!({ CONTEXT_WINDOWS_META_KEY: [] }),
            serde_json::json!({ CONTEXT_WINDOWS_META_KEY: [0, -5, "x"] }),
        ] {
            assert_eq!(parse_context_windows_meta(bad.as_object()), None);
        }
        for bad in [
            serde_json::json!({ CONTEXT_WINDOW_META_KEY: 0 }),
            serde_json::json!({ CONTEXT_WINDOW_META_KEY: "1m" }),
            serde_json::json!({ CONTEXT_WINDOW_META_KEY: -1 }),
        ] {
            assert_eq!(parse_context_window_meta(bad.as_object()), None);
        }
        // Zeros and junk inside an otherwise valid list are skipped
        let meta = serde_json::json!({ CONTEXT_WINDOWS_META_KEY: [0, 256000, "x"] });
        assert_eq!(
            parse_context_windows_meta(meta.as_object()),
            Some(vec![NonZeroU64::new(256_000).unwrap()])
        );
    }
}
