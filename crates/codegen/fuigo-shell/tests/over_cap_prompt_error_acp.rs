//! Opted-in clients get the hold header and provider fields in the `session/prompt` error.
//! A client that did not ask (`fuigo/overCapData` on `initialize`) gets the error data it got before.
//!
//! Against the REAL binary over stdio, with the mock as the configured router.
#![cfg(unix)]
use fuigo_test_support::{
    AgentSpawnSpec, InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer,
    MockModelEntry, RawStdioClient, TestSandbox,
    scripted::{ScriptedBody, ScriptedResponse},
};
use serde_json::{Value, json};
use std::time::Duration;

const MODEL: &str = "over-cap-model";

async fn call(client: &mut RawStdioClient, method: &str, params: Value) -> Value {
    client
        .request(method, method, params, Duration::from_secs(60), |_| None)
        .await
}

async fn prompt_error(client_capabilities: Value, response: ScriptedResponse) -> (Value, usize) {
    let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new(MODEL)])
        .await
        .unwrap();
    let sandbox = TestSandbox::new();
    let cwd = sandbox.workspace().to_owned();
    let mut client = RawStdioClient::spawn_with_spec(
        &server,
        &cwd,
        sandbox,
        &AgentSpawnSpec {
            agent_args: &["--no-leader", "-m", MODEL],
            ..AgentSpawnSpec::default()
        },
    )
    .await;
    let init = call(
        &mut client,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": client_capabilities}),
    )
    .await;
    assert!(init.get("result").is_some(), "initialize: {init}");
    let new = call(
        &mut client,
        "session/new",
        json!({"cwd": cwd, "mcpServers": []}),
    )
    .await;
    let session = new["result"]["sessionId"].clone();
    assert!(session.is_string(), "session/new: {new}");

    let refusal = server.expect_response(
        "over-cap",
        InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
        response,
    );
    let reply = call(
        &mut client,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "hello"}]}),
    )
    .await;
    refusal.assert_satisfied();
    let requests = server
        .requests()
        .iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .count();
    (reply, requests)
}

#[tokio::test]
async fn rate_limited_prompt_keeps_the_providers_reason_and_timing() {
    let response = ScriptedResponse {
        status: 429,
        headers: vec![("x-should-retry".into(), "false".into())],
        body: ScriptedBody::Json(json!({"error": {
            "message": "Earlier calls are still being settled.",
            "type": "rate_limit_error",
            "code": "cloud_home_busy",
            "provider_specific_fields": {
                "error": "cloud_home_busy",
                "reason": "example_reason",
                "retry_after_seconds": 120,
                "available_at": "2026-12-29T18:38:00.000Z"
            }
        }})),
    };
    let (reply, requests) =
        prompt_error(json!({"_meta": {"fuigo/overCapData": true}}), response).await;
    assert_eq!(requests, 1);
    assert_eq!(reply["error"]["code"], -32003);
    let data = &reply["error"]["data"];
    assert_eq!(data["upstream"]["http_status"], 429);
    assert!(data["upstream"].get("retry_after_s").is_none());
    assert!(data.get("response_headers").is_none());
    assert_eq!(
        data["body"],
        json!({"provider_specific_fields": {
            "code": "cloud_home_busy",
            "reason": "example_reason",
            "retry_after_seconds": 120,
            "available_at": "2026-12-29T18:38:00.000Z"
        }})
    );
}

#[tokio::test]
async fn a_daily_limit_403_is_sent_once_and_says_when_it_ends() {
    let response = || ScriptedResponse {
        status: 403,
        headers: vec![],
        body: ScriptedBody::Json(json!({"error": {
            "message": "Daily limit reached.", "type": "limit", "code": "daily_limit",
            "retry_after": 1, "available_at": "2027-01-06T00:00:00Z"
        }})),
    };
    let (opted, opted_requests) =
        prompt_error(json!({"_meta": {"fuigo/overCapData": true}}), response()).await;
    let (plain, plain_requests) = prompt_error(json!({}), response()).await;
    assert_eq!((opted_requests, plain_requests), (1, 1));
    let data = &opted["error"]["data"];
    assert_eq!(data["upstream"]["http_status"], 403, "{opted}");
    assert_eq!(
        data["body"],
        json!({"provider_specific_fields": {
            "code": "daily_limit", "retry_after_seconds": 1, "available_at": "2027-01-06T00:00:00Z"
        }}),
        "{opted}"
    );
    assert!(plain["error"]["data"].get("body").is_none(), "{plain}");
}

#[tokio::test]
async fn an_over_cap_prompt_error_carries_the_hold_only_for_a_client_that_asked() {
    let response = || ScriptedResponse {
        status: 402,
        headers: vec![("X-Flux-Hold-Reason".into(), "monthly_cap".into())],
        body: ScriptedBody::Json(json!({"error": {
            "message": "router text",
            "provider_specific_fields": {"code": "monthly_cap", "resets_at": "2027-01-01T00:00:00Z"}
        }})),
    };
    let (opted, opted_requests) =
        prompt_error(json!({"_meta": {"fuigo/overCapData": true}}), response()).await;
    let (plain, plain_requests) = prompt_error(json!({}), response()).await;

    // A router stop: the 402 is not retried.
    assert_eq!((opted_requests, plain_requests), (1, 1));

    let data = &opted["error"]["data"];
    assert!(data.is_object(), "session/prompt must fail: {opted}");
    assert_eq!(
        data["response_headers"],
        json!({"x-flux-hold-reason": "monthly_cap"}),
        "{opted}"
    );
    assert_eq!(
        data["body"],
        json!({"provider_specific_fields": {"code": "monthly_cap", "resets_at": "2027-01-01T00:00:00Z"}}),
        "{opted}"
    );
    // No router text rides on the new keys (`data.message` quotes the router as it did before them).
    for key in ["response_headers", "body", "upstream"] {
        assert!(!data[key].to_string().contains("router text"), "{opted}");
    }

    // A client that did not ask gets exactly the data a failed prompt carried before.
    let plain_data = &plain["error"]["data"];
    assert_eq!(
        plain_data,
        &json!({
            "message": "API error (status 402 Payment Required): router text",
            "http_status": 402,
            "error_kind": "api",
            "upstream": {
                "http_status": 402, "code": "monthly_cap", "codes": ["monthly_cap"],
                "hold_reason": "monthly_cap", "resets_at": "2027-01-01T00:00:00Z"
            },
            "verdicts": {
                "creditLimit": true, "freeUsage": false, "reauth": false, "httpStatus": 402,
                "maxTokensTruncation": false, "httpDump": false, "diskFull": false, "consumerUpsell": false
            }
        }),
        "{plain}"
    );
    assert_eq!(plain["error"]["code"], -32603, "{plain}");
    // The opted-in data is that plus the two keys.
    let mut without = data.clone();
    let map = without.as_object_mut().unwrap();
    map.remove("response_headers");
    map.remove("body");
    assert_eq!(&without, plain_data);
    assert_eq!(opted["error"]["code"], plain["error"]["code"]);
    assert_eq!(opted["error"]["message"], plain["error"]["message"]);
}
