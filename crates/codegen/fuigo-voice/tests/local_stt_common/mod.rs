//! Shared loopback servers for the D4 `local_stt_url` tests.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use fuigo_voice::config::VoiceConfig;
use fuigo_voice::stt::batch::pcm_to_wav;

/// A loopback server: records each request head, answers every request with `status`/`body`.
pub struct Server {
    pub port: u16,
    pub heads: Arc<Mutex<Vec<String>>>,
    pub hits: Arc<AtomicUsize>,
}

pub fn serve(status: &'static str, body: &'static str) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let (h, n) = (heads.clone(), hits.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            n.fetch_add(1, Ordering::SeqCst);
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let head = read_request(&mut stream);
            h.lock().unwrap().push(head);
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    Server { port, heads, hits }
}

/// Reads one request; returns its head, lowercased. Handles a sized or a chunked body.
fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&buf).to_lowercase(),
            Ok(k) => buf.extend_from_slice(&chunk[..k]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_lowercase();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok());
    let done = |b: &[u8]| match length {
        Some(len) => b.len() >= head_end + len,
        None => b.ends_with(b"0\r\n\r\n"),
    };
    while !done(&buf) {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(k) => buf.extend_from_slice(&chunk[..k]),
        }
    }
    head
}

/// A listener that only counts connections (a proxy or a cloud endpoint that must stay unused).
pub fn counting_listener() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let n = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            n.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (port, hits)
}

pub fn local_config(url: String) -> VoiceConfig {
    VoiceConfig {
        local_stt_url: Some(url),
        client_identifier: "fuigo-shell".into(),
        user_agent: "fuigo-test/1".into(),
        ..VoiceConfig::default()
    }
}

pub fn wav() -> Vec<u8> {
    pcm_to_wav(&[0u8; 3200], 16_000)
}
