//! Only the hold header and selected provider fields reach an opted-in client.
use fuigo_sampler::{ApiBackend, SamplerConfig, SamplingClient, SamplingErrorInfo};
use fuigo_sampling_types::{
    ContentPart, ConversationItem, ConversationRequest, SamplingError, UserItem,
    error::UpstreamError,
    refusal::{Action, stated_wait},
};
use fuigo_test_support::{MockInferenceServer, ScriptedResponse};
use serde_json::{Value, json};
use std::sync::Arc;

async fn refusal(status: u16, body: Value, hold_header: Option<&str>) -> SamplingError {
    let server = MockInferenceServer::start().await.unwrap();
    let mut r = ScriptedResponse::json(status, body);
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
        "provider_specific_fields": {
            "code": "monthly_cap", "resets_at": "2027-01-01T00:00:00Z",
            "reason": "other", "retry_after_seconds": 10, "available_at": 20
        }
    }});
    let hold = SamplingErrorInfo::from(&refusal(402, body, Some("monthly_cap_reached")).await)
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
    let numeric = json!({"provider_specific_fields": {"code": 42, "resets_at": 30}});
    assert_eq!(
        UpstreamError::default()
            .with_body(402, numeric.to_string().as_bytes())
            .client_hold
            .body(),
        Some(json!({"provider_specific_fields": {"resets_at": 30}}))
    );
}

#[tokio::test]
async fn a_403_limit_tells_the_client_when_it_ends() {
    let at = "2027-01-06T00:00:00Z";
    let limit = json!({"message": "router text", "type": "limit", "code": "daily_limit", "available_at": at});
    let nested = json!({"error": {"message": "router text", "code": "403", "provider_specific_fields": {
        "code": "daily_limit", "available_at": at
    }}});
    // Nothing is made up: no reason and no wait were sent, so none is handed on.
    let want = json!({"provider_specific_fields": {"code": "daily_limit", "available_at": at}});
    for body in [json!({"error": limit}), limit, nested] {
        let info = SamplingErrorInfo::from(&refusal(403, body.clone(), None).await);
        let replay: SamplingErrorInfo =
            serde_json::from_value(serde_json::to_value(&info).unwrap()).unwrap();
        assert_eq!(
            info.upstream().client_hold.body(),
            Some(want.clone()),
            "{body}"
        );
        assert_eq!(
            replay.upstream().client_hold.body(),
            Some(want.clone()),
            "{body}"
        );
    }
    let plain = json!({"error": {"message": "router text", "code": "403"}});
    let info = SamplingErrorInfo::from(&refusal(403, plain, None).await);
    assert_eq!(info.upstream().client_hold.body(), None);
}

#[tokio::test]
async fn plain_402_has_no_hold_facts() {
    let body = json!({"error": {"message": "router text"}});
    let hold = SamplingErrorInfo::from(&refusal(402, body, None).await)
        .upstream()
        .client_hold;
    assert_eq!((hold.response_headers(), hold.body()), (None, None));
}

#[tokio::test]
async fn nested_hold_fields_win_and_survive_sampler_replay() {
    let fields = json!({
        "reason": "future reason",
        "code": "monthly_cap",
        "retry_after_seconds": 600,
        "available_at": "2026-12-29T18:38:00.000Z",
        "resets_at": 1798761600
    });
    let body = json!({
        "reason": "flat", "code": "cloud_home_busy", "retry_after_seconds": 2, "available_at": 3,
        "error": {"code": "429", "provider_specific_fields": fields}
    });
    let info = SamplingErrorInfo::from(&refusal(429, body, Some("monthly_cap")).await);
    let upstream = info.upstream();
    assert_eq!(upstream.retry_after_s, None);
    assert_eq!(stated_wait(&upstream), None);
    assert_eq!(
        upstream.client_hold.body(),
        Some(json!({"provider_specific_fields": fields}))
    );
    let replay: SamplingErrorInfo =
        serde_json::from_value(serde_json::to_value(&info).unwrap()).unwrap();
    assert_eq!(replay.upstream(), upstream);
    assert!(
        !serde_json::to_string(&replay.upstream())
            .unwrap()
            .contains("future reason")
    );
}

