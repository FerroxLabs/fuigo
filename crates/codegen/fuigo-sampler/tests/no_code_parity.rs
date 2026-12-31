//! A name outside the code field must not select a coded refusal policy.
use fuigo_sampler::retry::{RetryDecision, classify_error};
use fuigo_sampler::{
    ApiBackend, RequestId, RetryPolicy, SamplerActor, SamplerConfig, SamplingClient, SamplingEvent,
};
use fuigo_sampling_types::refusal::{Action, Signals, decide};
use fuigo_sampling_types::{ContentPart, ConversationItem, ConversationRequest, UserItem};
use fuigo_test_support::{MockInferenceServer, ScriptedResponse, SseEvent};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const BACKENDS: [ApiBackend; 3] = [
    ApiBackend::ChatCompletions,
    ApiBackend::Messages,
    ApiBackend::Responses,
];

fn path(b: &ApiBackend) -> &'static str {
    match b {
        ApiBackend::ChatCompletions => "/v1/chat/completions",
        ApiBackend::Responses => "/v1/responses",
        ApiBackend::Messages => "/v1/messages",
    }
}

fn request() -> ConversationRequest {
    ConversationRequest {
        items: vec![ConversationItem::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::from("hi"),
            }],
            ..Default::default()
        })],
        ..Default::default()
    }
}

/// What the Flux of today sends: a sentence and a type, no code anywhere.
fn plain_body(b: &ApiBackend, status: u16, ty: &str) -> Value {
    let message = "Flux could not do that right now.";
    match b {
        ApiBackend::ChatCompletions => {
            json!({"error": {"message": message, "type": ty, "param": null, "code": status.to_string()}})
        }
        ApiBackend::Messages => json!({"type": "error", "error": {"type": ty, "message": message}}),
        ApiBackend::Responses => {
            json!({"error": {"type": ty, "code": status.to_string(), "message": message, "param": null}})
        }
    }
}

fn api(status: u16, body: Value, retry_after: Option<u64>) -> fuigo_sampling_types::SamplingError {
    let bytes = serde_json::to_vec(&body).unwrap();
    fuigo_sampling_types::SamplingError::Api {
        status: reqwest::StatusCode::from_u16(status).unwrap(),
        message: fuigo_sampling_types::error::user_facing_api_error_message(
            reqwest::StatusCode::from_u16(status).unwrap(),
            &bytes,
        ),
        model_metadata: None,
        retry_after_secs: retry_after,
        should_retry: None,
        error_code: fuigo_sampling_types::error::parse_error_code(&bytes),
        upstream_state: None,
        upstream_type: None,
        upstream_details: fuigo_sampling_types::error::UpstreamError {
            flux_routed: true,
            retry_after_s: retry_after,
            ..Default::default()
        }
        .with_body(status, &bytes),
    }
}

/// The first thing the sampler actor does with `response`: retry it, fail it, or complete it.
async fn first_event(b: &ApiBackend, response: ScriptedResponse) -> (&'static str, u32) {
    let server = MockInferenceServer::start().await.unwrap();
    for _ in 0..16 {
        server.enqueue_response(path(b), response.clone());
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let h = SamplerActor::spawn(
        SamplerConfig {
            base_url: server.url(),
            flux_base_url: Some(server.url()),
            api_key: Some("fixture-dummy".into()),
            api_backend: b.clone(),
            model: "test-model".into(),
            ..Default::default()
        },
        RetryPolicy::default(),
        tx,
    );
    h.submit(RequestId::from("no-code"), request());
    let first = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(event) = rx.recv().await {
            match event {
                SamplingEvent::Retrying { .. } => return "retrying",
                SamplingEvent::Completed { .. } => return "completed",
                SamplingEvent::Failed { .. } => return "failed",
                _ => (),
            }
        }
        "closed"
    })
    .await
    .expect("sampler neither retried, completed nor failed");
    (first, server.request_count())
}

#[test]
fn no_code_401_still_refreshes() {
    for b in &BACKENDS {
        let e = api(401, plain_body(b, 401, "authentication_error"), None);
        let c = e.upstream().classification();
        assert!(c.is_terminal(), "{b:?}");
        assert!(
            c.refresh_eligible(401, true),
            "{b:?}: the one token refresh"
        );
        assert_eq!(c.reason, "keyRefused", "{b:?}");
    }
}

