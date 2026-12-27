//! Cache-aware byte budgeting for inline images on owned request histories.

use std::num::{NonZeroU64, NonZeroUsize};

use fuigo_sampling_types::{ApiBackend, ContentPart, ConversationItem, ToolSpec};

/// Replaces an inline image evicted to keep the request body under the proxy's
/// 50 MB limit. Phrased so the model treats the image as gone rather than
/// describing it from memory — a silently-stripped image otherwise induces
/// confident hallucination of its contents.
const IMAGE_COMPACT_PLACEHOLDER: &str = "[An earlier image was removed to keep the request within its size limit and is no longer visible. Do not describe or reason about its contents from memory; ask the user to re-share it if you need to see it again.]";

/// Appended to a tool result when any of its images are evicted. Tool-result
/// image arrays cannot carry model-visible text, so the omission belongs in the
/// result content itself.
const TOOL_IMAGE_COMPACT_NOTE: &str = "[One or more images from this tool result were removed to keep the request within its size limit and are no longer visible. Do not describe or reason about their contents from memory.]";

/// Hard request-body ceiling enforced by the inference proxy
/// (nginx `proxy-body-size`). Bodies larger than this are rejected with HTTP
/// 413 — or a connection reset before the response is written. Inline image
/// `data:` URLs (base64) are the dominant term in this size.
const MAX_REQUEST_BYTES: usize = ApiBackend::ChatCompletions
    .default_max_request_bytes()
    .get() as usize;

/// Evict old images once the serialized body reaches this size.
///
/// We gate on the exact body (see [`conversation_body_bytes`]) — system prompt,
/// all message text, tool results, and image `data:` URLs are all counted
/// precisely. This sits 3 MB below [`MAX_REQUEST_BYTES`] as headroom for the
/// only parts of the wire request the body measurement does **not** include:
/// - **tool definitions** — sent alongside the conversation but not part of it
///   (tool JSON schemas + MCP tools); this is the bulk of the gap.
/// - the request envelope and sampling params.
/// - the small delta between our internal `ContentPart` JSON and the public-API
///   wire format (the dominant base64 image bytes are identical in both).
///
/// The uncounted remainder is only sub-MB to low-MB in practice, so 3 MB covers
/// it without needlessly sacrificing image capacity. The sampler's reactive 413
/// image-strip is the final backstop if this is ever under-estimated.
///
/// Below this threshold every image stays in place so the KV-cache prefix is
/// byte-stable across turns; eviction rewrites earlier turns and busts the
/// prefix cache, so we only pay that cost when a 413 is actually near.
pub const IMAGE_COMPACT_TRIGGER_BYTES: usize = MAX_REQUEST_BYTES - 3 * 1024 * 1024;

/// Low-water mark that eviction reclaims down to once it fires (hysteresis).
///
/// Eviction is **gated** at [`IMAGE_COMPACT_TRIGGER_BYTES`] but **reclaims** to
/// this strictly lower mark. Evicting only enough to clear the trigger means
/// the next image-bearing turn re-crosses it and evicts again — rewriting the
/// prefix and busting the KV cache on essentially every turn once the body sits
/// at the ceiling. Dropping to half the hard limit instead frees ~25 MB of
/// headroom, so the prefix is rewritten once and then stays stable (cache-warm)
/// across many turns until the headroom is consumed again. The oldest images
/// (least useful) are sacrificed in a batch rather than one-per-turn — a
/// high-water trigger paired with a lower reclaim mark (classic hysteresis).
pub const IMAGE_COMPACT_RECLAIM_TARGET_BYTES: usize = MAX_REQUEST_BYTES / 2;

// Hysteresis invariant: eviction is gated at the trigger but reclaims to a
// strictly lower mark, so one batch eviction buys many cache-warm turns rather
// than re-triggering (and re-busting the prompt cache) every turn at the
// ceiling. Enforced at compile time so the two constants can't drift together.
const _: () = assert!(IMAGE_COMPACT_RECLAIM_TARGET_BYTES < IMAGE_COMPACT_TRIGGER_BYTES);

