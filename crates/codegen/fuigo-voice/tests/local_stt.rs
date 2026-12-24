//! D4: `[voice].local_stt_url`, the opt-in loopback transcription server, against a real
//! loopback HTTP server. No credential, no attribution, no proxy, no cloud fallback.

mod local_stt_common;

use std::sync::atomic::Ordering;

use fuigo_voice::config::VoiceConfig;
use fuigo_voice::stt::batch::{BatchSttClient, target_url};
use local_stt_common::{counting_listener, local_config, serve, wav};

/// Loopback `http://` is accepted, and no `Authorization` or attribution header is sent.
#[tokio::test]
async fn loopback_http_is_accepted_and_carries_no_credential() {
    let server = serve("200 OK", r#"{"text":"hello there"}"#);
    let config = local_config(format!(
        "http://127.0.0.1:{}/v1/audio/transcriptions",
        server.port
    ));
    let client = BatchSttClient::local().unwrap();
    let text = client.transcribe(&config, None, wav()).await.unwrap();
    assert_eq!(text, "hello there");
    let heads = server.heads.lock().unwrap();
    assert_eq!(heads.len(), 1);
    assert!(
        heads[0].starts_with("post /v1/audio/transcriptions "),
        "{}",
        heads[0]
    );
    assert!(!heads[0].contains("\nauthorization:"), "{}", heads[0]);
    assert!(
        !heads[0].contains("\nx-fuigo-client-identifier:"),
        "{}",
        heads[0]
    );
}

/// `localhost` goes through the resolver and its loopback-only dial check, and connects.
#[tokio::test]
async fn localhost_name_is_dialled() {
    let server = serve("200 OK", r#"{"text":"ok"}"#);
    let config = local_config(format!("http://localhost:{}/inference", server.port));
    let client = BatchSttClient::local().unwrap();
    assert_eq!(client.transcribe(&config, None, wav()).await.unwrap(), "ok");
}

/// A local server error is reported as an error and never falls back to the cloud endpoint.
#[tokio::test]
async fn local_error_never_reaches_the_cloud() {
    let server = serve(
        "500 Internal Server Error",
        r#"{"error":"model not loaded"}"#,
    );
    let (cloud_port, cloud_hits) = counting_listener();
    let mut config = local_config(format!("http://127.0.0.1:{}/inference", server.port));
    config.api_base = format!("https://127.0.0.1:{cloud_port}/v1");
    let client = BatchSttClient::local().unwrap();
    let err = client
        .transcribe(&config, None, wav())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("500"), "{err}");
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    assert_eq!(cloud_hits.load(Ordering::SeqCst), 0, "the cloud was called");
}

/// A local 404 (whisper.cpp without `--inference-path`) names `local_stt_url`, not the cloud fixes.
#[tokio::test]
async fn local_error_names_the_local_key() {
    let server = serve("404 Not Found", r#"{"error":"not found"}"#);
    let config = local_config(format!(
        "http://127.0.0.1:{}/v1/audio/transcriptions",
        server.port
    ));
    let client = BatchSttClient::local().unwrap();
    let err = client
        .transcribe(&config, None, wav())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("local_stt_url"), "{err}");
    assert!(
        !err.contains("api_base") && !err.contains("fuigo login"),
        "{err}"
    );
}

/// R-133 (1): a `[voice]` table that fails to deserialize (`sample_rate` as a string) must not turn
/// local dictation into cloud dictation: the key is read from the raw table, so the audio still
/// goes to the local server and the cloud endpoint sees zero calls.
#[tokio::test]
async fn invalid_voice_sibling_never_reaches_the_cloud() {
    let server = serve("200 OK", r#"{"text":"local"}"#);
    let (cloud_port, cloud_hits) = counting_listener();
    let toml_src = format!(
        "[voice]\nlocal_stt_url = \"http://127.0.0.1:{}/inference\"\napi_base = \"https://127.0.0.1:{cloud_port}/v1\"\n\
         sample_rate = \"16000\"\nstt_mode = \"local\"\n",
        server.port
    );
    let table: toml::Table = toml::from_str(&toml_src).unwrap();
    let config = VoiceConfig::from_config_table(&table, None);
    assert!(
        config.local_stt_url.is_some(),
        "the key was lost with the table"
    );
    let client = BatchSttClient::local().unwrap();
    assert_eq!(
        client.transcribe(&config, None, wav()).await.unwrap(),
        "local"
    );
    assert_eq!(cloud_hits.load(Ordering::SeqCst), 0, "the cloud was called");
}

/// R-133 (1): a non-string `local_stt_url` is refused with an error naming the key, never the cloud.
#[test]
fn non_string_local_stt_url_is_refused_naming_the_key() {
    let table: toml::Table = toml::from_str("[voice]\nlocal_stt_url = 8080\n").unwrap();
    let config = VoiceConfig::from_config_table(&table, Some("https://api.example.com"));
    let err = target_url(&config).unwrap_err().to_string();
    assert!(err.contains("local_stt_url"), "{err}");
}

/// R-133 (2): no `User-Agent` goes to the local server.
#[tokio::test]
async fn local_request_sends_no_user_agent() {
    let server = serve("200 OK", r#"{"text":"ok"}"#);
    let config = local_config(format!("http://127.0.0.1:{}/inference", server.port));
    assert!(!config.user_agent.is_empty());
    let client = BatchSttClient::local().unwrap();
    client.transcribe(&config, None, wav()).await.unwrap();
    let heads = server.heads.lock().unwrap();
    assert!(!heads[0].contains("\nuser-agent:"), "{}", heads[0]);
}

/// R-133 (3): a refused connection names `[voice].local_stt_url`.
#[tokio::test]
async fn local_connect_error_names_the_local_key() {
    // Bound for the whole test but never listening: it refuses, and no other test's server can be given the port.
    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = reserved.local_addr().unwrap().port();
    let config = local_config(format!("http://127.0.0.1:{port}/inference"));
    let client = BatchSttClient::local().unwrap();
    let err = client
        .transcribe(&config, None, wav())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("[voice].local_stt_url"), "{err}");
}