#[test]
fn no_code_403_and_402_stop_as_before() {
    for b in &BACKENDS {
        for (status, ty) in [(403, "permission_error"), (402, "insufficient_quota")] {
            let e = api(status, plain_body(b, status, ty), None);
            assert!(
                e.upstream().classification().is_terminal(),
                "{b:?} {status}"
            );
            assert!(
                matches!(classify_error(&e, 0, 15, 2), RetryDecision::Fatal(_)),
                "{b:?} {status}"
            );
        }
    }
}

#[test]
fn no_code_413_still_strips_images() {
    for b in &BACKENDS {
        let e = api(413, plain_body(b, 413, "invalid_request_error"), None);
        assert!(
            matches!(
                classify_error(&e, 0, 15, 2),
                RetryDecision::RetryWithImageStrip
            ),
            "{b:?}"
        );
    }
}

#[test]
fn no_code_429_keeps_its_two_tries() {
    for b in &BACKENDS {
        let e = api(429, plain_body(b, 429, "rate_limit_exceeded"), Some(1));
        assert!(
            matches!(
                classify_error(&e, 0, 15, 2),
                RetryDecision::RetryWithBackoff { .. }
            ),
            "{b:?}"
        );
        assert!(
            matches!(classify_error(&e, 1, 15, 2), RetryDecision::Fatal(_)),
            "{b:?}"
        );
    }
}

#[test]
fn no_code_503_keeps_its_fifteen_tries() {
    for b in &BACKENDS {
        let e = api(503, plain_body(b, 503, "api_error"), Some(1));
        assert!(
            !matches!(classify_error(&e, 13, 15, 2), RetryDecision::Fatal(_)),
            "{b:?}"
        );
        assert!(
            matches!(classify_error(&e, 14, 15, 2), RetryDecision::Fatal(_)),
            "{b:?}"
        );
    }
}

#[tokio::test]
async fn overload_does_not_override_a_veto_or_an_unavailable_model() {
    let mut reply = ScriptedResponse::sse(vec![SseEvent::data(
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Busy"}}"#,
    )]);
    reply
        .headers
        .push(("x-should-retry".into(), "false".into()));
    assert_eq!(
        first_event(&ApiBackend::Messages, reply).await,
        ("failed", 1)
    );
    for body in [
        json!({"error":{"code":"model_unavailable","message":"Model not available"}}),
        json!({"code":"model_unavailable","error":"Model not available"}),
        json!({"code":"model_not_found","error":"Model not available"}),
    ] {
        let reply = ScriptedResponse::json(503, body);
        assert_eq!(
            first_event(&ApiBackend::Responses, reply).await,
            ("failed", 1)
        );
    }
}

#[tokio::test]
async fn direct_responses_failure_honors_retry_headers() {
    let server = MockInferenceServer::start().await.unwrap();
    let client = SamplingClient::new(SamplerConfig {
        base_url: server.url(),
        api_backend: ApiBackend::Responses,
        model: "test-model".into(),
        ..Default::default()
    })
    .unwrap();

    for should_retry in [true, false] {
        let mut reply = ScriptedResponse::sse(vec![SseEvent::data(
            json!({"type":"response.failed","sequence_number":0,
                "response":{"id":"r","object":"response","created_at":1,"model":"m",
                    "status":"failed","output":[],
                    "error":{"code":"server_error","message":"Model is at capacity"}}})
            .to_string(),
        )]);
        reply.headers.push(("retry-after".into(), "60".into()));
        reply
            .headers
            .push(("x-should-retry".into(), should_retry.to_string()));
        server.enqueue_response(path(&ApiBackend::Responses), reply);

        let error = client.conversation_collect(request()).await.unwrap_err();
        assert_eq!(error.retry_after(), Some(60));
        assert_eq!(error.should_retry_header(), Some(should_retry));
        let decision = classify_error(&error, 0, 4, 2);
        if should_retry {
            assert!(matches!(
                decision,
                RetryDecision::RetryWithClientRebuild { backoff }
                    if backoff == Duration::from_secs(60)
            ));
        } else {
            assert!(matches!(decision, RetryDecision::Fatal(_)));
        }
    }
}

