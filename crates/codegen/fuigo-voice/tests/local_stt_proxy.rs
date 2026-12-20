//! D4: an environment proxy never carries local dictation. Its own binary, because
//! `set_var` must not race other tests' environment reads (`getaddrinfo`).

mod local_stt_common;

use std::sync::atomic::Ordering;

use fuigo_voice::stt::batch::BatchSttClient;
use local_stt_common::{counting_listener, local_config, serve, wav};

/// With an environment proxy set, the request still goes direct.
#[tokio::test]
async fn env_proxy_is_bypassed() {
    let server = serve("200 OK", r#"{"text":"direct"}"#);
    let (proxy_port, proxy_hits) = counting_listener();
    let proxy = format!("http://127.0.0.1:{proxy_port}");
    // SAFETY: this binary has one test, so nothing else reads the environment concurrently.
    unsafe {
        for key in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            std::env::set_var(key, &proxy);
        }
        std::env::remove_var("NO_PROXY");
        std::env::remove_var("no_proxy");
    }
    let config = local_config(format!("http://127.0.0.1:{}/inference", server.port));
    let client = BatchSttClient::local().unwrap();
    let text = client.transcribe(&config, None, wav()).await;
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0, "the proxy was used");
    assert_eq!(text.unwrap(), "direct");
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
}
