//! Flux Cloud home codes on all three surfaces, through the real stream path and the sampler actor:
//! which refusals are never resent, which get a few attempts, and that the body's code is the one that counts.
use fuigo_sampler::retry::{RetryDecision, classify_error};
use fuigo_sampler::{
    ApiBackend, RequestId, RetryPolicy, SamplerActor, SamplerConfig, SamplingErrorInfo,
    SamplingEvent,
};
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

/// A refusal body as each surface sends it: chat keeps the code in `provider_specific_fields.code` (its `error.code`
/// is the HTTP status); Messages and Responses keep it in `error.code`.
fn refusal_body(b: &ApiBackend, status: u16, code: &str, ty: &str) -> Value {
    let message = format!("Flux refused this call ({code}).");
    match b {
        ApiBackend::ChatCompletions => json!({"error": {
            "message": message, "type": ty, "param": null, "code": status.to_string(),
            "provider_specific_fields": {"code": code}
        }}),
        ApiBackend::Messages => {
            json!({"type": "error", "error": {"type": ty, "code": code, "message": message}})
        }
        ApiBackend::Responses => {
            json!({"error": {"type": ty, "code": code, "message": message, "param": null}})
        }
    }
}

fn refusal(b: &ApiBackend, status: u16, code: &str, headers: &[(&str, &str)]) -> ScriptedResponse {
    let mut r = ScriptedResponse::json(status, refusal_body(b, status, code, wire_type(b, status)));
    for (k, v) in headers {
        r.headers.push(((*k).into(), (*v).into()));
    }
    r
}

/// The error type each surface sends with a refusal of `status`.
fn wire_type(b: &ApiBackend, status: u16) -> &'static str {
    let messages = matches!(b, ApiBackend::Messages);
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        402 if messages => "invalid_request_error",
        402 => "insufficient_quota",
        413 if messages => "request_too_large",
        413 => "invalid_request_error",
        429 if messages => "rate_limit_error",
        429 => "rate_limit_exceeded",
        _ if messages => "overloaded_error",
        _ => "api_error",
    }
}

/// Some text, then the reply ends with `code` the way each surface ends a reply early.
fn cut(b: &ApiBackend, code: &str, ty: &str) -> ScriptedResponse {
    ScriptedResponse::sse(cut_events(b, code, ty, true))
}

/// The frames of a reply ended with `code`; without `text` the error frame is the only thing the reply says.
fn cut_events(b: &ApiBackend, code: &str, ty: &str, text: bool) -> Vec<SseEvent> {
    let message = format!("Flux ended this reply early ({code}).");
    let events = match b {
        ApiBackend::ChatCompletions => {
            let chunk = |delta: Value, finish: Value| {
                json!({"id":"x","object":"chat.completion.chunk","created":1,"model":"m",
                    "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
            };
            let mut last = chunk(json!({}), json!("stop"));
            last["error"] = json!({"code": code, "type": ty, "message": message, "param": null,
                "provider_specific_fields": {"code": code}});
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
                json!({"type":"error","error":{"type":ty,"code":code,"message":message}}).to_string(),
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
                    "error":{"code":code,"message":message}}})
                .to_string(),
            ),
        ],
    };
    let skip: &[usize] = match b {
        ApiBackend::ChatCompletions => &[0],
        ApiBackend::Messages => &[1, 2],
        ApiBackend::Responses => &[1],
    };
    events
        .into_iter()
        .enumerate()
        .filter(|(i, _)| text || !skip.contains(i))
        .map(|(_, e)| e)
        .collect()
}

#[derive(Debug)]
struct Outcome {
    failed: Option<SamplingErrorInfo>,
    retrying: usize,
    /// `(attempt, max_retries)` of each `Retrying` event.
    announced: Vec<(u32, u32)>,
    requests: u32,
}