/// An [`std::io::Write`] sink that counts bytes instead of storing them. Lets
/// us measure a `serde_json` encoding's length without allocating the full
/// (potentially tens-of-MB) output buffer.
#[derive(Default)]
struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Exact JSON-serialized byte length of any value, measured through a
/// [`ByteCounter`] so no encoded buffer is allocated. JSON quoting and string
/// escaping are captured precisely (not estimated from field lengths).
fn serialized_json_bytes<T: serde::Serialize + ?Sized>(value: &T) -> usize {
    let mut counter = ByteCounter::default();
    if let Err(err) = serde_json::to_writer(&mut counter, value) {
        // Serializing in-memory state to a byte sink is infallible in
        // practice; if it ever fails, fall back to the bytes counted so far
        // (a lower bound) rather than forcing a needless compaction.
        tracing::warn!(%err, "failed to measure serialized size");
    }
    counter.0
}

pub(crate) fn inline_image_count(conversation: &[ConversationItem]) -> usize {
    conversation
        .iter()
        .map(|item| match item {
            ConversationItem::User(user) => user
                .content
                .iter()
                .filter(|part| matches!(part, ContentPart::Image { .. }))
                .count(),
            ConversationItem::ToolResult(tool_result) => tool_result
                .images
                .iter()
                .filter(|part| matches!(part, ContentPart::Image { .. }))
                .count(),
            ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => 0,
        })
        .sum()
}

/// Exact image-budget accounting for an owned request history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageBudgetOutcome {
    /// Exact serialized conversation bytes before any eviction.
    pub body_bytes: usize,
    /// Exact serialized conversation bytes after all eviction mutations.
    pub body_bytes_after: usize,
    /// Number of user and tool-result images before eviction.
    pub inline_images: usize,
    /// Whether the pre-eviction body reached the configured trigger.
    pub needs_image_compaction: bool,
    /// Number of images evicted from the request history.
    pub evicted: usize,
}

/// Owned request history paired with its image-budget outcome.
#[derive(Clone, Debug)]
pub struct BudgetedConversation {
    /// Request history after any required image eviction.
    pub items: Vec<ConversationItem>,
    /// Byte and eviction accounting for the transformation.
    pub outcome: ImageBudgetOutcome,
}

const TRIGGER_HEADROOM_BYTES: usize = MAX_REQUEST_BYTES - IMAGE_COMPACT_TRIGGER_BYTES;

/// Below this cap the reclaim mark would meet the trigger, so smaller caps are raised to it.
const MIN_REQUEST_BYTES: usize = 4 * TRIGGER_HEADROOM_BYTES;

/// Trigger and reclaim target for a provider request-body cap.
/// Model resolution fills the cap from `api_backend` when unset, so `None` only reaches here from a config that
/// skipped it and gets the 50 MiB default.
pub fn image_budget_limits(max_request_bytes: Option<NonZeroU64>) -> (usize, usize) {
    let Some(max_request_bytes) = max_request_bytes else {
        return (
            IMAGE_COMPACT_TRIGGER_BYTES,
            IMAGE_COMPACT_RECLAIM_TARGET_BYTES,
        );
    };
    let cap = usize::try_from(max_request_bytes.get())
        .unwrap_or(usize::MAX)
        .max(MIN_REQUEST_BYTES);
    (cap - TRIGGER_HEADROOM_BYTES, cap / 2)
}

/// [`image_budget_limits`] for a request that also carries `tools`: their serialized bytes travel in the same body,
/// so they come off both marks. The main request and the status-line request share this, so they evict alike.
pub fn request_image_limits(
    max_request_bytes: Option<NonZeroU64>,
    tools: &[ToolSpec],
) -> (usize, usize) {
    let tool_bytes: usize = tools
        .iter()
        .map(|tool| serde_json::to_vec(tool).map_or(0, |bytes| bytes.len() + 1))
        .sum();
    let (trigger_bytes, reclaim_target_bytes) = image_budget_limits(max_request_bytes);
    (
        trigger_bytes.saturating_sub(tool_bytes),
        reclaim_target_bytes.saturating_sub(tool_bytes),
    )
}

