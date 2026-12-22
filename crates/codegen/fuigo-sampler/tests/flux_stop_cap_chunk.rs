//! A FluxRouter stream that ends early with a cap error: the turn must end Fatal with no resend.
//! Three frame shapes x four codes, through the real chat-completions stream path and the sampler actor.
use fuigo_sampler::retry::{RetryDecision, classify_error};
use fuigo_sampler::{
    ApiBackend, RequestId, RetryPolicy, SamplerActor, SamplerConfig, SamplingEvent,
};
use fuigo_sampling_types::error::try_parse_stream_error_for_request;
use fuigo_sampling_types::{ContentPart, ConversationItem, ConversationRequest, UserItem};
use fuigo_test_support::{MockInferenceServer, ScriptedResponse, SseEvent};
use std::{sync::Arc, time::Duration};

const TERMINAL: [(&str, &str); 3] = [
    ("credit_exhausted", "credit"),
    ("daily_cap", "spendCap"),
    ("monthly_cap", "spendCap"),
];
const DEGRADED: &str = "billing_system_degraded";

#[derive(Clone, Copy, Debug)]
enum Shape {
    /// finish_reason "stop" plus `error:{code,message,type}` in one chat chunk
    StopWithError,
    /// the same chunk with `"type":"error"` inside the error object
    StopWithTypedError,
    /// flat `{"type":"error","code":..,"message":..}` (no `error` key)
    Flat,
}

fn frame(shape: Shape, code: &str) -> String {
    let stop = r#""id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]"#;
    match shape {
        Shape::StopWithError => format!(
            r#"{{{stop},"error":{{"code":"{code}","message":"Daily cap reached","type":"cap"}}}}"#
        ),
        Shape::StopWithTypedError => format!(
            r#"{{{stop},"error":{{"type":"error","code":"{code}","message":"Daily cap reached"}}}}"#
        ),
        Shape::Flat => {
            format!(r#"{{"type":"error","code":"{code}","message":"Daily cap reached"}}"#)
        }
    }
}

fn content(text: &str) -> String {
    format!(
        r#"{{"id":"x","object":"chat.completion.chunk","created":1,"model":"m","choices":[{{"index":0,"delta":{{"content":"{text}"}},"finish_reason":null}}]}}"#
    )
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

#[derive(Debug)]
struct Outcome {
    completed: bool,
    /// (error_kind the ACP client gets, classification reason, is_terminal)
    failed: Option<(String, String, bool)>,
    retrying: usize,
    requests: u32,
}

async fn run(shape: Shape, code: &str) -> Outcome {
    let server = MockInferenceServer::start().await.unwrap();
    for _ in 0..3 {
        server.enqueue_response(
            "/v1/chat/completions",
            ScriptedResponse::sse(vec![
                SseEvent::data(content("he")),
                SseEvent::data(content("llo")),
                SseEvent::data(frame(shape, code)),
            ]),
        );
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let h = SamplerActor::spawn(
        SamplerConfig {
            base_url: server.url(),
            flux_base_url: Some(server.url()),
            api_key: Some("fixture-dummy".into()),
            api_backend: ApiBackend::ChatCompletions,
            model: "test-model".into(),
            max_retries: Some(2),
            ..Default::default()
        },
        RetryPolicy::default(),
        tx,
    );
    h.submit(RequestId::from("stop-cap"), request());
    let mut out = Outcome {
        completed: false,
        failed: None,
        retrying: 0,
        requests: 0,
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(event) = rx.recv().await {
            match event {
                SamplingEvent::Retrying { .. } => out.retrying += 1,
                SamplingEvent::Completed { .. } => {
                    out.completed = true;
                    return;
                }
                SamplingEvent::Failed { error, .. } => {
                    let c = error.upstream().classification();
                    let terminal = c.is_terminal();
                    out.failed = Some((error.kind.as_str().into(), c.reason, terminal));
                    return;
                }
                _ => (),
            }
        }
    })
    .await
    .expect("sampler neither completed nor failed");
    // let any in-flight resend land before counting
    tokio::time::sleep(Duration::from_millis(300)).await;
    out.requests = server.request_count();
    out
}

#[test]
fn unit_stop_chunk_with_error_parses_and_classifies() {
    let f = |c: &str| frame(Shape::StopWithError, c);
    for (code, reason) in TERMINAL {
        let err = try_parse_stream_error_for_request(&f(code), true).expect("error parsed");
        assert_eq!(err.upstream().classification().reason, reason, "{code}");
        assert!(
            matches!(classify_error(&err, 0, 5, 3), RetryDecision::Fatal(_)),
            "{code} must be Fatal"
        );
    }
    let err = try_parse_stream_error_for_request(&f(DEGRADED), true).expect("error parsed");
    let d = classify_error(&err, 0, 5, 3);
    assert!(!matches!(d, RetryDecision::Fatal(_)), "degraded: {d:?}");
}

#[tokio::test]
async fn stream_level_cap_codes_end_fatal_without_resend_and_degraded_retries() {
    for shape in [Shape::StopWithError, Shape::StopWithTypedError, Shape::Flat] {
        for (code, reason) in TERMINAL {
            let o = run(shape, code).await;
            let ctx = format!("{shape:?} {code}: {o:?}");
            assert!(!o.completed, "taken as a success: {ctx}");
            assert_eq!(o.failed, Some(("api".into(), reason.into(), true)), "{ctx}");
            assert_eq!((o.retrying, o.requests), (0, 1), "{ctx}");
        }
        let o = run(shape, DEGRADED).await;
        let ctx = format!("{shape:?} {DEGRADED}: {o:?}");
        assert!(!o.completed, "taken as a success: {ctx}");
        assert!(o.retrying >= 1 && o.requests > 1, "must retry: {ctx}");
        assert!(matches!(&o.failed, Some((_, _, false))), "{ctx}");
    }
}
