use super::{PromptResponseMetaArgs, build_prompt_response_meta};
use fuigo_sampling_types::TokenUsage;

/// Baseline args with no usage, cancellation, or structured output.
fn args<'a>(
    session_id: &'a str,
    prompt_id: &'a str,
    total_tokens: u64,
    model_id: &'a str,
) -> PromptResponseMetaArgs<'a> {
    PromptResponseMetaArgs {
        left_out: Default::default(),
        session_id,
        tool_overrides: None,
        project_trusted: None,
        prompt_id,
        total_tokens,
        model_id,
        last_turn_usage: None,
        last_attempt_usage: None,
        prompt_usage: None,
        cancellation_category: None,
        cancellation_context: None,
        cancel_trigger: None,
        structured_output: None,
    }
}

#[test]
fn project_trusted_is_emitted_when_set_and_absent_when_not() {
    for trusted in [true, false] {
        let meta = build_prompt_response_meta(PromptResponseMetaArgs {
            project_trusted: Some(trusted),
            ..args("s", "p", 0, "m")
        });
        assert_eq!(meta["projectTrusted"], trusted);
    }
    assert!(build_prompt_response_meta(args("s", "p", 0, "m")).get("projectTrusted").is_none());
}

#[test]
fn left_out_parts_are_named_and_absent_otherwise() {
    let meta = build_prompt_response_meta(PromptResponseMetaArgs {
        left_out: ["unansweredMessage", "history"].into(),
        ..args("s", "p", 0, "m")
    });
    assert_eq!(meta["leftOut"], serde_json::json!(["history", "unansweredMessage"]));
    assert!(build_prompt_response_meta(args("s", "p", 0, "m")).get("leftOut").is_none());
}

#[test]
fn a_turn_queued_while_trusted_reports_false_after_an_untrust() {
    let dir = tempfile::tempdir().unwrap();
    crate::agent::folder_trust::record_for_test(dir.path(), true);
    assert!(super::project_trusted_at_reply(true, dir.path()));
    crate::agent::folder_trust::record_for_test(dir.path(), false);
    assert!(!super::project_trusted_at_reply(true, dir.path()), "arrived trusted, untrusted before the reply");
    crate::agent::folder_trust::record_for_test(dir.path(), true);
    assert!(!super::project_trusted_at_reply(false, dir.path()), "arrived untrusted, trusted since");
}

#[test]
fn includes_baseline_keys_without_usage() {
    let meta = build_prompt_response_meta(args("sess-1", "prompt-1", 42_000, "grok-4.5"));
    assert_eq!(meta["sessionId"], "sess-1");
    assert_eq!(meta["requestId"], "prompt-1");
    assert_eq!(meta["promptId"], "prompt-1");
    assert_eq!(meta["totalTokens"], 42_000);
    assert_eq!(meta["modelId"], "grok-4.5");
    // No per-turn keys when usage is absent.
    assert!(meta.get("inputTokens").is_none());
    assert!(meta.get("outputTokens").is_none());
    assert!(meta.get("cachedReadTokens").is_none());
}

#[test]
fn enriches_meta_with_camelcase_token_keys() {
    let usage = TokenUsage {
        prompt_tokens: 1500,
        completion_tokens: 200,
        total_tokens: 1700,
        reasoning_tokens: 75,
        cached_prompt_tokens: 1000,
        cache_creation_prompt_tokens: 0,
    };
    let meta = build_prompt_response_meta(PromptResponseMetaArgs {
        last_turn_usage: Some(&usage),
        last_attempt_usage: Some(&usage),
        ..args("sess-1", "prompt-1", 1_700, "grok-4.5")
    });
    // Bot's _META_TOKEN_KEY_MAP expects exactly these camelCase keys.
    assert_eq!(meta["inputTokens"], 1500);
    assert_eq!(meta["outputTokens"], 200);
    assert_eq!(meta["cachedReadTokens"], 1000);
    // Reasoning tokens are carried through so diagnostics can read them
    assert_eq!(meta["reasoningTokens"], 75);
}