/// Run one request through the sampler actor (default budget of 15 attempts) against `responses`, repeated.
async fn run(b: &ApiBackend, response: ScriptedResponse, flux: bool) -> Outcome {
    let server = MockInferenceServer::start().await.unwrap();
    for _ in 0..16 {
        server.enqueue_response(path(b), response.clone());
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let h = SamplerActor::spawn(
        SamplerConfig {
            base_url: server.url(),
            flux_base_url: flux.then(|| server.url()),
            api_key: Some("fixture-dummy".into()),
            api_backend: b.clone(),
            model: "test-model".into(),
            ..Default::default()
        },
        RetryPolicy::default(),
        tx,
    );
    h.submit(RequestId::from("home-code"), request());
    let mut out = Outcome {
        failed: None,
        retrying: 0,
        announced: Vec::new(),
        requests: 0,
    };
    tokio::time::timeout(Duration::from_secs(90), async {
        while let Some(event) = rx.recv().await {
            match event {
                SamplingEvent::Retrying {
                    attempt,
                    max_retries,
                    ..
                } => {
                    out.retrying += 1;
                    out.announced.push((attempt, max_retries));
                }
                SamplingEvent::Completed { .. } => return,
                SamplingEvent::Failed { error, .. } => {
                    out.failed = Some(error);
                    return;
                }
                _ => (),
            }
        }
    })
    .await
    .expect("sampler neither completed nor failed");
    tokio::time::sleep(Duration::from_millis(300)).await;
    out.requests = server.request_count();
    out
}

fn reason(o: &Outcome) -> (String, bool) {
    let c = o
        .failed
        .as_ref()
        .expect("failed")
        .upstream()
        .classification();
    (c.reason.clone(), c.is_terminal())
}

/// Refused before the reply: one request, final, and a 401 is not eligible for the token refresh.
#[tokio::test]
async fn never_resent_refusals_are_final_on_every_surface() {
    for b in &BACKENDS {
        for (status, code, want) in [
            (401, "cloud_home_key_revoked", "homeKey"),
            (401, "cloud_home_key_malformed", "homeKey"),
            (403, "cloud_home_stopped", "homeStopped"),
            (403, "cloud_home_ip_refused", "homeIpRefused"),
            (413, "cost_unbounded", "callTooLarge"),
            (402, "cloud_home_unfunded", "homeUnfunded"),
        ] {
            let o = run(b, refusal(b, status, code, &[]), true).await;
            let ctx = format!("{b:?} {status} {code}: {o:?}");
            assert_eq!(reason(&o), (want.into(), true), "{ctx}");
            assert_eq!((o.retrying, o.requests), (0, 1), "{ctx}");
            let info = o.failed.unwrap();
            assert!(
                !info
                    .upstream()
                    .classification()
                    .refresh_eligible(status, true),
                "{ctx}"
            );
            assert!(
                info.message.contains(code),
                "the user reads Flux's words: {ctx}"
            );
        }
    }
}

/// Ended mid-reply: final, never resent, and the over-cap facts carry the code on every surface.
#[tokio::test]
async fn mid_reply_endings_are_final_and_carry_the_code() {
    for b in &BACKENDS {
        for (code, ty, want) in [
            ("provider_silent", "timeout_error", "replyEnded"),
            ("reply_time_limit", "timeout_error", "replyEnded"),
            ("provider_broke_off", "api_error", "replyEnded"),
            ("cloud_home_stopped", "permission_error", "homeStopped"),
            (
                "billing_system_degraded",
                "service_unavailable",
                "billingDegraded",
            ),
            ("credit_hold", "insufficient_quota", "creditHold"),
            ("credit_exhausted", "billing_error", "credit"),
            ("monthly_cap", "billing_error", "spendCap"),
            ("daily_cap", "billing_error", "spendCap"),
        ] {
            let o = run(b, cut(b, code, ty), true).await;
            let ctx = format!("{b:?} {code}: {o:?}");
            assert_eq!(reason(&o), (want.into(), true), "{ctx}");
            assert_eq!((o.retrying, o.requests), (0, 1), "{ctx}");
            let hold = o.failed.unwrap().upstream().client_hold;
            assert_eq!(
                hold.body(),
                Some(json!({"provider_specific_fields": {"code": code}})),
                "{ctx}"
            );
        }
    }
}

/// 503s that a quick resend rarely fixes: three attempts in all, not the 15-attempt budget.
#[tokio::test]
async fn bounded_503_refusals_stop_after_three_attempts() {
    for (b, code) in [
        (ApiBackend::ChatCompletions, "billing_system_degraded"),
        (ApiBackend::Messages, "billing_system_degraded"),
        (ApiBackend::Responses, "billing_system_degraded"),
        (ApiBackend::ChatCompletions, "cloud_home_gate_unavailable"),
        (ApiBackend::Responses, "cloud_home_state_lost"),
    ] {
        let o = run(&b, refusal(&b, 503, code, &[("retry-after", "1")]), true).await;
        let ctx = format!("{b:?} {code}: {o:?}");
        assert_eq!((o.retrying, o.requests), (2, 3), "{ctx}");
        assert!(!reason(&o).1, "{ctx}");
    }
}

/// Flux can also send `billing_system_degraded` as a 429. That is an ordinary rate limit to the sampler: two tries
/// (one resend after the Retry-After), not the three a 503 gets; it then ends the turn with Flux's text, not final.
#[tokio::test]
async fn degraded_billing_sent_as_a_429_gets_two_tries_and_shows_flux_text() {
    for b in &BACKENDS {
        let o = run(
            b,
            refusal(b, 429, "billing_system_degraded", &[("retry-after", "1")]),
            true,
        )
        .await;
        let ctx = format!("{b:?}: {o:?}");
        assert_eq!((o.retrying, o.requests), (1, 2), "{ctx}");
        assert!(!reason(&o).1, "{ctx}");
        assert!(
            o.failed
                .unwrap()
                .message
                .contains("billing_system_degraded"),
            "{ctx}"
        );
    }
}

/// A 429 `provider_rate_limited` waits out its Retry-After up to three tries instead of failing after one resend.
#[tokio::test]
async fn provider_rate_limited_gets_three_tries() {
    for b in &BACKENDS {
        let o = run(
            b,
            refusal(b, 429, "provider_rate_limited", &[("retry-after", "1")]),
            true,
        )
        .await;
        let ctx = format!("{b:?}: {o:?}");
        assert_eq!((o.retrying, o.requests), (2, 3), "{ctx}");
        assert_eq!(
            o.announced.last(),
            Some(&(2, 3)),
            "the counter's total: {ctx}"
        );
    }
}

/// The same 503 and 429 away from Flux keep the ordinary budgets.
#[tokio::test]
async fn off_flux_codes_keep_the_ordinary_budgets() {
    let b = ApiBackend::ChatCompletions;
    let o = run(
        &b,
        refusal(&b, 429, "provider_rate_limited", &[("retry-after", "1")]),
        false,
    )
    .await;
    assert_eq!((o.retrying, o.requests), (1, 2), "{o:?}");
    let e = api(
        503,
        refusal_body(&b, 503, "billing_system_degraded", "error"),
        false,
        Some(1),
    );
    assert!(!matches!(
        classify_error(&e, 5, 15, 2),
        RetryDecision::Fatal(_)
    ));
}

/// The body's code wins over the header: a busy home with a stale hold header still takes the 429 path.
#[tokio::test]
async fn the_body_code_beats_the_header() {
    for b in &BACKENDS {
        let o = run(
            b,
            refusal(
                b,
                429,
                "cloud_home_busy",
                &[("retry-after", "1"), ("x-flux-hold-reason", "credit_hold")],
            ),
            true,
        )
        .await;
        assert_eq!((o.retrying, o.requests), (2, 3), "{b:?}: {o:?}");
        let o = run(
            b,
            refusal(
                b,
                402,
                "cloud_home_unfunded",
                &[("x-flux-hold-reason", "concurrency")],
            ),
            true,
        )
        .await;
        assert_eq!(reason(&o), ("homeUnfunded".into(), true), "{b:?}: {o:?}");
    }
}

/// Codes that already behaved right keep doing so.
#[tokio::test]
async fn already_correct_refusals_are_unchanged() {
    for b in &BACKENDS {
        for (status, code, headers, want) in [
            (
                429,
                "too_many_home_replies",
                &[
                    ("retry-after", "1"),
                    ("x-flux-hold-reason", "too_many_home_replies"),
                ][..],
                (1, 2),
            ),
            (429, "cloud_home_busy", &[("retry-after", "1")][..], (2, 3)),
            (
                402,
                "credit_hold",
                &[("x-flux-hold-reason", "credit_hold")][..],
                (0, 1),
            ),
            (402, "credit_exhausted", &[][..], (0, 1)),
            (402, "monthly_cap", &[][..], (0, 1)),
            (402, "daily_cap", &[][..], (0, 1)),
        ] {
            let o = run(b, refusal(b, status, code, headers), true).await;
            assert_eq!((o.retrying, o.requests), want, "{b:?} {code}: {o:?}");
        }
    }
}

fn api(
    status: u16,
    body: Value,
    flux: bool,
    retry_after: Option<u64>,
) -> fuigo_sampling_types::SamplingError {
    let bytes = serde_json::to_vec(&body).unwrap();
    let mut headers = serde_json::Map::new();
    if let Some(w) = retry_after {
        headers.insert("retry-after".into(), w.to_string().into());
    }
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
            flux_routed: flux,
            retry_after_s: retry_after,
            ..Default::default()
        }
        .with_body(status, &bytes),
    }
}

