//! A Flux key saved in `auth.json` starts like the same key in `FUIGO_API_KEY`: the start waits for the model list, or reads
//! the cached one, so a session begins on the model that was asked for or saved. Against the REAL binary over stdio.

use std::time::Duration;

use fuigo_test_support::{
    AgentSpawnSpec, MockInferenceServer, MockModelEntry, RawStdioClient, TestSandbox,
};
use serde_json::{Value, json};

const RPC: Duration = Duration::from_secs(40);
const AUTO: &str = "flux-auto";
/// Only the list knows it.
const LISTED: &str = "only-in-the-list";
/// The bundled list has it, hidden.
const HIDDEN: &str = "flux-fast";

struct Home {
    server: MockInferenceServer,
    dir: tempfile::TempDir,
}

/// When the model list answers.
#[derive(Clone, Copy, PartialEq)]
enum List {
    AtOnce,
    /// Only after the start has asked for it.
    Late,
    Never,
}

/// One agent process on the home. `custom`: the list comes from `FUIGO_MODELS_BASE_URL`.
struct Start<'a> {
    home: &'a Home,
    client: RawStdioClient,
    n: u32,
    current: String,
    sid: String,
}

impl Home {
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: makes a folder of the test-owned FUIGO_HOME; no product session writer runs there"
    )]
    async fn new() -> Self {
        let server = MockInferenceServer::start().await.expect("mock server");
        server.set_models([AUTO, LISTED, HIDDEN].map(MockModelEntry::new).to_vec());
        let dir = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(dir.path().join("work")).expect("work folder");
        fuigo_shell::auth::store_api_key(dir.path(), "fuigo-test-not-a-key").expect("save the key");
        Self { server, dir }
    }

    /// Start, then `session/new`, or `session/load` of `load` (its id and `_meta`).
    async fn start(
        &self,
        args: &[&str],
        custom: bool,
        list: List,
        load: Option<(&str, Value)>,
    ) -> Start<'_> {
        match list {
            List::AtOnce => self.server.clear_startup_fetch_stall(),
            List::Late => self.server.set_hang(true),
            List::Never => self.server.set_hang(true),
        }
        let asked = || {
            let log = self.server.requests();
            log.iter().filter(|r| r.path.ends_with("/models")).count()
        };
        let before = asked();
        let home = self.dir.path().to_str().expect("utf-8 path");
        let args: Vec<&str> = ["--no-leader"]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        let mut remove = vec![
            "FUIGO_API_KEY",
            "FUIGO_CODE_API_KEY",
            "FLUX_API_KEY",
            "FUIGO_MODELS_LIST_URL",
        ];
        if !custom {
            remove.push("FUIGO_MODELS_BASE_URL");
        }
        let url = self.server.url();
        let spec = AgentSpawnSpec {
            agent_args: &args,
            extra_env: &[("FUIGO_HOME", home), ("FUIGO_MODELS_BASE_URL", &url)],
            remove_env: &remove,
            ..AgentSpawnSpec::default()
        };
        let cwd = self.dir.path().join("work");
        let client =
            RawStdioClient::spawn_with_spec(&self.server, &cwd, TestSandbox::new(), &spec).await;
        let mut start = Start {
            home: self,
            client,
            n: 0,
            current: String::new(),
            sid: String::new(),
        };
        let initialize = start.call(
            "initialize",
            json!({ "protocolVersion": 1, "clientCapabilities": {} }),
        );
        let release = async {
            if list == List::Late {
                while asked() == before {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                self.server.clear_startup_fetch_stall();
            }
        };
        tokio::time::timeout(RPC, async { tokio::join!(initialize, release) })
            .await
            .expect("the start asks for the list");
        let mut params = json!({ "cwd": cwd, "mcpServers": [] });
        let method = match load {
            Some((sid, ref meta)) => {
                params["sessionId"] = json!(sid);
                params["_meta"] = meta.clone();
                "session/load"
            }
            None => "session/new",
        };
        let reply = start.call(method, params).await;
        start.current = reply["result"]["models"]["currentModelId"]
            .as_str()
            .unwrap_or_else(|| panic!("{method}: {reply}"))
            .to_owned();
        start.sid = load
            .as_ref()
            .map(|(sid, _)| *sid)
            .or(reply["result"]["sessionId"].as_str())
            .expect("session id")
            .to_owned();
        start
    }

    /// The model and the effort the session file names.
    fn saved(&self, sid: &str) -> [Value; 2] {
        let mut dirs = vec![self.dir.path().join("sessions")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).expect("sessions").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.ends_with(format!("{sid}/summary.json")) {
                    let text = std::fs::read_to_string(&path).expect("summary.json");
                    let summary: Value = serde_json::from_str(&text).expect("json");
                    return ["current_model_id", "reasoning_effort"].map(|k| summary[k].clone());
                }
            }
        }
        panic!("no session file for {sid}")
    }
}

