use super::*;

/// Which `thinking` request shape a Messages model accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingGeneration {
    /// Claude 4.6 and newer, aliases, and non-Claude ids routed over Messages: adaptive thinking plus `output_config.effort`.
    Adaptive,
    /// Claude Opus 4.5: `thinking.enabled` with `budget_tokens`, and it also takes `output_config.effort` (up to "high").
    /// It is the only budget-thinking model that accepts the effort parameter.
    BudgetWithEffort,
    /// Claude 3.7, 4.0, 4.1 and Sonnet/Haiku 4.5: `thinking.enabled` with `budget_tokens` only. These models reject `effort`.
    Budget,
    /// Other `claude-3*` models: no thinking and no effort.
    None,
}

/// `model` from its `claude-` on, lower case, with `4.6` spelled `4-6`: providers put a prefix before the name
/// (`anthropic/`, `us.anthropic.`) and some write the version with a dot.
fn claude_id(model: &str) -> String {
    let lower = model.to_ascii_lowercase().replace('.', "-");
    lower[lower.find("claude-").unwrap_or(0)..].to_string()
}

pub fn thinking_generation(model: &str) -> ThinkingGeneration {
    let id = claude_id(model);
    if id.starts_with("claude-opus-4-5") {
        return ThinkingGeneration::BudgetWithEffort;
    }
    if id.starts_with("claude-3-7") {
        return ThinkingGeneration::Budget;
    }
    if id.starts_with("claude-3") {
        return ThinkingGeneration::None;
    }
    // `claude-<family>-4-<rest>`: rest is a minor 0/1/5 or a YYYYMMDD snapshot for 4.0.
    if id.starts_with("claude-")
        && let Some((_, rest)) = id.split_once("-4-")
        && (rest.starts_with(['0', '1', '5'])
            || rest
                .get(..8)
                .is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit())))
    {
        return ThinkingGeneration::Budget;
    }
    ThinkingGeneration::Adaptive
}

/// Marks the last block that can carry one, scanning back past `Thinking`, which the API rejects a breakpoint on.
fn mark_message_cache_breakpoint(
    msg: &mut crate::messages::Message,
    mark: &crate::messages::CacheControl,
) -> bool {
    use crate::messages::{ContentBlock, MessageContent};

    match &mut msg.content {
        MessageContent::Blocks(blocks) => {
            for block in blocks.iter_mut().rev() {
                let cache_control = match block {
                    ContentBlock::Text { cache_control, .. }
                    | ContentBlock::ToolResult { cache_control, .. }
                    | ContentBlock::Image { cache_control, .. }
                    | ContentBlock::ToolUse { cache_control, .. } => cache_control,
                    ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {
                        continue;
                    }
                };
                *cache_control = Some(mark.clone());
                return true;
            }
            false
        }
        // Plain text cannot carry a breakpoint, so promote it to block form.
        MessageContent::Text(text) => {
            let text = std::mem::take(text);
            msg.content = MessageContent::Blocks(vec![ContentBlock::Text {
                text,
                cache_control: Some(mark.clone()),
            }]);
            true
        }
    }
}

/// An entry is written only at a breakpoint, so marking the system prompt alone leaves the transcript uncached.
/// The third covers a turn that appends more than the API's 20 block lookback.
/// The fourth slot stays free: a gateway that turns on automatic caching takes it, and five is rejected outright.
fn apply_cache_breakpoints(
    system_blocks: &mut [crate::messages::TextBlock],
    messages: &mut [crate::messages::Message],
    mark: &crate::messages::CacheControl,
) {
    use crate::messages::MessageRole;

    if let Some(last) = system_blocks.last_mut() {
        last.cache_control = Some(mark.clone());
    }

    let tip = (0..messages.len())
        .rev()
        .find(|&i| mark_message_cache_breakpoint(&mut messages[i], mark));

    // Where the previous request ended
    // A turn can append several user messages in a row, so skip the whole trailing run rather than a neighbour of the tip
    if let Some(tip) = tip
        && let Some(prev) = messages[..tip]
            .iter()
            .rposition(|m| matches!(m.role, MessageRole::Assistant))
            .and_then(|assistant| {
                messages[..assistant]
                    .iter()
                    .rposition(|m| matches!(m.role, MessageRole::User))
            })
    {
        mark_message_cache_breakpoint(&mut messages[prev], mark);
    }
}

