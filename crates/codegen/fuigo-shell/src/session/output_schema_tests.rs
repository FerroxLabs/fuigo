use super::*;
use serde_json::json;
use std::io::Write as _;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// A loopback server on its own thread (a fetch that blocks the runtime must not starve it). It ends when dropped.
pub(crate) struct Server {
    pub(crate) url: String,
    pub(crate) hits: Arc<AtomicUsize>,
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    /// `answer` writes the response to request number `n` (from 0); it must return soon after the flag is set.
    fn new(answer: impl Fn(&mut TcpStream, usize, &AtomicBool) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, stopped) = (hits.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 4096]);
                answer(&mut stream, seen.fetch_add(1, Ordering::SeqCst), &stopped);
            }
        });
        Self {
            url: format!("http://{addr}/s.json"),
            hits,
            addr,
            stop,
            thread: Some(thread),
        }
    }

    pub(crate) fn json(body: &Value) -> Self {
        Self::respond("200 OK", body.to_string())
    }

    fn respond(head: &str, body: String) -> Self {
        let response = format!("HTTP/1.1 {head}\r\nconnection: close\r\n\r\n{body}");
        Self::new(move |stream, _, _| {
            let _ = stream.write_all(response.as_bytes());
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        let _ = self.thread.take().unwrap().join();
    }
}

const OK: &[u8] = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n";

fn error_for(url: &str, budget: Duration, max_bytes: usize) -> String {
    let err = compile(&json!({"$ref": url}), SchemaRefs::new(budget, max_bytes)).unwrap_err();
    assert!(err.contains(url), "the error names the ref: {err}");
    err
}

#[test]
fn a_ref_over_the_size_budget_is_refused() {
    let body = json!({"description": "x".repeat(2000)});
    let len = body.to_string().len();
    let server = Server::json(&body);
    let err = error_for(&server.url, FETCH_BUDGET, 1000);
    assert!(err.contains("too large"), "{err}");
    let refs = SchemaRefs::new(FETCH_BUDGET, len);
    assert!(compile(&json!({"$ref": server.url}), refs).is_ok());
}

#[test]
fn a_server_that_drips_bytes_is_stopped_by_the_deadline() {
    let server = Server::new(|stream, _, stop| {
        let _ = stream.write_all(OK);
        while !stop.load(Ordering::SeqCst) && stream.write_all(b" ").is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let err = error_for(&server.url, Duration::from_secs(1), FETCH_MAX_BYTES);
    assert!(err.contains(TOO_LONG), "{err}");
}

/// The client's timeout starts again for the body, so only the caller's own limit keeps the budget here.
#[tokio::test]
async fn late_headers_and_a_stalled_body_do_not_outlast_the_budget() {
    let server = Server::new(|stream, _, stop| {
        std::thread::sleep(Duration::from_millis(1500));
        let _ = stream.write_all(OK);
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let started = Instant::now();
    let err = compile_within(&json!({"$ref": server.url}), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(err.contains(TOO_LONG), "{err}");
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(3), "waited {waited:?}");
}

#[test]
fn slow_redirects_share_one_budget() {
    let server = Server::new(|stream, n, _| {
        std::thread::sleep(Duration::from_millis(400));
        let _ = if n < 10 {
            stream.write_all(
                b"HTTP/1.1 302 Found\r\nlocation: /next\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
        } else {
            stream.write_all(OK).and_then(|()| stream.write_all(b"{}"))
        };
    });
    let err = error_for(&server.url, Duration::from_secs(1), FETCH_MAX_BYTES);
    assert!(err.contains(TOO_LONG), "{err}");
    let hits = server.hits.load(Ordering::SeqCst);
    assert!(
        hits < 10,
        "the chain stops at the deadline, not after {hits} hops"
    );
}

#[test]
fn a_redirect_is_followed_unless_it_leads_to_a_refused_host() {
    let target = Server::json(&json!({}));
    let server = Server::respond(
        &format!("302 Found\r\nlocation: {}", target.url),
        String::new(),
    );
    let refs = SchemaRefs::new(FETCH_BUDGET, FETCH_MAX_BYTES);
    assert!(compile(&json!({"$ref": server.url}), refs).is_ok());

    let server = Server::respond(
        "302 Found\r\nlocation: http://api.x.ai/s.json",
        String::new(),
    );
    let err = error_for(&server.url, FETCH_BUDGET, FETCH_MAX_BYTES);
    assert!(err.contains("refuses to contact"), "{err}");
}

#[test]
fn a_redirect_may_not_drop_https_or_turn_inward() {
    let hop = |from: &str, to: &str| check_hop(&from.parse().unwrap(), &to.parse().unwrap());
    for (from, to) in [
        ("http://schemas.example/a", "https://www.schemas.example/a"),
        ("https://schemas.example/a", "https://cdn.example/a"),
        ("https://schemas.example/a", "https://1.1.1.1/a"),
        ("http://127.0.0.1:1/a", "http://127.0.0.1:2/a"),
        ("http://localhost:1/a", "http://127.0.0.1:2/a"),
        ("http://10.0.0.1/a", "http://10.0.0.2/a"),
    ] {
        assert!(hop(from, to).is_ok(), "{from} -> {to}");
    }
    for (from, to) in [
        ("https://schemas.example/a", "http://schemas.example/a"),
        ("https://127.0.0.1/a", "http://127.0.0.1/a"),
        ("http://schemas.example/a", "http://169.254.169.254/a"),
        ("http://schemas.example/a", "http://10.0.0.1/a"),
        ("http://schemas.example/a", "http://127.0.0.1/a"),
        ("http://schemas.example/a", "http://localhost/a"),
        ("http://schemas.example/a", "http://[::1]/a"),
        ("http://schemas.example/a", "http://[fe80::1]/a"),
        ("http://schemas.example/a", "http://[::ffff:10.0.0.1]/a"),
        ("http://1.1.1.1/a", "http://192.168.0.1/a"),
    ] {
        assert!(hop(from, to).is_err(), "{from} -> {to}");
    }
}

#[test]
fn an_error_page_is_not_taken_for_a_schema() {
    let server = Server::respond("404 Not Found", "{}".to_owned());
    let err = error_for(&server.url, FETCH_BUDGET, FETCH_MAX_BYTES);
    assert!(err.contains("404"), "{err}");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: one schema file in a test-owned temp dir, not a session folder"
)]
fn a_file_ref_counts_against_the_size_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.json");
    let body = json!({"description": "x".repeat(2000)}).to_string();
    std::fs::write(&path, &body).unwrap();
    let url = reqwest::Url::from_file_path(&path).unwrap().to_string();
    let err = error_for(&url, FETCH_BUDGET, 1000);
    assert!(err.contains("too large"), "{err}");
    let refs = SchemaRefs::new(FETCH_BUDGET, body.len());
    assert!(compile(&json!({"$ref": url}), refs).is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_ref_must_be_a_regular_file() {
    use std::os::unix::ffi::OsStrExt as _;
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: mkfifo(3) on a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    for path in [std::path::Path::new("/dev/zero"), dir.path(), &fifo] {
        let url = reqwest::Url::from_file_path(path).unwrap();
        let err = compile_within(&json!({"$ref": url.as_str()}), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.contains("not a regular file"), "{path:?}: {err}");
    }
}