impl Start<'_> {
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.n += 1;
        let id = format!("start-{}", self.n);
        let refuse = |_: &Value| None::<Value>;
        self.client.request(&id, method, params, RPC, refuse).await
    }

    /// Send one prompt; the models of the requests that carry it, without the side call every session makes on `flux-fast`.
    async fn prompt(&mut self, text: &str) -> Vec<String> {
        let params = json!({ "sessionId": self.sid, "prompt": [{ "type": "text", "text": text }] });
        let reply = self.call("session/prompt", params).await;
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        let mut ran: Vec<String> = self
            .home
            .server
            .request_bodies()
            .iter()
            .filter(|body| {
                body["tools"].as_array().is_some_and(|t| !t.is_empty())
                    && body.to_string().contains(text)
            })
            .filter_map(|body| body["model"].as_str().map(str::to_owned))
            .filter(|model| model != HIDDEN)
            .collect();
        ran.dedup();
        ran
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: removes a file of the test-owned FUIGO_HOME; no product session writer runs there"
)]
fn forget_list(home: &Home) {
    std::fs::remove_file(home.dir.path().join("models_cache.json")).expect("the list was cached");
}

/// No cached list, and one that answers only after the start asked: the first session, and a later load of it, run on the
/// asked model. Then the list never answers, and the cached one is used.
#[tokio::test(flavor = "current_thread")]
async fn a_saved_key_starts_on_the_asked_and_the_saved_model() {
    for custom in [false, true] {
        let home = Home::new().await;
        let mut first = home.start(&["-m", LISTED], custom, List::Late, None).await;
        assert_eq!(first.current, LISTED, "custom={custom}");
        assert_eq!(
            first.prompt("PROMPT-NEW").await,
            [LISTED],
            "custom={custom}"
        );
        let sid = first.sid.clone();
        drop(first);

        forget_list(&home);
        for (list, text) in [(List::Late, "PROMPT-COLD"), (List::Never, "PROMPT-WARM")] {
            let load = Some((sid.as_str(), json!({})));
            let mut next = home.start(&[], custom, list, load).await;
            assert_eq!(next.current, LISTED, "{text}, custom={custom}");
            assert_eq!(next.prompt(text).await, [LISTED], "{text}, custom={custom}");
        }
    }
}

/// The list never arrives: the loaded session refuses its prompts, asks no other model, and its file keeps the saved
/// model. An effort given with the load is kept too. The next load with a list is on the saved model again.
#[tokio::test(flavor = "current_thread")]
async fn without_the_list_the_saved_model_is_kept() {
    let home = Home::new().await;
    let mut first = home.start(&["-m", LISTED], false, List::AtOnce, None).await;
    assert_eq!(first.prompt("PROMPT-FIRST").await, [LISTED]);
    let sid = first.sid.clone();
    drop(first);
    assert_eq!(home.saved(&sid)[0], LISTED);

    forget_list(&home);
    // The second load gives no effort: it keeps the one the first gave.
    for (meta, text) in [
        (json!({ "reasoningEffort": "high" }), "PROMPT-HELD-ONE"),
        (json!({}), "PROMPT-HELD-TWO"),
    ] {
        let mut lost = home
            .start(&[], false, List::Never, Some((&sid, meta)))
            .await;
        let prompt = json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": text }] });
        let reply = lost.call("session/prompt", prompt).await;
        assert_eq!(
            reply["error"]["data"]["code"], "model_list_unavailable",
            "{reply}"
        );
        let sent = home.server.request_bodies();
        assert!(
            !sent.iter().any(|body| body.to_string().contains(text)),
            "nothing is sent"
        );
        drop(lost);
        assert_eq!(home.saved(&sid), [json!(LISTED), json!("high")], "{text}");
    }

    let load = Some((sid.as_str(), json!({})));
    let mut back = home.start(&[], false, List::AtOnce, load).await;
    assert_eq!(back.prompt("PROMPT-BACK").await, [LISTED]);
}

/// The same for a model the bundled list has but hides.
#[tokio::test(flavor = "current_thread")]
async fn a_hidden_model_is_kept_without_the_list() {
    let home = Home::new().await;
    let mut first = home.start(&["-m", HIDDEN], false, List::AtOnce, None).await;
    assert_eq!(first.current, HIDDEN);
    first.prompt("PROMPT-FIRST").await;
    let sid = first.sid.clone();
    drop(first);

    forget_list(&home);
    let load = Some((sid.as_str(), json!({})));
    let mut lost = home.start(&[], false, List::Never, load).await;
    // The answer names the model the session runs.
    assert_eq!(lost.current, HIDDEN);
    // `prompt` leaves the hidden model out, so an empty list means every request ran on it: the session keeps its pick.
    let ran = lost.prompt("PROMPT-HELD").await;
    assert!(ran.is_empty(), "the load fell back and ran on {ran:?}");
    let said = lost.client.transcript();
    let update = said
        .iter()
        .find(|l| l.contains("models/update") && l.contains(AUTO));
    assert!(update.is_none(), "{update:?}");
    drop(lost);
    assert_eq!(home.saved(&sid)[0], HIDDEN);
}

