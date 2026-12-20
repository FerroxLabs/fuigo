//! Flux streaming speech. Each sentence resolves its credential against the exact POST URL.

use crate::auth::require_bearer;
use crate::stt::batch;
use crate::{SharedVoiceAuth, VoiceConfig, VoiceError};
use reqwest::{Request, Response, Url};

#[derive(Debug, thiserror::Error)]
pub enum TtsError {
    #[error(transparent)]
    Voice(#[from] VoiceError),
    #[error("this voice model is not supported for voice mode")]
    Unsupported,
    #[error("Voice replies need a paid Flux plan")]
    PaidPlan,
    #[error("This Flux endpoint does not offer speech yet")]
    Unavailable,
    #[error("Voice is busy, try again in a moment")]
    Busy,
    #[error("Check `[voice].tts_voice` and `[voice].tts_model`")]
    Settings,
    #[error("Speech request failed ({0})")]
    Status(reqwest::StatusCode),
    #[error("Speech request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("Speech request failed: {0}")]
    Dispatch(#[from] fuigo_extra_ca::dispatch::DispatchError),
    #[error("Speech playback failed: {0}")]
    Playback(#[from] std::io::Error),
}

/// Destination for the pager's availability check. Local transcription never overrides speech.
pub fn speech_url(config: &VoiceConfig) -> Result<Url, VoiceError> {
    let base = config.api_base.trim().trim_end_matches('/');
    let invalid =
        || VoiceError::Config("Voice replies require an HTTPS Flux Router API base".into());
    let mut url = if base.contains("://") {
        Url::parse(base)
    } else {
        Url::parse(&format!("https://{base}"))
    }
    .map_err(|_| invalid())?;
    if url.scheme() != "https"
        || url.host_str() != Some(fuigo_extra_ca::fluxrouter::FLUXROUTER_API_HOST)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let versioned = url.path().ends_with("/v1");
    let mut path = url.path_segments_mut().map_err(|_| invalid())?;
    path.pop_if_empty();
    if !versioned {
        path.push("v1");
    }
    path.extend(["audio", "speech"]);
    drop(path);
    Ok(url)
}

#[derive(Clone, Debug)]
pub struct TtsClient {
    http: reqwest::Client,
}

impl TtsClient {
    pub fn new() -> Result<Self, TtsError> {
        Ok(Self {
            http: fuigo_extra_ca::build_reqwest_client(batch::configure)?,
        })
    }

    async fn request(
        &self,
        config: &VoiceConfig,
        auth: &SharedVoiceAuth,
        input: &str,
    ) -> Result<Request, TtsError> {
        if !matches!(
            config.tts_model.as_str(),
            "flux-voice-speak" | "flux-voice-speak-hd" | "flux-voice-speak-grok"
        ) {
            return Err(TtsError::Unsupported);
        }
        let url = speech_url(config)?;
        let bearer = require_bearer(auth, url.as_str()).await?;
        let mut request = self
            .http
            .post(url.clone())
            .bearer_auth(bearer)
            .headers(batch::attribution_headers(url.as_str(), config));
        if !config.user_agent.is_empty() {
            request = request.header(reqwest::header::USER_AGENT, &config.user_agent);
        }
        let input = input
            .char_indices()
            .nth(4096)
            .map_or(input, |(end, _)| &input[..end]);
        let body = serde_json::json!({
            "model": config.tts_model,
            "voice": config.tts_voice,
            "input": input,
            "response_format": "pcm"
        });
        Ok(request.json(&body).build()?)
    }

    async fn send(&self, request: Request) -> Result<Response, TtsError> {
        let response = fuigo_extra_ca::dispatch::execute(&self.http, request).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(match status.as_u16() {
                400 => TtsError::Settings,
                401 | 403 => batch::status_error(status, &[]).into(),
                402 => TtsError::PaidPlan,
                404 => TtsError::Unavailable,
                429 => TtsError::Busy,
                _ => TtsError::Status(status),
            });
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default();
        if !content_type
            .split(';')
            .next()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("audio/pcm"))
        {
            return Err(TtsError::Unsupported);
        }
        Ok(response)
    }

    /// Stream one sentence to the speaker. Drop the future to stop both download and playback.
    pub async fn speak(
        &self,
        config: &VoiceConfig,
        auth: &SharedVoiceAuth,
        input: &str,
    ) -> Result<(), TtsError> {
        let request = self.request(config, auth, input).await?;
        let response = self.send(request).await?;
        crate::audio::playback::play(response).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StaticVoiceAuth, VoiceAuthProvider};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn config() -> VoiceConfig {
        VoiceConfig {
            api_base: "https://api.fluxrouter.ai/v1/".into(),
            local_stt_url: Some("http://localhost:9000/stt".into()),
            client_identifier: "voice-test".into(),
            user_agent: "fuigo-test/1".into(),
            ..VoiceConfig::default()
        }
    }

    async fn request(client: &TtsClient, config: &VoiceConfig, input: &str) -> reqwest::Request {
        let auth = StaticVoiceAuth::shared("fixture").unwrap();
        client.request(config, &auth, input).await.unwrap()
    }

    // Only the test rewrites the built request to the loopback server.
    async fn exchange(
        client: &TtsClient,
        mut req: reqwest::Request,
        reply: &str,
    ) -> (Result<reqwest::Response, TtsError>, serde_json::Value) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        *req.url_mut() = format!(
            "http://{}{}",
            listener.local_addr().unwrap(),
            req.url().path()
        )
        .parse()
        .unwrap();
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line, "POST /v1/audio/speech HTTP/1.1\r\n");
            let mut len = 0;
            let mut authorized = false;
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => len = value.trim().parse().unwrap(),
                    "authorization" => authorized = value.trim().starts_with("Bearer "),
                    "content-type" => assert_eq!(value.trim(), "application/json"),
                    _ => {}
                }
            }
            assert!(authorized);
            let mut body = vec![0; len];
            socket.read_exact(&mut body).await.unwrap();
            socket
                .write_all(format!("HTTP/1.1 {reply}\r\nConnection: close\r\n\r\nABCD").as_bytes())
                .await
                .unwrap();
            serde_json::from_slice(&body).unwrap()
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(client.send(req), server)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn speech_wire_defaults_unicode_cap_and_local_stt_isolation() {
        let client = TtsClient::new().unwrap();
        let cfg = config();
        assert_eq!(cfg.speak_max_chars, 1200);
        let req = request(&client, &cfg, &"音".repeat(4097)).await;
        assert_eq!(
            req.url().as_str(),
            "https://api.fluxrouter.ai/v1/audio/speech"
        );
        assert!(req.headers().values().any(|v| v == "voice-test"));
        assert_eq!(req.headers()["user-agent"], "fuigo-test/1");
        let (response, body) = exchange(&client, req, "200 OK\r\nContent-Type: audio/pcm").await;
        assert_eq!(
            body,
            serde_json::json!({
                "model": "flux-voice-speak",
                "voice": "alloy",
                "input": "音".repeat(4096),
                "response_format": "pcm"
            })
        );
        assert_eq!(&response.unwrap().bytes().await.unwrap()[..], b"ABCD");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn first_audio_reaches_the_pipe_before_eof() {
        let client = TtsClient::new().unwrap();
        let mut req = request(&client, &config(), "hi").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        *req.url_mut() = format!("http://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let (writer, mut reader) = tokio::io::duplex(8);
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            assert_ne!(socket.read(&mut buf).await.unwrap(), 0);
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: 4\r\n\r\nAB",
                )
                .await
                .unwrap();
            let mut pair = [0; 2];
            reader.read_exact(&mut pair).await.unwrap();
            assert_eq!(pair, *b"AB");
            socket.write_all(b"CD").await.unwrap();
            reader.read_exact(&mut pair).await.unwrap();
            assert_eq!(pair, *b"CD");
        };
        let play = async {
            let response = client.send(req).await.unwrap();
            crate::audio::playback::forward(response, writer)
                .await
                .unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(server, play)
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn configured_pcm_models_only() {
        let client = TtsClient::new().unwrap();
        for model in ["flux-voice-speak-hd", "flux-voice-speak-grok"] {
            let table =
                format!("[voice]\ntts_model='{model}'\ntts_voice='custom'\nspeak_max_chars=42")
                    .parse()
                    .unwrap();
            let cfg = VoiceConfig::from_config_table(&table, Some("api.fluxrouter.ai"));
            assert_eq!(cfg.speak_max_chars, 42);
            let req = request(&client, &cfg, "hello").await;
            let (response, body) = exchange(
                &client,
                req,
                "200 OK\r\nContent-Type: Audio/PCM; rate=24000",
            )
            .await;
            response.unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["voice"], "custom");
        }
        for model in [
            "flux-voice-speak-eleven",
            "flux-voice-hd",
            "flux-voice-grok",
            "other",
        ] {
            let cfg = VoiceConfig {
                tts_model: model.into(),
                ..config()
            };
            let auth = StaticVoiceAuth::shared("fixture").unwrap();
            assert!(matches!(
                client.request(&cfg, &auth, "hi").await,
                Err(TtsError::Unsupported)
            ));
        }
    }

    #[tokio::test]
    async fn status_messages_and_media_type_checked_before_playback() {
        let client = TtsClient::new().unwrap();
        for (reply, msg) in [
            ("400 Bad Request", "[voice].tts_voice"),
            ("401 Unauthorized", "fuigo login"),
            (
                "402 Payment Required",
                "Voice replies need a paid Flux plan",
            ),
            (
                "404 Not Found",
                "This Flux endpoint does not offer speech yet",
            ),
            (
                "429 Too Many Requests",
                "Voice is busy, try again in a moment",
            ),
            ("307 Redirect\r\nLocation: /wrong", "307"),
            ("200 OK", "this voice model is not supported for voice mode"),
            (
                "200 OK\r\nContent-Type: audio/mpeg",
                "this voice model is not supported for voice mode",
            ),
            (
                "200 OK\r\nContent-Type: audio/pcm-fake",
                "this voice model is not supported for voice mode",
            ),
        ] {
            let req = request(&client, &config(), "hi").await;
            let err = exchange(&client, req, reply).await.0.unwrap_err();
            assert!(err.to_string().contains(msg), "{reply}: {err}");
            if reply.starts_with("400") {
                assert!(err.to_string().contains("tts_model"));
            }
            if reply.starts_with("402") {
                assert!(matches!(err, TtsError::PaidPlan));
            }
        }
    }

    #[tokio::test]
    async fn only_tls_flux_and_only_with_destination_approval() {
        #[derive(Debug)]
        struct Deny;
        impl VoiceAuthProvider for Deny {
            fn bearer_for(
                &self,
                endpoint: &str,
            ) -> std::pin::Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
                assert_eq!(endpoint, "https://api.fluxrouter.ai/v1/audio/speech");
                Box::pin(std::future::ready(None))
            }
        }
        let client = TtsClient::new().unwrap();
        let auth: SharedVoiceAuth = Arc::new(Deny);
        assert!(matches!(
            client.request(&config(), &auth, "hi").await,
            Err(TtsError::Voice(VoiceError::Auth(_)))
        ));
        let auth = StaticVoiceAuth::shared("fixture").unwrap();
        for base in [
            "http://api.fluxrouter.ai",
            "HTTP://api.fluxrouter.ai",
            "https://api.fluxrouter.ai.invalid",
            "https://localhost",
            "https://user@api.fluxrouter.ai",
            "",
        ] {
            let cfg = VoiceConfig {
                api_base: base.into(),
                ..config()
            };
            assert!(client.request(&cfg, &auth, "hi").await.is_err());
        }
    }
}