#[test]
fn each_429_field_uses_the_first_valid_value_without_changing_retry_policy() {
    let mut body = json!({
        "code": "fallback", "reason": "flat", "retry_after_seconds": 5, "available_at": 100,
        "provider_specific_fields": {"reason": "outer", "retry_after_seconds": 20},
        "error": {
            "code": "unknown_code", "reason": "inner", "retry_after_seconds": 30,
            "provider_specific_fields": {"reason": "preferred", "retry_after_seconds": false}
        }
    });
    let upstream = |body: &Value| {
        UpstreamError {
            flux_routed: true,
            ..Default::default()
        }
        .with_body(429, body.to_string().as_bytes())
    };
    let result = upstream(&body);
    assert_eq!(
        result.client_hold.body(),
        Some(json!({"provider_specific_fields": {
            "reason": "preferred", "retry_after_seconds": 20,
            "code": "unknown_code", "available_at": 100
        }}))
    );
    assert_eq!(result.client_hold.code, None);
    assert_eq!(result.retry_after_s, None);
    assert_eq!(result.classification().action, Action::Pause);
    for status in [json!("429"), json!(429)] {
        body["error"]["code"] = status;
        assert_eq!(
            upstream(&body).client_hold.body_code,
            Some(json!("fallback"))
        );
    }
    body["code"] = Value::Null;
    assert_eq!(upstream(&body).client_hold.body_code, None);
}

#[tokio::test]
async fn the_wait_reaches_the_client_under_either_name() {
    let nested = json!({"error": {
        "code": "cloud_home_busy",
        "provider_specific_fields": {"error": "busy", "message": "busy", "reason": "starting", "retry_after": 7}
    }});
    let inner = json!({"error": {"code": "429", "provider_specific_fields": {"error": {
        "code": "cloud_home_busy", "reason": "starting", "retry_after": 7
    }}}});
    let flat = json!({"error": {
        "code": "cloud_home_busy", "state": "busy", "retry_after": 7, "retry_after_seconds": 9
    }});
    let starting = || Some(json!("starting"));
    for (body, reason) in [(nested, starting()), (inner, starting()), (flat, None)] {
        let info = SamplingErrorInfo::from(&refusal(429, body, None).await);
        let replay: SamplingErrorInfo =
            serde_json::from_value(serde_json::to_value(&info).unwrap()).unwrap();
        for hold in [info.upstream().client_hold, replay.upstream().client_hold] {
            let sent = hold.body().expect("hold fields");
            let sent = &sent["provider_specific_fields"];
            assert_eq!(sent["retry_after_seconds"], json!(7));
            assert_eq!(sent["code"], json!("cloud_home_busy"));
            assert_eq!(sent.get("reason"), reason.as_ref());
        }
    }
}

#[test]
fn flat_429_keeps_unknown_values_without_changing_the_wait() {
    let fields = json!({
        "code": "future_code", "reason": "pending_reconciliation",
        "retry_after_seconds": "600", "available_at": 1798761600
    });
    let upstream = UpstreamError {
        flux_routed: true,
        ..Default::default()
    }
    .with_body(429, fields.to_string().as_bytes());
    assert_eq!(upstream.classification().action, Action::Pause);
    assert_eq!(upstream.retry_after_s, None);
    assert_eq!(
        upstream.client_hold.body(),
        Some(json!({"provider_specific_fields": fields}))
    );
    assert_eq!(
        UpstreamError::default()
            .with_body(400, fields.to_string().as_bytes())
            .client_hold
            .body(),
        None
    );
}

#[test]
fn invalid_hold_values_are_dropped_and_numbers_stay_numbers() {
    let body = json!({"error": {"provider_specific_fields": {
        "reason": "x".repeat(129), "retry_after_seconds": true, "available_at": {}, "code": 42
    }}});
    let upstream = UpstreamError::default().with_body(429, body.to_string().as_bytes());
    assert_eq!(
        upstream.client_hold.body(),
        Some(json!({"provider_specific_fields": {"code": 42}}))
    );
}
