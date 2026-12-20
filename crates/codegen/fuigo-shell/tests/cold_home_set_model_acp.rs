//! R-202: with a cold home, a `session/set_model` sent right behind `session/new` waits for the model lists that are
//! still loading instead of calling their models unknown, and `session/new` does not wait.
//!
//! Against the REAL binary over stdio. The Flux list is the mock's; the provider list (a found provider key, the path
//! that was never waited for) is held open by the test.

use std::io::{Read as _, Write as _};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fuigo_test_support::{
    AgentSpawnSpec, MockInferenceServer, MockModelEntry, RawStdioClient, TestSandbox,
};
use serde_json::{Value, json};

const RPC: Duration = Duration::from_secs(40);
const FLUX: &str = "cold-flux-model";
const FLUX_OTHER: &str = "cold-flux-other";
const HELD: &str = "openrouter-key/held-a";
const HELD_OTHER: &str = "openrouter-key/held-b";
/// The wait's bound: the startup loader's auth refresh ceiling (5 s) plus its fetch ceiling (5 s).
const BOUND: Duration = Duration::from_secs(10);

fn refuse(_: &Value) -> Option<Value> {
    None
}

/// A provider's `GET /models` that answers with `status` only once released.
#[derive(Clone, Default)]
struct Held(Arc<(Mutex<Option<u16>>, Condvar)>);

impl Held {
    fn serve(&self) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the provider list");
        let base = format!("http://{}/v1", listener.local_addr().expect("addr"));
        let held = self.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let held = held.clone();
                std::thread::spawn(move || {
                    let mut conn = conn;
                    let _ = conn.read(&mut [0u8; 8192]);
                    let (released, wake) = &*held.0;
                    let status = wake
                        .wait_while(released.lock().expect("lock"), |s| s.is_none())
                        .expect("wait")
                        .expect("released");
                    let body = r#"{"data":[{"id":"held-a"},{"id":"held-b"}]}"#;
                    let _ = write!(
                        conn,
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        base
    }

    fn release(&self, status: u16) {
        *self.0.0.lock().expect("lock") = Some(status);
        self.0.1.notify_all();
    }
}

struct Cold {
    client: RawStdioClient,
    held: Held,
    cwd: std::path::PathBuf,
    n: u32,
    _server: MockInferenceServer,
}

impl Cold {
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: writes a file of the test-owned FUIGO_HOME; no product session writer runs there"
    )]
    /// The agent on an empty home, its provider list held, initialized and signed in with the Flux key.
    async fn start() -> Self {
        let server = MockInferenceServer::start_with_models(vec![
            MockModelEntry::new(FLUX),
            MockModelEntry::new(FLUX_OTHER),
        ])
        .await
        .expect("mock server");
        let held = Held::default();
        let base = held.serve();
        let sandbox = TestSandbox::new();
        let cwd = sandbox.workspace().to_path_buf();
        // The only file of the home: where the found key's provider answers.
        std::fs::write(
            sandbox.fuigo_home().join("config.toml"),
            format!("[model_providers.openrouter]\nbase_url = \"{base}\"\n"),
        )
        .expect("write config.toml");
        let spec = AgentSpawnSpec {
            agent_args: &["--no-leader", "-m", FLUX],
            extra_env: &[(
                "OPENROUTER_API_KEY",
                "sk\x2dor-v1-0123456789abcdef0123456789abcdef",
            )],
            remove_env: &["FUIGO_DISABLE_MODEL_REFRESH"],
            ..AgentSpawnSpec::default()
        };
        let client = RawStdioClient::spawn_with_spec(&server, &cwd, sandbox, &spec).await;
        let mut cold = Self {
            client,
            held,
            cwd,
            n: 0,
            _server: server,
        };
        let init = cold
            .call(
                "initialize",
                json!({ "protocolVersion": 1, "clientCapabilities": {} }),
            )
            .await;
        assert!(init.get("result").is_some(), "initialize: {init}");
        let auth = cold
            .call("authenticate", json!({ "methodId": "fuigo.api_key" }))
            .await;
        assert_eq!(auth["result"], json!({}), "authenticate: {auth}");
        cold
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.n += 1;
        let id = format!("cold-{}", self.n);
        self.client.request(&id, method, params, RPC, refuse).await
    }

    /// Send a request without waiting; its id.
    async fn send(&mut self, method: &str, params: Value) -> String {
        self.n += 1;
        let id = format!("cold-{}", self.n);
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.client.send_line(&line.to_string()).await;
        id
    }

    /// The reply to `id`, which an earlier wait may already have read past.
    async fn reply(&mut self, id: &str) -> Value {
        if let Some(read) = self.read_reply(id) {
            return read;
        }
        self.client.response_for_id(id, id, RPC).await
    }

