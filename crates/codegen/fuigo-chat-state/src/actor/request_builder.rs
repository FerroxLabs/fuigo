//! ConversationRequest assembly — image compaction, pruning, repair, memory injection.

use fuigo_sampling_types::{ConversationItem, ConversationRequest, ToolSpec, TraceContext};

use super::ChatStateActor;
use crate::events::ChatStateEvent;
use crate::image_budget::{
    ImageBudgetOutcome, apply_image_budget_with_limits, request_image_limits,
};
use crate::types::PruningConfig;

/// Placeholder inserted when a tool result is hard-cleared.
///
/// `pub(super)` so that `mutations.rs` can use the same string when it
/// hard-clears tool results in the retained in-memory conversation.
pub(super) const HARD_CLEAR_PLACEHOLDER: &str = "[Tool result omitted — too old]";

/// Separator inserted between head and tail in soft-trimmed results.
const SOFT_TRIM_SEPARATOR: &str = "\n\n[…trimmed…]\n\n";

impl ChatStateActor {
    /// Build a `ConversationRequest` from the current actor state.
    ///
    /// 1. Evict oldest inline images when the inline-image bytes near 50 MB
    /// 2. Prune old tool results if the untrimmed request fills over 50% of the context window
    /// 3. Optionally persist the memory reminder into actor state
    /// 4. Inject memory reminder into the request clone (if needed)
    /// 5. Assemble and return the `ConversationRequest`
    ///
    /// # Repair invariant
    ///
    /// The `BuildConversationRequest` command handler calls
    /// `ensure_conversation_integrity()` on the actor's own conversation
    /// **before** this function runs. The clone therefore starts from an
    /// already-repaired state, so there is no need to run
    /// `dedup_duplicate_tool_results` / `repair_dangling_tool_calls` on the
    /// clone — those would be O(n) no-ops.
    pub(super) fn build_conversation_request(
        &mut self,
        tool_definitions: Vec<ToolSpec>,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
    ) -> ConversationRequest {
        let mut memory_reminder = memory_reminder;
        if let Some(reminder) = memory_reminder.as_deref()
            && persist_memory_reminder
        {
            // A live in-place inject can prepend a `System` item, shifting indices
            // under an active capture; snapshot + rebase like the other mutators.
            self.snapshot_turn_slice();
            let injected = inject_memory_reminder(&mut self.state.conversation, reminder);
            if injected {
                self.persistence.replace_history(&self.state.conversation);
                memory_reminder = None;
            }
            self.rebase_turn_capture_offset();
        }
        // The tool definitions travel in the same body as the conversation, so they come off the budget.
        let (trigger_bytes, reclaim_target_bytes) = request_image_limits(
            self.state.sampling_config.max_request_bytes,
            &tool_definitions,
        );
        let mut items = self.state.conversation.clone();
        ConversationItem::omit_rejected_images(&mut items);
        for item in &mut items {
            if let ConversationItem::ToolResult(result) = item {
                result.present_screen(&conv_id, &self.state.sampling_config.base_url);
            }
        }
        let request_tokens = super::state::estimate_request_tokens(&items, &tool_definitions);
        let budgeted = apply_image_budget_with_limits(items, trigger_bytes, reclaim_target_bytes);
        let ImageBudgetOutcome {
            body_bytes,
            body_bytes_after,
            inline_images,
            needs_image_compaction,
            evicted,
        } = budgeted.outcome;
        let mut items = budgeted.items;
        if inline_images > 0 {
            self.send_event(ChatStateEvent::ImageBudget {
                body_bytes,
                trigger_bytes,
                reclaim_target_bytes,
                inline_images,
                needs_image_compaction,
                evicted,
                body_bytes_after,
            });
        }
        // Decided from the untrimmed request alone: the size a reply reports is that of the trimmed one, which fits again,
        // so going by it switched trimming off and on between requests. Nothing is stored, so a session resumed in a new
        // process decides the same, and compaction, a rewind or a larger window end it by themselves.
        if should_prune(request_tokens, self.state.sampling_config.context_window)
            || should_prune_for_bytes(request_tokens, self.state.sampling_config.max_request_bytes)
        {
            let limits = stepped_limits(&self.pruning_config, &items);
            prune_conversation(&mut items, &limits);
        }
        if let Some(reminder) = memory_reminder {
            inject_memory_reminder(&mut items, &reminder);
        }
        items = crate::compaction_utils::ModelRequestHistory::from_raw(items).into_items();
        // Peer messaging S7 data markers (kinds, hashes, ids) are state, never model context.
        items.retain(|i| !i.is_peer_denial_data_marker());

        // Step 4: Assemble request
        ConversationRequest {
            input_estimate_and_window: None,
            purpose: Default::default(),
            execution_admission: Default::default(),
            items,
            tools: tool_definitions,
            hosted_tools: vec![],
            tool_choice: None,
            model: Some(self.state.sampling_config.model.clone()),
            temperature: self.state.sampling_config.temperature,
            max_output_tokens: self.state.sampling_config.max_completion_tokens,
            top_p: self.state.sampling_config.top_p,
            x_fuigo_conv_id: Some(conv_id),
            x_fuigo_req_id: Some(req_id),
            x_fuigo_session_id: None,
            x_fuigo_turn_idx: None,
            x_fuigo_transient_retry: None,
            prior_sends: 0,
            output_retries: None,
            first_send_at: None,
            extended_overload_window: false,
            x_fuigo_agent_id: None,
            x_fuigo_deployment_id: None,
            x_fuigo_user_id: None,
            trace,
            prompt_cache_key: None,
            reasoning_effort: self.state.sampling_config.reasoning_effort,
            json_schema: None,
            // Execute completed tool calls on a Length-truncated turn instead
            // of failing it; text-only salvage stays behind `CompletePartial`.
            length_policy: fuigo_sampling_types::LengthPolicy::CompleteToolCalls,
            // Decided by the shell per request (model family, session interactivity)
            text_verbosity: None,
            prompt_cache_ttl: None,
            suppress_reasoning_summary: false,
        }
    }
}