#[test]
fn preserves_zero_token_values() {
    // Responses API hits with no cache return a cached_prompt_tokens of 0
    // The key is still emitted as 0 so the bot can tell "no cache hit" from "no usage data"
    // The bot's _merge_meta_usage requires the key to be present and integer-typed
    let usage = TokenUsage {
        prompt_tokens: 100,
        completion_tokens: 10,
        total_tokens: 110,
        reasoning_tokens: 0,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
    };
    let meta = build_prompt_response_meta(PromptResponseMetaArgs {
        last_turn_usage: Some(&usage),
        last_attempt_usage: Some(&usage),
        ..args("s", "p", 110, "m")
    });
    assert_eq!(meta["cachedReadTokens"], 0);
    assert_eq!(meta["reasoningTokens"], 0);
}

#[test]
fn usage_object_lands_on_meta() {
    let mut ledger = fuigo_chat_state::UsageLedger::default();
    ledger.record_main_loop_call(
        "m",
        &TokenUsage {
            prompt_tokens: 100,
            completion_tokens: 10,
            total_tokens: 999_999,
            reasoning_tokens: 0,
            cached_prompt_tokens: 0,
            cache_creation_prompt_tokens: 0,
        },
        None,
        None,
    );
    let meta = build_prompt_response_meta(PromptResponseMetaArgs {
        prompt_usage: Some(crate::extensions::notification::PromptUsage::from(&ledger)),
        ..args("s", "p", 110, "m")
    });
    assert_eq!(meta["usage"]["totalTokens"], 110);
    assert_eq!(meta["usage"]["modelUsage"]["m"]["inputTokens"], 100);
    assert!(
        build_prompt_response_meta(args("s", "p", 0, "m"))
            .get("usage")
            .is_none()
    );
}

#[test]
fn cancel_trigger_lands_as_camelcase_meta_key() {
    // When send-now cancels a turn, the PromptResponse `_meta` carries `cancelTrigger: "send_now"`
    let meta = build_prompt_response_meta(PromptResponseMetaArgs {
        cancel_trigger: Some("send_now".to_string()),
        ..args("s", "p", 0, "m")
    });
    assert_eq!(meta["cancelTrigger"], "send_now");

    // When nothing was cancelled, the key must not appear
    let none = build_prompt_response_meta(args("s", "p", 0, "m"));
    assert!(none.get("cancelTrigger").is_none());
}

#[test]
fn tool_overrides_land_as_camelcase_meta_key() {
    let overrides = fuigo_sampling_types::ToolOverrides {
        x_search: Some(fuigo_sampling_types::XSearchOptions {
            date_bound: Some(
                fuigo_sampling_types::SearchDateBound::new(None, Some("2024-03-15".to_string()))
                    .unwrap(),
            ),
        }),
        web_search: None,
    };
    let meta = build_prompt_response_meta(PromptResponseMetaArgs {
        tool_overrides: Some(overrides),
        ..args("s", "p", 0, "m")
    });
    assert_eq!(
        meta["toolOverrides"]["xSearch"]["dateBound"]["toDate"],
        "2024-03-15"
    );
    assert!(meta["toolOverrides"].get("webSearch").is_none());

    let none = build_prompt_response_meta(args("s", "p", 0, "m"));
    assert!(none.get("toolOverrides").is_none());
}

#[test]
fn structured_output_maps_to_camelcase_meta_keys() {
    // Success carries the validated value under `structuredOutput`; no error key.
    let ok = build_prompt_response_meta(PromptResponseMetaArgs {
        structured_output: Some(Ok(serde_json::json!({"name": "ada"}))),
        ..args("s", "p", 0, "m")
    });
    assert_eq!(ok["structuredOutput"]["name"], "ada");
    assert!(ok.get("structuredOutputError").is_none());

    // Failure carries the message under `structuredOutputError`; no value key.
    let err = build_prompt_response_meta(PromptResponseMetaArgs {
        structured_output: Some(Err("output does not match the required schema".to_string())),
        ..args("s", "p", 0, "m")
    });
    assert_eq!(
        err["structuredOutputError"],
        "output does not match the required schema"
    );
    assert!(err.get("structuredOutput").is_none());

    // When no schema was requested, neither key is present
    let none = build_prompt_response_meta(args("s", "p", 0, "m"));
    assert!(none.get("structuredOutput").is_none());
    assert!(none.get("structuredOutputError").is_none());
}