    fn read_reply(&self, id: &str) -> Option<Value> {
        self.client
            .transcript()
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|msg| msg.get("method").is_none() && msg["id"] == id)
    }

    /// `session/new`, which must answer while the provider list is held and must not name its models.
    async fn session(&mut self) -> String {
        let cwd = self.cwd.clone();
        let new = self
            .call("session/new", json!({ "cwd": cwd, "mcpServers": [] }))
            .await;
        assert!(
            !new["result"]["models"].to_string().contains("held-a"),
            "precondition: the held list is not known yet: {new}"
        );
        new["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new: {new}"))
            .to_owned()
    }

    async fn send_set_model(&mut self, sid: &str, model: &str) -> String {
        self.send(
            "session/set_model",
            json!({ "sessionId": sid, "modelId": model }),
        )
        .await
    }

    /// The model the session runs, from `fuigo/session/info`.
    async fn model(&mut self, sid: &str) -> String {
        let info = self
            .call("_fuigo/session/info", json!({ "sessionId": sid }))
            .await;
        info["result"]["result"]["model"]
            .as_str()
            .unwrap_or_else(|| panic!("session/info: {info}"))
            .to_owned()
    }
}

fn message(reply: &Value) -> &str {
    reply["error"]["data"]["message"].as_str().unwrap_or("")
}

/// The report, plus what must keep working while the pick waits.
#[tokio::test(flavor = "current_thread")]
async fn a_pick_right_after_session_new_waits_for_the_provider_list() {
    let mut cold = Cold::start().await;
    let sid = cold.session().await;
    let pick = cold.send_set_model(&sid, HELD).await;

    // Another session, and this one, are served meanwhile; a model the catalog names is accepted at once.
    let other = cold.session().await;
    let known = cold.send_set_model(&other, FLUX_OTHER).await;
    let known = cold.reply(&known).await;
    assert!(known.get("result").is_some(), "a known model: {known}");
    assert_eq!(cold.model(&sid).await, FLUX, "this session still answers");
    let early = cold.read_reply(&pick);
    assert!(early.is_none(), "the pick must still be waiting: {early:?}");

    cold.held.release(200);
    let picked = cold.reply(&pick).await;
    assert!(
        picked.get("result").is_some(),
        "the pick waits for the list: {picked}"
    );

    // With the lists there, an unknown model is refused at once, as unknown.
    let unknown = cold.send_set_model(&sid, "no-such-model").await;
    let unknown = cold.reply(&unknown).await;
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    assert_eq!(message(&unknown), "unknown model id", "{unknown}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_config_option_route_waits_too() {
    let mut cold = Cold::start().await;
    let sid = cold.session().await;
    let pick = cold
        .send(
            "session/set_config_option",
            json!({ "sessionId": sid, "configId": "model", "value": HELD }),
        )
        .await;
    cold.session().await;
    cold.held.release(200);
    let picked = cold.reply(&pick).await;
    assert!(picked.get("result").is_some(), "{picked}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_or_endless_list_says_so() {
    let mut cold = Cold::start().await;
    let sid = cold.session().await;
    let asked = Instant::now();
    let pick = cold.send_set_model(&sid, HELD).await;
    let late = cold.reply(&pick).await;
    assert_eq!(late["error"]["code"], -32602, "{late}");
    assert!(message(&late).contains("could not be loaded"), "{late}");
    assert!(
        asked.elapsed() >= BOUND - Duration::from_secs(1),
        "it waited for the bound, not less: {:?}",
        asked.elapsed()
    );

    let pick = cold.send_set_model(&sid, HELD).await;
    cold.held.release(500);
    let failed = cold.reply(&pick).await;
    assert_eq!(failed["error"]["code"], -32602, "{failed}");
    assert!(message(&failed).contains("could not be loaded"), "{failed}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_last_of_two_quick_picks_wins() {
    let mut cold = Cold::start().await;

    // Both wait: only the last one is applied.
    let both = cold.session().await;
    let first = cold.send_set_model(&both, HELD_OTHER).await;
    let last = cold.send_set_model(&both, HELD).await;

    // The later one is known: it goes ahead at once and the waiting one never lands on top of it.
    let mixed = cold.session().await;
    let waiting = cold.send_set_model(&mixed, HELD).await;
    let known = cold.send_set_model(&mixed, FLUX_OTHER).await;
    let known = cold.reply(&known).await;
    assert!(known.get("result").is_some(), "{known}");
    let waiting = cold.reply(&waiting).await;
    assert_eq!(waiting["error"]["code"], -32800, "{waiting}");

    cold.held.release(200);
    let last = cold.reply(&last).await;
    assert!(last.get("result").is_some(), "{last}");
    let first = cold.reply(&first).await;
    assert_eq!(first["error"]["code"], -32800, "{first}");
    let now = cold.model(&both).await;
    assert!(now.ends_with("held-a"), "{now}");
    assert_eq!(cold.model(&mixed).await, FLUX_OTHER);
}

#[tokio::test(flavor = "current_thread")]
async fn close_ends_the_wait_and_cancel_does_not() {
    let mut cold = Cold::start().await;
    let closed = cold.session().await;
    let ended = cold.send_set_model(&closed, HELD).await;
    cold.send("session/close", json!({ "sessionId": closed }))
        .await;
    let ended = cold.reply(&ended).await;
    assert_eq!(ended["error"]["code"], -32800, "{ended}");

    let sid = cold.session().await;
    let pick = cold.send_set_model(&sid, HELD).await;
    let line =
        json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": sid } });
    cold.client.send_line(&line.to_string()).await;
    assert_eq!(cold.model(&sid).await, FLUX);
    cold.held.release(200);
    let pick = cold.reply(&pick).await;
    assert!(pick.get("result").is_some(), "{pick}");
}
