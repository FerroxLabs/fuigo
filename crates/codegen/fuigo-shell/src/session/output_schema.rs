//! Compiles a turn's output schema (`--json-schema`, ACP `outputSchema`). Only the client supplies it, so its `$ref`s may
//! name another document; an http(s) one is fetched under the fuigo egress and CA policy, within one time and size
//! budget per compile. (Workflow schemas are script-authored and refuse every external ref: `workflow::schema_contract`.)

use fuigo_extra_ca::dispatch::{BlockingRequestBuilderExt as _, DispatchError, check_url};
use serde_json::Value;
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const FETCH_BUDGET: Duration = Duration::from_secs(30);
const FETCH_MAX_BYTES: usize = 16 * 1024 * 1024;
/// The session thread's own size: compiling recurses with the schema, and a pool thread has only 2 MiB.
const STACK_SIZE: usize = 8 * 1024 * 1024;
const TOO_LONG: &str = "fetching the schema's references took too long";

type RetrieveError = Box<dyn std::error::Error + Send + Sync>;

/// Compile `schema` on its own thread: the session thread must not wait for a `$ref`'s server.
pub(crate) async fn compile_output_schema(schema: &Value) -> Result<jsonschema::Validator, String> {
    compile_within(schema, FETCH_BUDGET)
        .await
        .map_err(|e| format!("invalid output schema: {e}"))
}

async fn compile_within(schema: &Value, budget: Duration) -> Result<jsonschema::Validator, String> {
    let schema = schema.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("output-schema".to_owned())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            let _ = tx.send(compile(&schema, SchemaRefs::new(budget, FETCH_MAX_BYTES)));
        })
        .map_err(|e| e.to_string())?;
    // The caller stops waiting here; the thread ends by itself when its current read times out.
    match tokio::time::timeout(budget, rx).await {
        Ok(Ok(compiled)) => compiled,
        Ok(Err(_)) => Err("the schema compiler stopped".to_owned()),
        Err(_) => Err(TOO_LONG.to_owned()),
    }
}

fn compile(schema: &Value, refs: SchemaRefs) -> Result<jsonschema::Validator, String> {
    jsonschema::options()
        .with_retriever(refs)
        .build(schema)
        .map_err(|e| e.to_string())
}

/// The crate's default retriever, with the fuigo policy on http(s) and a budget on every document it reads.
struct SchemaRefs {
    deadline: Instant,
    bytes_left: AtomicUsize,
}

impl SchemaRefs {
    fn new(budget: Duration, max_bytes: usize) -> Self {
        Self {
            deadline: Instant::now() + budget,
            bytes_left: AtomicUsize::new(max_bytes),
        }
    }

    fn fetch(&self, url: &str) -> Result<Value, RetrieveError> {
        let deadline = self.deadline;
        let timeout = time_left(deadline)?;
        // The request has no header or body of ours, so a redirect may leave the origin (http to https is common for
        // schemas); `check_hop` decides each one.
        let client = fuigo_extra_ca::build_blocking_reqwest_client(|b| {
            b.timeout(timeout)
                .referer(false)
                .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                    if attempt.previous().len() > 10 {
                        return attempt.error("too many redirects");
                    }
                    let hop = match attempt.previous().last() {
                        Some(from) => check_hop(from, attempt.url()),
                        None => Ok(()),
                    };
                    match time_left(deadline).and(hop) {
                        Ok(()) => attempt.follow(),
                        Err(e) => attempt.error(e),
                    }
                }))
        })?;
        let response = client
            .get(url)
            .send_checked()
            .map_err(|e| match e {
                e if e.is_timeout() => TOO_LONG.to_owned(),
                // With its causes: reqwest's own text for a refused redirect does not say why.
                DispatchError::Transport(e) => format!("{:#}", anyhow::Error::new(e)),
                denied => denied.to_string(),
            })?
            .error_for_status()?;
        self.read_json(response)
    }

    fn read_file(&self, path: &str) -> Result<Value, RetrieveError> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        // Opening a FIFO must not wait for a writer; it is refused just below.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err("not a regular file".into());
        }
        self.read_json(file)
    }

    fn read_json(&self, mut from: impl Read) -> Result<Value, RetrieveError> {
        let mut body = Vec::new();
        let mut chunk = [0; 16 * 1024];
        loop {
            // The client's timeout is per read, so a server that drips bytes is stopped here.
            time_left(self.deadline)?;
            let n = from.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
            if body.len() > self.bytes_left.load(Ordering::Relaxed) {
                return Err("the schema's references are too large".into());
            }
        }
        self.bytes_left.fetch_sub(body.len(), Ordering::Relaxed);
        Ok(serde_json::from_slice(&body)?)
    }
}

fn time_left(deadline: Instant) -> Result<Duration, RetrieveError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| TOO_LONG.into())
}

/// Whether a redirect may go `from` one URL `to` another: the same egress check as a first request, never from https to
/// http, and never from another host to an address inside this machine or its network.
fn check_hop(from: &reqwest::Url, to: &reqwest::Url) -> Result<(), RetrieveError> {
    check_url(to)?;
    if from.scheme() == "https" && to.scheme() != "https" {
        return Err("refused a redirect from https to http".into());
    }
    if is_internal(to) && !is_internal(from) {
        return Err("refused a redirect to a private address".into());
    }
    Ok(())
}

/// `localhost` or a non-public address literal. A host name is not resolved here.
fn is_internal(url: &reqwest::Url) -> bool {
    fuigo_extra_ca::service_trust::is_local_host(url)
        || url
            .host_str()
            .and_then(|host| host.trim_matches(['[', ']']).parse().ok())
            .is_some_and(|ip| !fuigo_extra_ca::ip::is_public_ip(ip))
}

impl jsonschema::Retrieve for SchemaRefs {
    fn retrieve(&self, uri: &jsonschema::Uri<String>) -> Result<Value, RetrieveError> {
        match uri.scheme().as_str() {
            "http" | "https" => self.fetch(uri.as_str()),
            "file" => {
                let path = uri.path().as_str();
                #[cfg(windows)]
                let path = &path.trim_start_matches('/').replace('/', "\\");
                self.read_file(path)
            }
            scheme => Err(format!("Unknown scheme {scheme}").into()),
        }
    }
}

#[cfg(test)]
#[path = "output_schema_tests.rs"]
pub(crate) mod tests;