pub fn build_messages_request(req: &ConversationRequest) -> crate::messages::MessagesRequest {
    use crate::messages::{
        ContentBlock, ImageSource, Message, MessageContent, MessageRole, MessagesRequest,
        OutputConfig, SystemParam, TextBlock, ToolChoiceParam, ToolParam, ToolResultContent,
    };

    let mut system_blocks: Vec<TextBlock> = Vec::new();
    let mut messages: Vec<Message> = Vec::new();
    let mut pending_assistant: Vec<ContentBlock> = Vec::new();
    let mut pending_tool_results: Vec<ContentBlock> = Vec::new();

    let sanitize_tool_call_id = |id: &str| -> String {
        id.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };

    let content_parts_to_anthropic_blocks = |parts: &[ContentPart]| -> Vec<ContentBlock> {
        parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => ContentBlock::Text {
                    text: text.as_ref().to_owned(),
                    cache_control: None,
                },
                ContentPart::Image { url } => {
                    if url.starts_with("data:") {
                        if let Some((header, data)) = url.split_once(',') {
                            let media_type = header
                                .strip_prefix("data:")
                                .and_then(|h| h.strip_suffix(";base64"))
                                .unwrap_or("image/png")
                                .to_string();
                            ContentBlock::Image {
                                source: ImageSource::Base64 {
                                    media_type,
                                    data: data.to_string(),
                                },
                                cache_control: None,
                            }
                        } else {
                            // Malformed data URI, treat as text
                            ContentBlock::Text {
                                text: format!("[invalid image: {}]", url),
                                cache_control: None,
                            }
                        }
                    } else if url.starts_with("http://") || url.starts_with("https://") {
                        ContentBlock::Image {
                            source: ImageSource::Url {
                                url: url.as_ref().to_owned(),
                            },
                            cache_control: None,
                        }
                    } else {
                        // Unknown format, treat as text
                        ContentBlock::Text {
                            text: format!("[image: {}]", url),
                            cache_control: None,
                        }
                    }
                }
            })
            .collect()
    };

    let flush_assistant = |pending: &mut Vec<ContentBlock>, msgs: &mut Vec<Message>| {
        if !pending.is_empty() {
            msgs.push(Message {
                role: MessageRole::Assistant,
                content: MessageContent::Blocks(pending.clone()),
            });
            pending.clear();
        }
    };

    let flush_tool_results = |pending: &mut Vec<ContentBlock>, msgs: &mut Vec<Message>| {
        if !pending.is_empty() {
            msgs.push(Message {
                role: MessageRole::User,
                content: MessageContent::Blocks(pending.clone()),
            });
            pending.clear();
        }
    };

    // A model id with the spelling differences between an alias and its wire name removed: case, a `provider/` prefix,
    // `.` vs `-`, `-latest`, and a trailing snapshot date (`-20250929` or `-2025-09-29`)
    fn same_model_family(id: &str) -> String {
        let id = id
            .rsplit('/')
            .next()
            .unwrap_or(id)
            .to_ascii_lowercase()
            .replace('.', "-");
        let id = id.strip_suffix("-latest").unwrap_or(&id);
        let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
        let parts: Vec<&str> = id.split('-').collect();
        let n = parts.len();
        let keep = if n > 1 && digits(parts[n - 1], 8) {
            n - 1
        } else if n > 3
            && digits(parts[n - 3], 4)
            && digits(parts[n - 2], 2)
            && digits(parts[n - 1], 2)
        {
            n - 3
        } else {
            n
        };
        parts[..keep].join("-")
    }

    // Reasoning text from another model's turn that carries no signature (Chat Completions `reasoning_content`, kept
    // across a model switch) is rejected by the Messages API as a `thinking` block; the model that produced it gets it back
    let mut foreign_unsigned = vec![false; req.items.len()];
    let mut owner: Option<&str> = None;
    for (index, item) in req.items.iter().enumerate().rev() {
        match item {
            ConversationItem::Assistant(a) => owner = a.model_id.as_deref(),
            ConversationItem::Reasoning(r) => {
                foreign_unsigned[index] = r.encrypted_content.as_deref().is_none_or(str::is_empty)
                    && owner
                        .zip(req.model.as_deref())
                        .is_some_and(|(o, m)| same_model_family(o) != same_model_family(m));
            }
            ConversationItem::User(_) | ConversationItem::System(_) => owner = None,
            _ => {}
        }
    }

    for (index, item) in req.items.iter().enumerate() {
        match item {
            ConversationItem::System(s) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                flush_tool_results(&mut pending_tool_results, &mut messages);
                system_blocks.push(TextBlock {
                    r#type: "text".to_string(),
                    text: s.content.as_ref().to_owned(),
                    cache_control: None,
                });
            }
            ConversationItem::User(u) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                flush_tool_results(&mut pending_tool_results, &mut messages);
                let blocks = content_parts_to_anthropic_blocks(&u.content);
                messages.push(Message {
                    role: MessageRole::User,
                    content: MessageContent::Blocks(blocks),
                });
            }
            ConversationItem::Assistant(a) => {
                flush_tool_results(&mut pending_tool_results, &mut messages);

                if !a.content.is_empty() {
                    pending_assistant.push(ContentBlock::Text {
                        text: a.content.as_ref().to_owned(),
                        cache_control: None,
                    });
                }

                for tc in &a.tool_calls {
                    let input =
                        serde_json::from_str(&tc.arguments).unwrap_or(serde_json::json!({}));
                    pending_assistant.push(ContentBlock::ToolUse {
                        id: sanitize_tool_call_id(&tc.id),
                        name: tc.name.clone(),
                        input,
                        cache_control: None,
                    });
                }
            }
            ConversationItem::ToolResult(t) => {
                flush_assistant(&mut pending_assistant, &mut messages);
                let content = if t.images.is_empty() {
                    ToolResultContent::Text(t.content.as_ref().to_owned())
                } else {
                    let mut blocks = vec![ContentBlock::Text {
                        text: t.content.as_ref().to_owned(),
                        cache_control: None,
                    }];
                    for img in &t.images {
                        if let ContentPart::Image { url } = img {
                            let source = if let Some(rest) = url.strip_prefix("data:") {
                                if let Some((media_type, data)) = rest.split_once(";base64,") {
                                    ImageSource::Base64 {
                                        media_type: media_type.to_string(),
                                        data: data.to_string(),
                                    }
                                } else {
                                    ImageSource::Url {
                                        url: url.as_ref().to_owned(),
                                    }
                                }
                            } else {
                                ImageSource::Url {
                                    url: url.as_ref().to_owned(),
                                }
                            };
                            blocks.push(ContentBlock::Image {
                                source,
                                cache_control: None,
                            });
                        }
                    }
                    ToolResultContent::Blocks(blocks)
                };
                pending_tool_results.push(ContentBlock::ToolResult {
                    tool_use_id: sanitize_tool_call_id(&t.tool_call_id),
                    content,
                    cache_control: None,
                });
            }
            // No native equivalent, so emit synthetic text to retain context.
            ConversationItem::BackendToolCall(b) => {
                flush_tool_results(&mut pending_tool_results, &mut messages);
                pending_assistant.push(ContentBlock::Text {
                    text: b.text_summary(),
                    cache_control: None,
                });
            }
            // `tco_*` blobs carry only `signature`; real reasoning sets `thinking`
            ConversationItem::Reasoning(r) => {
                flush_tool_results(&mut pending_tool_results, &mut messages);
                // A redacted item replays as `redacted_thinking`: its opaque blob goes back unchanged
                if is_redacted_thinking_item(r) {
                    if let Some(data) = r.encrypted_content.as_deref().filter(|d| !d.is_empty()) {
                        pending_assistant.push(ContentBlock::RedactedThinking {
                            data: data.to_owned(),
                        });
                    }
                    continue;
                }
                // An `rs_...` id marks an OpenAI Responses reasoning item: its `encrypted_content` is not an
                // Anthropic signature and the Messages API would reject it
                if r.id.starts_with("rs_")
                    || is_display_only_reasoning_item(r)
                    || foreign_unsigned[index]
                {
                    continue;
                }
                let thinking = reasoning_item_text(r);
                let signature = r
                    .encrypted_content
                    .as_deref()
                    .map(str::to_owned)
                    .unwrap_or_default();
                if !thinking.is_empty() || !signature.is_empty() {
                    pending_assistant.push(ContentBlock::Thinking {
                        thinking,
                        signature,
                    });
                }
            }
        }
    }

    flush_assistant(&mut pending_assistant, &mut messages);
    flush_tool_results(&mut pending_tool_results, &mut messages);

    let mark = crate::messages::CacheControl {
        ttl: req
            .prompt_cache_ttl
            .and_then(|ttl| ttl.to_messages_api())
            .map(str::to_owned),
        ..crate::messages::CacheControl::ephemeral()
    };
    apply_cache_breakpoints(&mut system_blocks, &mut messages, &mark);

    let system: Option<SystemParam> = if system_blocks.is_empty() {
        None
    } else if system_blocks.len() == 1 && system_blocks[0].cache_control.is_none() {
        Some(SystemParam::Text(system_blocks[0].text.clone()))
    } else {
        Some(SystemParam::Blocks(system_blocks))
    };

    let tools: Option<Vec<ToolParam>> = if req.tools.is_empty() {
        None
    } else {
        Some(
            req.tools
                .iter()
                .map(|t| ToolParam {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    input_schema: t.parameters.clone(),
                })
                .collect(),
        )
    };

    let tool_choice: Option<ToolChoiceParam> = req.tool_choice.as_ref().map(|tc| match tc {
        ConversationToolChoice::Auto => ToolChoiceParam::Auto,
        ConversationToolChoice::Required => ToolChoiceParam::Any,
        ConversationToolChoice::Function(name) => ToolChoiceParam::Tool { name: name.clone() },
        ConversationToolChoice::None => ToolChoiceParam::None,
    });

    let effort = req
        .reasoning_effort
        .and_then(|e| e.to_messages_api())
        .map(|s| s.to_string());

    // A wire schema here suppresses tool calls, so the agent routes structured output through the StructuredOutput tool instead
    let format = req
        .json_schema
        .as_ref()
        .map(|schema| crate::messages::OutputFormat::JsonSchema {
            schema: schema.clone(),
        });

    // thinking is driven by reasoning_effort only, not by json_schema; the model id picks the wire shape it accepts.
    let max_tokens = req.max_output_tokens.unwrap_or(0);
    let model = req.model.as_deref().unwrap_or_default();
    // Claude 4.6 takes "max" but not "xhigh".
    let no_xhigh = ["claude-opus-4-6", "claude-sonnet-4-6"]
        .iter()
        .any(|m| claude_id(model).starts_with(m));
    let effort = effort.map(|e| {
        if no_xhigh && e == "xhigh" {
            "high".to_string()
        } else {
            e
        }
    });
    let (thinking, effort) = match (thinking_generation(model), effort) {
        (ThinkingGeneration::Adaptive, Some(e)) => (
            Some(crate::messages::ThinkingConfig::Adaptive {
                display: Some(crate::messages::ThinkingDisplay::Summarized),
            }),
            Some(e),
        ),
        (
            generation @ (ThinkingGeneration::Budget | ThinkingGeneration::BudgetWithEffort),
            Some(e),
        ) => {
            let budget_tokens = match e.as_str() {
                "low" => 4_096,
                "medium" => 10_000,
                _ => 32_000,
            }
            .min(max_tokens.saturating_sub(1));
            // The API rejects budgets under 1_024, so a small max_tokens simply skips thinking.
            let thinking = (budget_tokens >= 1_024)
                .then_some(crate::messages::ThinkingConfig::Enabled { budget_tokens });
            // Opus 4.5 takes effort only up to "high"; it stays even when the budget is skipped.
            let effort = (generation == ThinkingGeneration::BudgetWithEffort).then(|| {
                if matches!(e.as_str(), "xhigh" | "max") {
                    "high".to_string()
                } else {
                    e
                }
            });
            (thinking, effort)
        }
        _ => (None, None),
    };

    let output_config = if effort.is_some() || format.is_some() {
        Some(OutputConfig { effort, format })
    } else {
        None
    };

    MessagesRequest {
        model: req.model.clone().unwrap_or_default(),
        messages,
        max_tokens: req.max_output_tokens.unwrap_or(0),
        system,
        tools,
        tool_choice,
        temperature: req.temperature,
        top_p: req.top_p,
        top_k: None,
        stream: None, // The caller sets this
        stop_sequences: None,
        thinking,
        output_config,
        metadata: None,
    }
}

