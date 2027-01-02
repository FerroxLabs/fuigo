//! An empty `FUIGO_HOME` whose only login is a Flux key saved at `FUIGO_AUTH_PATH`, and a client that never calls
//! `authenticate`. The key is read before the startup fetch, which waits for the held list up to its deadline.
//!
//! Against the REAL binary over stdio. The inference endpoint is the mock's; the Flux model list is a listener of the
//! test, or the mock's own with the ordinary address. Either answers only once released.

use std::io::{Read as _, Write as _};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

#[cfg(unix)]
mod common;

#[cfg(unix)]
use fuigo_test_support::leader::LeaderFixture;
use fuigo_test_support::{
    AgentSpawnSpec, MockInferenceServer, MockModelEntry, RawStdioClient, TestSandbox,
};
use futures::StreamExt as _;
use serde_json::{Value, json};

const RPC: Duration = Duration::from_secs(40);
const LISTED: &str = "cold-flux-model";
const FAST: &str = "flux-fast";
const AUTO: &str = "flux-auto";
/// On the bundled catalog only an effort variant of `flux-auto`; a model of its own in the Flux list.
const REASONING: &str = "flux-reasoning";
const PROMPT: &str = "COLD-HOME-PROMPT";
const UNKNOWN: &str = "no-such-model";
const PENDING: &str = "fuigo/pendingModel";

/// The Flux `GET /models`, answered with `status` once released.
#[derive(Clone, Default)]
struct List {
    status: Arc<(Mutex<Option<u16>>, Condvar)>,
    asked: Arc<AtomicUsize>,
    returned: Arc<std::sync::atomic::AtomicBool>,
}