/// Applies the trigger and reclaim target derived from `max_request_bytes`.
#[must_use]
pub fn apply_image_budget(
    items: Vec<ConversationItem>,
    max_request_bytes: Option<NonZeroU64>,
) -> BudgetedConversation {
    let (trigger_bytes, reclaim_target_bytes) = image_budget_limits(max_request_bytes);
    apply_image_budget_with_limits(items, trigger_bytes, reclaim_target_bytes)
}

/// `FUIGO_MAX_REQUEST_IMAGES`: the most images one request may carry, for hosts that refuse by image count or cost.
/// Unset, empty, zero or not a number means no limit by count.
fn max_request_images() -> Option<NonZeroUsize> {
    std::env::var("FUIGO_MAX_REQUEST_IMAGES")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// How many of the oldest images to drop so at most `max` remain.
///
/// The stored history keeps every image, so this is decided anew for each request. Dropping in fixed batches of half the
/// limit makes the answer the same for several requests in a row; dropping one per new image would rewrite an earlier
/// message, and lose the prompt cache, every time.
///
/// `newest` is how many of the images belong to the newest prompt (or come after it). The oldest go first, so a
/// batch that would reach them is cut back to the exact excess: the pictures just sent stay while the limit allows.
fn images_over_limit(images: usize, max: Option<NonZeroUsize>, newest: usize) -> usize {
    let Some(max) = max.map(NonZeroUsize::get) else {
        return 0;
    };
    let excess = images.saturating_sub(max);
    let batch = max.div_ceil(2);
    let batched = excess.div_ceil(batch) * batch;
    if batched > images.saturating_sub(newest) {
        excess
    } else {
        batched
    }
}

/// Images in the newest prompt and after it.
fn newest_image_count(conversation: &[ConversationItem]) -> usize {
    let start = conversation
        .iter()
        .rposition(ConversationItem::starts_prompt_turn)
        .unwrap_or(conversation.len());
    inline_image_count(&conversation[start..])
}

/// Applies an explicit high-water trigger and low-water reclaim target, and the limit by image count.
///
/// Callers that add request fields outside the conversation can subtract those
/// serialized bytes from both limits before calling this function.
#[must_use]
pub fn apply_image_budget_with_limits(
    items: Vec<ConversationItem>,
    trigger_bytes: usize,
    reclaim_target_bytes: usize,
) -> BudgetedConversation {
    apply_limits(
        items,
        trigger_bytes,
        reclaim_target_bytes,
        max_request_images(),
    )
}

fn apply_limits(
    mut items: Vec<ConversationItem>,
    trigger_bytes: usize,
    reclaim_target_bytes: usize,
    max_images: Option<NonZeroUsize>,
) -> BudgetedConversation {
    let body_bytes = conversation_body_bytes(&items);
    let inline_images = inline_image_count(&items);
    let needs_image_compaction = body_bytes >= trigger_bytes;
    let over_limit = images_over_limit(inline_images, max_images, newest_image_count(&items));
    let target_bytes = if needs_image_compaction {
        reclaim_target_bytes
    } else {
        usize::MAX
    };
    let mut evicted = 0;
    if over_limit > 0 || body_bytes > target_bytes {
        evicted = evict_images_to_budget(&mut items, body_bytes, target_bytes, over_limit);
    }
    let body_bytes_after = if evicted == 0 {
        body_bytes
    } else {
        conversation_body_bytes(&items)
    };
    BudgetedConversation {
        items,
        outcome: ImageBudgetOutcome {
            body_bytes,
            body_bytes_after,
            inline_images,
            needs_image_compaction,
            evicted,
        },
    }
}

fn encoded_url_bytes(url: &str) -> usize {
    let Some((header, base64_tail)) = url.split_once(",") else {
        return serialized_json_bytes(url).saturating_sub(2);
    };
    if header.starts_with("data:") && header.ends_with(";base64") {
        serialized_json_bytes(header).saturating_sub(2) + 1 + base64_tail.len()
    } else {
        serialized_json_bytes(url).saturating_sub(2)
    }
}

const IMAGE_PART_FRAME_BYTES: usize = r#"{"type":"image","url":""}"#.len();

fn image_part_bytes(part: &ContentPart) -> usize {
    match part {
        ContentPart::Image { url } => IMAGE_PART_FRAME_BYTES + encoded_url_bytes(url),
        ContentPart::Text { .. } => unreachable!("image discovery must return only images"),
    }
}

/// Exact serialized size of the conversation body without scanning base64
/// image tails.
///
/// The copy blanks image URLs before serialization, then adds back each URL's
/// exact escaped contribution. For a base64 data URI, only the caller-supplied
/// header is escape-scanned; the base64 tail cannot require JSON escaping.
fn conversation_body_bytes(conversation: &[ConversationItem]) -> usize {
    let mut blanked = conversation.to_vec();
    let mut image_url_bytes = 0usize;
    for item in &mut blanked {
        match item {
            ConversationItem::User(user) => {
                // Harness-only provenance never reaches the model; measure without it.
                user.instruction_provenance = None;
                blank_image_urls(&mut user.content, &mut image_url_bytes);
            }
            ConversationItem::ToolResult(tool_result) => {
                blank_image_urls(&mut tool_result.images, &mut image_url_bytes);
            }
            ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => {}
        }
    }
    serialized_json_bytes(&blanked) + image_url_bytes
}

fn blank_image_urls(parts: &mut [ContentPart], image_url_bytes: &mut usize) {
    for part in parts {
        if let ContentPart::Image { url } = part {
            *image_url_bytes += encoded_url_bytes(url);
            *url = std::sync::Arc::<str>::from("");
        }
    }
}

#[derive(Clone, Copy)]
enum ImageLocation {
    User { item: usize, part: usize },
    ToolResult { item: usize },
}

fn evict_images_to_budget(
    conversation: &mut [ConversationItem],
    current_bytes: usize,
    target_bytes: usize,
    at_least: usize,
) -> usize {
    let placeholder = ContentPart::Text {
        text: std::sync::Arc::<str>::from(IMAGE_COMPACT_PLACEHOLDER),
    };
    let placeholder_bytes = serialized_json_bytes(&placeholder);
    let tool_note_suffix = format!("\n\n{TOOL_IMAGE_COMPACT_NOTE}");
    let tool_note_bytes = serialized_json_bytes(&tool_note_suffix).saturating_sub(2);
    let mut images = Vec::new();
    for (item, conversation_item) in conversation.iter().enumerate() {
        match conversation_item {
            ConversationItem::User(user) => {
                for (part, content_part) in user.content.iter().enumerate() {
                    if let ContentPart::Image { .. } = content_part {
                        images.push((
                            ImageLocation::User { item, part },
                            image_part_bytes(content_part),
                        ));
                    }
                }
            }
            ConversationItem::ToolResult(tool_result) => {
                for content_part in &tool_result.images {
                    if let ContentPart::Image { .. } = content_part {
                        images.push((
                            ImageLocation::ToolResult { item },
                            image_part_bytes(content_part),
                        ));
                    }
                }
            }
            ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => {}
        }
    }

    let mut running = current_bytes;
    let mut evicted = 0;
    for (location, image_bytes) in images {
        if running <= target_bytes && evicted >= at_least {
            break;
        }
        match location {
            ImageLocation::User { item, part } => {
                let ConversationItem::User(user) = &mut conversation[item] else {
                    unreachable!("image location must retain its item variant")
                };
                user.content[part] = placeholder.clone();
                running = running.saturating_sub(image_bytes.saturating_sub(placeholder_bytes));
            }
            ImageLocation::ToolResult { item } => {
                let ConversationItem::ToolResult(tool_result) = &mut conversation[item] else {
                    unreachable!("image location must retain its item variant")
                };
                let image_index = tool_result
                    .images
                    .iter()
                    .position(|part| matches!(part, ContentPart::Image { .. }))
                    .unwrap_or_else(|| unreachable!("discovered tool image must remain present"));
                tool_result.images.remove(image_index);
                running = running
                    .saturating_sub(image_bytes + usize::from(!tool_result.images.is_empty()));
                if !tool_result.content.contains(TOOL_IMAGE_COMPACT_NOTE) {
                    tool_result.content =
                        format!("{}\n\n{TOOL_IMAGE_COMPACT_NOTE}", tool_result.content).into();
                    running = running.saturating_add(tool_note_bytes);
                }
            }
        }
        evicted += 1;
    }
    evicted
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_sampling_types::ToolCall;

    fn image(url: impl Into<String>) -> ContentPart {
        ContentPart::Image {
            url: url.into().into(),
        }
    }

    fn data_image(byte: char, bytes: usize) -> ContentPart {
        let prefix = "data:image/png;base64,";
        image(format!(
            "{prefix}{}",
            byte.to_string().repeat(bytes - prefix.len())
        ))
    }

    fn mixed_history() -> Vec<ConversationItem> {
        vec![
            ConversationItem::user_with_parts(vec![
                ContentPart::Text {
                    text: "old user".into(),
                },
                data_image('U', 500),
            ]),
            ConversationItem::assistant_tool_calls(vec![ToolCall {
                id: "call-1".into(),
                name: "read_file".into(),
                arguments: r#"{"target_file":"image.png"}"#.into(),
            }]),
            ConversationItem::tool_result_with_images(
                "call-1",
                "tool text",
                vec![
                    ContentPart::Text {
                        text: "metadata".into(),
                    },
                    data_image('A', 500),
                    data_image('B', 500),
                    data_image('C', 500),
                ],
            ),
            ConversationItem::user_with_parts(vec![data_image('N', 500)]),
            ConversationItem::assistant_tool_calls(vec![ToolCall {
                id: "call-2".into(),
                name: "read_file".into(),
                arguments: r#"{"target_file":"new.png"}"#.into(),
            }]),
            ConversationItem::tool_result_with_images(
                "call-2",
                "new tool text",
                vec![data_image('Z', 500)],
            ),
        ]
    }

    fn expected_after_three_evictions() -> Vec<ConversationItem> {
        let mut expected = mixed_history();
        let ConversationItem::User(user) = &mut expected[0] else {
            unreachable!()
        };
        user.content[1] = ContentPart::Text {
            text: IMAGE_COMPACT_PLACEHOLDER.into(),
        };
        let ConversationItem::ToolResult(tool_result) = &mut expected[2] else {
            unreachable!()
        };
        tool_result.images.remove(1);
        tool_result.images.remove(1);
        tool_result.content = format!("tool text\n\n{TOOL_IMAGE_COMPACT_NOTE}").into();
        expected
    }

    #[test]
    fn mixed_escaped_urls_measure_exactly() {
        let history = vec![
            ConversationItem::user_with_parts(vec![image("https://example.com/a\"b\\c\n")]),
            ConversationItem::tool_result_with_images(
                "call-1",
                "tool",
                vec![
                    image("https://example.com/d\"e\\f\t"),
                    image("data:image/\"png\\escaped;base64,AAAA"),
                ],
            ),
        ];
        assert_eq!(
            conversation_body_bytes(&history),
            serde_json::to_vec(&history).unwrap().len()
        );
    }

    #[test]
    fn limits_follow_the_request_cap() {
        assert_eq!(
            image_budget_limits(None),
            (
                IMAGE_COMPACT_TRIGGER_BYTES,
                IMAGE_COMPACT_RECLAIM_TARGET_BYTES
            )
        );
        assert_eq!(
            image_budget_limits(NonZeroU64::new(30_000_000)),
            (30_000_000 - TRIGGER_HEADROOM_BYTES, 15_000_000)
        );
        assert_eq!(
            image_budget_limits(NonZeroU64::new(1)),
            image_budget_limits(NonZeroU64::new(MIN_REQUEST_BYTES as u64))
        );
    }

    #[test]
    fn backend_defaults_scale_the_limits() {
        assert_eq!(
            image_budget_limits(None),
            image_budget_limits(Some(
                ApiBackend::ChatCompletions.default_max_request_bytes()
            )),
            "the resolved default matches the unresolved fallback"
        );
        assert_eq!(
            image_budget_limits(Some(ApiBackend::Responses.default_max_request_bytes())),
            image_budget_limits(Some(
                ApiBackend::ChatCompletions.default_max_request_bytes()
            ))
        );
        assert_eq!(
            (30_000_000 - TRIGGER_HEADROOM_BYTES, 15_000_000),
            image_budget_limits(Some(ApiBackend::Messages.default_max_request_bytes()))
        );
    }

    /// A Messages-API body between its 30 MB cap and the old fixed 47 MiB trigger used to ride through
    /// unevicted (and be rejected by the host); under the Messages cap it now evicts.
    #[test]
    fn a_messages_cap_evicts_a_body_the_fixed_trigger_would_have_sent() {
        let history: Vec<ConversationItem> = (0..35)
            .map(|_| ConversationItem::user_with_parts(vec![data_image('A', 1024 * 1024)]))
            .collect();
        let fixed = apply_image_budget(history.clone(), None);
        assert!(
            !fixed.outcome.needs_image_compaction,
            "35 MiB is under 47 MiB"
        );
        assert_eq!(fixed.outcome.evicted, 0);
        let capped = apply_image_budget(
            history,
            Some(ApiBackend::Messages.default_max_request_bytes()),
        );
        assert!(capped.outcome.needs_image_compaction);
        assert!(capped.outcome.evicted > 0);
        assert!(capped.outcome.body_bytes_after <= 15_000_000);
    }

    /// Instruction provenance is harness-only metadata that never reaches the model, so a marked history just below the
    /// trigger gets the same budget outcome as the same history unmarked, and keeps its marks.
    #[test]
    fn provenance_does_not_count_toward_the_image_budget() {
        let unmarked = mixed_history();
        let mut marked = unmarked.clone();
        let ConversationItem::User(user) = &mut marked[0] else {
            unreachable!()
        };
        user.instruction_provenance = Some(
            fuigo_sampling_types::InstructionProvenance::HarnessPrefix(vec![
            fuigo_sampling_types::FragmentMark {
                start: 0,
                end: 3,
                span_digest: "s".repeat(64),
                source_digest: "d".repeat(64),
            };
            8
        ]),
        );
        let trigger = conversation_body_bytes(&unmarked) + 1;
        let reclaim = trigger / 2;
        let plain = apply_image_budget_with_limits(unmarked, trigger, reclaim);
        let with_marks = apply_image_budget_with_limits(marked.clone(), trigger, reclaim);
        assert!(!plain.outcome.needs_image_compaction);
        assert_eq!(with_marks.outcome, plain.outcome);
        assert_eq!(
            serde_json::to_value(&with_marks.items).unwrap(),
            serde_json::to_value(&marked).unwrap(),
            "history keeps its provenance"
        );
    }

    #[test]
    fn below_trigger_preserves_complete_history() {
        let history = mixed_history();
        let expected = serde_json::to_value(&history).unwrap();
        let budgeted = apply_image_budget(history, None);
        assert_eq!(
            budgeted.outcome,
            ImageBudgetOutcome {
                body_bytes: budgeted.outcome.body_bytes,
                body_bytes_after: budgeted.outcome.body_bytes,
                inline_images: 6,
                needs_image_compaction: false,
                evicted: 0,
            }
        );
        assert_eq!(serde_json::to_value(budgeted.items).unwrap(), expected);
        assert_eq!(IMAGE_COMPACT_TRIGGER_BYTES, 47 * 1024 * 1024);
        assert_eq!(IMAGE_COMPACT_RECLAIM_TARGET_BYTES, 25 * 1024 * 1024);
    }

    #[test]
    fn partial_tool_result_eviction_is_exact_and_ordered() {
        let expected = expected_after_three_evictions();
        let target = conversation_body_bytes(&expected);
        let budgeted = apply_image_budget_with_limits(mixed_history(), 1, target);
        assert_eq!(
            serde_json::to_value(&budgeted.items).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(
            budgeted.outcome,
            ImageBudgetOutcome {
                body_bytes: conversation_body_bytes(&mixed_history()),
                body_bytes_after: target,
                inline_images: 6,
                needs_image_compaction: true,
                evicted: 3,
            }
        );
        assert_eq!(
            budgeted.outcome.body_bytes_after,
            serde_json::to_vec(&budgeted.items).unwrap().len()
        );
        let ConversationItem::ToolResult(tool_result) = &budgeted.items[2] else {
            unreachable!()
        };
        assert_eq!(tool_result.tool_call_id, "call-1");
        assert_eq!(
            tool_result.content.as_ref(),
            format!("tool text\n\n{TOOL_IMAGE_COMPACT_NOTE}")
        );
        assert_eq!(
            tool_result.content.matches(TOOL_IMAGE_COMPACT_NOTE).count(),
            1
        );
        assert!(
            matches!(&tool_result.images[..], [ContentPart::Text { text }, ContentPart::Image { url }] if text.as_ref() == "metadata" && url.contains('C'))
        );
        assert!(
            matches!(&budgeted.items[3], ConversationItem::User(user) if matches!(user.content.first(), Some(ContentPart::Image { url }) if url.contains('N')))
        );
        assert!(
            matches!(&budgeted.items[5], ConversationItem::ToolResult(result) if matches!(result.images.first(), Some(ContentPart::Image { url }) if url.contains('Z')))
        );
    }

    #[test]
    fn final_tool_image_removal_reports_exact_omitted_field_size() {
        let history = vec![ConversationItem::tool_result_with_images(
            "call-1",
            "tool",
            vec![data_image('A', 500)],
        )];
        let expected = vec![ConversationItem::tool_result(
            "call-1",
            format!("tool\n\n{TOOL_IMAGE_COMPACT_NOTE}"),
        )];
        let target = conversation_body_bytes(&expected);
        let budgeted = apply_image_budget_with_limits(history, 1, target);
        assert_eq!(
            serde_json::to_value(&budgeted.items).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(budgeted.outcome.evicted, 1);
        assert_eq!(budgeted.outcome.body_bytes_after, target);
        assert_eq!(target, serde_json::to_vec(&budgeted.items).unwrap().len());
    }

    #[test]
    fn production_threshold_reclaims_a_batch_to_low_water_mark() {
        let image_bytes = 2 * 1024 * 1024;
        let image_count = IMAGE_COMPACT_TRIGGER_BYTES / image_bytes + 2;
        let history = (0..image_count)
            .map(|index| {
                ConversationItem::user_with_parts(vec![data_image(
                    char::from(b'A' + (index % 26) as u8),
                    image_bytes,
                )])
            })
            .collect();
        let budgeted = apply_image_budget(history, None);

        assert!(budgeted.outcome.body_bytes >= IMAGE_COMPACT_TRIGGER_BYTES);
        assert!(budgeted.outcome.body_bytes_after <= IMAGE_COMPACT_RECLAIM_TARGET_BYTES);
        assert!(budgeted.outcome.evicted > image_count / 4);
        assert!(matches!(
            budgeted.items.last(),
            Some(ConversationItem::User(user))
                if matches!(user.content.first(), Some(ContentPart::Image { .. }))
        ));
        assert_eq!(
            budgeted.outcome.body_bytes_after,
            serde_json::to_vec(&budgeted.items).unwrap().len()
        );
    }

    #[test]
    fn trigger_and_reclaim_boundaries_are_inclusive() {
        let history = vec![ConversationItem::user_with_parts(vec![data_image(
            'A', 500,
        )])];
        let bytes = conversation_body_bytes(&history);

        let at_trigger = apply_image_budget_with_limits(history.clone(), bytes, bytes);
        assert!(at_trigger.outcome.needs_image_compaction);
        assert_eq!(at_trigger.outcome.evicted, 0);
        assert_eq!(
            serde_json::to_value(at_trigger.items).unwrap(),
            serde_json::to_value(&history).unwrap()
        );

        let below_trigger = apply_image_budget_with_limits(history.clone(), bytes + 1, 0);
        assert!(!below_trigger.outcome.needs_image_compaction);
        assert_eq!(below_trigger.outcome.evicted, 0);
        assert_eq!(
            serde_json::to_value(below_trigger.items).unwrap(),
            serde_json::to_value(history).unwrap()
        );
    }

    /// Eight pictures in the first message with seven allowed: one goes, not a batch of four.
    #[test]
    fn image_count_limit_keeps_the_newest_message_whole_when_it_fits() {
        let mut parts = vec![ContentPart::Text {
            text: "look".into(),
        }];
        parts.extend((0..8).map(|n| ContentPart::Image {
            url: format!("data:image/png;base64,{n}").into(),
        }));
        let items = vec![ConversationItem::user_with_parts(parts)];
        let limited = apply_limits(items, usize::MAX, usize::MAX, NonZeroUsize::new(7));
        assert_eq!(limited.outcome.evicted, 1);
        assert_eq!(inline_image_count(&limited.items), 7);
    }

    #[test]
    fn image_count_limit_drops_the_oldest_in_batches() {
        let max = NonZeroUsize::new(7);
        let kept: Vec<_> = (0..=16).map(|n| n - images_over_limit(n, max, 0)).collect();
        assert_eq!(kept, [0, 1, 2, 3, 4, 5, 6, 7, 4, 5, 6, 7, 4, 5, 6, 7, 4]);
        assert_eq!(images_over_limit(3, NonZeroUsize::new(1), 0), 2);
        assert_eq!(images_over_limit(1000, None, 0), 0);

        let items: Vec<_> = (0..9)
            .map(|n| {
                let mut item = ConversationItem::user(format!("photo {n}"));
                if let ConversationItem::User(user) = &mut item {
                    user.content.push(ContentPart::Image {
                        url: format!("data:image/png;base64,{n}").into(),
                    });
                }
                item
            })
            .collect();
        let limited = apply_limits(items.clone(), usize::MAX, usize::MAX, max);
        assert_eq!(limited.outcome.evicted, 4);
        assert_eq!(inline_image_count(&limited.items), 5);
        assert_eq!(inline_image_count(&limited.items[..4]), 0);
        assert_eq!(
            apply_limits(items, usize::MAX, usize::MAX, None)
                .outcome
                .evicted,
            0
        );
    }

    /// The runtime adds `User` items during a turn; they must not turn the pictures just sent into old ones.
    #[test]
    fn image_count_limit_keeps_the_prompt_whole_after_a_mid_turn_reminder() {
        let photos = |from: usize, to: usize| {
            let parts = (from..to).map(|n| ContentPart::Image {
                url: format!("data:image/png;base64,{n}").into(),
            });
            ConversationItem::user_with_parts(parts.collect())
        };
        let mut items = vec![
            photos(0, 2),
            ConversationItem::assistant("seen"),
            photos(2, 8),
        ];
        let max = NonZeroUsize::new(7);
        let first = apply_limits(items.clone(), usize::MAX, usize::MAX, max);
        items.push(ConversationItem::assistant("working"));
        items.push(ConversationItem::system_reminder("a note"));
        let later = apply_limits(items, usize::MAX, usize::MAX, max);
        assert_eq!(later.outcome.evicted, 1);
        assert_eq!(
            serde_json::to_value(&later.items[..3]).unwrap(),
            serde_json::to_value(&first.items).unwrap(),
            "earlier messages stay as they were sent"
        );
    }
}
