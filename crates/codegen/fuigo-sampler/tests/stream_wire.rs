//! Wire-level stream framing on every streaming backend: a UTF-8 BOM split across chunks, and an
//! error body that never finishes.

use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use fuigo_sampler::{ApiBackend, SamplerConfig, SamplingClient};
use fuigo_sampling_types::{ConversationItem, ConversationRequest, SamplingError};
use fuigo_test_support::scripted::SseEvent;
use tokio::net::TcpListener;

const BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

fn config(base_url: String, backend: ApiBackend) -> SamplerConfig {
    SamplerConfig {
        api_key: Some("test-key".into()),
        base_url,
        model: "m".into(),
        api_backend: backend,
        max_retries: Some(0),
        ..SamplerConfig::default()
    }
}

fn request() -> ConversationRequest {
    ConversationRequest::from_items(vec![ConversationItem::user("hi")])
}

fn messages_events(with_stop: bool) -> Vec<SseEvent> {
    let mut events: Vec<SseEvent> = [
        r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"m","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5,"input_tokens":10}}"#,
    ]
    .into_iter()
    .map(SseEvent::data)
    .collect();
    if with_stop {
        events.push(SseEvent::data(r#"{"type":"message_stop"}"#));
    }
    events
}

fn sse_body(events: Vec<SseEvent>) -> String {
    events
        .into_iter()
        .map(|e| match e.event {
            Some(name) => format!("event: {name}\ndata: {}\n\n", e.data),
            None => format!("data: {}\n\n", e.data),
        })
        .collect()
}

fn path(backend: &ApiBackend) -> &'static str {
    match backend {
        ApiBackend::ChatCompletions => "/v1/chat/completions",
        ApiBackend::Responses => "/v1/responses",
        ApiBackend::Messages => "/v1/messages",
    }
}

fn ok_body(backend: &ApiBackend) -> String {
    match backend {
        ApiBackend::ChatCompletions => sse_body(
            fuigo_test_support::sse::chat_completion_script_exact("hello", "m"),
        ),
        ApiBackend::Responses => sse_body(fuigo_test_support::sse::responses_api_script_exact(
            "hello", "m",
        )),
        ApiBackend::Messages => sse_body(messages_events(true)),
    }
}

/// Serves `status` with `chunks` as separate body frames, paced so the client reads them apart.
/// `then_hang` keeps the body open after the last chunk.
async fn serve_chunks(
    backend: &ApiBackend,
    status: StatusCode,
    chunks: Vec<Vec<u8>>,
    then_hang: bool,
) -> String {
    let route = path(backend);
    let app = Router::new().route(
        route,
        post(move || {
            let chunks = chunks.clone();
            async move {
                let body = async_stream::stream! {
                    for chunk in chunks {
                        yield Ok::<_, std::io::Error>(Bytes::from(chunk));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    if then_hang {
                        std::future::pending::<()>().await;
                    }
                };
                (
                    status,
                    [(CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(body),
                )
                    .into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/v1")
}

const BACKENDS: [ApiBackend; 3] = [
    ApiBackend::ChatCompletions,
    ApiBackend::Responses,
    ApiBackend::Messages,
];

/// A BOM split across chunks, a BOM after an empty first chunk, and a doubled BOM used to panic the SSE parser.
#[tokio::test]
async fn a_leading_bom_in_any_framing_is_stripped_on_every_backend() {
    for backend in BACKENDS {
        let body = ok_body(&backend).into_bytes();
        let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
            (
                "split",
                vec![BOM[..1].to_vec(), [&BOM[1..], &body[..]].concat()],
            ),
            (
                "split-2",
                vec![BOM[..2].to_vec(), [&BOM[2..], &body[..]].concat()],
            ),
            ("empty-first", vec![Vec::new(), [BOM, &body[..]].concat()]),
            ("doubled", vec![[BOM, BOM, &body[..]].concat()]),
            ("bom-alone", vec![BOM.to_vec(), body.clone()]),
            ("plain", vec![body.clone()]),
        ];
        for (name, chunks) in cases {
            let base = serve_chunks(&backend, StatusCode::OK, chunks, false).await;
            let client = SamplingClient::new(config(base, backend.clone())).unwrap();
            let response = client
                .conversation_collect(request())
                .await
                .unwrap_or_else(|e| panic!("{backend:?} {name}: {e:?}"));
            assert_eq!(
                response.assistant().unwrap().content.as_ref(),
                "hello",
                "{backend:?} {name}"
            );
        }
    }
}

/// A non-2xx whose body never finishes must not hang the turn: the read is bounded and the status still classifies it.
#[tokio::test]
async fn a_stalled_error_body_does_not_hang_the_turn() {
    for backend in BACKENDS {
        for status in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::UNAUTHORIZED] {
            let base = serve_chunks(&backend, status, vec![b"{\"error\":".to_vec()], true).await;
            let client = SamplingClient::new(config(base, backend.clone())).unwrap();
            let Ok(result) = tokio::time::timeout(
                Duration::from_secs(30),
                client.conversation_collect(request()),
            )
            .await
            else {
                panic!("{backend:?} {status}: the error body read hung");
            };
            let err = result.expect_err("a non-2xx is an error");
            match status {
                StatusCode::UNAUTHORIZED => assert!(err.is_auth_error(), "{backend:?}: {err:?}"),
                _ => assert!(
                    matches!(err, SamplingError::Api { status: s, .. } if s == status),
                    "{backend:?} {status}: {err:?}"
                ),
            }
        }
    }
}

/// The same bound on the non-streaming requests.
#[tokio::test]
async fn a_stalled_error_body_does_not_hang_a_non_streaming_request() {
    for backend in BACKENDS {
        for status in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::UNAUTHORIZED] {
            let base = serve_chunks(&backend, status, vec![b"{\"error\":".to_vec()], true).await;
            let client = SamplingClient::new(config(base, backend.clone())).unwrap();
            let call = async {
                match backend {
                    ApiBackend::ChatCompletions => client.conversation(request()).await.map(drop),
                    ApiBackend::Responses => {
                        client.conversation_responses(request()).await.map(drop)
                    }
                    ApiBackend::Messages => client.conversation_messages(request()).await.map(drop),
                }
            };
            let Ok(result) = tokio::time::timeout(Duration::from_secs(30), call).await else {
                panic!("{backend:?} {status}: the error body read hung");
            };
            let err = result.expect_err("a non-2xx is an error");
            match status {
                StatusCode::UNAUTHORIZED => assert!(err.is_auth_error(), "{backend:?}: {err:?}"),
                _ => assert!(
                    matches!(err, SamplingError::Api { status: s, .. } if s == status),
                    "{backend:?} {status}: {err:?}"
                ),
            }
        }
    }
}