/// A request that is too large is tried without images; a cost Flux cannot bound stays final, as no size changes it.
#[test]
fn only_an_unbounded_cost_413_skips_the_image_strip() {
    let coded = |b: &ApiBackend| refusal_body(b, 413, "cost_unbounded", "error");
    for b in &BACKENDS {
        let large = refusal_body(b, 413, "cloud_home_call_too_large", "error");
        assert!(
            matches!(
                classify_error(&api(413, large, true, None), 0, 15, 2),
                RetryDecision::RetryWithImageStrip
            ),
            "{b:?} too large"
        );
        assert!(
            matches!(
                classify_error(&api(413, coded(b), true, None), 0, 15, 2),
                RetryDecision::Fatal(_)
            ),
            "{b:?}"
        );
        assert!(
            matches!(
                classify_error(&api(413, coded(b), false, None), 0, 15, 2),
                RetryDecision::RetryWithImageStrip
            ),
            "{b:?} off Flux"
        );
    }
    let plain = json!({"error": {"message": "request too large", "type": "error", "code": "413"}});
    assert!(matches!(
        classify_error(&api(413, plain, true, None), 0, 15, 2),
        RetryDecision::RetryWithImageStrip
    ));
}

/// A plain Flux 401 keeps its one token refresh; the home key codes do not get it.
#[test]
fn only_a_plain_401_is_refresh_eligible() {
    let plain = api(
        401,
        json!({"error": {"message": "bad key", "type": "authentication_error"}}),
        true,
        None,
    );
    assert!(
        plain
            .upstream()
            .classification()
            .refresh_eligible(401, true)
    );
    for b in &BACKENDS {
        let e = api(
            401,
            refusal_body(b, 401, "cloud_home_key_revoked", "error"),
            true,
            None,
        );
        assert!(
            !e.upstream().classification().refresh_eligible(401, true),
            "{b:?}"
        );
        assert!(e.is_terminal_refusal(), "{b:?}");
    }
}

/// `media_busy` keeps the ordinary 503 path and waits its 5 s Retry-After.
#[test]
fn media_busy_honours_its_retry_after() {
    let e = api(
        503,
        refusal_body(&ApiBackend::ChatCompletions, 503, "media_busy", "error"),
        true,
        Some(5),
    );
    for attempt in [0, 5] {
        let backoff = match classify_error(&e, attempt, 15, 2) {
            RetryDecision::Retry { backoff }
            | RetryDecision::RetryWithClientRebuild { backoff } => backoff,
            other => panic!("attempt {attempt}: {other:?}"),
        };
        assert!(
            (Duration::from_secs(4)..=Duration::from_secs(6)).contains(&backoff),
            "{backoff:?}"
        );
    }
}

/// A coded Flux 503 says its own cause instead of the generic overload text; the same body off Flux is an overload.
#[test]
fn a_coded_flux_503_is_not_a_generic_overload() {
    for b in &BACKENDS {
        for code in [
            "billing_system_degraded",
            "cloud_home_gate_unavailable",
            "media_busy",
        ] {
            let body = refusal_body(b, 503, code, wire_type(b, 503));
            assert!(
                !api(503, body, true, Some(5)).is_overloaded(),
                "{b:?} {code}"
            );
        }
    }
    let body = refusal_body(
        &ApiBackend::Messages,
        503,
        "billing_system_degraded",
        "overloaded_error",
    );
    assert!(api(503, body, false, Some(5)).is_overloaded());
}

