//! A reply that Flux ends with `provider_broke_off`, on all three surfaces: the request is never sent again.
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
            last["error"] = json!({"code": code, "type": ty, "message": message, "param": null});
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

/// One request, a final error, and Flux's own words reach the user. Without Flux the code means nothing.
#[tokio::test]
async fn a_reply_that_broke_off_is_never_asked_again() {
    for b in &BACKENDS {
        for text in [true, false] {
            let reply =
                ScriptedResponse::sse(cut_events(b, "provider_broke_off", "api_error", text));
            let o = run(b, reply, true).await;
            let ctx = format!("{b:?} text={text}: {o:?}");
            assert_eq!(reason(&o), ("replyEnded".into(), true), "{ctx}");
            assert_eq!((o.retrying, o.requests), (0, 1), "{ctx}");
            assert!(
                o.failed.unwrap().message.contains("ended this reply"),
                "{ctx}"
            );
        }
    }
}
