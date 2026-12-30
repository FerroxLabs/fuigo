//! A Chat Completions stream with neither `finish_reason` nor `[DONE]` is a cut-short body, not a success.

use axum::Router;
use axum::http::header::CONTENT_TYPE;
use axum::routing::post;
use fuigo_sampler::{SamplerConfig, SamplingClient};
use fuigo_sampling_types::{ContentPart, ConversationItem, ConversationRequest, UserItem};
use tokio::net::TcpListener;

const TOOL_DELTA: &str = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"f","arguments":"{\"a\""}}]},"finish_reason":null}]}"#;
const TEXT_DELTA: &str = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}"#;
const FINISH: &str = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;

async fn serve(body: String) -> SamplingClient {
    serve_as(body, false).await
}

async fn serve_as(body: String, flux: bool) -> SamplingClient {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let body = body.clone();
            async move { ([(CONTENT_TYPE, "text/event-stream")], body) }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    SamplingClient::new(SamplerConfig {
        api_key: Some("test-key".into()),
        base_url: format!("http://{addr}/v1"),
        flux_base_url: flux.then(|| format!("http://{addr}/v1")),
        model: "m".into(),
        max_retries: Some(0),
        ..SamplerConfig::default()
    })
    .unwrap()
}

fn request() -> ConversationRequest {
    ConversationRequest {
        items: vec![ConversationItem::User(UserItem {
            content: vec![ContentPart::Text {
                text: std::sync::Arc::<str>::from("hi"),
            }],
            ..Default::default()
        })],
        ..Default::default()
    }
}

#[tokio::test]
async fn partial_tool_call_without_finish_or_done_is_a_retryable_error() {
    let client = serve(format!("data: {TOOL_DELTA}\n\n")).await;
    let err = client
        .conversation_collect(request())
        .await
        .expect_err("truncated stream was accepted");
    assert!(err.to_string().contains("truncated"), "{err:?}");
    assert!(err.is_retryable());
}

#[tokio::test]
async fn done_without_finish_reason_is_a_proper_end() {
    let client = serve(format!("data: {TEXT_DELTA}\n\ndata: [DONE]\n\n")).await;
    client
        .conversation_collect(request())
        .await
        .expect("[DONE] alone ends the stream");
}

/// Flux always names a finish reason, so its text without one was cut: a side call fails, the main turn keeps the text.
#[tokio::test]
async fn flux_text_without_finish_reason_is_cut() {
    use fuigo_sampling_types::{LengthPolicy, StopReason};
    let body = format!("data: {TEXT_DELTA}\n\ndata: [DONE]\n\n");
    let client = serve_as(body, true).await;
    client
        .conversation_collect(request())
        .await
        .expect_err("a cut answer was accepted");
    let mut main = request();
    main.length_policy = LengthPolicy::CompletePartial;
    let response = client.conversation_collect(main).await.unwrap();
    assert_eq!(response.assistant_text(), "hi");
    assert_eq!(response.stop_reason, Some(StopReason::Length));
}

#[tokio::test]
async fn finish_reason_without_done_is_a_proper_end() {
    let client = serve(format!("data: {TEXT_DELTA}\n\ndata: {FINISH}\n\n")).await;
    client
        .conversation_collect(request())
        .await
        .expect("finish_reason alone ends the stream");
}

async fn raw(body: String) -> Vec<Result<(), String>> {
    use futures_util::StreamExt;
    let client = serve(body).await;
    let (stream, _) = client
        .conversation_stream(request())
        .await
        .expect("stream opens");
    stream
        .map(|r| r.map(|_| ()).map_err(|e| e.to_string()))
        .collect()
        .await
}

/// The consumer stops at the first error, but nothing may be queued behind it.
#[tokio::test]
async fn an_in_band_error_is_not_followed_by_a_truncation_error() {
    let err = r#"{"code":"The service is currently unavailable","error":"Service temporarily unavailable. The model did not respond to this request."}"#;
    let items = raw(format!("data: {TEXT_DELTA}\n\ndata: {err}\n\n")).await;
    let errors = items.iter().filter(|r| r.is_err()).count();
    assert_eq!(errors, 1, "{items:?}");
}

#[tokio::test]
async fn finish_reason_without_a_trailing_blank_line_is_a_proper_end() {
    let client = serve(format!("data: {TEXT_DELTA}\n\ndata: {FINISH}")).await;
    client
        .conversation_collect(request())
        .await
        .expect("a finish_reason chunk cut off at EOF still ends the stream");
}

/// A 200 with no chunk at all is not a truncation: it keeps the empty-response path, which has its own low retry cap.
#[tokio::test]
async fn a_zero_chunk_stream_yields_no_chunks_and_no_truncation_error() {
    let items = raw(String::new()).await;
    assert!(items.is_empty(), "{items:?}");
}
