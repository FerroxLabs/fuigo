use super::*;
use crate::session::helpers::prepared_compaction_history::build_compaction_chat_history;

#[test]
fn compact_failure_maps_onto_engine_error_classes() {
    let err = |msg: &str| acp::Error::internal_error().data(msg.to_string());

    // Overflow → ContextOverflow with the message preserved, so the flag
    // doesn't depend on message text.
    let mapped = compact_failure_to_sample_error(CompactFailure::Overflow(err(
        "compact failed: API error (status 413 Payload Too Large): Request failed (HTTP 413).",
    )));
    assert!(matches!(&mapped, CompactionSampleError::ContextOverflow(m)
        if m.contains("HTTP 413")));
    assert!(mapped.is_deterministic());

    let mapped =
        compact_failure_to_sample_error(CompactFailure::Deterministic(err("compact failed: 400")));
    assert!(matches!(&mapped, CompactionSampleError::Build(_)));

    let mapped =
        compact_failure_to_sample_error(CompactFailure::Transient(err("compact failed: blip")));
    assert!(matches!(&mapped, CompactionSampleError::Other(_)));
    assert!(!mapped.is_deterministic());
}

#[test]
fn sampler_state_keeps_exact_latest_prepared_items() {
    let mut state = SamplerState::default();
    let first =
        build_compaction_chat_history(vec![ConversationItem::user("first")], None, true, None, 0);
    let second =
        build_compaction_chat_history(vec![ConversationItem::user("second")], None, true, None, 0);
    state.record_attempt(&first);
    state.record_attempt(&second);

    assert_eq!(
        serde_json::to_value(state.last_attempted_items.unwrap()).unwrap(),
        serde_json::to_value(second.items).unwrap()
    );
}

#[test]
fn acp_error_message_reads_string_and_object_shaped_data() {
    let string_err = acp::Error::internal_error().data("compact failed: boom");
    assert_eq!(
        crate::sampling::error::acp_error_message(&string_err),
        "compact failed: boom"
    );
    let object_err = acp::Error::internal_error()
        .data(serde_json::json!({"kind": "compact_cancelled", "message": "compact cancelled"}));
    assert_eq!(
        crate::sampling::error::acp_error_message(&object_err),
        "compact cancelled"
    );
    let no_data = acp::Error::internal_error();
    assert_eq!(
        crate::sampling::error::acp_error_message(&no_data),
        "Internal error"
    );
}

#[tokio::test]
async fn failed_summary_receipt_is_billed_once_as_a_side_call() {
    use fuigo_test_support::{MockInferenceServer, ScriptedResponse};

    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/responses",
        ScriptedResponse::json(
            502,
            serde_json::json!({
                "error": {"message": "Temporary failure"},
                "usage": {"input_tokens": 25, "output_tokens": 7, "cost_in_usd_ticks": 12}
            }),
        ),
    );
    let chat = crate::session::acp_session::support::spawn_test_chat_state(
        256_000,
        Box::new(fuigo_chat_state::NullChatPersistence),
    );
    let sampler = test_summary_sampler(
        &server,
        std::sync::Arc::new({
            let chat = chat.clone();
            move |model, usage, cost| {
                chat.record_side_call_usage(model.to_owned(), usage, cost, true);
            }
        }),
    );
    let result = sampler
        .sample_compaction(
            &[ConversationItem::user("request")],
            &CompactionPrompt {
                system: String::new(),
                user: String::new(),
            },
            Duration::from_secs(30),
        )
        .await;
    assert!(result.is_err());
    let bill = chat
        .try_get_prompt_usage()
        .await
        .unwrap()
        .expect("summary bill");
    assert_eq!(bill.totals.total_tokens(), 32);
    assert_eq!(bill.totals.cost_usd_ticks, Some(12));
    assert_eq!(bill.main_loop_model_calls, 0);
}

#[tokio::test]
async fn summary_veto_prevents_validation_retries_and_smaller_requests() {
    use fuigo_compaction::{FullReplaceConfig, FullReplaceError, sample_full_replace_summary};
    use fuigo_test_support::{
        MockInferenceServer, ScriptedResponse, sse::responses_api_script_exact,
    };

    for mut rejected in [
        ScriptedResponse::sse(responses_api_script_exact("too short", "test")),
        ScriptedResponse::text(413, "Request too large"),
    ] {
        let server = MockInferenceServer::start().await.unwrap();
        rejected
            .headers
            .push(("x-should-retry".into(), "false".into()));
        server.enqueue_response("/v1/responses", rejected);
        server.set_response("A usable summary of the request. ".repeat(30));
        let sampler = test_summary_sampler(&server, std::sync::Arc::new(|_, _, _| {}));
        let result = sample_full_replace_summary(
            &sampler,
            &[ConversationItem::user("request")],
            None,
            &FullReplaceConfig {
                max_attempts: 2,
                retry_delay_secs: 0,
                sampling_timeout_secs: 30,
            },
            &(),
        )
        .await;
        assert!(matches!(
            result,
            Err(FullReplaceError::Sampler {
                deterministic: true,
                context_overflow: false,
                ..
            })
        ));
        assert_eq!(server.request_count_for("/v1/responses"), 1);
    }
}

fn test_summary_sampler(
    server: &fuigo_test_support::MockInferenceServer,
    record_usage: SummaryUsageRecorder,
) -> ShellCompactionSampler {
    let config = SamplingConfig {
        base_url: server.url(),
        model: "test".into(),
        api_backend: fuigo_sampler::ApiBackend::Responses,
        ..Default::default()
    };
    ShellCompactionSampler::new(
        false,
        None,
        Vec::new(),
        Vec::new(),
        0,
        fuigo_sampler::SamplingClient::new(config.clone()).unwrap(),
        record_usage,
        acp::SessionId::new("summary-test"),
        config,
        Duration::from_secs(30),
        0,
        crate::util::config::CompactionToolChoice::None,
        tokio_util::sync::CancellationToken::new(),
    )
}
