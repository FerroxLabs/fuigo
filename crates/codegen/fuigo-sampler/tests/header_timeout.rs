//! A provider that accepts the connection and never sends response headers must end in a timeout, not hang.

use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::mpsc;

use fuigo_sampler::{
    RequestId, RetryPolicy, SamplerActor, SamplerConfig, SamplingClient, SamplingErrorKind,
    SamplingEvent,
};
use fuigo_sampling_types::{
    ContentPart, ConversationItem, ConversationRequest, SamplingError, UserItem,
};

/// Accepts connections and holds them open without ever writing.
async fn silent_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });
    format!("http://{addr}/v1")
}

fn config(base_url: String) -> SamplerConfig {
    SamplerConfig {
        api_key: Some("test-key".into()),
        base_url,
        model: "test-model".into(),
        max_retries: Some(0),
        idle_timeout_secs: Some(1),
        ..SamplerConfig::default()
    }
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
async fn client_stream_times_out_waiting_for_headers() {
    let client = SamplingClient::new(config(silent_server().await)).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        client.conversation_stream(request()),
    )
    .await
    .expect("request hung waiting for response headers");
    assert!(
        matches!(result, Err(SamplingError::IdleTimeout { .. })),
        "expected an idle timeout"
    );
}

/// The headless `-p` path submits through this actor, so a hang here is the `-p` hang.
#[tokio::test]
async fn actor_turn_fails_with_timeout_when_headers_never_arrive() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let handle = SamplerActor::spawn(
        config(silent_server().await),
        RetryPolicy::default(),
        event_tx,
    );
    handle.submit(RequestId::from("silent-turn"), request());
    let kind = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = event_rx.recv().await {
            if let SamplingEvent::Failed { error, .. } = event {
                return error.kind;
            }
        }
        panic!("event channel closed without a terminal event");
    })
    .await
    .expect("turn hung waiting for response headers");
    assert_eq!(kind, SamplingErrorKind::IdleTimeout);
}

/// W-NET-01: the same bound on the Messages and Responses protocols.
#[tokio::test]
async fn messages_and_responses_streams_time_out_waiting_for_headers() {
    let client = SamplingClient::new(config(silent_server().await)).unwrap();
    let limit = Duration::from_secs(3);
    let messages = tokio::time::timeout(limit, client.conversation_stream_messages(request()))
        .await
        .expect("messages request hung");
    assert!(matches!(messages, Err(SamplingError::IdleTimeout { .. })));
    let responses = tokio::time::timeout(limit, client.conversation_stream_responses(request()))
        .await
        .expect("responses request hung");
    assert!(matches!(responses, Err(SamplingError::IdleTimeout { .. })));
}
