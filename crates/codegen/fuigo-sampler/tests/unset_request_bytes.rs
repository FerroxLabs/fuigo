//! Whole request bodies with no `prompt_cache_ttl` set, compared with fixtures captured from 28cf9165b, before the key existed.
//! The file uses nothing newer than that commit, so it runs there unchanged. Each run leaves its bodies in `CARGO_TARGET_TMPDIR`.

use std::time::Duration;

use fuigo_sampler::{SamplerConfig, SamplingClient};
use fuigo_sampling_types::{ConversationItem, ConversationRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Refuses every request and hands its body to the test, byte for byte.
async fn recorder() -> (String, mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut seen = Vec::new();
            let mut chunk = [0; 4096];
            while let Ok(n) = stream.read(&mut chunk).await {
                seen.extend_from_slice(&chunk[..n]);
                let head = seen.windows(4).position(|w| w == b"\r\n\r\n");
                let body = head.map(|at| &seen[at + 4..]);
                if let Some(body) =
                    body.filter(|b| serde_json::from_slice::<serde_json::Value>(b).is_ok())
                {
                    let _ = tx.send(String::from_utf8(body.to_vec()).unwrap());
                    break;
                }
                if n == 0 {
                    break;
                }
            }
            let _ = stream
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                )
                .await;
        }
    });
    (url, rx)
}

#[tokio::test]
async fn unset_sends_the_bytes_it_sent_before_the_key_existed() {
    let (base_url, mut seen) = recorder().await;
    let client = SamplingClient::new(SamplerConfig {
        api_key: Some("test-key".into()),
        base_url,
        model: "test-model".into(),
        max_completion_tokens: Some(16),
        max_retries: Some(0),
        idle_timeout_secs: Some(5),
        ..SamplerConfig::default()
    })
    .unwrap();
    let request = || ConversationRequest {
        items: vec![
            ConversationItem::system("s"),
            ConversationItem::user("one"),
            ConversationItem::assistant("two"),
            ConversationItem::user("three"),
        ],
        prompt_cache_key: Some("cache-key".into()),
        ..Default::default()
    };
    let _ = client.conversation_stream_messages(request()).await;
    let _ = client.conversation_messages(request()).await;
    let _ = client.conversation_stream_responses(request()).await;
    let _ = client.conversation_responses(request()).await;
    let _ = client.conversation_stream(request()).await;
    let _ = client.conversation(request()).await;
    let mut sent = String::new();
    for _ in 0..6 {
        let body = tokio::time::timeout(Duration::from_secs(5), seen.recv()).await;
        sent += &body.expect("a request per call").unwrap();
        sent.push('\n');
    }
    let dump = concat!(env!("CARGO_TARGET_TMPDIR"), "/unset_request_bytes.jsonl");
    std::fs::write(dump, &sent).unwrap();
    assert_eq!(sent.matches("cache-key").count(), 2, "{sent}");
    let golden = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/unset_request_bytes.jsonl"
    );
    assert_eq!(sent, std::fs::read_to_string(golden).unwrap());
}
