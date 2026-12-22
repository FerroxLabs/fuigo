//! A FluxRouter over-cap 402 keeps exactly the hold-reason header and `provider_specific_fields.{code,resets_at}`, nothing else.
use fuigo_sampler::{ApiBackend, SamplerConfig, SamplingClient, SamplingErrorInfo};
use fuigo_sampling_types::{
    ContentPart, ConversationItem, ConversationRequest, SamplingError, UserItem,
};
use fuigo_test_support::{MockInferenceServer, ScriptedResponse};
use serde_json::{Value, json};
use std::sync::Arc;

async fn refusal(body: Value, hold_header: Option<&str>) -> SamplingError {
    let server = MockInferenceServer::start().await.unwrap();
    let mut r = ScriptedResponse::json(402, body);
    if let Some(h) = hold_header {
        r.headers.push(("x-flux-hold-reason".into(), h.into()));
    }
    server.enqueue_response("/v1/chat/completions", r);
    let client = SamplingClient::new(SamplerConfig {
        base_url: server.url(),
        flux_base_url: Some(server.url()),
        api_key: Some("fixture-dummy".into()),
        api_backend: ApiBackend::ChatCompletions,
        model: "test-model".into(),
        max_retries: Some(3),
        ..Default::default()
    })
    .unwrap();
    let request = ConversationRequest {
        items: vec![ConversationItem::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::from("hi"),
            }],
            ..Default::default()
        })],
        ..Default::default()
    };
    client.conversation(request).await.unwrap_err()
}

#[tokio::test]
async fn over_cap_402_keeps_only_the_three_facts() {
    let body = json!({"error": {
        "message": "router text",
        "provider_specific_fields": {"code": "monthly_cap", "resets_at": "2027-01-01T00:00:00Z"}
    }});
    let hold = SamplingErrorInfo::from(&refusal(body, Some("monthly_cap_reached")).await)
        .upstream()
        .client_hold;
    assert_eq!(
        hold.response_headers(),
        Some(json!({"x-flux-hold-reason": "monthly_cap_reached"}))
    );
    assert_eq!(
        hold.body(),
        Some(
            json!({"provider_specific_fields": {"code": "monthly_cap", "resets_at": "2027-01-01T00:00:00Z"}})
        )
    );
    assert!(!format!("{hold:?}").contains("router text"));
}

#[tokio::test]
async fn plain_402_has_no_hold_facts() {
    let body = json!({"error": {"message": "router text"}});
    let hold = SamplingErrorInfo::from(&refusal(body, None).await)
        .upstream()
        .client_hold;
    assert_eq!((hold.response_headers(), hold.body()), (None, None));
}