/// Only a Flux code rides on the over-cap facts; a relayed provider code does not.
#[test]
fn a_provider_code_is_not_an_over_cap_fact() {
    for b in [ApiBackend::Messages, ApiBackend::Responses] {
        let e = api(
            400,
            refusal_body(&b, 400, "invalid_api_key", "invalid_request_error"),
            true,
            None,
        );
        assert_eq!(e.upstream().client_hold.body(), None, "{b:?}");
        let e = api(
            402,
            refusal_body(&b, 402, "cloud_home_unfunded", "billing_error"),
            true,
            None,
        );
        assert_eq!(
            e.upstream().client_hold.body(),
            Some(json!({"provider_specific_fields": {"code": "cloud_home_unfunded"}})),
            "{b:?}"
        );
    }
}

/// With rate-limit retries turned off, `provider_rate_limited` is not retried either.
#[test]
fn provider_rate_limited_respects_disabled_rate_limit_retries() {
    let b = ApiBackend::ChatCompletions;
    let e = api(
        429,
        refusal_body(&b, 429, "provider_rate_limited", "rate_limit_exceeded"),
        true,
        Some(1),
    );
    assert!(matches!(
        classify_error(&e, 0, 15, fuigo_sampler::RATE_LIMIT_RETRY_DISABLED),
        RetryDecision::Fatal(_)
    ));
    assert!(!matches!(
        classify_error(&e, 1, 15, 2),
        RetryDecision::Fatal(_)
    ));
}

/// A user-configured rate-limit retry count above three is kept: the Flux code never lowers it.
#[test]
fn provider_rate_limited_never_lowers_a_raised_rate_limit_count() {
    let b = ApiBackend::ChatCompletions;
    let e = api(
        429,
        refusal_body(&b, 429, "provider_rate_limited", "rate_limit_exceeded"),
        true,
        Some(1),
    );
    // Configured 6 of a 15-attempt budget: the fifth resend is still allowed, the sixth try is the last.
    assert!(!matches!(
        classify_error(&e, 4, 15, 6),
        RetryDecision::Fatal(_)
    ));
    assert!(matches!(
        classify_error(&e, 5, 15, 6),
        RetryDecision::Fatal(_)
    ));
    // The ordinary threshold of 2 is raised to 3, and off means off.
    assert!(!matches!(
        classify_error(&e, 1, 15, 2),
        RetryDecision::Fatal(_)
    ));
    assert!(matches!(
        classify_error(&e, 2, 15, 2),
        RetryDecision::Fatal(_)
    ));
    assert!(matches!(
        classify_error(&e, 0, 15, 1),
        RetryDecision::Fatal(_)
    ));
}

/// Credit and cap refusals, before the reply (402) and mid-reply: final on every surface, no resend, and Flux's
/// own text is the one shown. A 402 carries no Retry-After; the monthly cap keeps its header and the body still wins.
#[tokio::test]
async fn credit_and_cap_refusals_are_final_and_show_flux_text() {
    for b in &BACKENDS {
        for (code, headers, want) in [
            (
                "credit_hold",
                &[("x-flux-hold-reason", "credit_hold")][..],
                "creditHold",
            ),
            ("credit_exhausted", &[][..], "credit"),
            (
                "monthly_cap",
                &[("x-flux-hold-reason", "monthly_cap")][..],
                "spendCap",
            ),
            (
                "monthly_cap",
                &[("x-flux-hold-reason", "concurrency")][..],
                "spendCap",
            ),
        ] {
            let o = run(b, refusal(b, 402, code, headers), true).await;
            let ctx = format!("{b:?} 402 {code} {headers:?}: {o:?}");
            assert_eq!(reason(&o), (want.into(), true), "{ctx}");
            assert_eq!((o.retrying, o.requests), (0, 1), "{ctx}");
            assert!(o.failed.unwrap().message.contains(code), "{ctx}");
        }
        for (code, ty, want) in [
            (
                "credit_hold",
                if matches!(b, ApiBackend::Messages) {
                    "billing_error"
                } else {
                    "insufficient_quota"
                },
                "creditHold",
            ),
            ("credit_exhausted", "billing_error", "credit"),
            ("monthly_cap", "billing_error", "spendCap"),
        ] {
            let o = run(b, cut(b, code, ty), true).await;
            let ctx = format!("{b:?} mid-reply {code}: {o:?}");
            assert_eq!(reason(&o), (want.into(), true), "{ctx}");
            assert_eq!((o.retrying, o.requests), (0, 1), "{ctx}");
            assert!(o.failed.unwrap().message.contains(code), "{ctx}");
        }
    }
}

/// A busy home says it clears in a moment and gives no Retry-After: with its code it gets one short resend.
#[tokio::test]
async fn a_coded_busy_home_without_a_retry_after_is_resent_once() {
    for b in &BACKENDS {
        let o = run(b, refusal(b, 429, "cloud_home_busy", &[]), true).await;
        assert_eq!((o.retrying, o.requests), (1, 2), "{b:?}: {o:?}");
        assert!(!reason(&o).1, "{b:?}: {o:?}");
    }
}

/// Put `word` where a Flux that keeps its old fields also names the refusal.
fn old_error_field(b: &ApiBackend, body: &mut Value, word: &str) {
    match b {
        ApiBackend::ChatCompletions => {
            body["error"]["provider_specific_fields"]["error"] = json!(word)
        }
        _ => body["error"]["error"] = json!(word),
    }
}

/// `recent_stops` with no stated wait has nothing to wait for: it stops, and is not resent on a guess.
#[tokio::test]
async fn recent_stops_without_a_retry_after_is_not_resent() {
    for b in &BACKENDS {
        let mut body = refusal_body(b, 429, "recent_stops", wire_type(b, 429));
        old_error_field(b, &mut body, "cloud_home_busy");
        let o = run(b, ScriptedResponse::json(429, body), true).await;
        assert_eq!((o.retrying, o.requests), (0, 1), "{b:?}: {o:?}");
        assert!(o.failed.unwrap().message.contains("recent_stops"), "{b:?}");
    }
}

