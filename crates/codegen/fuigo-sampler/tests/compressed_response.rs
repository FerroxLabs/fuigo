//! The sampler client advertises compression and decodes it, and a compressed SSE body still streams incrementally.

use std::io::Write;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::HeaderMap;
use axum::http::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE};
use axum::routing::post;
use fuigo_sampler::{SamplerConfig, SamplingClient};
use fuigo_sampling_types::{ContentPart, ConversationItem, ConversationRequest, UserItem};
use futures_util::StreamExt;
use tokio::net::TcpListener;
use zstd::stream::write::Encoder as ZstdEncoder;

const TEXT_DELTA: &str = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}"#;
const FINISH: &str = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;

fn client(addr: std::net::SocketAddr) -> SamplingClient {
    SamplingClient::new(SamplerConfig {
        api_key: Some("test-key".into()),
        base_url: format!("http://{addr}/v1"),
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

fn zstd_flushed(encoder: &mut ZstdEncoder<'static, Vec<u8>>, text: &str) -> Vec<u8> {
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.flush().unwrap(); // flush: the decoder can emit this much before the rest arrives
    std::mem::take(encoder.get_mut())
}

#[tokio::test]
async fn zstd_sse_is_requested_decoded_and_streams_incrementally() {
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let release_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    let seen_accept = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let seen = seen_accept.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap| {
            let release_rx = release_rx.clone();
            let seen = seen.clone();
            async move {
                *seen.lock().unwrap() = headers
                    .get(ACCEPT_ENCODING)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let mut encoder = ZstdEncoder::new(Vec::new(), 3).unwrap();
                let first = zstd_flushed(&mut encoder, &format!("data: {TEXT_DELTA}\n\n"));
                let body = async_stream_body(first, encoder, release_rx);
                (
                    [
                        (CONTENT_TYPE, "text/event-stream"),
                        (CONTENT_ENCODING, "zstd"),
                    ],
                    body,
                )
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (mut chunks, _) = client(addr)
        .conversation_stream(request())
        .await
        .expect("stream opens");
    // The first chunk must arrive while the server is still holding the rest of the body.
    let first = tokio::time::timeout(Duration::from_secs(10), chunks.next())
        .await
        .expect("compressed stream did not deliver its first chunk before the body ended")
        .expect("stream ended early")
        .expect("first chunk decodes");
    assert_eq!(first.model, "m");
    release_tx.send(()).unwrap();
    while chunks.next().await.is_some() {}
    let accept = seen_accept.lock().unwrap().clone();
    for coding in ["gzip", "br", "zstd", "deflate"] {
        assert!(
            accept.contains(coding),
            "Accept-Encoding {accept:?} lacks {coding}"
        );
    }
}

fn async_stream_body(
    first: Vec<u8>,
    mut encoder: ZstdEncoder<'static, Vec<u8>>,
    release: std::sync::Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
) -> Body {
    let s = async_stream::stream! {
        yield Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(first));
        if let Some(rx) = release.lock().await.take() {
            let _ = rx.await;
        }
        encoder.write_all(format!("data: {FINISH}\n\n").as_bytes()).unwrap();
        let rest = encoder.finish().unwrap();
        yield Ok(axum::body::Bytes::from(rest));
    };
    Body::from_stream(s)
}