/// An error frame with no code after the reply began is resent, as it was.
#[tokio::test]
async fn no_code_mid_reply_error_is_still_resent() {
    for b in &BACKENDS {
        let message = "Flux had a problem with this reply.";
        let events = match b {
            ApiBackend::ChatCompletions => {
                let chunk = |delta: Value, finish: Value| {
                    json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"m",
                        "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
                };
                let mut last = chunk(json!({}), json!("stop"));
                last["error"] = json!({"type": "api_error", "message": message, "param": null});
                vec![
                    SseEvent::data(chunk(json!({"content":"hel"}), Value::Null).to_string()),
                    SseEvent::data(last.to_string()),
                ]
            }
            ApiBackend::Messages => vec![
                SseEvent::data(
                    json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant",
                        "content":[],"model":"m","stop_reason":null,
                        "usage":{"input_tokens":1,"output_tokens":0}}})
                    .to_string(),
                ),
                SseEvent::data(
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})
                        .to_string(),
                ),
                SseEvent::data(
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hel"}})
                        .to_string(),
                ),
                SseEvent::with_event(
                    "error",
                    json!({"type":"error","error":{"type":"api_error","message":message}}).to_string(),
                ),
            ],
            ApiBackend::Responses => vec![
                SseEvent::data(
                    json!({"type":"response.created","sequence_number":0,"response":{"id":"r","object":"response",
                        "created_at":1,"model":"m","status":"in_progress","output":[]}})
                    .to_string(),
                ),
                SseEvent::data(
                    json!({"type":"response.output_text.delta","sequence_number":1,"item_id":"i",
                        "output_index":0,"content_index":0,"delta":"hel"})
                    .to_string(),
                ),
                SseEvent::data(
                    json!({"type":"response.failed","sequence_number":2,"response":{"id":"r","object":"response",
                        "created_at":1,"model":"m","status":"failed","output":[],
                        "error":{"message":message}}})
                    .to_string(),
                ),
            ],
        };
        let (first, _) = first_event(b, ScriptedResponse::sse(events)).await;
        assert_eq!(first, "retrying", "{b:?}");
    }
}

/// A plain 429 from a surface that sends no code still takes its timed resend through the real actor.
#[tokio::test]
async fn no_code_429_is_retried_through_the_actor() {
    for b in &BACKENDS {
        let mut r = ScriptedResponse::json(429, plain_body(b, 429, "rate_limit_exceeded"));
        r.headers.push(("retry-after".into(), "1".into()));
        let (first, _) = first_event(b, r).await;
        assert_eq!(first, "retrying", "{b:?}");
    }
}

/// Words that stop a refusal today still stop it when no code names it.
#[test]
fn no_code_text_rules_are_unchanged() {
    let signals = |status: u16, text: &str| Signals {
        endpoint: "chat".into(),
        status,
        codes: vec![],
        limit: None,
        text: text.into(),
        wait: Some(30),
        hold_header: false,
    };
    assert_eq!(
        decide(&signals(503, "Cloud credit is exhausted.")).action,
        Action::Stop
    );
    assert_eq!(
        decide(&signals(
            503,
            "Flux billing is briefly unavailable. Please retry in 30s."
        ))
        .action,
        decide(&signals(503, "Something went wrong.")).action
    );
}

/// What 1.0.53 does with a refusal of this status when nothing names it in the code field.
#[derive(Clone, Copy)]
enum Today {
    /// 401: ends the request and is eligible for the one token refresh.
    Refresh,
    /// 402 and 403: final.
    Stop,
    /// 413: the images are stripped and the request resent.
    StripImages,
    /// 400: ends the request.
    NoRetry,
    Fifteen,
    /// 429: one resend after Retry-After, and none without it.
    TwoTries,
}

