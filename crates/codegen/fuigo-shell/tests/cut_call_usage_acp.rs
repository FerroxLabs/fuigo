//! A turn with a cut model call (it was sent, not refused, and ended without a usage report: cancelled, broken off, or
//! no usage sent; or its reply was not accepted) tells a client that reads partial costs (`fuigo/partialCost` on `initialize`) what is known and that it
//! is not all. Every other client gets the usage it got before, compared here with `fixtures/cut_usage_before.json`,
//! which was recorded from the agent before cut calls were counted. To record it again, run
//! `usage_without_the_capability_is_unchanged` on that agent with `FUIGO_RECORD_CUT_USAGE=<file>`.
//!
//! Against the REAL binary over stdio, and one REAL leader process with two clients.
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use fuigo_test_support::leader::LeaderFixture;
use fuigo_test_support::{
    AgentSpawnSpec, InferenceEndpoint, InferenceExpectation, InferenceRequestMatcher,
    MockInferenceServer, MockModelEntry, RawStdioClient, ScriptedResponse, SseEvent, TestSandbox,
    run_headless,
};
use futures::StreamExt as _;
use serde_json::{Map, Value, json};

const MODEL: &str = "cut-usage-model";
const RPC: Duration = Duration::from_secs(180);
const SHOWN: &str = "half-an-answer";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Api {
    Chat,
    Responses,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Cancel,
    FinishedCallThenCancel,
    CancelBeforeHeaders,
    BreakThenSuccess,
    InterruptedTool,
    BreakThenFailure,
    TwoBreaks,
    NoUsageSent,
    OutOfTokens,
    NoBreak,
    RejectedThenSuccess,
    BackgroundSubagent,
}

const CASES: [Case; 11] = [
    Case::Cancel,
    Case::FinishedCallThenCancel,
    Case::CancelBeforeHeaders,
    Case::BreakThenSuccess,
    Case::BreakThenFailure,
    Case::TwoBreaks,
    Case::NoUsageSent,
    Case::OutOfTokens,
    Case::NoBreak,
    Case::RejectedThenSuccess,
    Case::BackgroundSubagent,
];

impl Api {
    fn endpoint(self) -> InferenceEndpoint {
        match self {
            Api::Chat => InferenceEndpoint::ChatCompletions,
            Api::Responses => InferenceEndpoint::Responses,
        }
    }