/// A session already on the hidden model, loaded again by the same process while the list is still missing, stays on it
/// .
#[tokio::test(flavor = "current_thread")]
async fn a_hidden_model_loaded_again_without_the_list_is_kept() {
    let home = Home::new().await;
    let mut first = home.start(&["-m", HIDDEN], false, List::AtOnce, None).await;
    first.prompt("PROMPT-FIRST").await;
    let sid = first.sid.clone();
    drop(first);

    forget_list(&home);
    let load = Some((sid.as_str(), json!({})));
    let mut lost = home.start(&[], false, List::Never, load).await;
    lost.prompt("PROMPT-HELD").await;
    let cwd = home.dir.path().join("work");
    let again = json!({ "cwd": cwd, "mcpServers": [], "sessionId": sid });
    let reply = lost.call("session/load", again).await;
    assert_eq!(
        reply["result"]["models"]["currentModelId"], HIDDEN,
        "{reply}"
    );
    lost.prompt("PROMPT-AGAIN").await;
    drop(lost);
    assert_eq!(home.saved(&sid)[0], HIDDEN);
}

/// Without a key and a sign-in no list can come, so a missing model is final: prompts, side questions and summaries are
/// refused, nothing is sent and the saved model stays. Once the model is back the session runs on it. With and without a
/// custom models address.
#[tokio::test(flavor = "current_thread")]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: writes files of the test-owned FUIGO_HOME; no product session writer runs there"
)]
async fn a_session_whose_model_is_gone_never_runs_on_another() {
    for custom in [false, true] {
        let home = Home::new().await;
        std::fs::remove_file(home.dir.path().join("auth.json")).expect("no saved key");
        let config = |names: &[&str]| {
            let url = home.server.url();
            let own = names.iter().map(|name| {
                format!(
                    "[model.{name}]\nmodel = \"{name}\"\nbase_url = \"{url}\"\napi_key = \"own\"\n"
                )
            });
            let text = own.collect::<String>();
            std::fs::write(home.dir.path().join("config.toml"), text).expect("config.toml");
        };
        config(&["mine", "other"]);
        let mut first = home.start(&["-m", "mine"], custom, List::Never, None).await;
        assert_eq!(first.current, "mine", "custom={custom}");
        assert_eq!(first.prompt("PROMPT-MINE").await, ["mine"]);
        let sid = first.sid.clone();
        drop(first);
        assert_eq!(home.saved(&sid)[0], "mine");

        config(&["other"]);
        for _ in 0..2 {
            let load = Some((sid.as_str(), json!({})));
            let mut next = home.start(&[], custom, List::Never, load).await;
            let before = home.server.request_bodies().len();
            let text = json!([{ "type": "text", "text": "PROMPT-GONE" }]);
            for (method, params) in [
                (
                    "session/prompt",
                    json!({ "sessionId": sid, "prompt": text }),
                ),
                (
                    "_fuigo/btw",
                    json!({ "sessionId": sid, "question": "PROMPT-GONE" }),
                ),
                ("_fuigo/compact_conversation", json!({ "sessionId": sid })),
            ] {
                let reply = next.call(method, params).await;
                assert_eq!(
                    reply["error"]["data"]["code"], "model_unavailable",
                    "{method}, custom={custom}: {reply}"
                );
            }
            assert_eq!(
                home.server.request_bodies().len(),
                before,
                "nothing is sent, custom={custom}"
            );
            let said = next.client.transcript();
            let said = said.iter().filter(|l| l.contains("model_auto_switched"));
            assert_eq!(said.count(), 1, "custom={custom}");
            drop(next);
            assert_eq!(home.saved(&sid)[0], "mine", "custom={custom}");
        }

        config(&["mine", "other"]);
        let load = Some((sid.as_str(), json!({})));
        let mut back = home.start(&[], custom, List::Never, load).await;
        assert_eq!(
            back.prompt("PROMPT-BACK").await,
            ["mine"],
            "custom={custom}"
        );
        drop(back);

        // Another model chosen in the blocked session runs, and is the saved one from then on.
        config(&["other"]);
        let load = Some((sid.as_str(), json!({})));
        let mut moved = home.start(&[], custom, List::Never, load).await;
        let pick = json!({ "sessionId": sid, "modelId": "other" });
        let reply = moved.call("session/set_model", pick).await;
        assert!(reply.get("result").is_some(), "custom={custom}: {reply}");
        assert_eq!(
            moved.prompt("PROMPT-CHOSEN").await,
            ["other"],
            "custom={custom}"
        );
        drop(moved);
        assert_eq!(home.saved(&sid)[0], "other", "custom={custom}");
    }
}