/// One refusal with no code: plain, with its name only in the old `error` field, and with it only in the header.
fn no_code_row(status: u16, name: &str, today: Today) {
    for b in &BACKENDS {
        for place in ["nowhere", "old field", "header"] {
            for retry_after in [None, Some(60)] {
                let ty = match status {
                    401 => "authentication_error",
                    403 => "permission_error",
                    _ => "None",
                };
                let mut body = plain_body(b, status, ty);
                if place == "old field" {
                    match b {
                        ApiBackend::ChatCompletions => {
                            body["error"]["provider_specific_fields"] = json!({"error": name})
                        }
                        _ => body["error"]["error"] = json!(name),
                    }
                }
                let mut e = api(status, body.clone(), retry_after);
                if place == "header"
                    && let fuigo_sampling_types::SamplingError::Api {
                        upstream_details, ..
                    } = &mut e
                {
                    *upstream_details = fuigo_sampling_types::error::UpstreamError {
                        flux_routed: true,
                        hold_reason: Some(name.into()),
                        retry_after_s: retry_after,
                        ..Default::default()
                    }
                    .with_body(status, &serde_json::to_vec(&body).unwrap());
                }
                let ctx = format!("{b:?} {status} {name} in {place}, retry-after {retry_after:?}");
                // What the client is told: a name 1.0.53 did not know reads "other".
                if place != "nowhere" {
                    let wire = serde_json::to_string(&e.upstream()).unwrap();
                    let known = [
                        "credit_hold",
                        "credit_exhausted",
                        "monthly_cap",
                        "billing_system_degraded",
                    ]
                    .contains(&name);
                    assert_eq!(wire.contains(name), known, "{ctx}: {wire}");
                    assert_eq!(wire.contains(r#""other""#), !known, "{ctx}: {wire}");
                }
                let c = e.upstream().classification();
                let first = classify_error(&e, 0, 15, 2);
                match today {
                    Today::Refresh => assert!(c.refresh_eligible(401, true), "{ctx}: {c:?}"),
                    Today::Stop => {
                        assert!(c.is_terminal(), "{ctx}");
                        assert!(matches!(first, RetryDecision::Fatal(_)), "{ctx}");
                    }
                    Today::StripImages => assert!(
                        matches!(first, RetryDecision::RetryWithImageStrip),
                        "{ctx}: {first:?}"
                    ),
                    Today::NoRetry => {
                        assert!(!c.is_terminal(), "{ctx}");
                        assert!(matches!(first, RetryDecision::Fatal(_)), "{ctx}");
                    }
                    Today::Fifteen => {
                        let RetryDecision::RetryWithClientRebuild { backoff } = first else {
                            panic!("{ctx}: {first:?}");
                        };
                        if let Some(secs) = retry_after {
                            assert_eq!(backoff, Duration::from_secs(secs), "{ctx}");
                        } else {
                            assert!(
                                (Duration::from_millis(1600)..=Duration::from_millis(2400))
                                    .contains(&backoff),
                                "{ctx}: {backoff:?}"
                            );
                        }
                        assert!(
                            matches!(classify_error(&e, 13, 15, 2), RetryDecision::Retry { .. }),
                            "{ctx}"
                        );
                        assert!(
                            matches!(classify_error(&e, 14, 15, 2), RetryDecision::Fatal(_)),
                            "{ctx}"
                        );
                    }
                    Today::TwoTries => match (first, retry_after) {
                        (RetryDecision::RetryWithBackoff { backoff, .. }, Some(secs)) => {
                            assert_eq!(backoff, Duration::from_secs(secs), "{ctx}");
                            assert!(
                                matches!(classify_error(&e, 1, 15, 2), RetryDecision::Fatal(_)),
                                "{ctx}"
                            );
                        }
                        (RetryDecision::Fatal(_), None) => assert!(c.is_terminal(), "{ctx}"),
                        (other, _) => panic!("{ctx}: {other:?}"),
                    },
                }
            }
        }
    }
}

macro_rules! no_code_rows {
    ($($test:ident: $status:literal $name:literal $today:ident;)*) => {$(
        #[test]
        fn $test() {
            no_code_row($status, $name, Today::$today);
        }
    )*};
}
no_code_rows! {
    no_code_cloud_home_busy: 429 "cloud_home_busy" TwoTries;
    no_code_recent_stops: 429 "recent_stops" TwoTries;
    no_code_too_many_home_replies: 429 "too_many_home_replies" TwoTries;
    no_code_cloud_home_unfunded: 402 "cloud_home_unfunded" Stop;
    no_code_credit_hold: 402 "credit_hold" Stop;
    no_code_credit_exhausted: 402 "credit_exhausted" Stop;
    no_code_monthly_cap: 402 "monthly_cap" Stop;
    no_code_cloud_home_stopped: 403 "cloud_home_stopped" Stop;
    no_code_cloud_home_ip_refused: 403 "cloud_home_ip_refused" Stop;
    no_code_elevation_not_available: 403 "elevation_not_available_for_cloud_home" Stop;
    no_code_cloud_home_key_revoked: 401 "cloud_home_key_revoked" Refresh;
    no_code_cloud_home_key_malformed: 401 "cloud_home_key_malformed" Refresh;
    no_code_cloud_home_billing_identity_missing: 401 "cloud_home_billing_identity_missing" Refresh;
    no_code_conflicting_credentials: 401 "conflicting_credentials" Refresh;
    no_code_cloud_home_gate_unavailable: 503 "cloud_home_gate_unavailable" Fifteen;
    no_code_cloud_home_state_lost: 503 "cloud_home_state_lost" Fifteen;
    no_code_cloud_home_billing_gate_off: 503 "cloud_home_billing_gate_off" Fifteen;
    no_code_cloud_home_gate_disabled: 503 "cloud_home_gate_disabled" Fifteen;
    no_code_media_busy: 503 "media_busy" Fifteen;
    no_code_billing_system_degraded: 503 "billing_system_degraded" Fifteen;
    no_code_cloud_home_call_too_large: 413 "cloud_home_call_too_large" StripImages;
    no_code_cost_unbounded: 413 "cost_unbounded" StripImages;
    no_code_memory_unavailable: 400 "memory_unavailable_for_cloud_home" NoRetry;
}

/// A provider rate limit named only in the old field keeps two tries, not three.
#[test]
fn no_code_provider_rate_limited() {
    for b in &BACKENDS {
        let mut body = plain_body(b, 429, "None");
        body["error"]["error"] = json!("provider_rate_limited");
        let e = api(429, body, Some(60));
        assert!(
            matches!(
                classify_error(&e, 0, 15, 2),
                RetryDecision::RetryWithBackoff { .. }
            ),
            "{b:?}"
        );
        assert!(
            matches!(classify_error(&e, 1, 15, 2), RetryDecision::Fatal(_)),
            "{b:?}"
        );
    }
}

/// "Retry in 120s" in the text of a plain 429 is not kept as a wait: the resend takes the short ladder.
#[test]
fn no_code_wait_in_the_text_keeps_the_short_ladder() {
    for b in &BACKENDS {
        let mut body = plain_body(b, 429, "None");
        body["error"]["message"] = json!("Too many replies are running. Retry in 120s.");
        let e = api(429, body, None);
        match classify_error(&e, 0, 15, 2) {
            RetryDecision::RetryWithBackoff { backoff, .. } => {
                assert!(backoff <= Duration::from_secs(3), "{b:?}: {backoff:?}")
            }
            other => panic!("{b:?}: {other:?}"),
        }
    }
}

/// `flux_busy` byte for byte: the ordinary 503 path, waiting about its 5 s.
#[test]
fn no_code_flux_busy_bytes() {
    let body: Value = serde_json::from_str(r#"{"error":{"message":"Flux is busy for a moment. Please send your message again in a minute.","type":"server_error","code":"flux_busy"}}"#).unwrap();
    let e = api(503, body, Some(5));
    let RetryDecision::RetryWithClientRebuild { backoff } = classify_error(&e, 0, 15, 2) else {
        panic!("not retried");
    };
    assert!(
        (Duration::from_secs(4)..=Duration::from_secs(6)).contains(&backoff),
        "{backoff:?}"
    );
    assert!(matches!(
        classify_error(&e, 13, 15, 2),
        RetryDecision::Retry { .. }
    ));
}

/// Mid-reply with the name only in the old field: the money stops end the reply as before, the others are resent.
#[test]
fn no_code_mid_reply_endings() {
    for (name, stops) in [
        ("credit_hold", true),
        ("credit_exhausted", true),
        ("monthly_cap", true),
        ("cloud_home_stopped", false),
        ("provider_silent", false),
        ("reply_time_limit", false),
    ] {
        let frame = json!({"error": {"type": "api_error", "message": "Flux ended this reply.", "error": name}});
        let e = fuigo_sampling_types::error::try_parse_stream_error_for_request(
            &frame.to_string(),
            true,
        )
        .expect("an error frame");
        assert_eq!(
            matches!(classify_error(&e, 0, 15, 2), RetryDecision::Fatal(_)),
            stops,
            "{name}"
        );
    }
}
