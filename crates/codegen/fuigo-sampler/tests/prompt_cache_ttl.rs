//! `[model.<id>] prompt_cache_ttl` on the wire: set by the client on every request it makes, absent when unset.

use std::time::Duration;

use fuigo_sampler::{SamplerConfig, SamplingClient};
use fuigo_sampling_types::{ConversationItem, ConversationRequest, PromptCacheTtl};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Refuses every request and hands its JSON body to the test.
async fn recorder() -> (String, mpsc::UnboundedReceiver<serde_json::Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut seen = Vec::new();
            let mut chunk = [0; 4096];
            while let Ok(n) = stream.read(&mut chunk).await {
                seen.extend_from_slice(&chunk[..n]);
                let body = seen.windows(4).position(|w| w == b"\r\n\r\n");
                if let Some(Ok(body)) = body.map(|at| serde_json::from_slice(&seen[at + 4..])) {
                    let _ = tx.send(body);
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

/// The four bodies (Messages then Responses, streamed then not) a client configured with `ttl` sends.
async fn bodies(ttl: Option<PromptCacheTtl>) -> Vec<String> {
    let (base_url, mut seen) = recorder().await;
    let client = SamplingClient::new(SamplerConfig {
        api_key: Some("test-key".into()),
        base_url,
        model: "test-model".into(),
        max_completion_tokens: Some(16),
        max_retries: Some(0),
        idle_timeout_secs: Some(5),
        prompt_cache_ttl: ttl,
        ..SamplerConfig::default()
    })
    .unwrap();
    // A lifetime left over from another model's request must not survive.
    let request = || ConversationRequest {
        items: vec![ConversationItem::system("s"), ConversationItem::user("hi")],
        prompt_cache_ttl: Some(PromptCacheTtl::M5),
        ..Default::default()
    };
    let _ = client.conversation_stream_messages(request()).await;
    let _ = client.conversation_messages(request()).await;
    let _ = client.conversation_stream_responses(request()).await;
    let _ = client.conversation_responses(request()).await;
    let mut out = Vec::new();
    for _ in 0..4 {
        let body = tokio::time::timeout(Duration::from_secs(5), seen.recv()).await;
        out.push(body.expect("a request per call").unwrap().to_string());
    }
    out
}

#[tokio::test]
async fn unset_sends_no_lifetime_on_any_path() {
    for body in bodies(None).await {
        assert!(
            !body.contains("ttl") && !body.contains("prompt_cache_retention"),
            "{body}"
        );
    }
}

#[tokio::test]
async fn a_set_lifetime_reaches_streamed_and_plain_requests_of_its_protocol() {
    let one_hour = bodies(Some(PromptCacheTtl::H1)).await;
    for body in &one_hour[..2] {
        assert_eq!(body.matches("cache_control").count(), 2, "{body}");
        assert_eq!(body.matches(r#""ttl":"1h""#).count(), 2, "{body}");
    }
    for body in &one_hour[2..] {
        assert!(!body.contains("prompt_cache_retention"), "{body}");
    }
    let day = bodies(Some(PromptCacheTtl::H24)).await;
    for body in &day[..2] {
        assert!(!body.contains("ttl"), "{body}");
    }
    for body in &day[2..] {
        assert!(body.contains(r#""prompt_cache_retention":"24h""#), "{body}");
    }
}

#[tokio::test]
async fn a_request_for_another_model_sends_no_lifetime() {
    let (base_url, mut seen) = recorder().await;
    let client = SamplingClient::new(SamplerConfig {
        api_key: Some("test-key".into()),
        base_url,
        model: "test-model".into(),
        max_retries: Some(0),
        prompt_cache_ttl: Some(PromptCacheTtl::H24),
        ..SamplerConfig::default()
    })
    .unwrap();
    for (model, sent) in [("test-model", true), ("other-model", false)] {
        let request = ConversationRequest {
            items: vec![ConversationItem::user("hi")],
            model: Some(model.into()),
            ..Default::default()
        };
        let _ = client.conversation_responses(request).await;
        let body = seen.recv().await.unwrap().to_string();
        assert_eq!(body.contains("prompt_cache_retention"), sent, "{body}");
    }
}