impl List {
    fn serve(&self) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the model list");
        let url = format!("http://{}/v1/models", listener.local_addr().expect("addr"));
        let list = self.clone();
        std::thread::spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let list = list.clone();
                std::thread::spawn(move || {
                    let _ = conn.read(&mut [0u8; 8192]);
                    list.asked.fetch_add(1, Ordering::SeqCst);
                    let (status, wake) = &*list.status;
                    let status = wake
                        .wait_while(status.lock().expect("lock"), |s| s.is_none())
                        .expect("wait")
                        .expect("released");
                    let rows: Vec<Value> = [AUTO, LISTED, FAST, REASONING]
                        .into_iter()
                        .chain(list.returned.load(Ordering::SeqCst).then_some(UNKNOWN))
                        .map(|id| json!({ "id": id, "object": "model" }))
                        .collect();
                    let body = json!({ "object": "list", "data": rows }).to_string();
                    let _ = write!(
                        conn,
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        url
    }

    fn hold(&self) {
        *self.status.0.lock().expect("lock") = None;
    }

    fn release(&self, status: u16) {
        *self.status.0.lock().expect("lock") = Some(status);
        self.status.1.notify_all();
    }
}

struct Cold {
    client: RawStdioClient,
    server: MockInferenceServer,
    list: List,
    url: String,
    cwd: std::path::PathBuf,
    /// `FUIGO_HOME`, and the saved key's folder.
    dirs: [tempfile::TempDir; 2],
    n: u32,
    /// The frames up to here are the replay of a load.
    replayed: usize,
    /// When the last prompt was sent, and its text.
    prompted: (SystemTime, String),
}

impl Cold {
    /// The agent on an empty home, initialized and nothing more.
    async fn start(args: &[&str], extra_env: &[(&str, &str)]) -> Self {
        Self::start_with(args, extra_env, "").await
    }

    async fn start_with(args: &[&str], extra_env: &[(&str, &str)], config: &str) -> Self {
        let remove = ["FUIGO_API_KEY", "FUIGO_CODE_API_KEY"];
        Self::start_without(args, extra_env, &remove, config).await
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "test code: writes a file of the test-owned FUIGO_HOME; no product session writer runs there"
    )]
    async fn start_without(
        args: &[&str],
        extra_env: &[(&str, &str)],
        remove: &[&str],
        config: &str,
    ) -> Self {
        let server = MockInferenceServer::start().await.expect("mock server");
        server.set_models(
            [AUTO, LISTED, FAST, REASONING]
                .map(MockModelEntry::new)
                .to_vec(),
        );
        // Only the ordinary set-up asks the mock itself for the list.
        server.set_hang(true);
        let list = List::default();
        let url = list.serve();
        let login = tempfile::tempdir().expect("login dir");
        fuigo_shell::auth::store_api_key(login.path(), "fuigo-test-not-a-key").expect("login");
        let home = tempfile::tempdir().expect("home");
        if !config.is_empty() {
            std::fs::write(home.path().join("config.toml"), config).expect("config");
        }
        Self::launch(server, list, url, [home, login], args, extra_env, remove).await
    }

    /// The next start on the same home, with the same servers.
    async fn restart(self, args: &[&str], remove: &[&str]) -> Self {
        drop(self.client);
        Self::launch(
            self.server,
            self.list,
            self.url,
            self.dirs,
            args,
            &[],
            remove,
        )
        .await
    }

    async fn launch(
        server: MockInferenceServer,
        list: List,
        url: String,
        dirs: [tempfile::TempDir; 2],
        args: &[&str],
        extra_env: &[(&str, &str)],
        remove: &[&str],
    ) -> Self {
        let auth = dirs[1].path().join("auth.json");
        let auth = auth.to_str().expect("utf-8 path");
        let home = dirs[0].path().to_str().expect("utf-8 path");
        let sandbox = TestSandbox::new();
        let cwd = dirs[0].path().join("work");
        #[allow(clippy::disallowed_methods, reason = "test-owned home")]
        std::fs::create_dir_all(&cwd).expect("work folder");
        let base = server.url();
        let args: Vec<&str> = std::iter::once("--no-leader")
            .chain(args.iter().copied())
            .collect();
        let env: Vec<(&str, &str)> = [
            ("FUIGO_HOME", home),
            ("FUIGO_AUTH_PATH", auth),
            ("FUIGO_MODELS_BASE_URL", base.as_str()),
            ("FUIGO_MODELS_LIST_URL", url.as_str()),
        ]
        .into_iter()
        .chain(extra_env.iter().copied())
        .collect();
        let spec = AgentSpawnSpec {
            agent_args: &args,
            extra_env: &env,
            remove_env: remove,
            ..AgentSpawnSpec::default()
        };
        let client = RawStdioClient::spawn_with_spec(&server, &cwd, sandbox, &spec).await;
        let mut cold = Self {
            client,
            server,
            list,
            url,
            cwd,
            dirs,
            n: 0,
            replayed: 0,
            prompted: (SystemTime::now(), String::new()),
        };
        let init = cold
            .call(
                "initialize",
                json!({ "protocolVersion": 1, "clientCapabilities": {} }),
            )
            .await;
        assert!(init.get("result").is_some(), "initialize: {init}");
        cold
    }

    fn hold(&self) {
        self.list.hold();
        self.server.set_hang(true);
    }

    fn release(&self, status: u16) {
        self.list.release(status);
        self.server.clear_startup_fetch_stall();
    }

    /// Wait for `seen`, with a round trip to the agent between two looks.
    async fn until(&mut self, sid: &str, what: &str, seen: impl Fn(&Self) -> bool) {
        tokio::time::timeout(RPC, async {
            while !seen(self) {
                self.model(sid).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    async fn send(&mut self, method: &str, params: Value) -> String {
        self.n += 1;
        let id = format!("cold-{}", self.n);
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.client.send_line(&line.to_string()).await;
        id
    }

    fn read(&self, pick: impl Fn(&Value) -> bool) -> Option<Value> {
        self.client
            .transcript()
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|msg| pick(msg))
    }

    async fn reply(&mut self, id: &str) -> Value {
        let read = self.read(|msg| msg.get("method").is_none() && msg["id"] == id);
        match read {
            Some(read) => read,
            None => self.client.response_for_id(id, id, RPC).await,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params).await;
        self.reply(&id).await
    }

    /// `session/new`: its id, the model it reports, and the one it says is pending.
    async fn session(&mut self) -> (String, String, Value) {
        self.session_with(json!({})).await
    }

    async fn session_with(&mut self, meta: Value) -> (String, String, Value) {
        let cwd = self.cwd.clone();
        let new = self
            .call(
                "session/new",
                json!({ "cwd": cwd, "mcpServers": [], "_meta": meta }),
            )
            .await;
        let text = |v: &Value| v.as_str().unwrap_or_else(|| panic!("{new}")).to_owned();
        (
            text(&new["result"]["sessionId"]),
            text(&new["result"]["models"]["currentModelId"]),
            new["result"]["_meta"][PENDING].clone(),
        )
    }

    /// The frame numbers whose text contains every one of `needles`.
    fn frames(&self, needles: &[&str]) -> Vec<usize> {
        let transcript = self.client.transcript();
        let hit = |line: &str| needles.iter().all(|needle| line.contains(needle));
        (0..transcript.len())
            .filter(|i| hit(&transcript[*i]))
            .collect()
    }

    /// [`Self::frames`] without `fuigo/models/update`, whose current model is the process default.
    fn of_a_session(&self, needles: &[&str]) -> Vec<usize> {
        let transcript = self.client.transcript();
        let mut frames = self.frames(needles);
        frames.retain(|i| !transcript[*i].contains("fuigo/models/update"));
        frames
    }

    /// No session so far has `model` as its current one, in the model state or in the config options.
    fn never_current(&self, model: &str) {
        for key in ["currentModelId", "currentValue", "model_id"] {
            let named = format!("\"{key}\":\"{model}\"");
            assert_eq!(self.of_a_session(&[&named]), Vec::<usize>::new(), "{named}");
        }
    }

    /// The one notice that `model` is not used, sent before the prompt's answer. Returns its text.
    fn one_notice(&self, sid: &str, model: &str, prompt: &str) -> String {
        let notices = self.frames(&["model_auto_switched", sid]);
        assert_eq!(notices.len(), 1, "one notice");
        let answer = self.frames(&[&format!("\"id\":\"{prompt}\"")]);
        let mut turn = self.frames(&["agent_message_chunk", sid]);
        turn.retain(|frame| *frame >= self.replayed);
        assert!(
            notices[0] < answer[0] && turn.iter().all(|t| notices[0] < *t),
            "before the turn"
        );
        assert!(self.before_the_request(notices[0]), "before its request");
        let text = self.client.transcript()[notices[0]].clone();
        assert!(
            text.contains(model) && text.contains(AUTO),
            "names both: {text}"
        );
        text
    }

    async fn set_model(&mut self, sid: &str, model: &str) -> String {
        self.send(
            "session/set_model",
            json!({ "sessionId": sid, "modelId": model }),
        )
        .await
    }

    async fn prompt(&mut self, sid: &str) -> String {
        self.prompt_with(sid, PROMPT).await
    }

    /// Frame `frame` was read before the model was asked for the turn of the last prompt.
    fn before_the_request(&self, frame: usize) -> bool {
        let (sent, text) = &self.prompted;
        let asked = self.server.requests().into_iter().filter(|request| {
            // A side call has no turn number.
            request.at >= *sent
                && request.header("x-fuigo-turn-idx").is_some()
                && request
                    .body
                    .as_ref()
                    .is_some_and(|body| body.to_string().contains(text.as_str()))
        });
        let asked = asked.map(|request| request.at).min();
        self.client.arrived_at(frame) < asked.expect("the turn's request")
    }

    async fn prompt_with(&mut self, sid: &str, text: &str) -> String {
        self.prompted = (SystemTime::now(), text.to_owned());
        self.send(
            "session/prompt",
            json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": text }] }),
        )
        .await
    }

    /// The models of the requests that carry the prompt: the turn, and one side call on `flux-fast` for every session.
    fn turns(&self) -> Vec<String> {
        self.turns_with(PROMPT)
    }

    /// The prompt `text` ran, and on `model` only (the side call aside).
    fn only_on(&self, model: &str, text: &str) {
        let turns = self.turns_with(text);
        assert!(
            turns.iter().any(|m| m == model) && turns.iter().all(|m| m == model || m == FAST),
            "{text} on {model}: {turns:?}"
        );
    }

    fn turns_with(&self, text: &str) -> Vec<String> {
        turns_in(&self.server, text)
    }

    /// The turn of `prompt` ran on `model`, and the change to it was announced before the turn.
    async fn ran_on(&mut self, sid: &str, model: &str, prompt: &str) {
        let reply = self.reply(prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        self.only_on(model, PROMPT);
        let changed = self.frames(&["model_changed", model, sid]);
        let turn = self.frames(&["agent_message_chunk", sid]);
        assert!(
            !changed.is_empty() && changed[0] < turn[0],
            "announced first: {changed:?} {turn:?}"
        );
        assert!(self.before_the_request(changed[0]), "before its request");
        assert_eq!(self.frames(&["model_auto_switched"]), Vec::<usize>::new());
        let named = self.of_a_session(&[&format!("\"currentModelId\":\"{model}\"")]);
        assert!(
            named.iter().all(|frame| changed[0] < *frame),
            "no list names it as current before the session is on it: {named:?} {changed:?}"
        );
        // The second message too.
        let second = self.prompt(sid).await;
        let reply = self.reply(&second).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        self.only_on(model, PROMPT);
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

/// Case A: `-m` names a model only the list knows. Pending until the list names it, then used; a `set_model` for the
/// same model joins it.
#[tokio::test(flavor = "current_thread")]
async fn a_listed_dash_m_is_pending_then_used() {
    let mut cold = Cold::start(&["-m", LISTED], &[]).await;
    let (sid, current, pending) = cold.session().await;
    assert_eq!((current.as_str(), &pending), (AUTO, &json!(LISTED)));
    let prompt = cold.prompt(&sid).await;
    let pick = cold.set_model(&sid, LISTED).await;
    assert_eq!(cold.model(&sid).await, AUTO);
    cold.never_current(LISTED);
    assert!(cold.turns().is_empty(), "the prompt waits");
    cold.release(200);
    let pick = cold.reply(&pick).await;
    assert_eq!(pick["result"]["_meta"]["model"], LISTED, "{pick}");
    let prompt = cold.reply(&prompt).await;
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    let turns = cold.turns();
    assert!(
        turns.iter().any(|m| m == LISTED) && !turns.iter().any(|m| m == AUTO),
        "the turn ran on the asked model: {turns:?}"
    );
    assert_eq!(cold.frames(&["model_auto_switched"]), Vec::<usize>::new());
}

/// Case B, with `-m flux-fast`, and every other way to name a model at the start: the change is announced before the turn.
#[tokio::test(flavor = "current_thread")]
async fn the_asked_model_runs_the_first_prompt() {
    let default = format!("[models]\ndefault = \"{LISTED}\"\n");
    // Independent homes can wait on their held startup fetches together.
    let cases = [
        (FAST, vec!["-m", FAST], vec![], "", json!({})),
        (FAST, vec![], vec![], "", json!({ "modelId": FAST })),
        (
            REASONING,
            vec![],
            vec![],
            "",
            json!({ "modelId": REASONING }),
        ),
        (
            LISTED,
            vec![],
            vec![("FUIGO_DEFAULT_MODEL", LISTED)],
            "",
            json!({}),
        ),
        (LISTED, vec![], vec![], default.as_str(), json!({})),
    ];
    let runs = futures::stream::iter(cases).map(|(asked, args, env, config, meta)| async move {
        let mut cold = Cold::start_with(&args, &env, config).await;
        let (sid, current, pending) = cold.session_with(meta).await;
        assert_eq!((current.as_str(), &pending), (AUTO, &json!(asked)));
        let prompt = cold.prompt(&sid).await;
        cold.never_current(asked);
        cold.release(200);
        cold.ran_on(&sid, asked, &prompt).await;
        assert_eq!(cold.model(&sid).await, asked);
    });
    runs.buffer_unordered(3).collect::<()>().await;
}

/// A model no list names, cold and then warm, from each way to set a default: the default runs, and one notice per
/// session says so.
#[tokio::test(flavor = "current_thread")]
async fn an_unknown_default_keeps_the_session_going_and_says_so() {
    let default = format!("[models]\ndefault = \"{UNKNOWN}\"\n");
    let cases = [
        (vec!["-m", UNKNOWN], vec![], ""),
        (vec![], vec![("FUIGO_DEFAULT_MODEL", UNKNOWN)], ""),
        (vec![], vec![], default.as_str()),
    ];
    let runs = futures::stream::iter(cases).map(|(args, env, config)| async move {
        let mut cold = Cold::start_with(&args, &env, config).await;
        for start in ["cold", "warm"] {
            let (sid, current, _) = cold.session().await;
            assert_eq!(current, AUTO, "{start}");
            let prompt = cold.prompt(&sid).await;
            cold.release(200);
            let reply = cold.reply(&prompt).await;
            assert_eq!(
                reply["result"]["stopReason"], "end_turn",
                "{start}: {reply}"
            );
            let notice = cold.one_notice(&sid, UNKNOWN, &prompt);
            assert!(!notice.contains("could not be loaded"), "{start}: {notice}");
            let pick = cold.set_model(&sid, UNKNOWN).await;
            let pick = cold.reply(&pick).await;
            assert_eq!(pick["error"]["code"], -32602, "{pick}");
            assert_eq!(
                pick["error"]["data"]["message"], "unknown model id",
                "{pick}"
            );
        }
        assert!(cold.turns().iter().all(|m| m != UNKNOWN));
        cold.never_current(UNKNOWN);
    });
    runs.buffer_unordered(3).collect::<()>().await;
}

/// `features.remote_fetch = false`: no list is coming, so nothing waits and the notice does not blame a failed load.
#[tokio::test(flavor = "current_thread")]
async fn with_remote_fetch_off_nothing_waits() {
    let off = "[features]\nremote_fetch = false\n";
    let mut cold = Cold::start_with(&["-m", LISTED], &[], off).await;
    let (sid, current, pending) = cold.session().await;
    assert_eq!((current.as_str(), &pending), (AUTO, &json!(LISTED)));
    let prompt = cold.prompt(&sid).await;
    let reply = cold.reply(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let notice = cold.one_notice(&sid, LISTED, &prompt);
    assert!(!notice.contains("could not be loaded"), "{notice}");
    assert_eq!(cold.list.asked.load(Ordering::SeqCst), 0);
    cold.never_current(LISTED);
}

/// Closing the session ends its pending `-m` and the prompt behind it; nothing is sent to a model.
#[tokio::test(flavor = "current_thread")]
async fn close_ends_the_pending_pick_and_its_prompt() {
    let mut cold = Cold::start(&["-m", LISTED], &[]).await;
    let (sid, _, _) = cold.session().await;
    let prompt = cold.prompt(&sid).await;
    cold.model(&sid).await;
    let close = cold
        .send("session/close", json!({ "sessionId": sid }))
        .await;
    let reply = cold.reply(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "cancelled", "{reply}");
    let close = cold.reply(&close).await;
    assert!(close.get("result").is_some(), "{close}");
    cold.release(200);
    // The next session gets the model; the closed one sent nothing.
    let (sid, _, _) = cold.session().await;
    let next = cold.prompt_with(&sid, "AFTER-THE-CLOSE").await;
    cold.reply(&next).await;
    cold.only_on(LISTED, "AFTER-THE-CLOSE");
    assert!(cold.turns().is_empty(), "{:?}", cold.turns());
}

/// The list fails: the same notice says it could not be loaded, and so does the refused `set_model`.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_list_is_named_in_the_notice_and_the_refusal() {
    let mut cold = Cold::start(&["-m", LISTED], &[]).await;
    let (sid, _, pending) = cold.session().await;
    assert_eq!(pending, LISTED);
    let prompt = cold.prompt(&sid).await;
    cold.release(500);
    let reply = cold.reply(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let notice = cold.one_notice(&sid, LISTED, &prompt);
    assert!(notice.contains("could not be loaded"), "{notice}");
    let pick = cold.set_model(&sid, LISTED).await;
    let pick = cold.reply(&pick).await;
    assert_eq!(pick["error"]["code"], -32602, "{pick}");
    let message = pick["error"]["data"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("could not be loaded"), "{pick}");
    cold.never_current(LISTED);
}

/// A prompt sent right behind a `set_model` that still waits runs on the picked model.
#[tokio::test(flavor = "current_thread")]
async fn a_prompt_behind_a_waiting_pick_runs_on_it() {
    let mut cold = Cold::start(&[], &[]).await;
    let (sid, _, pending) = cold.session().await;
    assert_eq!(pending, Value::Null);
    let pick = cold.set_model(&sid, LISTED).await;
    let prompt = cold.prompt(&sid).await;
    cold.never_current(LISTED);
    cold.release(200);
    let pick = cold.reply(&pick).await;
    assert!(pick.get("result").is_some(), "{pick}");
    let reply = cold.reply(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    let turns = cold.turns();
    assert!(
        turns.iter().any(|m| m == LISTED) && !turns.iter().any(|m| m == AUTO),
        "{turns:?}"
    );
}

/// `session/cancel` ends the prompt that waits, not the pick: neither the start's own nor a client's `set_model`.
#[tokio::test(flavor = "current_thread")]
async fn cancel_ends_the_waiting_prompt_and_not_the_pick() {
    for args in [&["-m", LISTED][..], &[]] {
        let mut cold = Cold::start(args, &[]).await;
        let (sid, _, _) = cold.session().await;
        let pick = match args {
            [] => Some(cold.set_model(&sid, LISTED).await),
            _ => None,
        };
        let prompts = [cold.prompt(&sid).await, cold.prompt(&sid).await];
        cold.model(&sid).await;
        let line =
            json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": sid } });
        cold.client.send_line(&line.to_string()).await;
        for prompt in &prompts {
            let reply = cold.reply(prompt).await;
            assert_eq!(reply["result"]["stopReason"], "cancelled", "{reply}");
        }
        assert_eq!(cold.model(&sid).await, AUTO, "still waiting");
        cold.release(200);
        if let Some(pick) = pick {
            let pick = cold.reply(&pick).await;
            assert!(pick.get("result").is_some(), "{pick}");
        }
        cold.until(&sid, "the pick lands", |cold| {
            !cold.frames(&["model_changed", LISTED]).is_empty()
        })
        .await;
        assert!(cold.turns().is_empty(), "{:?}", cold.turns());
        let next = cold.prompt(&sid).await;
        cold.ran_on(&sid, LISTED, &next).await;
    }
}

/// Signed out, or with a saved key where key sign-in is switched off: the list is not asked for, before or after
/// `session/new` is refused.
#[tokio::test(flavor = "current_thread")]
async fn signed_out_asks_for_no_list() {
    let no_login = [("FUIGO_AUTH_PATH", "/nonexistent/auth.json")];
    let no_keys = "[fuigo_com_config]\ndisable_api_key_auth = true\n";
    for (env, config) in [(&no_login[..], ""), (&[], no_keys)] {
        let mut cold = Cold::start_with(&["-m", LISTED], env, config).await;
        let cwd = cold.cwd.clone();
        let new = cold
            .call("session/new", json!({ "cwd": cwd, "mcpServers": [] }))
            .await;
        assert_eq!(new["error"]["data"]["error_kind"], "auth", "{new}");
        assert_eq!(cold.list.asked.load(Ordering::SeqCst), 0, "{config}");
    }
}

/// No custom models address, only the inference address replaced, which keeps the fetch kind of an ordinary
/// set-up, and a list that is held. With a saved key the bundled catalog answers first: it hides `flux-fast` and has
/// `flux-reasoning` only as an effort of `flux-auto`. With the key in the environment the list is asked for at the start.
#[tokio::test(flavor = "current_thread")]
async fn an_ordinary_set_up_runs_the_first_prompt_on_the_asked_model() {
    let custom = ["FUIGO_MODELS_BASE_URL", "FUIGO_MODELS_LIST_URL"];
    let saved = [custom[0], custom[1], "FUIGO_API_KEY", "FUIGO_CODE_API_KEY"];
    let in_env = [custom[0], custom[1], "FUIGO_AUTH_PATH"];
    for (asked, remove) in [
        (FAST, &saved[..]),
        (REASONING, &saved[..]),
        (FAST, &in_env[..]),
    ] {
        let mut cold = Cold::start_without(&["-m", asked], &[], remove, "").await;
        if remove == in_env {
            cold.release(200);
        }
        let (sid, current, pending) = cold.session().await;
        let prompt = cold.prompt(&sid).await;
        if remove == in_env {
            let reply = cold.reply(&prompt).await;
            assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
            cold.only_on(asked, PROMPT);
        } else {
            assert_eq!((current.as_str(), &pending), (AUTO, &json!(asked)));
            cold.release(200);
            cold.ran_on(&sid, asked, &prompt).await;
        }
        assert_eq!(
            cold.list.asked.load(Ordering::SeqCst),
            0,
            "not the custom address"
        );
    }
}

/// The same set-up and a `set_model` that names only an effort of a bundled model: it waits for the list, and `current`
/// is never a name the requests do not carry.
#[tokio::test(flavor = "current_thread")]
async fn an_effort_of_a_bundled_model_does_not_pass_for_the_model_itself() {
    let remove = [
        "FUIGO_MODELS_BASE_URL",
        "FUIGO_MODELS_LIST_URL",
        "FUIGO_API_KEY",
        "FUIGO_CODE_API_KEY",
    ];
    let mut cold = Cold::start_without(&[], &[], &remove, "").await;
    let (sid, current, pending) = cold.session().await;
    assert_eq!((current.as_str(), &pending), (AUTO, &Value::Null));
    let pick = cold.set_model(&sid, REASONING).await;
    let prompt = cold.prompt(&sid).await;
    assert_eq!(cold.model(&sid).await, AUTO);
    cold.release(200);
    let pick = cold.reply(&pick).await;
    assert!(pick.get("result").is_some(), "{pick}");
    cold.ran_on(&sid, REASONING, &prompt).await;
}

/// Case B, no `-m`: the list is asked for without a prompt, and a pick right behind `session/new` is accepted.
#[tokio::test(flavor = "current_thread")]
async fn the_list_loads_without_a_prompt() {
    let mut cold = Cold::start(&[], &[]).await;
    let (sid, current, _) = cold.session().await;
    assert_eq!(current, AUTO);
    cold.until(&sid, "the list is asked for", |cold| {
        cold.list.asked.load(Ordering::SeqCst) > 0
    })
    .await;
    let pick = cold.set_model(&sid, FAST).await;
    cold.release(200);
    let pick = cold.reply(&pick).await;
    assert!(pick.get("result").is_some(), "{pick}");
    cold.until(&sid, "the client is told about the models", |cold| {
        !cold.frames(&["_fuigo/models/update", LISTED]).is_empty()
    })
    .await;
    assert_eq!(cold.model(&sid).await, FAST);
    // The notification belongs to no session: its `currentModelId` stays the process default (`AUTO`) for older clients, not
    // this session's `FAST`. Its `availableModels` ids stay: embedders read the catalog from them.
    let transcript = cold.client.transcript();
    for i in cold.frames(&["_fuigo/models/update", LISTED]) {
        let frame: Value = serde_json::from_str(&transcript[i]).expect("a JSON frame");
        let params = &frame["params"];
        assert_eq!(params["currentModelId"], AUTO, "{frame}");
        let ids: Vec<&str> = params["availableModels"]
            .as_array()
            .expect("availableModels")
            .iter()
            .filter_map(|m| m["modelId"].as_str())
            .collect();
        assert!(ids.contains(&LISTED) && ids.contains(&FAST), "{frame}");
    }
}

/// `authenticate` with the client's own key, sent right behind `initialize`, asks for the list at once and answers
/// when it is there; the next `session/new` has the models. The key stays in memory: no file has it.
#[tokio::test(flavor = "current_thread")]
async fn authenticate_with_a_key_answers_with_the_list_in() {
    const KEY: &str = "fuigo-a-client-key";
    let mut cold = Cold::start(&[], &[("FUIGO_AUTH_PATH", "/nonexistent/auth.json")]).await;
    let auth = cold
        .send(
            "authenticate",
            json!({ "methodId": "fuigo.api_key", "_meta": { "fuigo/apiKey": { "key": KEY } } }),
        )
        .await;
    tokio::time::timeout(RPC, async {
        while cold.list.asked.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the list is asked for");
    // Refused or answered, it shows the agent is serving while the sign-in waits.
    cold.call("session/close", json!({ "sessionId": "none" }))
        .await;
    let early = cold.read(|msg| msg.get("method").is_none() && msg["id"] == auth);
    assert_eq!(early, None, "answered before the list");
    cold.release(200);
    let auth = cold.reply(&auth).await;
    assert!(auth.get("result").is_some(), "{auth}");
    let cwd = cold.cwd.clone();
    let new = cold
        .call("session/new", json!({ "cwd": cwd, "mcpServers": [] }))
        .await;
    assert!(
        new["result"]["models"].to_string().contains(LISTED),
        "{new}"
    );
    let mut folders: Vec<_> = cold.dirs.iter().map(|d| d.path().to_owned()).collect();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                assert!(
                    !String::from_utf8_lossy(&bytes).contains(KEY),
                    "{} has the key",
                    path.display()
                );
            }
        }
    }
}

/// A warm home: the list cached by the last start names the model, so the session starts on it at once, while the next
/// list is held; also when that list is a day old, and then the next one is asked for. With a custom models address, and
/// with the ordinary one.
#[tokio::test(flavor = "current_thread")]
async fn a_cached_list_is_used_with_a_saved_key() {
    let cases = [
        (&ORDINARY[..2], false),
        (&ORDINARY[..], false),
        (&ORDINARY[..2], true),
        (&ORDINARY[..], true),
    ];
    let runs = futures::stream::iter(cases).map(|(remove, stale)| async move {
        let row = format!("{remove:?} stale={stale}");
        let mut cold = Cold::start_without(&["-m", LISTED], &[], remove, "").await;
        cold.release(200);
        let (sid, _, _) = cold.session().await;
        let prompt = cold.prompt(&sid).await;
        let reply = cold.reply(&prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{row}: {reply}");
        cold.only_on(LISTED, PROMPT);
        cold.until(&sid, "the cached list", |cold| {
            cold.dirs[0].path().join("models_cache.json").exists()
        })
        .await;
        cold.hold();
        if stale {
            age_the_cached_list(&cold);
        }

        let asked = cold.list.asked.load(Ordering::SeqCst);
        let mut warm = cold.restart(&["-m", LISTED], remove).await;
        let (sid, current, pending) = warm.session().await;
        assert_eq!(
            (current.as_str(), &pending),
            (LISTED, &Value::Null),
            "{row}"
        );
        let prompt = warm.prompt(&sid).await;
        let reply = warm.reply(&prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{row}: {reply}");
        warm.only_on(LISTED, PROMPT);
        // Named by the client instead.
        let pick = warm.set_model(&sid, REASONING).await;
        let pick = warm.reply(&pick).await;
        assert!(pick.get("result").is_some(), "{row}: {pick}");
        if stale && remove.len() == 2 {
            warm.until(&sid, "the next list is asked for", |warm| {
                warm.list.asked.load(Ordering::SeqCst) > asked
            })
            .await;
        }
    });
    runs.buffer_unordered(3).collect::<()>().await;
}

#[allow(clippy::disallowed_methods, reason = "test-owned home")]
fn age_the_cached_list(cold: &Cold) {
    let path = cold.dirs[0].path().join("models_cache.json");
    let mut cache: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("cached list")).expect("json");
    assert!(cache["fetched_at"].is_string(), "{cache}");
    cache["fetched_at"] = json!("2026-01-01T00:00:00Z");
    std::fs::write(&path, cache.to_string()).expect("aged list");
}

const ORDINARY: [&str; 4] = [
    "FUIGO_API_KEY",
    "FUIGO_CODE_API_KEY",
    "FUIGO_MODELS_BASE_URL",
    "FUIGO_MODELS_LIST_URL",
];

/// H1: with remote fetch off the bundled catalog is final. `flux-reasoning` is there only as an effort of `flux-auto`:
/// `flux-auto` runs at that effort, the requests carry the asked name, and `current` is a model that can be picked again.
/// The hidden `flux-fast` is a model of its own.
#[tokio::test(flavor = "current_thread")]
async fn an_effort_name_runs_its_model_at_that_effort_when_no_list_is_coming() {
    let off = "[features]\nremote_fetch = false\n";
    for (asked, args, meta) in [
        (REASONING, vec!["-m", REASONING], json!({})),
        (REASONING, vec![], json!({ "modelId": REASONING })),
        (REASONING, vec![], json!({})),
        (FAST, vec!["-m", FAST], json!({})),
        (FAST, vec![], json!({ "modelId": FAST })),
    ] {
        let row = format!("{args:?} {meta}");
        let mut cold = Cold::start_without(&args, &[], &ORDINARY, off).await;
        let client_picks = args.is_empty() && meta == json!({});
        let (sid, _, _) = cold.session_with(meta).await;
        if client_picks {
            let pick = cold.set_model(&sid, asked).await;
            let pick = cold.reply(&pick).await;
            assert_eq!(pick["result"]["_meta"]["model"], asked, "{row}: {pick}");
        }
        let prompt = cold.prompt(&sid).await;
        let reply = cold.reply(&prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{row}: {reply}");
        cold.only_on(asked, PROMPT);
        assert_eq!(
            cold.frames(&["model_auto_switched"]),
            Vec::<usize>::new(),
            "{row}"
        );
        if asked == REASONING {
            cold.never_current(REASONING);
        }
        // What the session reports can be asked for, and keeps running the same.
        let (_, current, _) = cold.session_with(json!({ "modelId": asked })).await;
        let pick = cold.set_model(&sid, &current).await;
        let pick = cold.reply(&pick).await;
        assert!(pick.get("result").is_some(), "{row}: {pick}");
        let again = cold.prompt_with(&sid, "ONCE-MORE").await;
        cold.reply(&again).await;
        cold.only_on(asked, "ONCE-MORE");
    }
}

/// The list fails, and the name is an effort of a bundled model: it runs, with the asked name on the wire.
#[tokio::test(flavor = "current_thread")]
async fn an_effort_name_still_runs_when_the_list_fails() {
    let mut cold = Cold::start_without(&["-m", REASONING], &[], &ORDINARY, "").await;
    let (sid, current, pending) = cold.session().await;
    assert_eq!((current.as_str(), &pending), (AUTO, &json!(REASONING)));
    // Held past the bound.
    let prompt = cold.prompt(&sid).await;
    let reply = cold.reply(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    cold.only_on(REASONING, PROMPT);
    cold.never_current(REASONING);
    assert_eq!(cold.frames(&["model_auto_switched"]), Vec::<usize>::new());
}

/// A default this login is not offered keeps the fallback, and the notice says so; the same model asked for by name runs.
#[tokio::test(flavor = "current_thread")]
async fn a_default_the_login_is_not_offered_is_announced() {
    const OWN: &str = "subscribers-only";
    let table = format!("[model.{OWN}]\nmodel = \"{OWN}\"\nsupported_in_api = false\n");
    let config = format!("[models]\ndefault = \"{OWN}\"\n{table}");
    let mut cold = Cold::start_without(&[], &[], &ORDINARY, &config).await;
    cold.release(200);
    let (sid, current, _) = cold.session().await;
    assert_eq!(current, AUTO);
    let prompt = cold.prompt(&sid).await;
    let reply = cold.reply(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    cold.one_notice(&sid, OWN, &prompt);
    cold.only_on(AUTO, PROMPT);
    cold.never_current(OWN);
}

/// H2: a session saved on a model only the list knows, loaded by a cold start: it is pending until the list names it, and
/// the next prompt runs on it. With a custom models address (empty catalog), and with the ordinary one (bundled catalog).
/// When the list fails the prompt is refused, no other model is asked, and the saved model stays saved.
#[tokio::test(flavor = "current_thread")]
async fn a_cold_load_runs_the_saved_model() {
    let cases = [
        (&ORDINARY[..2], 200),
        (&ORDINARY[..], 200),
        (&ORDINARY[..2], 500),
    ];
    let runs = futures::stream::iter(cases).map(|(remove, status)| async move {
        let mut cold = Cold::start_without(&["-m", LISTED], &[], remove, "").await;
        cold.release(200);
        let (sid, _, _) = cold.session().await;
        let prompt = cold.prompt(&sid).await;
        let reply = cold.reply(&prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        cold.only_on(LISTED, PROMPT);

        let mut next = cold.forget_list_and_restart(remove).await;
        let (current, pending) = next.load(&sid).await;
        assert_eq!(
            (current, pending),
            (json!(AUTO), json!(LISTED)),
            "{remove:?}"
        );
        let prompt = next.prompt_with(&sid, "AFTER-THE-LOAD").await;
        assert_eq!(next.model(&sid).await, AUTO);
        next.never_current(LISTED);
        next.release(status);
        let reply = next.reply(&prompt).await;
        if status == 200 {
            assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
            next.only_on(LISTED, "AFTER-THE-LOAD");
            assert_eq!(next.frames(&["model_auto_switched"]), Vec::<usize>::new());
            assert_eq!(next.model(&sid).await, LISTED);
            return;
        }
        assert_eq!(reply["error"]["data"]["reason"], "list_failed", "{reply}");
        assert_eq!(next.turns_with("AFTER-THE-LOAD"), Vec::<String>::new());
        let notices = next.frames(&["model_auto_switched", "could not be loaded", &sid]);
        assert_eq!(notices.len(), 1, "one notice");
        let mut last = next.forget_list_and_restart(remove).await;
        assert_eq!(last.load(&sid).await.1, LISTED, "still the saved model");
        last.release(200);
        let prompt = last.prompt_with(&sid, "WITH-THE-LIST").await;
        let reply = last.reply(&prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        last.only_on(LISTED, "WITH-THE-LIST");
    });
    runs.buffer_unordered(3).collect::<()>().await;
}

/// A start whose model no list could name runs the fallback, and the session keeps the model it was asked for: the
/// next process, with the list, runs it. Loaded with remote fetch off meanwhile, it asks no other model.
#[tokio::test(flavor = "current_thread")]
async fn a_fallback_is_never_saved() {
    let cases = [false, true];
    let runs = futures::stream::iter(cases).map(|off| async move {
        let mut cold = Cold::start_without(&["-m", LISTED], &[], &ORDINARY, "").await;
        let config = cold.dirs[0].path().join("config.toml");
        let (sid, _, _) = cold.session().await;
        if off {
            // Saved on the listed model, then loaded by a process that asks for no list.
            cold.release(200);
            let prompt = cold.prompt(&sid).await;
            cold.ran_on(&sid, LISTED, &prompt).await;
            #[allow(clippy::disallowed_methods, reason = "test-owned home")]
            std::fs::write(&config, "[features]\nremote_fetch = false\n").expect("config");
            cold = cold.forget_list_and_restart(&ORDINARY).await;
            cold.load(&sid).await;
        }
        let before = std::fs::read_to_string(&config).unwrap_or_default();
        let prompt = cold.prompt_with(&sid, "ON-THE-FALLBACK").await;
        let reply = cold.reply(&prompt).await;
        if off {
            assert_eq!(
                reply["error"]["data"]["code"], "model_unavailable",
                "{reply}"
            );
            assert_eq!(cold.turns_with("ON-THE-FALLBACK"), Vec::<String>::new());
        } else {
            assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
            cold.only_on(AUTO, "ON-THE-FALLBACK");
        }
        // The effort is saved, the model that stands in is not.
        let effort = json!({ "sessionId": sid, "configId": "reasoning_effort", "value": "high" });
        let effort = cold.call("session/set_config_option", effort).await;
        assert!(effort.get("result").is_some(), "{effort}");
        let prompt_on_effort = cold.prompt_with(&sid, "WITH-AN-EFFORT").await;
        cold.reply(&prompt_on_effort).await;
        assert!(
            !cold
                .turns_with("WITH-AN-EFFORT")
                .contains(&LISTED.to_owned())
        );
        // Saved in the background; a refused prompt does not wait for it.
        cold.until(&sid, "the effort is saved", |cold| {
            cold.summary(&sid)["reasoning_effort"] == "high"
        })
        .await;
        let summary = cold.summary(&sid);
        assert_eq!(summary["current_model_id"], LISTED, "{summary}");
        if !off {
            cold.one_notice(&sid, LISTED, &prompt);
        }
        assert_eq!(std::fs::read_to_string(&config).unwrap_or_default(), before);

        #[allow(clippy::disallowed_methods, reason = "test-owned home")]
        std::fs::write(&config, "").expect("config");
        let mut next = cold.forget_list_and_restart(&ORDINARY).await;
        next.release(200);
        next.load(&sid).await;
        let prompt = next.prompt_with(&sid, "WITH-THE-LIST").await;
        let reply = next.reply(&prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        next.only_on(LISTED, "WITH-THE-LIST");
    });
    runs.buffer_unordered(3).collect::<()>().await;
}

/// A fork of a session whose model is still pending asks for that model, not for the one its source runs meanwhile.
#[tokio::test(flavor = "current_thread")]
async fn a_fork_takes_the_pending_model_along() {
    let mut cold = Cold::start(&["-m", LISTED], &[]).await;
    let (sid, _, _) = cold.session().await;
    let cwd = cold.cwd.clone();
    let fork = cold
        .call(
            "_fuigo/session/fork",
            json!({ "sourceSessionId": sid, "sourceCwd": cwd, "newCwd": cwd }),
        )
        .await;
    let child = fork["result"]["result"]["newSessionId"]
        .as_str()
        .or(fork["result"]["newSessionId"].as_str())
        .unwrap_or_else(|| panic!("{fork}"))
        .to_owned();
    let (current, pending) = cold.load(&child).await;
    assert_eq!((current, pending), (json!(AUTO), json!(LISTED)));
    let prompt = cold.prompt(&child).await;
    assert_eq!(cold.model(&child).await, AUTO);
    cold.release(200);
    cold.ran_on(&child, LISTED, &prompt).await;
}

/// H3: a pick that its `PreModelSwitch` hook refuses, with a prompt waiting behind it: the prompt runs on the old model,
/// and the notice says so first.
#[tokio::test(flavor = "current_thread")]
async fn a_refused_pick_is_announced_before_the_waiting_prompt() {
    let hooks = "[[hooks.PreModelSwitch]]\nhooks = [{ type = \"command\", command = \"echo refused-by-hook >&2; exit 2\" }]\n";
    let mut cold = Cold::start_with(&[], &[], hooks).await;
    let (sid, _, _) = cold.session().await;
    let pick = cold.set_model(&sid, LISTED).await;
    let prompt = cold.prompt(&sid).await;
    assert_eq!(cold.model(&sid).await, AUTO);
    cold.release(200);
    let pick = cold.reply(&pick).await;
    assert_eq!(pick["error"]["code"], -32600, "the hook refuses: {pick}");
    let reply = cold.reply(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    cold.only_on(AUTO, PROMPT);
    let notice = cold.one_notice(&sid, LISTED, &prompt);
    assert!(notice.contains("refused-by-hook"), "{notice}");
}

/// Two sessions at once, each with a pick and a prompt behind it: one gets its model, the other its own notice.
#[tokio::test(flavor = "current_thread")]
async fn two_sessions_each_have_their_own_pick() {
    let mut cold = Cold::start(&[], &[]).await;
    let (one, _, _) = cold.session().await;
    let (two, _, _) = cold.session().await;
    cold.set_model(&one, LISTED).await;
    cold.set_model(&two, UNKNOWN).await;
    let first = cold.prompt_with(&one, "IN-THE-FIRST").await;
    let second = cold.prompt_with(&two, "IN-THE-SECOND").await;
    assert_eq!(cold.model(&one).await, AUTO);
    cold.release(200);
    for prompt in [&first, &second] {
        let reply = cold.reply(prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    }
    cold.only_on(LISTED, "IN-THE-FIRST");
    cold.only_on(AUTO, "IN-THE-SECOND");
    cold.one_notice(&two, UNKNOWN, &second);
    assert_eq!(
        cold.frames(&["model_auto_switched", &one]),
        Vec::<usize>::new()
    );
}

impl Cold {
    /// The session's saved `summary.json`.
    fn summary(&self, sid: &str) -> Value {
        let text = std::fs::read(self.summary_path(sid)).expect("summary");
        serde_json::from_slice(&text).expect("json")
    }

    fn summary_path(&self, sid: &str) -> std::path::PathBuf {
        let mut folders = vec![self.dirs[0].path().join("sessions")];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.ends_with(format!("{sid}/summary.json")) {
                    return path;
                }
            }
        }
        panic!("no summary of {sid}");
    }

    /// The next start on the same home without the cached list, which is held again.
    async fn forget_list_and_restart(self, remove: &[&str]) -> Self {
        self.hold();
        let path = self.dirs[0].path().join("models_cache.json");
        #[allow(clippy::disallowed_methods, reason = "test-owned home")]
        let _ = std::fs::remove_file(path);
        self.restart(&[], remove).await
    }

    /// `session/load`: the model it reports, and the one it says is pending.
    async fn load(&mut self, sid: &str) -> (Value, Value) {
        let cwd = self.cwd.clone();
        let load = self
            .call(
                "session/load",
                json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }),
            )
            .await;
        assert!(load.get("result").is_some(), "{load}");
        self.replayed = self.client.transcript().len();
        (
            load["result"]["models"]["currentModelId"].clone(),
            load["result"]["_meta"][PENDING].clone(),
        )
    }
}

impl Cold {
    async fn loaded(config: &str, provider: &MockInferenceServer) -> Self {
        let url = provider.url();
        let mut cold = Self::start_with(&[], &[("FUIGO_MODELS_BASE_URL", &url)], config).await;
        cold.release(200);
        let list = cold
            .call("_fuigo/models/list", json!({"refresh": "force"}))
            .await;
        assert!(list["result"].to_string().contains(AUTO), "{list}");
        cold
    }

    fn assert_pin(&self, sid: &str, id: &str) {
        let saved = self.summary(sid);
        assert_eq!(saved["current_model_id"], id);
        assert_eq!(saved["model_pinned"], true);
    }

    async fn refused(
        &mut self,
        sid: &str,
        id: &str,
        prompt: &str,
        reason: &str,
        provider: &MockInferenceServer,
    ) {
        let reply = self.reply(prompt).await;
        let retry = reason == "list_failed";
        let (rpc, kind, code, message) = if retry {
            (
                -32603,
                "internal",
                "model_list_unavailable",
                format!(
                    "The model list could not be loaded, so \"{id}\" may exist and you should try again."
                ),
            )
        } else {
            (
                -32600,
                "invalid_request",
                "model_unavailable",
                format!(
                    "Model \"{id}\" is unavailable. Choose another model or retry when it returns."
                ),
            )
        };
        assert_eq!(
            reply,
            json!({
                "jsonrpc": "2.0", "id": prompt,
                "error": {"code": rpc, "message": message, "data": {
                    "message": message, "error_kind": kind, "code": code,
                    "reason": reason, "model_id": id, "retryable": retry
                }}
            })
        );
        let frames = self.frames(&["model_auto_switched", sid]);
        assert_eq!(frames.len(), 1);
        assert!(frames[0] < self.frames(&[&format!("\"id\":\"{prompt}\"")])[0]);
        let notice: Value = serde_json::from_str(&self.client.transcript()[frames[0]]).unwrap();
        let update = &notice["params"]["update"];
        assert_eq!(update["previous_model_id"], id);
        assert_eq!(update["new_model_id"], "");
        assert!(update["reason"].as_str().unwrap().contains("blocked"));
        self.assert_pin(sid, id);
        assert_eq!(provider.request_count(), 0, "including side calls");
        assert!(
            self.server.request_bodies().is_empty(),
            "no calls via the default endpoint"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn named_new_missing_never_samples() {
    let provider = MockInferenceServer::start().await.unwrap();
    let mut cold = Cold::loaded("", &provider).await;
    let (sid, _, _) = cold
        .session_with(json!({"modelId": UNKNOWN, "fuigo/leaderDefaultModel": true}))
        .await;
    cold.assert_pin(&sid, UNKNOWN);
    let prompt = cold.prompt(&sid).await;
    cold.refused(&sid, UNKNOWN, &prompt, "not_listed", &provider)
        .await;

    cold.list.returned.store(true, Ordering::SeqCst);
    let list = cold
        .call("_fuigo/models/list", json!({"refresh": "force"}))
        .await;
    assert!(list["result"].to_string().contains(UNKNOWN), "{list}");
    let again = cold.prompt(&sid).await;
    assert_eq!(cold.reply(&again).await["result"]["stopReason"], "end_turn");
    let turns = provider
        .requests()
        .into_iter()
        .filter(|r| r.header("x-fuigo-turn-idx").is_some())
        .map(|r| r.body.unwrap()["model"].clone())
        .collect::<Vec<_>>();
    assert_eq!(turns, [json!(UNKNOWN)]);
    assert_eq!(cold.model(&sid).await, UNKNOWN);
}

#[tokio::test(flavor = "current_thread")]
async fn named_new_denied_stays_named() {
    let provider = MockInferenceServer::start().await.unwrap();
    let config = format!("[models]\nallowed_models = [\"{AUTO}\"]\n");
    let mut cold = Cold::loaded(&config, &provider).await;
    let (sid, _, _) = cold.session_with(json!({"modelId": LISTED})).await;
    cold.assert_pin(&sid, LISTED);
    let prompt = cold.prompt(&sid).await;
    cold.refused(&sid, LISTED, &prompt, "not_allowed", &provider)
        .await;
    let set = cold.set_model(&sid, AUTO).await;
    assert!(cold.reply(&set).await.get("result").is_some());
    let again = cold.prompt(&sid).await;
    assert_eq!(cold.reply(&again).await["result"]["stopReason"], "end_turn");
    assert!(turns_in(&provider, PROMPT).contains(&AUTO.to_owned()));
}

#[tokio::test(flavor = "current_thread")]
#[allow(clippy::disallowed_methods, reason = "test-owned home")]
async fn failed_list_recovers_on_next_prompt() {
    let mut seed = Cold::start(&[], &[]).await;
    let (sid, _, _) = seed.session_with(json!({"modelId": LISTED})).await;
    seed.release(200);
    let first = seed.prompt_with(&sid, "FIRST-TURN").await;
    assert_eq!(seed.reply(&first).await["result"]["stopReason"], "end_turn");
    seed.assert_pin(&sid, LISTED);
    drop(seed.client);
    let _ = std::fs::remove_file(seed.dirs[0].path().join("models_cache.json"));
    let provider = MockInferenceServer::start().await.unwrap();
    let control = MockInferenceServer::start().await.unwrap();
    let list = List::default();
    let url = list.serve();
    let mut cold = Cold::launch(
        control,
        list,
        url,
        seed.dirs,
        &[],
        &[("FUIGO_MODELS_BASE_URL", &provider.url())],
        &ORDINARY[..2],
    )
    .await;
    assert_eq!(cold.load(&sid).await.1, LISTED);
    let prompt = cold.prompt(&sid).await;
    cold.model(&sid).await;
    cold.release(500);
    cold.refused(&sid, LISTED, &prompt, "list_failed", &provider)
        .await;

    let before = cold.list.asked.load(Ordering::SeqCst);
    cold.release(200);
    let again = cold.prompt(&sid).await;
    assert_eq!(cold.reply(&again).await["result"]["stopReason"], "end_turn");
    assert_eq!(cold.list.asked.load(Ordering::SeqCst), before + 1);
    assert_eq!(cold.model(&sid).await, LISTED);
    let turns: Vec<_> = provider
        .requests()
        .into_iter()
        .filter(|r| r.header("x-fuigo-turn-idx").is_some())
        .collect();
    assert_eq!(turns.len(), 1);
    let body = turns[0].body.as_ref().unwrap();
    assert_eq!(body["model"], LISTED);
    let history = body
        .get("messages")
        .or_else(|| body.get("input"))
        .expect("history");
    assert_eq!(history.to_string().matches(PROMPT).count(), 1);
    let close = cold.call("session/close", json!({"sessionId": sid})).await;
    assert!(close.get("result").is_some());
    let history = cold.summary_path(&sid).with_file_name("chat_history.jsonl");
    let saved = std::fs::read_to_string(history).unwrap();
    // The provider echoes the prompt, so only the user's own lines count.
    let asked = saved
        .lines()
        .filter(|line| line.starts_with(r#"{"type":"user""#) && line.contains(PROMPT));
    assert_eq!(asked.count(), 1, "{saved}");
    cold.assert_pin(&sid, LISTED);
}

#[tokio::test(flavor = "current_thread")]
async fn available_pin_does_not_wait_for_an_unrelated_list() {
    let mut cold = Cold::start_without(&[], &[], &ORDINARY, "").await;
    let (sid, current, pending) = cold.session_with(json!({"modelId": AUTO})).await;
    assert_eq!(current, AUTO);
    assert_eq!(pending, Value::Null);
    if cold.server.request_count_for("/v1/models") == 0 {
        cold.send("_fuigo/models/list", json!({"refresh": "revalidate"}))
            .await;
    }
    cold.until(&sid, "the list is held", |c| {
        c.server.request_count_for("/v1/models") > 0
    })
    .await;
    let before = cold.server.request_count_for("/v1/models");
    let prompt = cold.prompt(&sid).await;
    let reply = tokio::time::timeout(Duration::from_secs(4), cold.reply(&prompt))
        .await
        .expect("no catalog wait");
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    assert_eq!(cold.server.request_count_for("/v1/models"), before);
    cold.only_on(AUTO, PROMPT);
}

/// The client that started the session is gone while its model is pending: the session still gets that model.
#[tokio::test(flavor = "current_thread")]
async fn the_start_model_survives_its_client() {
    let mut cold = Cold::start(&["-m", LISTED], &[]).await;
    let (sid, _, pending) = cold
        .session_with(json!({ "fuigo/leaderConnectionId": 7 }))
        .await;
    assert_eq!(pending, LISTED);
    let gone = json!({
        "jsonrpc": "2.0",
        "method": "_fuigo/internal/client_gone",
        "params": { "connectionId": 7 },
    });
    cold.client.send_line(&gone.to_string()).await;
    assert_eq!(cold.model(&sid).await, AUTO);
    cold.release(200);
    let prompt = cold.prompt(&sid).await;
    cold.ran_on(&sid, LISTED, &prompt).await;
}

/// A side question sent while the model is pending waits for it as a prompt does; one cancelled meanwhile is
/// never asked.
#[tokio::test(flavor = "current_thread")]
async fn a_side_question_waits_for_the_pending_model() {
    const QUESTION: &str = "COLD-SIDE-QUESTION";
    let mut cold = Cold::start(&["-m", LISTED], &[]).await;
    let (sid, _, _) = cold.session().await;
    let asked = |cold: &Cold, question: &str| -> Vec<String> {
        let bodies = cold.server.request_bodies();
        let side = bodies.iter().filter(|b| b.to_string().contains(question));
        side.map(|b| b["model"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let side = cold
        .send(
            "_fuigo/btw",
            json!({ "sessionId": sid, "question": QUESTION }),
        )
        .await;
    let dropped = cold
        .send(
            "_fuigo/btw",
            json!({ "sessionId": sid, "question": "COLD-DROPPED", "requestId": "dropped" }),
        )
        .await;
    assert_eq!(cold.model(&sid).await, AUTO);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(asked(&cold, QUESTION), Vec::<String>::new());
    cold.call("_fuigo/btw/cancel", json!({ "requestId": "dropped" }))
        .await;
    let dropped = cold.reply(&dropped).await;
    assert_eq!(dropped["error"]["code"], -32800, "{dropped}");
    cold.release(200);
    let answer = cold.reply(&side).await;
    assert!(answer.get("result").is_some(), "{answer}");
    assert_eq!(asked(&cold, QUESTION), [LISTED]);
    assert_eq!(asked(&cold, "COLD-DROPPED"), Vec::<String>::new());
}

/// A subagent waits for its configured model. A failed list or a missing model must reach the parent as a tool
/// error before any child request. A cached list can satisfy the choice while the next list is held.
#[tokio::test(flavor = "current_thread")]
async fn a_subagent_waits_for_the_model_set_for_it() {
    use fuigo_test_support::{InferenceEndpoint, InferenceRequestMatcher, ScriptedResponse};
    const CHILD: &str = "COLD-CHILD-PROMPT";
    const CACHED: u16 = 0;
    let cases = [
        (LISTED, 200, None),
        (LISTED, 500, Some("model list could not be loaded")),
        (REASONING, 200, None),
        (REASONING, 500, Some("model list could not be loaded")),
        (UNKNOWN, 200, Some("Choose another model")),
        (FAST, 200, Some("Choose another model")),
        (LISTED, CACHED, None),
    ];
    let runs = futures::stream::iter(cases).map(|(set, status, failure)| async move {
        let row = format!("{set} {status}");
        let mut config = format!(
            "[ui]\npermission_mode = \"always-approve\"\n[subagents]\nenabled = true\n[subagents.models]\n\"general-purpose\" = \"{set}\"\n"
        );
        if set == FAST {
            config.push_str(&format!("[models]\nallowed_models = [\"{AUTO}\"]\n"));
        }
        let mut cold = Cold::start_with(&[], &[], &config).await;
        if status == CACHED {
            cold.release(200);
            let (sid, _, _) = cold.session().await;
            cold.until(&sid, "the cached list", |cold| {
                cold.dirs[0].path().join("models_cache.json").exists()
            })
            .await;
            cold.hold();
            age_the_cached_list(&cold);
            cold = cold.restart(&[], &ORDINARY[..2]).await;
        }
        let (sid, _, pending) = cold.session().await;
        assert_eq!(pending, Value::Null, "{row}");
        let call = json!({
            "description": "cold child",
            "prompt": CHILD,
            "subagent_type": "general-purpose",
        });
        let spawn = |cold: &Cold| {
            let events = fuigo_test_support::sse::chat_completions_reasoning_then_tool_call_events(
                "spawn",
                "call_child",
                "spawn_subagent",
                &call.to_string(),
                AUTO,
            );
            cold.server.expect_response(
                "spawn",
                InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
                ScriptedResponse::sse(events),
            )
        };
        let first = spawn(&cold);
        let prompt = cold.prompt(&sid).await;
        cold.until(&sid, &format!("{row}: the tool call"), |cold| {
            !cold.frames(&["call_child", &sid]).is_empty()
        })
        .await;
        if status != CACHED {
            cold.until(&sid, &format!("{row}: the list was requested"), |cold| {
                cold.list.asked.load(Ordering::SeqCst) > 0
            })
            .await;
            assert_eq!(
                child_turns(&cold.server, CHILD),
                Vec::<String>::new(),
                "{row}: waits"
            );
            cold.release(status);
        }
        let reply = cold.reply(&prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{row}: {reply}");
        first.assert_satisfied();
        let turns = child_turns(&cold.server, CHILD);
        if let Some(reason) = failure {
            assert!(turns.is_empty(), "{row}: child ran on {turns:?}");
            let bodies = cold.server.request_bodies();
            let result = bodies
                .iter()
                .filter_map(|body| body["messages"].as_array())
                .flatten()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_child")
                .expect("the parent received the failed spawn");
            let error = result["content"].to_string();
            assert!(
                error.contains(set) && error.contains(reason) && error.contains(AUTO),
                "{row}: {error}"
            );
            assert!(cold.frames(&["model_auto_switched"]).is_empty(), "{row}");
            return;
        }
        assert!(
            turns.iter().any(|m| m == set) && turns.iter().all(|m| m == set || m == AUTO),
            "{row}: {turns:?}"
        );
        // A second child says nothing new.
        let second = spawn(&cold);
        let prompt = cold.prompt(&sid).await;
        let reply = cold.reply(&prompt).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{row}: {reply}");
        second.assert_satisfied();
        cold.until(&sid, "the second child", |cold| {
            cold.frames(&["subagent_spawned"]).len() >= 2
        })
        .await;
        assert!(cold.frames(&["model_auto_switched"]).is_empty(), "{row}");
    });
    runs.buffer_unordered(3).collect::<()>().await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_agent_file_with_an_unknown_model_still_runs() {
    check_file_agent("sonnet", "").await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_agent_file_with_an_excluded_model_uses_the_parent() {
    check_file_agent(LISTED, "[models]\nallowed_models = [\"flux-auto\"]\n").await;
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: writes a file of the test-owned FUIGO_HOME; no product session writer runs there"
)]
async fn check_file_agent(model: &str, policy: &str) {
    use fuigo_test_support::{InferenceEndpoint, InferenceRequestMatcher, ScriptedResponse};
    const CHILD: &str = "COLD-FILE-AGENT-PROMPT";
    let config = format!(
        "{policy}[ui]\npermission_mode = \"always-approve\"\n[subagents]\nenabled = true\n"
    );
    let mut cold = Cold::start_with(&[], &[], &config).await;
    let agents = cold.dirs[0].path().join("agents");
    std::fs::create_dir_all(&agents).expect("agents dir");
    std::fs::write(
        agents.join("foreign.md"),
        format!("---\nname: foreign\ndescription: From another tool\nmodel: {model}\n---\nAnswer briefly.\n"),
    )
    .expect("agent file");
    cold.release(200);
    let loaded = cold
        .call("_fuigo/models/list", json!({"refresh": "force"}))
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let (sid, _, _) = cold.session().await;
    let call = json!({
        "description": "file agent",
        "prompt": CHILD,
        "subagent_type": "foreign",
    });
    let spawn = cold.server.expect_response(
        "spawn",
        InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions),
        ScriptedResponse::sse(
            fuigo_test_support::sse::chat_completions_reasoning_then_tool_call_events(
                "spawn",
                "call_child",
                "spawn_subagent",
                &call.to_string(),
                AUTO,
            ),
        ),
    );
    let prompt = cold.prompt(&sid).await;
    let reply = cold.reply(&prompt).await;
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    spawn.assert_satisfied();
    cold.until(&sid, "the child's turn", |cold| {
        !child_turns(&cold.server, CHILD).is_empty()
    })
    .await;
    let turns = child_turns(&cold.server, CHILD);
    assert!(turns.iter().all(|m| m == AUTO), "{turns:?}");
    assert_eq!(cold.frames(&["model_auto_switched", model, AUTO]).len(), 1);
}

/// One leader, two clients, the list held: the first waits for the default from the environment, the second picks another
/// model meanwhile. Each prompt runs on the model its own client asked for.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn two_clients_of_one_leader_each_run_their_model() {
    use agent_client_protocol::{self as acp, Agent as _};
    let server = MockInferenceServer::start().await.expect("mock server");
    let server: &'static MockInferenceServer = Box::leak(Box::new(server));
    server.set_models([AUTO, LISTED, REASONING].map(MockModelEntry::new).to_vec());
    server.set_hang(true);
    let list: &'static List = Box::leak(Box::default());
    let mut sandbox = TestSandbox::new();
    sandbox
        .remove_env("FUIGO_API_KEY")
        .remove_env("FUIGO_CODE_API_KEY")
        .set_env("FUIGO_DEFAULT_MODEL", LISTED)
        .set_env("FUIGO_MODELS_BASE_URL", server.url())
        .set_env("FUIGO_MODELS_LIST_URL", list.serve());
    fuigo_shell::auth::store_api_key(sandbox.fuigo_home(), "fuigo-test-not-a-key").expect("login");
    let cwd: &'static std::path::Path = Box::leak(sandbox.workspace().into());
    let body = async {
        let leader = LeaderFixture::start(server, cwd, &sandbox)
            .await
            .expect("leader");
        let mut clients = Vec::new();
        for _ in 0..2 {
            let client = leader.spawn_client(server, cwd, &sandbox).await;
            clients.push(client.expect("client"));
        }
        common::leader::run_with_cleanup(&leader, &mut clients, |_, clients| {
            Box::pin(async move {
                let mut sessions = Vec::new();
                for client in clients.iter() {
                    let init = acp::InitializeRequest::new(acp::ProtocolVersion::V1);
                    client.conn.initialize(init).await.expect("initialize");
                    let new = client.conn.new_session(acp::NewSessionRequest::new(cwd));
                    let new = new.await.expect("session/new");
                    let current = new.models.expect("models").current_model_id;
                    assert_eq!(current.0.as_ref(), AUTO);
                    assert_eq!(new.meta.expect("meta")[PENDING], LISTED);
                    sessions.push(new.session_id);
                }
                let prompt = |n: usize, text: &str| {
                    let text = acp::ContentBlock::Text(acp::TextContent::new(text));
                    let request = acp::PromptRequest::new(sessions[n].clone(), vec![text]);
                    clients[n].conn.prompt(request)
                };
                let pick = acp::SetSessionModelRequest::new(sessions[1].clone(), REASONING);
                let (first, pick, second, ()) = tokio::join!(
                    prompt(0, "FROM-THE-FIRST"),
                    clients[1].conn.set_session_model(pick),
                    prompt(1, "FROM-THE-SECOND"),
                    async {
                        // Both sides have something waiting when the list comes.
                        let other = acp::NewSessionRequest::new(cwd);
                        clients[1].conn.new_session(other).await.expect("served");
                        assert!(turns_in(server, "FROM-THE").is_empty());
                        list.release(200);
                        server.clear_startup_fetch_stall();
                    }
                );
                pick.expect("set_model");
                for reply in [first, second] {
                    let stop = reply.expect("prompt").stop_reason;
                    assert_eq!(stop, acp::StopReason::EndTurn);
                }
                for (model, text) in [(LISTED, "FROM-THE-FIRST"), (REASONING, "FROM-THE-SECOND")] {
                    let turns = turns_in(server, text);
                    assert!(
                        turns.iter().any(|m| m == model)
                            && turns.iter().all(|m| m == model || m == FAST),
                        "{text} on {model}: {turns:?}"
                    );
                }

                // The leader remembers this request as a default even though the setter refused it.
                let client = &clients[0].conn;
                let missing = acp::SetSessionModelRequest::new(sessions[0].clone(), UNKNOWN);
                client
                    .set_session_model(missing)
                    .await
                    .expect_err("missing model");
                let new = client
                    .new_session(acp::NewSessionRequest::new(cwd))
                    .await
                    .unwrap();
                assert_eq!(new.meta.expect("default pending")[PENDING], UNKNOWN);
                let fallback = new.models.unwrap().current_model_id;
                let text = "LEADER-DEFAULT";
                let block = acp::ContentBlock::Text(acp::TextContent::new(text));
                let reply = client
                    .prompt(acp::PromptRequest::new(new.session_id, vec![block]))
                    .await
                    .unwrap();
                assert_eq!(reply.stop_reason, acp::StopReason::EndTurn);
                assert!(turns_in(server, text).contains(&fallback.0.to_string()));
            })
        })
        .await;
    };
    tokio::task::LocalSet::new().run_until(body).await;
}

/// The models of the requests of a child whose prompt is `text`: the parent's next request carries the call too, but also
/// the parent's own prompt.
fn child_turns(server: &MockInferenceServer, text: &str) -> Vec<String> {
    server
        .request_bodies()
        .iter()
        .filter(|body| {
            let all = body.to_string();
            body["tools"].as_array().is_some_and(|t| !t.is_empty())
                && all.contains(text)
                && !all.contains(PROMPT)
        })
        .filter_map(|body| body["model"].as_str().map(str::to_owned))
        .collect()
}

fn turns_in(server: &MockInferenceServer, text: &str) -> Vec<String> {
    server
        .request_bodies()
        .iter()
        .filter(|body| {
            body["tools"].as_array().is_some_and(|t| !t.is_empty())
                && body.to_string().contains(text)
        })
        .filter_map(|body| body["model"].as_str().map(str::to_owned))
        .collect()
}