// ============================================================================
// Pruning
// ============================================================================

/// How many turns apart the trimming edge moves. Every move rewrites the prefix the provider has cached.
const PRUNE_STEP_TURNS: usize = 5;

/// `config` with the turns since the trimming edge last moved added to every age limit. The only edge there is: requests,
/// the retained history and a restored session all clear at it, so none of them moves the prefix of another.
pub fn stepped_limits(config: &PruningConfig, conversation: &[ConversationItem]) -> PruningConfig {
    let shift = conversation
        .iter()
        .filter(|item| starts_prune_turn(item))
        .count()
        % PRUNE_STEP_TURNS;
    PruningConfig {
        keep_last_n_turns: config.keep_last_n_turns.saturating_add(shift),
        hard_clear_age_turns: config.hard_clear_age_turns.saturating_add(shift),
        ..config.clone()
    }
}

/// Check whether pruning should run based on context utilization.
///
/// Returns `true` when `total_tokens` (of the untrimmed request) exceeds 50% of `context_window`.
pub fn should_prune(total_tokens: u64, context_window: std::num::NonZeroU64) -> bool {
    total_tokens > context_window.get() / 2
}

/// Check whether pruning should run because the request nears the host's body cap.
///
/// The same half-way rule as [`should_prune`], on the bytes the token estimate stands for (text, tool results and tool
/// definitions; images count by [`crate::image_budget`]). Without a cap there is nothing to trim for.
pub fn should_prune_for_bytes(
    total_tokens: u64,
    max_request_bytes: Option<std::num::NonZeroU64>,
) -> bool {
    max_request_bytes
        .is_some_and(|cap| fuigo_token_estimation::estimate_chars(total_tokens) > cap.get() / 2)
}

/// Bytes of a request that compaction can shrink (messages, tool results) plus the fixed parts (system prompt, tool
/// definitions), on the same estimate as [`should_prune_for_bytes`]. Pictures are left out: the picture budget handles them.
pub fn estimate_text_request_bytes(items: &[ConversationItem], tools: &[ToolSpec]) -> u64 {
    let images = crate::image_budget::inline_image_count(items) as u64;
    fuigo_token_estimation::estimate_chars(
        super::state::estimate_request_tokens(items, tools)
            .saturating_sub(fuigo_token_estimation::estimate_image_tokens(images)),
    )
}

/// See [`ConversationItem::starts_prompt_turn`].
pub fn starts_prune_turn(item: &ConversationItem) -> bool {
    item.starts_prompt_turn()
}