/// `too_many_home_replies` waits the time Flux states (header or the words "Retry in 120s"), then resends once.
#[test]
fn too_many_home_replies_waits_its_stated_time() {
    let b = ApiBackend::ChatCompletions;
    let waits = |e: &fuigo_sampling_types::SamplingError| match classify_error(e, 0, 15, 2) {
        RetryDecision::RetryWithBackoff { backoff, .. } => backoff,
        other => panic!("{other:?}"),
    };
    let by_header = api(
        429,
        refusal_body(&b, 429, "too_many_home_replies", "rate_limit_exceeded"),
        true,
        Some(120),
    );
    assert!(waits(&by_header) >= Duration::from_secs(120));
    assert!(matches!(
        classify_error(&by_header, 1, 15, 2),
        RetryDecision::Fatal(_)
    ));
    let by_text = api(
        429,
        json!({"error": {
            "message": "Too many replies are running at once on this account. Please retry shortly. Retry in 120s.",
            "type": "rate_limit_exceeded", "code": "429",
            "provider_specific_fields": {"code": "too_many_home_replies"}
        }}),
        true,
        None,
    );
    assert!(waits(&by_text) >= Duration::from_secs(120));
}

/// Until Flux sends a degraded billing system as a 503, it arrives as a 200 with one error frame and nothing else:
/// the turn ends at once with Flux's text, with no automatic retry and no resend.
#[tokio::test]
async fn degraded_billing_as_a_bare_error_frame_ends_the_turn_at_once() {
    for b in &BACKENDS {
        let frames = cut_events(b, "billing_system_degraded", "service_unavailable", false);
        let o = run(b, ScriptedResponse::sse(frames), true).await;
        let ctx = format!("{b:?}: {o:?}");
        assert_eq!(reason(&o), ("billingDegraded".into(), true), "{ctx}");
        assert_eq!((o.retrying, o.requests), (0, 1), "{ctx}");
        assert!(
            o.failed
                .unwrap()
                .message
                .contains("billing_system_degraded"),
            "{ctx}"
        );
    }
}