/// Every item a non-streaming Messages response carries: one sibling `Reasoning` per thinking / redacted_thinking
/// block in wire order, then the `Assistant` item.
/// Replaying a history that kept only the `Assistant` would lose the reasoning (or fail signature checks).
pub fn messages_response_to_items(
    resp: crate::messages::MessagesResponse,
) -> Vec<ConversationItem> {
    use crate::messages::ContentBlock;

    let mut content = String::new();
    let mut tool_calls = Vec::new();
    let mut items = Vec::new();

    for block in resp.content {
        // `Open`: a content-block type this client does not model contributes nothing here
        // rather than failing the whole response
        match block.into_known() {
            Some(ContentBlock::Text { text, .. }) => {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(&text);
            }
            Some(ContentBlock::ToolUse {
                id, name, input, ..
            }) => {
                tool_calls.push(ToolCall {
                    id: Arc::<str>::from(id),
                    name,
                    arguments: Arc::<str>::from(serde_json::to_string(&input).unwrap_or_default()),
                });
            }
            Some(ContentBlock::Thinking {
                thinking,
                signature,
            }) => {
                if !thinking.is_empty() || !signature.is_empty() {
                    let mut item = rs::ReasoningItem {
                        id: String::new(),
                        summary: Vec::new(),
                        content: None,
                        encrypted_content: (!signature.is_empty()).then_some(signature),
                        status: None,
                    };
                    if !thinking.is_empty() {
                        item.summary = vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                            text: thinking,
                        })];
                    }
                    items.push(ConversationItem::Reasoning(item));
                }
            }
            Some(ContentBlock::RedactedThinking { data }) => {
                if !data.is_empty() {
                    items.push(ConversationItem::Reasoning(redacted_thinking_item(data)));
                }
            }
            // Image and ToolResult are not expected in assistant responses; `None` is a block
            // type this client does not model
            Some(_) | None => {}
        }
    }

    items.push(ConversationItem::Assistant(AssistantItem {
        content: Arc::<str>::from(content),
        tool_calls,
        model_id: Some(resp.model),
        model_fingerprint: None,
        reasoning_effort: None,
        output_order: None,
    }));
    items
}

/// The single-item conversion yields only the `Assistant`; the sibling `Reasoning` items come from
/// [`messages_response_to_items`] (and, for streams, from the streaming consumer).
impl From<crate::messages::MessagesResponse> for ConversationItem {
    fn from(resp: crate::messages::MessagesResponse) -> Self {
        messages_response_to_items(resp)
            .pop()
            .expect("messages_response_to_items always ends with the Assistant item")
    }
}