/// Prune old, large tool results from the conversation in place.
///
/// Turn age is estimated by walking backward through the conversation and
/// counting real `User` turns (see [`starts_prune_turn`]) to determine which "turn" each tool result belongs to.
/// Returns how many results this call hard-cleared.
pub(crate) fn prune_conversation(
    conversation: &mut [ConversationItem],
    config: &PruningConfig,
) -> usize {
    if !config.enabled {
        return 0;
    }

    let mut cleared = 0;
    let mut turn_from_end: usize = 0;
    let mut seen_first_user = false;

    for i in (0..conversation.len()).rev() {
        if matches!(&conversation[i], ConversationItem::User(_)) {
            if starts_prune_turn(&conversation[i]) {
                if seen_first_user {
                    turn_from_end += 1;
                }
                seen_first_user = true;
            }
            continue;
        }

        let ConversationItem::ToolResult(tool_result) = &mut conversation[i] else {
            continue;
        };

        // Never prune recent turns.
        if turn_from_end < config.keep_last_n_turns {
            continue;
        }

        // Hard clear: very old tool results → replace entirely.
        if turn_from_end >= config.hard_clear_age_turns {
            if tool_result.content.as_ref() != HARD_CLEAR_PLACEHOLDER {
                if tool_result.screen.take().is_some() {
                    tool_result.images.clear();
                }
                tool_result.content = std::sync::Arc::<str>::from(HARD_CLEAR_PLACEHOLDER);
                cleared += 1;
            }
            continue;
        }

        // Soft trim: large tool results → keep head + tail.
        // The byte length first: it is at least the character count and costs nothing
        if tool_result.content.len() > config.soft_trim_threshold
            && tool_result.content.chars().count() > config.soft_trim_threshold
        {
            let head = safe_char_slice(&tool_result.content, 0, config.soft_trim_head);
            let tail = safe_char_slice_tail(&tool_result.content, config.soft_trim_tail);
            tool_result.content =
                std::sync::Arc::<str>::from(format!("{head}{SOFT_TRIM_SEPARATOR}{tail}"));
        }
    }
    cleared
}

// ============================================================================
// Memory reminder injection
// ============================================================================

use crate::types::{find_memory_context_block, memory_context_block_nonce};

/// Upsert a memory reminder into the conversation's system message.
///
/// If the first item is a `System` message, a previously injected block with the
/// same nonce as `reminder` is replaced in place (text after it is kept);
/// otherwise the reminder is appended. Text that merely contains a
/// `<memory-context>` literal is never treated as a block and never cut.
/// If no system message exists, a new `System` item is prepended.
///
/// Returns `true` when the conversation was changed.
pub(super) fn inject_memory_reminder(items: &mut Vec<ConversationItem>, reminder: &str) -> bool {
    let reminder = reminder.trim();
    if reminder.is_empty() {
        return false;
    }

    if let Some(ConversationItem::System(sys)) = items.first_mut() {
        upsert_memory_reminder_text(&mut sys.content, reminder)
    } else {
        items.insert(0, ConversationItem::system(reminder));
        true
    }
}

fn upsert_memory_reminder_text(system_prompt: &mut std::sync::Arc<str>, reminder: &str) -> bool {
    let existing = memory_context_block_nonce(reminder)
        .and_then(|nonce| find_memory_context_block(system_prompt, nonce, 0));

    let updated: String = if let Some(range) = existing {
        let prefix = system_prompt[..range.start].trim_end_matches('\n');
        let suffix = &system_prompt[range.end..];
        if prefix.is_empty() {
            format!("{reminder}{suffix}")
        } else {
            format!("{prefix}\n\n{reminder}{suffix}")
        }
    } else if system_prompt.trim_end() == reminder {
        system_prompt.as_ref().to_owned()
    } else if system_prompt.is_empty() {
        reminder.to_string()
    } else {
        format!("{}\n\n{reminder}", system_prompt.trim_end_matches('\n'))
    };

    if system_prompt.as_ref() == updated.as_str() {
        false
    } else {
        *system_prompt = std::sync::Arc::<str>::from(updated);
        true
    }
}

// ============================================================================
// String helpers
// ============================================================================

fn safe_char_slice(s: &str, start: usize, count: usize) -> String {
    s.chars().skip(start).take(count).collect()
}