#[derive(Clone, Copy)]
enum Want {
    Final(&'static str),
    Bounded,
    Timed,
    /// The ordinary 503 budget, each try after the stated wait.
    Many,
}

/// The same body with the code removed, as an unknown future code or an old gateway would send it.
fn without_code(b: &ApiBackend, mut body: Value) -> Value {
    match b {
        ApiBackend::ChatCompletions => {
            body["error"]["provider_specific_fields"]
                .as_object_mut()
                .map(|p| p.remove("code"));
        }
        _ => {
            body["error"].as_object_mut().map(|e| e.remove("code"));
        }
    }
    body
}

/// Every code on Flux's final Cloud home list, on all three surfaces: the code is read from its own place, before
/// the old `error` field, and decides the behaviour. 429/503 that clear get their timed tries; the rest stop with
/// Flux's own text, never refreshed, never resent.
#[tokio::test]
async fn every_cloud_home_code_behaves_as_listed_on_every_surface() {
    use Want::{Bounded, Final, Many, Timed};
    let list: &[(u16, &str, Want)] = &[
        (429, "cloud_home_busy", Bounded),
        (429, "recent_stops", Timed),
        (429, "too_many_home_replies", Timed),
        (503, "media_busy", Many),
        (402, "cloud_home_unfunded", Final("homeUnfunded")),
        (403, "cloud_home_stopped", Final("homeStopped")),
        (403, "cloud_home_ip_refused", Final("homeIpRefused")),
        (
            403,
            "elevation_not_available_for_cloud_home",
            Final("homeRefused"),
        ),
        (401, "cloud_home_key_revoked", Final("homeKey")),
        (401, "cloud_home_key_malformed", Final("homeKey")),
        (401, "cloud_home_billing_identity_missing", Final("homeKey")),
        (401, "conflicting_credentials", Final("homeKey")),
        (503, "cloud_home_gate_unavailable", Bounded),
        (503, "cloud_home_state_lost", Bounded),
        (503, "cloud_home_billing_gate_off", Bounded),
        (503, "cloud_home_gate_disabled", Bounded),
        (413, "cost_unbounded", Final("callTooLarge")),
        (
            400,
            "memory_unavailable_for_cloud_home",
            Final("homeRefused"),
        ),
    ];
    for b in &BACKENDS {
        for (status, code, want) in list {
            if matches!(want, Many) {
                let body = refusal_body(b, *status, code, wire_type(b, *status));
                let e = api(*status, body, true, Some(5));
                for attempt in 0..14 {
                    let backoff = match classify_error(&e, attempt, 15, 2) {
                        RetryDecision::Retry { backoff }
                        | RetryDecision::RetryWithClientRebuild { backoff } => backoff,
                        other => panic!("{b:?} {code} {attempt}: {other:?}"),
                    };
                    assert_eq!(backoff, Duration::from_secs(5), "{b:?} {code} {attempt}");
                }
                continue;
            }
            let mut headers = vec![("retry-after", "1")];
            if *status != 402 {
                headers.push(("x-flux-hold-reason", *code));
            }
            if matches!(want, Final(_)) {
                headers.remove(0);
            }
            let mut body = refusal_body(b, *status, code, wire_type(b, *status));
            if *code == "recent_stops" {
                // Flux's old field still says cloud_home_busy: the code is read first.
                old_error_field(b, &mut body, "cloud_home_busy");
            }
            let mut r = ScriptedResponse::json(*status, body);
            for (k, v) in &headers {
                r.headers.push(((*k).into(), (*v).into()));
            }
            let o = run(b, r, true).await;
            let ctx = format!("{b:?} {status} {code}: {o:?}");
            match want {
                Final(reason_name) => {
                    assert_eq!(reason(&o), ((*reason_name).into(), true), "{ctx}");
                    assert_eq!((o.retrying, o.requests), (0, 1), "{ctx}");
                    let info = o.failed.unwrap();
                    assert_eq!(info.upstream().code.as_deref(), Some(*code), "{ctx}");
                    assert!(info.message.contains(code), "Flux's words: {ctx}");
                    assert!(
                        !info
                            .upstream()
                            .classification()
                            .refresh_eligible(*status, true),
                        "{ctx}"
                    );
                }
                Bounded => {
                    assert_eq!((o.retrying, o.requests), (2, 3), "{ctx}");
                    assert!(!reason(&o).1, "{ctx}");
                }
                Timed => {
                    assert_eq!((o.retrying, o.requests), (1, 2), "{ctx}");
                    assert!(!reason(&o).1, "{ctx}");
                    assert_eq!(
                        o.failed.as_ref().unwrap().upstream().code.as_deref(),
                        Some(*code),
                        "{ctx}"
                    );
                }
                Many => unreachable!(),
            }
        }
    }
}

/// A code Flux has not told us about behaves as its HTTP status does without a code.
#[test]
fn an_unknown_future_code_falls_back_to_the_status_behaviour() {
    for b in &BACKENDS {
        for status in [400u16, 401, 402, 403, 413, 429, 503] {
            let ty = wire_type(b, status);
            let coded = refusal_body(b, status, "cloud_home_future_code", ty);
            let plain = without_code(b, coded.clone());
            let (c, p) = (
                api(status, coded, true, Some(1)),
                api(status, plain, true, Some(1)),
            );
            let ctx = format!("{b:?} {status}");
            assert_eq!(
                std::mem::discriminant(&classify_error(&c, 0, 15, 2)),
                std::mem::discriminant(&classify_error(&p, 0, 15, 2)),
                "{ctx}"
            );
            assert_eq!(
                c.upstream().classification().action,
                p.upstream().classification().action,
                "{ctx}"
            );
            assert_eq!(
                c.upstream().classification().refresh_eligible(status, true),
                p.upstream().classification().refresh_eligible(status, true),
                "{ctx}"
            );
        }
    }
}

/// Both fields together: the code says `recent_stops`, the old error field still says `cloud_home_busy`. The code is
/// read first, so the resend waits the whole Retry-After (past the usual 120 s cap too) and never the busy home's 2 s.
#[tokio::test]
async fn recent_stops_with_the_old_busy_field_waits_its_retry_after() {
    for b in &BACKENDS {
        let mut body = refusal_body(b, 429, "recent_stops", wire_type(b, 429));
        old_error_field(b, &mut body, "cloud_home_busy");
        for secs in [1, 120, 300, 3600] {
            let e = api(429, body.clone(), true, Some(secs));
            let ctx = format!("{b:?} retry-after {secs}");
            let u = e.upstream();
            assert_eq!(u.code.as_deref(), Some("recent_stops"), "{ctx}");
            assert!(!u.codes.iter().any(|c| c == "cloud_home_busy"), "{ctx}");
            match classify_error(&e, 0, 15, 2) {
                RetryDecision::RetryWithBackoff { backoff, .. } => {
                    assert_eq!(backoff, Duration::from_secs(secs), "{ctx}")
                }
                other => panic!("{ctx}: {other:?}"),
            }
            assert!(
                matches!(classify_error(&e, 1, 15, 2), RetryDecision::Fatal(_)),
                "{ctx}: one resend"
            );
        }
        // Through the real client and actor: nothing goes out before the stated four seconds.
        let mut r = ScriptedResponse::json(429, body);
        r.headers.push(("retry-after".into(), "4".into()));
        r.headers
            .push(("x-flux-hold-reason".into(), "recent_stops".into()));
        let start = std::time::Instant::now();
        let o = run(b, r, true).await;
        assert!(start.elapsed() >= Duration::from_secs(4), "{b:?}: {o:?}");
        assert_eq!((o.retrying, o.requests), (1, 2), "{b:?}: {o:?}");
    }
}

/// The client caps a 429's header at 120 s; a coded wait beyond it still reaches the retry in full.
#[test]
fn a_coded_wait_beyond_the_header_cap_is_kept() {
    let b = ApiBackend::Messages;
    let mut e = api(
        429,
        refusal_body(&b, 429, "recent_stops", "rate_limit_error"),
        true,
        Some(300),
    );
    if let fuigo_sampling_types::SamplingError::Api {
        retry_after_secs, ..
    } = &mut e
    {
        *retry_after_secs = Some(120);
    }
    match classify_error(&e, 0, 15, 2) {
        RetryDecision::RetryWithBackoff { backoff, .. } => {
            assert_eq!(backoff, Duration::from_secs(300))
        }
        other => panic!("{other:?}"),
    }
}

/// A coded 503 waits at least what Flux states, not the 30 s cap with jitter.
#[test]
fn a_coded_503_waits_its_stated_time() {
    for b in &BACKENDS {
        for code in [
            "billing_system_degraded",
            "cloud_home_gate_unavailable",
            "cloud_home_state_lost",
            "cloud_home_billing_gate_off",
            "cloud_home_gate_disabled",
            "media_busy",
        ] {
            let body = refusal_body(b, 503, code, wire_type(b, 503));
            let e = api(503, body, true, Some(60));
            for attempt in [0, 1] {
                let backoff = match classify_error(&e, attempt, 15, 2) {
                    RetryDecision::Retry { backoff }
                    | RetryDecision::RetryWithClientRebuild { backoff } => backoff,
                    other => panic!("{b:?} {code}: {other:?}"),
                };
                assert_eq!(backoff, Duration::from_secs(60), "{b:?} {code}");
            }
        }
    }
}

/// `flux_busy` byte for byte as Flux sends it on every surface (chat too has it in `error.code`): not a code this
/// table acts on, so it keeps the ordinary 503 path.
#[tokio::test]
async fn flux_busy_bytes_keep_the_ordinary_503_path() {
    const BYTES: &str = r#"{"error":{"message":"Flux is busy for a moment. Please send your message again in a minute.","type":"server_error","code":"flux_busy"}}"#;
    let body: Value = serde_json::from_str(BYTES).unwrap();
    let e = api(503, body.clone(), true, Some(5));
    assert_eq!(e.upstream().client_hold.body(), None);
    assert!(!matches!(
        classify_error(&e, 13, 15, 2),
        RetryDecision::Fatal(_)
    ));
    assert!(matches!(
        classify_error(&e, 14, 15, 2),
        RetryDecision::Fatal(_)
    ));
    for b in &BACKENDS {
        let mut r = ScriptedResponse::json(503, body.clone());
        r.headers.push(("retry-after".into(), "1".into()));
        let o = run(b, r, true).await;
        assert_eq!((o.retrying, o.requests), (14, 15), "{b:?}: {o:?}");
    }
}

/// Run `calls` requests one after another through one actor that caps stated waits at `cap`; the mock answers from `script`.
/// Returns each call's failure (`None` = it completed) and the requests the mock saw.
async fn run_calls(
    script: Vec<ScriptedResponse>,
    calls: usize,
    cap: Option<Duration>,
) -> (Vec<Option<SamplingErrorInfo>>, u32) {
    let b = ApiBackend::ChatCompletions;
    let server = MockInferenceServer::start().await.unwrap();
    for r in script {
        server.enqueue_response(path(&b), r);
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let h = SamplerActor::spawn(
        SamplerConfig {
            base_url: server.url(),
            flux_base_url: Some(server.url()),
            api_key: Some("fixture-dummy".into()),
            api_backend: b.clone(),
            model: "test-model".into(),
            stated_wait_cap: cap,
            ..Default::default()
        },
        RetryPolicy::default(),
        tx,
    );
    let mut out = Vec::new();
    for i in 0..calls {
        h.submit(RequestId::from(format!("call-{i}").as_str()), request());
        let failed = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(event) = rx.recv().await {
                match event {
                    SamplingEvent::Completed { .. } => return None,
                    SamplingEvent::Failed { error, .. } => return Some(error),
                    _ => (),
                }
            }
            panic!("sampler closed")
        })
        .await
        .expect("sampler neither completed nor failed");
        out.push(failed);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    (out, server.request_count())
}

fn answer() -> ScriptedResponse {
    ScriptedResponse::sse(fuigo_test_support::sse::chat_completion_script_exact(
        "ok",
        "test-model",
    ))
}

/// The cap in these tests is 3 s instead of 90 s, so the waits are real but short: Retry-After 3 fits exactly (as 90
/// does), 4 does not (as 91 does not). The real 90 is the constant `STATED_WAIT_CAP`, checked below.
const TEST_CAP: Duration = Duration::from_secs(3);

#[test]
fn the_cap_is_ninety_seconds() {
    assert_eq!(
        fuigo_sampling_types::refusal::STATED_WAIT_CAP,
        Duration::from_secs(90)
    );
}

/// A wait that fits (also exactly) is taken and resent; one past the cap ends the turn at once with Flux's sentence, the
/// real code, and no hold on later wakes. Without a cap (our own terminal) the long wait is taken.
#[tokio::test]
async fn a_stated_wait_past_the_cap_ends_the_turn_at_once() {
    let b = ApiBackend::ChatCompletions;
    for code in [
        "recent_stops",
        "too_many_home_replies",
        "provider_rate_limited",
    ] {
        for (secs, fits) in [(1, true), (3, true), (4, false)] {
            let r = refusal(&b, 429, code, &[("retry-after", &secs.to_string())]);
            let (out, requests) = run_calls(vec![r, answer()], 1, Some(TEST_CAP)).await;
            let ctx = format!("{code} retry-after {secs}: {out:?} {requests}");
            if fits {
                assert!(out[0].is_none() && requests == 2, "{ctx}");
            } else {
                assert_eq!(requests, 1, "{ctx}");
                let error = out[0].as_ref().expect("ended");
                let c = error.upstream().classification();
                assert!(c.is_terminal() && !c.holds_wakes(), "{ctx}");
                assert_eq!(error.upstream().code.as_deref(), Some(code), "{ctx}");
                assert!(error.message.contains(code), "{ctx}");
            }
        }
    }
}

#[tokio::test]
async fn the_long_wait_is_still_taken_without_a_cap() {
    let b = ApiBackend::ChatCompletions;
    let r = refusal(&b, 429, "recent_stops", &[("retry-after", "4")]);
    let (out, requests) = run_calls(vec![r, answer()], 1, None).await;
    assert!(out[0].is_none() && requests == 2, "{out:?} {requests}");
}

/// Two stated waits in a row with no answer between: the second would pass the cap, so it is not started.
#[tokio::test]
async fn two_waits_with_no_answer_between_stop_at_the_second() {
    let b = ApiBackend::ChatCompletions;
    let r = refusal(&b, 429, "provider_rate_limited", &[("retry-after", "2")]);
    let (out, requests) = run_calls(vec![r.clone(), r, answer()], 1, Some(TEST_CAP)).await;
    assert_eq!(requests, 2, "{out:?}");
    assert!(out[0].is_some(), "{out:?}");
}

/// A wait, an answer, another wait, another answer: both waits happen. A later call starts from zero after a stop.
#[tokio::test]
async fn an_answer_restarts_the_count_and_a_new_call_starts_from_zero() {
    let b = ApiBackend::ChatCompletions;
    let r = refusal(&b, 429, "provider_rate_limited", &[("retry-after", "2")]);
    let (out, requests) = run_calls(
        vec![r.clone(), answer(), r.clone(), answer()],
        2,
        Some(TEST_CAP),
    )
    .await;
    assert!(
        out.iter().all(Option::is_none) && requests == 4,
        "{out:?} {requests}"
    );
    let (out, requests) =
        run_calls(vec![r.clone(), r.clone(), r, answer()], 2, Some(TEST_CAP)).await;
    assert!(
        out[0].is_some() && out[1].is_none() && requests == 4,
        "{out:?} {requests}"
    );
}

/// Only waits Flux states count: a 429 with no code keeps taking its Retry-After under a cap.
#[tokio::test]
async fn a_refusal_with_no_code_is_not_capped() {
    let mut r = ScriptedResponse::json(
        429,
        json!({"error": {"message": "Slow down.", "type": "rate_limit_error"}}),
    );
    r.headers.push(("retry-after".into(), "4".into()));
    let (out, requests) = run_calls(vec![r, answer()], 1, Some(TEST_CAP)).await;
    assert!(out[0].is_none() && requests == 2, "{out:?} {requests}");
}

/// A flat 429 body (code and message at the top level, no `error` object) names the refusal like a nested one does.
#[tokio::test]
async fn a_flat_busy_home_body_is_read_like_a_nested_one() {
    for b in &BACKENDS {
        let mut r = ScriptedResponse::json(
            429,
            json!({"code": "cloud_home_busy", "message": "The cloud home is busy."}),
        );
        r.headers.push(("retry-after".into(), "1".into()));
        let o = run(b, r, true).await;
        assert_eq!((o.retrying, o.requests), (2, 3), "{b:?}: {o:?}");
    }
}

/// A busy home waits what it states, but never past the window from the first send: with a stated wait of 100 s the
/// first resend starts (0 + 100 <= 180) and the second would end at 200 s, so the prompt stops there with a clear error.
#[tokio::test]
async fn a_busy_home_wait_stays_inside_the_window_from_the_first_send() {
    let b = ApiBackend::ChatCompletions;
    let server = MockInferenceServer::start().await.unwrap();
    let response = refusal(&b, 429, "cloud_home_busy", &[("retry-after", "100")]);
    for _ in 0..16 {
        server.enqueue_response(path(&b), response.clone());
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
    h.submit(RequestId::from("home-window"), request());
    let (mut retrying, mut failed) = (0, None);
    loop {
        let event = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("event before the timeout")
            .expect("event stream open");
        match event {
            SamplingEvent::Retrying { .. } => {
                retrying += 1;
                // Move the clock through the stated wait while no request is in flight
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(100)).await;
                tokio::time::resume();
            }
            SamplingEvent::Failed { error, .. } => {
                failed = Some(error);
                break;
            }
            SamplingEvent::Completed { .. } => break,
            _ => (),
        }
    }
    assert_eq!(retrying, 1, "the second wait would pass the window");
    assert_eq!(server.request_count(), 2);
    let c = failed.expect("failed").upstream().classification();
    assert_eq!((c.reason.as_str(), c.is_terminal()), ("waitOver", true));
}

/// The window starts at the first send of the model call: a resubmit that carries the time of the first send is held to
/// what is left of it, so a stated wait of 100 s after 100 s already spent stops the prompt without a new wait.
#[tokio::test]
async fn a_busy_home_wait_counts_from_the_first_send_of_the_call() {
    let b = ApiBackend::ChatCompletions;
    let server = MockInferenceServer::start().await.unwrap();
    for _ in 0..4 {
        server.enqueue_response(
            path(&b),
            refusal(&b, 429, "cloud_home_busy", &[("retry-after", "100")]),
        );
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
    let mut resubmit = request();
    resubmit.first_send_at = Some(std::time::Instant::now() - Duration::from_secs(100));
    h.submit(RequestId::from("home-carry"), resubmit);
    let mut retrying = 0;
    let failed = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = rx.recv().await {
            match event {
                SamplingEvent::Retrying { .. } => retrying += 1,
                SamplingEvent::Failed { error, .. } => return Some(error),
                SamplingEvent::Completed { .. } => return None,
                _ => (),
            }
        }
        None
    })
    .await
    .expect("sampler neither completed nor failed")
    .expect("failed");
    assert_eq!((retrying, server.request_count()), (0, 1));
    assert_eq!(failed.upstream().classification().reason, "waitOver");
}

/// A coded refusal that states a wait far past the window ("Retry in 600s") ends the prompt at once with a clear error
/// instead of holding it for ten minutes, whatever the code: the window is not only a busy home's.
#[tokio::test]
async fn a_stated_wait_past_the_window_ends_the_prompt_for_any_code() {
    let b = ApiBackend::ChatCompletions;
    let mut body = refusal_body(&b, 429, "recent_stops", wire_type(&b, 429));
    body["error"]["message"] = json!("Too many stops. Retry in 600s");
    let o = run(&b, ScriptedResponse::json(429, body), true).await;
    assert_eq!((o.retrying, o.requests), (0, 1), "{o:?}");
    assert_eq!(reason(&o), ("waitOver".into(), true), "{o:?}");
}
