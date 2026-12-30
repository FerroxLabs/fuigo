//! A Messages stream cut before its stop reason is a cut-short body, not an answer.

use fuigo_sampler::{ApiBackend, SamplerConfig, SamplingClient};
use fuigo_sampling_types::{ConversationItem, ConversationRequest};
use fuigo_test_support::MockInferenceServer;
use fuigo_test_support::scripted::{ScriptedResponse, SseEvent};

fn request() -> ConversationRequest {
    ConversationRequest::from_items(vec![ConversationItem::user("hi")])
}

const BEFORE_DELTA: [&str; 4] = [
    r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"m","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
    r#"{"type":"content_block_stop","index":0}"#,
];
const DELTA: &str = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5,"input_tokens":10}}"#;

fn messages_events(with_delta: bool, with_stop: bool) -> Vec<SseEvent> {
    let mut events: Vec<SseEvent> = BEFORE_DELTA.into_iter().map(SseEvent::data).collect();
    if with_delta {
        events.push(SseEvent::data(DELTA));
    }
    if with_stop {
        events.push(SseEvent::data(r#"{"type":"message_stop"}"#));
    }
    events
}

/// The same events as a raw body, followed by `tail` verbatim (so a test controls how the body ends).
fn raw_body(with_delta: bool, tail: &str) -> ScriptedResponse {
    let mut body = String::new();
    for data in BEFORE_DELTA.into_iter().chain(with_delta.then_some(DELTA)) {
        body.push_str(&format!("data: {data}\n\n"));
    }
    body.push_str(tail);
    ScriptedResponse::text(200, body)
}

fn client(server: &MockInferenceServer) -> SamplingClient {
    SamplingClient::new(SamplerConfig {
        api_key: Some("test-key".into()),
        base_url: server.url(),
        model: "m".into(),
        api_backend: ApiBackend::Messages,
        max_retries: Some(0),
        ..SamplerConfig::default()
    })
    .unwrap()
}

/// A Messages body that ends before its stop reason is a cut stream: a retryable error, like Chat Completions and Responses.
#[tokio::test]
async fn messages_body_cut_before_message_stop_is_a_retryable_error() {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        ScriptedResponse::sse(messages_events(false, false)),
    );
    let client = client(&server);
    let err = client
        .conversation_collect(request())
        .await
        .expect_err("a cut Messages stream was accepted as an answer");
    assert!(err.is_retryable(), "{err:?}");

    server.enqueue_response(
        "/v1/messages",
        ScriptedResponse::sse(messages_events(true, true)),
    );
    let response = client.conversation_collect(request()).await.unwrap();
    assert_eq!(response.assistant().unwrap().content.as_ref(), "hello");
}

#[tokio::test]
async fn messages_body_closing_without_blank_line_after_message_stop_completes() {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        raw_body(
            true,
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n",
        ),
    );
    let response = client(&server)
        .conversation_collect(request())
        .await
        .expect("a finished answer was failed because its last event lacked a blank line");
    assert_eq!(response.assistant().unwrap().content.as_ref(), "hello");
}

#[tokio::test]
async fn messages_preserve_the_final_event() {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        raw_body(false, r#"data: {"type":"message_stop"}"#),
    );
    let response = client(&server)
        .conversation_collect(request())
        .await
        .unwrap();
    assert_eq!(response.assistant_text(), "hello");
}

/// A body cut in the middle of the event that carries the stop reason stays a retryable failure.
#[tokio::test]
async fn messages_body_cut_mid_event_stays_retryable() {
    let server = MockInferenceServer::start().await.unwrap();
    server.enqueue_response(
        "/v1/messages",
        raw_body(
            false,
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_re",
        ),
    );
    let err = client(&server)
        .conversation_collect(request())
        .await
        .expect_err("a body cut mid-event was accepted as an answer");
    assert!(err.is_retryable(), "{err:?}");
}