fn safe_char_slice_tail(s: &str, count: usize) -> String {
    let total = s.chars().count();
    if count >= total {
        return s.to_string();
    }
    s.chars().skip(total - count).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_prune_for_bytes_gating() {
        use std::num::NonZeroU64;
        let cap = NonZeroU64::new(200_000);
        assert!(!should_prune_for_bytes(1_000_000, None));
        assert!(!should_prune_for_bytes(20_000, cap)); // 80 KB of 200 KB
        assert!(should_prune_for_bytes(30_000, cap)); // 120 KB
    }

    #[test]
    fn should_prune_gating() {
        use std::num::NonZeroU64;
        let cw = NonZeroU64::new(10000).unwrap();
        assert!(!should_prune(1000, cw)); // 10%
        assert!(should_prune(6000, cw)); // 60%
        assert!(!should_prune(5000, cw)); // 50% exact (> not >=)
    }

    /// System reminders (runtime `User` injections) are not turn boundaries: a tool result from the current prompt
    /// must survive any number of reminders pushed after it.
    #[test]
    fn prune_ignores_system_reminders_as_turn_boundaries() {
        let big = "x".repeat(10_000);
        let config = PruningConfig {
            enabled: true,
            keep_last_n_turns: 1,
            soft_trim_threshold: 4000,
            soft_trim_head: 100,
            soft_trim_tail: 100,
            hard_clear_age_turns: 3,
        };
        let mut conv = vec![
            ConversationItem::user("real prompt"),
            ConversationItem::assistant_tool_calls(vec![]),
            ConversationItem::tool_result("c1", big.clone()),
        ];
        for n in 0..5 {
            conv.push(ConversationItem::system_reminder(format!(
                "<system-reminder>\nreminder {n}\n</system-reminder>"
            )));
            // A legacy reminder: tag only, no synthetic reason
            conv.push(ConversationItem::user(format!(
                "<system-reminder>\nlegacy reminder {n}\n</system-reminder>"
            )));
        }
        prune_conversation(&mut conv, &config);
        let ConversationItem::ToolResult(tr) = &conv[2] else {
            panic!("tool result expected");
        };
        assert_eq!(
            tr.content.len(),
            10_000,
            "reminders must not age the current turn's tool result"
        );

        // Real prompts do age it (age = real prompts after it, minus the current one): one later prompt keeps it
        // in the current window, the second soft-trims it (keep_last_n_turns = 1), the fourth hard-clears it (3).
        conv.push(ConversationItem::user("second prompt"));
        prune_conversation(&mut conv, &config);
        let ConversationItem::ToolResult(tr) = &conv[2] else {
            panic!("tool result expected");
        };
        assert_eq!(tr.content.len(), 10_000);
        conv.push(ConversationItem::user("third"));
        prune_conversation(&mut conv, &config);
        let ConversationItem::ToolResult(tr) = &conv[2] else {
            panic!("tool result expected");
        };
        assert!(
            tr.content.len() < 10_000,
            "a real prompt ages the tool result"
        );
        assert!(tr.content.contains(SOFT_TRIM_SEPARATOR));
        conv.push(ConversationItem::user("fourth"));
        conv.push(ConversationItem::user("fifth"));
        prune_conversation(&mut conv, &config);
        let ConversationItem::ToolResult(tr) = &conv[2] else {
            panic!("tool result expected");
        };
        assert_eq!(tr.content.as_ref(), HARD_CLEAR_PLACEHOLDER);
    }

    #[test]
    fn prune_disabled_is_noop() {
        let mut conv = vec![ConversationItem::tool_result("c1", "x".repeat(10_000))];
        let config = PruningConfig {
            enabled: false,
            ..Default::default()
        };
        prune_conversation(&mut conv, &config);
        if let ConversationItem::ToolResult(ref tr) = conv[0] {
            assert_eq!(tr.content.len(), 10_000);
        }
    }

    #[test]
    fn inject_memory_into_existing_system() {
        let mut items = vec![
            ConversationItem::system("You are helpful."),
            ConversationItem::user("hi"),
        ];
        inject_memory_reminder(&mut items, "Remember: user likes rust");
        if let ConversationItem::System(ref sys) = items[0] {
            assert!(sys.content.contains("Remember: user likes rust"));
            assert!(sys.content.starts_with("You are helpful."));
        }
        assert_eq!(items.len(), 2); // no new item added
    }

    #[test]
    fn inject_memory_prepends_when_no_system() {
        let mut items = vec![ConversationItem::user("hi")];
        inject_memory_reminder(&mut items, "Remember: user likes rust");
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[0], ConversationItem::System(_)));
    }
}

#[cfg(test)]
#[path = "request_builder_p91_tests.rs"]
mod p91_tests;