    fn backend(self) -> &'static str {
        match self {
            Api::Chat => "chat_completions",
            Api::Responses => "responses",
        }
    }

    /// The opening of an answer. Chat Completions can report usage on the way (100 in, 7 out, 700 ticks); Responses
    /// reports it only at the end.
    fn opening(self) -> Vec<SseEvent> {
        match self {
            Api::Chat => vec![
                chat(
                    json!([]),
                    Some(
                        json!({"prompt_tokens": 100, "completion_tokens": 7, "total_tokens": 107, "cost_in_usd_ticks": 700}),
                    ),
                ),
                chat(
                    json!([{"index": 0, "delta": {"role": "assistant", "content": SHOWN}, "finish_reason": null}]),
                    None,
                ),
            ],
            Api::Responses => vec![
                event(
                    json!({"type": "response.created", "sequence_number": 0, "response": response("in_progress", json!([]), None)}),
                ),
                event(
                    json!({"type": "response.output_text.delta", "sequence_number": 1, "item_id": "msg_1", "output_index": 0, "content_index": 0, "delta": SHOWN}),
                ),
            ],
        }
    }

    /// The end of an answer; `usage`: 100 in, 20 out, 2000 ticks.
    fn ending(self, usage: bool) -> Vec<SseEvent> {
        match self {
            Api::Chat => vec![
                chat(
                    json!([{"index": 0, "delta": {}, "finish_reason": "stop"}]),
                    usage.then(|| json!({"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120, "cost_in_usd_ticks": 2000})),
                ),
                SseEvent::data("[DONE]"),
            ],
            Api::Responses => vec![completed(
                json!([{"type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
                    "content": [{"type": "output_text", "text": SHOWN, "annotations": []}]}]),
                usage,
            )],
        }
    }

    /// The output limit is reached before an answer; the usage is reported: 100 in, 20 out, 2000 ticks.
    fn out_of_tokens(self) -> ScriptedResponse {
        ScriptedResponse::sse(match self {
            Api::Chat => vec![
                chat(
                    json!([{"index": 0, "delta": {"role": "assistant", "reasoning_content": "hm"}, "finish_reason": null}]),
                    None,
                ),
                chat(
                    json!([{"index": 0, "delta": {}, "finish_reason": "length"}]),
                    Some(
                        json!({"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120, "cost_in_usd_ticks": 2000}),
                    ),
                ),
                SseEvent::data("[DONE]"),
            ],
            Api::Responses => {
                let mut response = response("incomplete", json!([]), Some(responses_usage()));
                response["incomplete_details"] = json!({"reason": "max_output_tokens"});
                vec![event(
                    json!({"type": "response.incomplete", "sequence_number": 9, "response": response}),
                )]
            }
        })
    }

    fn answer(self) -> ScriptedResponse {
        let mut events = self.opening();
        if self == Api::Chat {
            events.remove(0);
        }
        events.extend(self.ending(true));
        ScriptedResponse::sse(events)
    }

    /// The connection closes after the opening: fewer bytes than announced. The last event may be lost with it.
    fn broken(self) -> ScriptedResponse {
        let mut events = self.opening();
        events.push(match self {
            Api::Chat => chat(json!([]), None),
            Api::Responses => event(json!({"type": "response.in_progress", "sequence_number": 2, "response": response("in_progress", json!([]), None)})),
        });
        let mut broken = ScriptedResponse::sse(events);
        broken
            .headers
            .push(("content-length".into(), "1000000".into()));
        broken
    }

    /// An answer that stays open before its last event, which carries the end.
    fn held(self) -> ScriptedResponse {
        let mut events = self.opening();
        events.push(match self {
            Api::Chat => SseEvent::data("[DONE]"),
            Api::Responses => self.ending(true).remove(0),
        });
        ScriptedResponse::sse(events)
    }

    fn tool_call(self, id: &str, name: &str, arguments: Value) -> ScriptedResponse {
        let arguments = arguments.to_string();
        ScriptedResponse::sse(match self {
            Api::Chat => vec![
                chat(
                    json!([{"index": 0, "delta": {"role": "assistant", "content": null, "tool_calls": [
                    {"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}]}, "finish_reason": null}]),
                    None,
                ),
                chat(
                    json!([{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]),
                    Some(
                        json!({"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120, "cost_in_usd_ticks": 2000}),
                    ),
                ),
                SseEvent::data("[DONE]"),
            ],
            Api::Responses => {
                let item = json!({"type": "function_call", "id": "fc_1", "call_id": id, "name": name, "arguments": arguments, "status": "completed"});
                vec![
                    event(
                        json!({"type": "response.created", "sequence_number": 0, "response": response("in_progress", json!([]), None)}),
                    ),
                    event(
                        json!({"type": "response.output_item.added", "sequence_number": 1, "output_index": 0, "item": item}),
                    ),
                    event(
                        json!({"type": "response.output_item.done", "sequence_number": 2, "output_index": 0, "item": item}),
                    ),
                    completed(json!([item]), true),
                ]
            }
        })
    }
}

fn event(data: Value) -> SseEvent {
    SseEvent::data(data.to_string())
}

fn chat(choices: Value, usage: Option<Value>) -> SseEvent {
    let mut chunk = json!({"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": MODEL, "choices": choices});
    if let Some(usage) = usage {
        chunk["usage"] = usage;
    }
    event(chunk)
}

fn response(status: &str, output: Value, usage: Option<Value>) -> Value {
    let mut response = json!({"id": "resp_1", "object": "response", "created_at": 1, "model": MODEL, "status": status, "output": output});
    if let Some(usage) = usage {
        response["usage"] = usage;
    }
    response
}

fn responses_usage() -> Value {
    json!({"input_tokens": 100, "output_tokens": 20, "total_tokens": 120, "cost_in_usd_ticks": 2000,
        "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}})
}

fn completed(output: Value, usage: bool) -> SseEvent {
    let usage = usage.then(responses_usage);
    event(
        json!({"type": "response.completed", "sequence_number": 9, "response": response("completed", output, usage)}),
    )
}

async fn mock(api: Api) -> MockInferenceServer {
    let server = MockInferenceServer::start_with_models(vec![
        MockModelEntry::new(MODEL).with_api_backend(api.backend()),
    ])
    .await
    .unwrap();
    // Each event is on the wire before the next: a connection that breaks loses what is still buffered
    server.set_chunk_delay(Some(Duration::from_millis(20)));
    server
}

/// The main-turn requests are answered with `responses` in order. The last is held open if `hold`.
fn script(
    server: &MockInferenceServer,
    api: Api,
    responses: Vec<ScriptedResponse>,
    hold: bool,
) -> Vec<InferenceExpectation> {
    let last = responses.len() - 1;
    let matcher = InferenceRequestMatcher::foreground(api.endpoint());
    responses
        .into_iter()
        .enumerate()
        .map(|(n, response)| {
            if hold && n == last {
                server.expect_response_blocked(format!("call {n}"), matcher, response)
            } else {
                server.expect_response(format!("call {n}"), matcher, response)
            }
        })
        .collect()
}

/// No request of the agent is answered.
fn refuse(_: &Value) -> Option<Value> {
    None
}

struct Client(RawStdioClient);

impl Client {
    async fn call(&mut self, id: &str, method: &str, params: Value) -> Value {
        self.0.request(id, method, params, RPC, refuse).await
    }

    async fn initialize(&mut self, partial_cost: bool) {
        let capabilities = if partial_cost {
            json!({"_meta": {"fuigo/partialCost": true}})
        } else {
            json!({})
        };
        let params = json!({"protocolVersion": 1, "clientCapabilities": capabilities});
        let init = self.call("init", "initialize", params).await;
        assert!(init["result"].is_object(), "initialize: {init}");
    }

    async fn new_session(&mut self, cwd: &Path) -> Value {
        let params = json!({"cwd": cwd, "mcpServers": [], "_meta": {"yoloMode": true}});
        let new = self.call("new", "session/new", params).await;
        assert!(new["result"]["sessionId"].is_string(), "session/new: {new}");
        new["result"]["sessionId"].clone()
    }

    async fn send(&mut self, message: Value) {
        self.0.send_line(&message.to_string()).await;
    }

    /// Send a prompt, cancel it once text of the held answer is shown, and return the reply.
    async fn prompt_and_cancel(&mut self, id: &str, session: &Value) -> Value {
        let prompt = json!([{"type": "text", "text": "cut-probe"}]);
        let params = json!({"sessionId": session, "prompt": prompt});
        self.send(
            json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params}),
        )
        .await;
        self.0
            .wait_for_message(
                "text of the held answer",
                RPC,
                |m| {
                    m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                        && m["params"]["update"]["content"]["text"] == SHOWN
                },
                refuse,
            )
            .await
            .expect("the held answer is shown");
        self.send(
            json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}}),
        )
        .await;
        self.0.response_for_id(id, "cancelled prompt", RPC).await
    }

    /// Send a prompt, cancel it once `reached` is done, and return the reply. The prompt's id is `id`.
    async fn prompt_and_cancel_at(
        &mut self,
        id: &str,
        session: &Value,
        reached: impl Future<Output = ()>,
        cancel_meta: Value,
    ) -> Value {
        let prompt = json!([{"type": "text", "text": "cut-probe"}]);
        let params = json!({"sessionId": session, "prompt": prompt, "_meta": {"promptId": id}});
        self.send(
            json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params}),
        )
        .await;
        tokio::time::timeout(RPC, reached)
            .await
            .expect("the point to cancel at");
        let params = json!({"sessionId": session, "_meta": cancel_meta});
        self.send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": params}))
            .await;
        self.0.response_for_id(id, "cancelled prompt", RPC).await
    }

    /// The usage object of each `turn_completed` update received so far; `null` where it had none.
    fn turns_completed(&self) -> Vec<Value> {
        let lines = self.0.transcript().iter();
        lines
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|m| m["params"]["update"]["sessionUpdate"] == "turn_completed")
            .map(|m| m["params"]["update"]["usage"].clone())
            .collect()
    }

    async fn session_usage(&mut self, session: &Value) -> Value {
        let params = json!({"sessionId": session});
        let reply = self.call("usage", "_fuigo/session/usage", params).await;
        assert!(reply["result"].is_object(), "session usage: {reply}");
        reply["result"]["usage"].clone()
    }
}

/// The usage of a prompt reply: on the result, or on the error.
fn reply_usage(reply: &Value) -> Value {
    json!({
        "ok": reply["result"].is_object(),
        "usage": reply.pointer("/result/_meta/usage").or(reply.pointer("/error/data/promptUsage")),
    })
}

/// The usage of each `turn_completed` in the files of `session` under `dir`.
fn stored_turns(dir: &Path, session: &str, found: &mut Vec<Value>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            stored_turns(&path, session, found);
        } else if path.ends_with(Path::new(session).join("updates.jsonl")) {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            for line in text.lines().filter(|l| l.contains("turn_completed")) {
                assert!(!line.contains("cutCalls"), "{line}");
                // The last line may still be half written
                if let Ok(line) = serde_json::from_str::<Value>(line) {
                    found.push(line["params"]["update"]["usage"].clone());
                }
            }
        }
    }
}

/// Durations differ from run to run.
fn without_times(mut value: Value) -> Value {
    fn clear(value: &mut Value) {
        match value {
            Value::Object(map) => {
                if let Some(ms) = map.get_mut("apiDurationMs") {
                    *ms = json!(0);
                }
                map.values_mut().for_each(clear);
            }
            Value::Array(items) => items.iter_mut().for_each(clear),
            _ => {}
        }
    }
    clear(&mut value);
    value
}

/// Everything a client is told about the usage of the case's turn, and how many main-turn requests it took.
async fn run(api: Api, case: Case, partial_cost: bool) -> (Value, u64) {
    let server = mock(api).await;
    let sandbox = TestSandbox::new();
    let cwd = sandbox.workspace().to_owned();
    let refused = ScriptedResponse::json(503, json!({"error": {"message": "busy"}}));
    let mut unreported = api.opening();
    if api == Api::Chat {
        unreported.remove(0);
    }
    unreported.extend(api.ending(false));
    let before_headers = case == Case::CancelBeforeHeaders;
    let hold = before_headers || matches!(case, Case::Cancel | Case::FinishedCallThenCancel);
    let responses = match case {
        Case::Cancel => vec![api.held()],
        Case::FinishedCallThenCancel => vec![
            api.tool_call("tc_1", "list_dir", json!({"target_directory": cwd})),
            api.held(),
        ],
        // Held whole, response headers included: it is not an event stream
        Case::CancelBeforeHeaders => vec![
            api.tool_call("tc_1", "list_dir", json!({"target_directory": cwd})),
            ScriptedResponse::json(200, json!({})),
        ],
        Case::BreakThenSuccess => vec![api.broken(), api.answer()],
        Case::InterruptedTool => {
            let mut first = api.tool_call("tc_1", "list_dir", json!({"target_directory": cwd}));
            let fuigo_test_support::scripted::ScriptedBody::Sse(events) = &mut first.body else {
                unreachable!()
            };
            events.remove(1);
            events.insert(0, api.opening().remove(0));
            vec![first, api.answer()]
        }
        Case::BreakThenFailure => vec![api.broken(); 12],
        Case::TwoBreaks => vec![api.broken(), api.broken(), api.answer()],
        Case::NoUsageSent => vec![ScriptedResponse::sse(unreported)],
        Case::OutOfTokens => {
            let mut all = vec![api.tool_call("tc_1", "list_dir", json!({"target_directory": cwd}))];
            all.resize(12, api.out_of_tokens());
            all
        }
        Case::NoBreak => vec![api.answer()],
        Case::RejectedThenSuccess => vec![refused, api.answer()],
        Case::BackgroundSubagent => vec![],
    };
    let mut expected = if case == Case::BackgroundSubagent {
        // Only the parent's second request has the call id; the child's answer never ends
        let on = InferenceRequestMatcher::foreground(api.endpoint());
        let spawn = json!({"description": "wait", "prompt": "CHILD-WORK", "subagent_type": "general-purpose", "background": true});
        vec![
            server.expect_response(
                "spawn",
                on,
                api.tool_call("tc_spawn", "spawn_subagent", spawn),
            ),
            server.expect_response("parent", on.containing("tc_spawn"), api.answer()),
            server.expect_response_blocked("child", on.containing("CHILD-WORK"), api.held()),
        ]
    } else {
        script(&server, api, responses, hold)
    };
    let env: &[(&str, &str)] = match case {
        Case::BreakThenFailure => &[("FUIGO_MAX_RETRIES", "0")],
        _ => &[],
    };
    let mut client = Client(
        RawStdioClient::spawn_with_spec(
            &server,
            &cwd,
            sandbox,
            &AgentSpawnSpec {
                agent_args: &["--no-leader", "-m", MODEL],
                extra_env: env,
                ..AgentSpawnSpec::default()
            },
        )
        .await,
    );
    client.initialize(partial_cost).await;
    let session = client.new_session(&cwd).await;
    let reply = if before_headers {
        let request = expected.last_mut().unwrap().wait_blocked();
        client
            .prompt_and_cancel_at("prompt", &session, request, json!({}))
            .await
    } else if hold {
        client.prompt_and_cancel("prompt", &session).await
    } else {
        let prompt = json!([{"type": "text", "text": "cut-probe"}]);
        let params = json!({"sessionId": session, "prompt": prompt});
        client.call("prompt", "session/prompt", params).await
    };
    let session_usage = client.session_usage(&session).await;
    if client.turns_completed().is_empty() {
        let completed = |m: &Value| m["params"]["update"]["sessionUpdate"] == "turn_completed";
        client
            .0
            .wait_for_message("turn_completed", RPC, completed, refuse)
            .await
            .expect("turn_completed");
    }
    for line in client.0.transcript() {
        assert!(!line.contains("cutCalls"), "{line}");
    }
    let turns = client.turns_completed();
    let served = expected.iter().filter(|e| e.is_satisfied()).count() as u64;
    let home = client.0.sandbox().fuigo_home().to_owned();
    // The file is written after the update is sent
    let mut stored = Vec::new();
    for _ in 0..600 {
        stored.clear();
        stored_turns(&home, session.as_str().unwrap(), &mut stored);
        if stored.len() == turns.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(stored.len(), turns.len(), "stored and live turns");
    client.0.close().await.expect("agent exit");
    let seen = json!({
        "reply": reply_usage(&reply),
        "turnCompleted": turns,
        "session": session_usage,
        "stored": stored,
    });
    (without_times(seen), served)
}

fn before() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cut_usage_before.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[allow(
    clippy::disallowed_methods,
    reason = "the recorded fixture, outside session storage"
)]
#[tokio::test]
async fn usage_without_the_capability_is_unchanged() {
    // Each run owns its mock, home and agent. Keep fixture order while overlapping retries.
    let cases = [Api::Chat, Api::Responses]
        .into_iter()
        .flat_map(|api| CASES.map(|case| (api, case)));
    let seen: Map<String, Value> =
        futures::stream::iter(cases)
            .map(|(api, case)| async move {
                (format!("{api:?} {case:?}"), run(api, case, false).await.0)
            })
            .buffered(4)
            .collect()
            .await;
    if let Some(path) = std::env::var_os("FUIGO_RECORD_CUT_USAGE") {
        let recorded = serde_json::to_string_pretty(&seen).unwrap();
        std::fs::write(path, recorded + "\n").unwrap();
        return;
    }
    let before = before();
    for (name, seen) in &seen {
        // As text: the order of the keys counts too
        assert_eq!(seen.to_string(), before[name].to_string(), "{name}");
    }
}

/// `usage` counts `input`/`output` tokens and `cost`, and says that is not all.
fn assert_partial(usage: &Value, (input, output, cost): (u64, u64, Option<u64>), what: &str) {
    assert_eq!(usage["usageIsIncomplete"], true, "{what}: {usage}");
    for row in [usage, &usage["modelUsage"][MODEL]] {
        assert_eq!(row["costIsPartial"], true, "{what}: {usage}");
        assert_eq!(row["inputTokens"], input, "{what}: {usage}");
        assert_eq!(row["outputTokens"], output, "{what}: {usage}");
        assert_eq!(row["totalTokens"], input + output, "{what}: {usage}");
        // A cost that is not known is left out, never 0
        let sent = row.get("costUsdTicks").and_then(Value::as_u64);
        assert_eq!(sent, cost, "{what}: {usage}");
        assert_eq!(
            row.get("costUsdTicks").is_some(),
            cost.is_some(),
            "{what}: {usage}"
        );
    }
}

async fn check_cut(api: Api, case: Case) {
    let (seen, served) = run(api, case, true).await;
    // What each cut attempt reported before it was cut
    let cut = match (api, case) {
        (_, Case::OutOfTokens) => (100, 20, 2000),
        (_, Case::CancelBeforeHeaders) | (Api::Responses, _) => (0, 0, 0),
        (Api::Chat, _) => (100, 7, 700),
    };
    let (cut_calls, finished) = match case {
        Case::Cancel => (1, 0),
        Case::FinishedCallThenCancel | Case::CancelBeforeHeaders | Case::BreakThenSuccess => (1, 1),
        Case::OutOfTokens => (served - 1, 1),
        Case::TwoBreaks => (2, 1),
        Case::BreakThenFailure => (served, 0),
        _ => (0, 0),
    };
    let cost = cut_calls * cut.2 + finished * 2000;
    let known = (
        cut_calls * cut.0 + finished * 100,
        cut_calls * cut.1 + finished * 20,
        (cost > 0).then_some(cost),
    );
    let what = format!("{api:?} {case:?}");
    assert!(
        cut_calls + finished > 0 || case == Case::NoUsageSent,
        "{what}"
    );
    assert_eq!(
        seen["reply"]["ok"],
        !matches!(case, Case::BreakThenFailure | Case::OutOfTokens),
        "{what}: {seen}"
    );
    assert_partial(&seen["reply"]["usage"], known, &what);
    assert_partial(&seen["session"], known, &what);
    assert_eq!(
        seen["turnCompleted"],
        json!([seen["reply"]["usage"]]),
        "{what}"
    );
    let before = before();
    assert_eq!(
        seen["stored"], before[&what]["stored"],
        "{what}: stored form"
    );
}

macro_rules! cut_cases {
    ($($name:ident: $api:ident $case:ident,)*) => {$(
        #[tokio::test]
        async fn $name() {
            check_cut(Api::$api, Case::$case).await;
        }
    )*};
}

cut_cases! {
    chat_cancelled_in_the_middle: Chat Cancel,
    chat_cancelled_after_a_finished_call: Chat FinishedCallThenCancel,
    chat_cancelled_before_the_headers: Chat CancelBeforeHeaders,
    chat_out_of_tokens: Chat OutOfTokens,
    chat_broken_then_retried: Chat BreakThenSuccess,
    chat_broken_then_failed: Chat BreakThenFailure,
    chat_broken_twice: Chat TwoBreaks,
    chat_ended_without_usage: Chat NoUsageSent,
    responses_cancelled_in_the_middle: Responses Cancel,
    responses_cancelled_after_a_finished_call: Responses FinishedCallThenCancel,
    responses_cancelled_before_the_headers: Responses CancelBeforeHeaders,
    responses_out_of_tokens: Responses OutOfTokens,
    responses_broken_then_retried: Responses BreakThenSuccess,
    responses_broken_then_failed: Responses BreakThenFailure,
    responses_broken_twice: Responses TwoBreaks,
    responses_ended_without_usage: Responses NoUsageSent,
}

#[tokio::test]
async fn an_interrupted_turn_keeps_its_partial_cost_after_recovery() {
    let (seen, _) = run(Api::Chat, Case::InterruptedTool, true).await;
    assert_eq!(seen["reply"]["ok"], true, "{seen}");
    let known = (200, 27, Some(2700));
    assert_partial(&seen["reply"]["usage"], known, "prompt");
    assert_partial(&seen["session"], known, "session");
    assert_eq!(seen["turnCompleted"], json!([seen["reply"]["usage"]]));
}

#[tokio::test]
async fn a_turn_without_a_cut_call_is_the_same_for_every_client() {
    let before = before();
    for case in [
        Case::NoBreak,
        Case::RejectedThenSuccess,
        Case::BackgroundSubagent,
    ] {
        let (chat, responses) =
            tokio::join!(run(Api::Chat, case, true), run(Api::Responses, case, true));
        for (api, (seen, _)) in [(Api::Chat, chat), (Api::Responses, responses)] {
            let name = format!("{api:?} {case:?}");
            assert_eq!(seen.to_string(), before[&name].to_string(), "{name}");
        }
    }
    for api in [Api::Chat, Api::Responses] {
        let subagent = &before[&format!("{api:?} BackgroundSubagent")]["reply"]["usage"];
        assert_eq!(subagent["usageIsIncomplete"], true, "{subagent}");
        assert_eq!(subagent.get("costUsdTicks"), None, "{subagent}");
    }
}

/// A turn that is taken back with its prompt has no usage of its own. Its call stays in the session totals, and the next
/// turn, cancelled before it sent anything, is not marked for it.
#[allow(
    clippy::disallowed_methods,
    reason = "a hook file and a marker in the test's own home, outside session storage"
)]
#[tokio::test]
async fn a_rewound_turn_leaves_its_cut_call_to_the_session_only() {
    let api = Api::Chat;
    let server = mock(api).await;
    let sandbox = TestSandbox::new();
    let cwd = sandbox.workspace().to_owned();
    let home = sandbox.fuigo_home().to_owned();
    // Holds a prompt before its first model request, once `slow` exists
    let (slow, waiting) = (home.join("slow"), home.join("waiting"));
    let command = format!(
        "if [ -e '{}' ]; then touch '{}'; sleep 60; fi",
        slow.display(),
        waiting.display()
    );
    let hook = json!([{"hooks": [{"type": "command", "command": command, "timeout": 100}]}]);
    std::fs::create_dir_all(home.join("hooks")).unwrap();
    std::fs::write(
        home.join("hooks/slow.json"),
        json!({"hooks": {"UserPromptSubmit": hook}}).to_string(),
    )
    .unwrap();
    let unanswered = vec![ScriptedResponse::json(200, json!({}))];
    let mut calls = script(&server, api, unanswered, true);
    let spec = AgentSpawnSpec {
        agent_args: &["--no-leader", "-m", MODEL],
        ..AgentSpawnSpec::default()
    };
    let mut client = Client(RawStdioClient::spawn_with_spec(&server, &cwd, sandbox, &spec).await);
    client.initialize(true).await;
    let session = client.new_session(&cwd).await;

    let rewind = json!({"rewindIfNoOutput": true, "promptId": "first"});
    let reply = client
        .prompt_and_cancel_at("first", &session, calls[0].wait_blocked(), rewind)
        .await;
    assert_eq!(reply_usage(&reply), json!({"ok": true, "usage": null}));
    assert!(client.turns_completed().is_empty(), "not taken back");
    let after_first = client.session_usage(&session).await;
    assert_partial(&after_first, (0, 0, None), "session totals");

    std::fs::write(&slow, "").unwrap();
    let held = async {
        while !waiting.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let reply = client
        .prompt_and_cancel_at("second", &session, held, json!({}))
        .await;
    assert_eq!(reply_usage(&reply), json!({"ok": true, "usage": null}));
    assert_eq!(client.session_usage(&session).await, after_first);
    assert_eq!(client.turns_completed(), [Value::Null]);
    client.0.close().await.expect("agent exit");
}

/// One leader process, one session, two clients attached: each is told in the form it reads, whoever sent the prompt.
#[tokio::test(flavor = "current_thread")]
async fn each_client_of_one_leader_gets_its_own_form() {
    let api = Api::Chat;
    let server = mock(api).await;
    let sandbox = TestSandbox::new();
    let cwd = sandbox.workspace().to_owned();
    let home = sandbox.fuigo_home().to_owned();
    let home = home.to_str().unwrap();
    let socket = format!("{home}/leader.sock");
    let leader = LeaderFixture::start(&server, &cwd, &sandbox)
        .await
        .expect("leader");
    let pid = leader.leader_pid().expect("a leader process");
    let env = [
        ("FUIGO_HOME", home),
        ("FUIGO_LEADER_SOCKET", socket.as_str()),
    ];
    let spec = AgentSpawnSpec {
        agent_args: &["--leader", "-m", MODEL],
        extra_env: &env,
        ..AgentSpawnSpec::default()
    };
    let other = TestSandbox::new();
    let mut old = Client(RawStdioClient::spawn_with_spec(&server, &cwd, sandbox, &spec).await);
    let mut new = Client(RawStdioClient::spawn_with_spec(&server, &cwd, other, &spec).await);
    // The client that reads partial costs initializes last: an agent-wide flag would now be set for both
    old.initialize(false).await;
    new.initialize(true).await;
    let session = old.new_session(&cwd).await;
    let load = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    let loaded = new.call("load", "session/load", load).await;
    assert!(loaded["result"].is_object(), "session/load: {loaded}");

    let first = script(&server, api, vec![api.held()], true);
    let old_reply = old.prompt_and_cancel("prompt", &session).await;
    drop(first);
    let old_session = old.session_usage(&session).await;
    let new_session = new.session_usage(&session).await;
    let known = (100, 7, Some(700));
    let before = before();
    let before = &before["Chat Cancel"];
    assert_eq!(without_times(reply_usage(&old_reply)), before["reply"]);
    assert_eq!(without_times(old_session), before["session"]);
    assert_eq!(
        without_times(json!(old.turns_completed())),
        before["turnCompleted"]
    );
    assert_partial(&new_session, known, "session totals");
    let [turn] = &new.turns_completed()[..] else {
        panic!("one finished turn: {:?}", new.0.transcript());
    };
    assert_partial(turn, known, "turn_completed of the other client's prompt");

    // The other way round
    let answer = server.expect_response_blocked(
        "second turn",
        InferenceRequestMatcher::foreground(api.endpoint()),
        api.held(),
    );
    let new_reply = new.prompt_and_cancel("prompt", &session).await;
    drop(answer);
    assert_partial(&reply_usage(&new_reply)["usage"], known, "own prompt");
    old.session_usage(&session).await;
    let turns = old.turns_completed();
    assert_eq!(turns.len(), 2);
    assert_eq!(without_times(turns[1].clone()), before["turnCompleted"][0]);
    for line in old.0.transcript().iter().chain(new.0.transcript()) {
        assert!(!line.contains("cutCalls"), "{line}");
    }
    assert_eq!(leader.leader_pid(), Some(pid), "still the one leader");

    old.0.close().await.expect("client exit");
    new.0.close().await.expect("client exit");
    leader.close().await.expect("leader exit");
}

/// Headless output has no way to say that a cost is partial: a provider that sends no usage leaves it without a usage
/// object, not with one of zeros.
#[tokio::test]
async fn headless_output_shows_no_usage_for_a_turn_of_cut_calls() {
    for api in [Api::Chat, Api::Responses] {
        let server = mock(api).await;
        let mut events = api.opening();
        if api == Api::Chat {
            events.remove(0);
        }
        events.extend(api.ending(false));
        let answers = script(&server, api, vec![ScriptedResponse::sse(events)], false);
        let sandbox = TestSandbox::new();
        let args = ["-p", "cut-probe", "-m", MODEL, "--output-format", "json"];
        let run = run_headless(&server, &args, sandbox.workspace()).await;
        assert!(answers[0].is_satisfied(), "{}", run.stderr);
        let out: Value = serde_json::from_str(&run.stdout).unwrap();
        assert!(out.to_string().contains(SHOWN), "{out}");
        for key in ["usage", "usage_is_incomplete", "num_turns", "modelUsage"] {
            assert_eq!(out.get(key), None, "{api:?}: {out}");
        }
    }
}
