//! The last call of an answer the provider cut never runs, even when its arguments parse: they may be half of what the
//! model meant to send. The calls before it run, the model is told, and the turn goes on.
//!
//! Against the REAL binary over stdio.
#![cfg(unix)]

use std::time::Duration;

use fuigo_test_support::scripted::ScriptedBody;
use fuigo_test_support::{
    AgentSpawnSpec, InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer,
    MockModelEntry, RawStdioClient, ScriptedResponse, SseEvent, TestSandbox, sse,
};
use serde_json::{Value, json};

const RPC: Duration = Duration::from_secs(180);
const NOT_RUN: &str = "It was not run and nothing was changed";

#[derive(Clone, Copy, PartialEq)]
enum Api {
    Chat,
    Responses,
    Messages,
}

impl Api {
    fn endpoint(self) -> InferenceEndpoint {
        match self {
            Api::Chat => InferenceEndpoint::ChatCompletions,
            Api::Responses => InferenceEndpoint::Responses,
            Api::Messages => InferenceEndpoint::Messages,
        }
    }

    fn backend(self) -> &'static str {
        match self {
            Api::Chat => "chat_completions",
            Api::Responses => "responses",
            Api::Messages => "messages",
        }
    }

    /// An answer of `calls` (id, tool, arguments) that ends with the provider's word for `end`.
    fn calls(self, model: &str, calls: &[(&str, &str, String)], end: &str) -> ScriptedResponse {
        self.calls_after("", model, calls, end)
    }

    /// `text` is for Messages only.
    fn calls_after(
        self,
        text: &str,
        model: &str,
        calls: &[(&str, &str, String)],
        end: &str,
    ) -> ScriptedResponse {
        let events: Vec<Value> = match self {
            Api::Chat => {
                let chunk = |delta: Value, finish: Value| {
                    json!({"id": "c", "object": "chat.completion.chunk", "created": 1, "model": model,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                };
                let calls: Vec<Value> = calls
                    .iter()
                    .enumerate()
                    .map(|(n, (id, name, arguments))| json!({"index": n, "id": id, "type": "function", "function": {"name": name, "arguments": arguments}}))
                    .collect();
                vec![
                    chunk(
                        json!({"role": "assistant", "tool_calls": calls}),
                        Value::Null,
                    ),
                    chunk(json!({}), json!(end)),
                ]
            }
            Api::Responses => {
                let output: Vec<Value> = calls
                    .iter()
                    .map(|(id, name, arguments)| if *name == "apply_patch" {
                        json!({"type": "custom_tool_call", "id": format!("ctc_{id}"), "call_id": id, "name": name, "input": arguments})
                    } else {
                        json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id, "name": name, "arguments": arguments, "status": "completed"})
                    })
                    .collect();
                vec![
                    json!({"type": "response.incomplete", "sequence_number": 1, "response": {"id": "r", "object": "response", "created_at": 1,
                    "model": model, "status": "incomplete", "incomplete_details": {"reason": end}, "output": output}}),
                ]
            }
            Api::Messages => {
                let mut events = vec![
                    json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "content": [],
                    "model": model, "stop_reason": null, "usage": {"input_tokens": 10, "output_tokens": 0}}}),
                ];
                if !text.is_empty() {
                    events.extend([
                        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
                        json!({"type": "content_block_stop", "index": 0}),
                    ]);
                }
                for (n, (id, name, arguments)) in calls.iter().enumerate() {
                    events.extend([
                        json!({"type": "content_block_start", "index": n, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
                        json!({"type": "content_block_delta", "index": n, "delta": {"type": "input_json_delta", "partial_json": arguments}}),
                        json!({"type": "content_block_stop", "index": n}),
                    ]);
                }
                events.push(json!({"type": "message_delta", "delta": {"stop_reason": end}, "usage": {"output_tokens": 5}}));
                events.push(json!({"type": "message_stop"}));
                events
            }
        };
        ScriptedResponse::sse(
            events
                .into_iter()
                .map(|e| match e["type"].as_str() {
                    Some(name) if self == Api::Messages => {
                        SseEvent::with_event(name, e.to_string())
                    }
                    _ => SseEvent::data(e.to_string()),
                })
                .collect(),
        )
    }

    fn done(self, model: &str) -> ScriptedResponse {
        ScriptedResponse::sse(match self {
            Api::Chat => sse::chat_completion_script_exact("Done.", model),
            Api::Responses => sse::responses_api_script_exact("Done.", model),
            Api::Messages => {
                return self.calls_after("Done.", model, &[], "end_turn");
            }
        })
    }
}

fn write(path: &str) -> String {
    json!({"file_path": path, "old_string": "", "new_string": "half"}).to_string()
}

struct Seen {
    ok: bool,
    files: Vec<String>,
    /// Model requests of the turn that carried the "not run" answer
    told: usize,
    /// Failed tool calls the client was shown with that text
    shown: usize,
    /// Those that name `half.txt`
    named: usize,
    /// The prompt error carries the marker too
    marked_error: bool,
    /// What is in `whole.txt`
    whole: Option<String>,
}

async fn run(api: Api, model: &str, mut answers: Vec<ScriptedResponse>) -> Seen {
    let server = MockInferenceServer::start_with_models(vec![
        MockModelEntry::new(model).with_api_backend(api.backend()),
    ])
    .await
    .unwrap();
    answers.push(api.done(model));
    let script: Vec<_> = answers
        .into_iter()
        .enumerate()
        .map(|(n, a)| {
            server.expect_response(
                format!("answer {n}"),
                InferenceRequestMatcher::foreground(api.endpoint()),
                a,
            )
        })
        .collect();
    let sandbox = TestSandbox::new();
    let cwd = sandbox.workspace().to_owned();
    let mut client = RawStdioClient::spawn_with_spec(
        &server,
        &cwd,
        sandbox,
        &AgentSpawnSpec {
            agent_args: &["--no-leader", "-m", model],
            ..AgentSpawnSpec::default()
        },
    )
    .await;
    let init = json!({"protocolVersion": 1, "clientCapabilities": {}});
    client
        .request("init", "initialize", init, RPC, |_| None)
        .await;
    let new = json!({"cwd": cwd, "mcpServers": [], "_meta": {"yoloMode": true}});
    let new = client
        .request("new", "session/new", new, RPC, |_| None)
        .await;
    let prompt = json!({"sessionId": new["result"]["sessionId"], "prompt": [{"type": "text", "text": "write"}]});
    let reply = client
        .request("prompt", "session/prompt", prompt, RPC, |_| None)
        .await;
    let shown = client
        .transcript()
        .iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|m| m["params"]["update"].clone())
        .filter(|u| u["_meta"]["fuigo/notRun"] == "answer_cut")
        .inspect(|u| {
            assert_eq!(u["sessionUpdate"], "tool_call_update", "{u}");
            assert_eq!(u["status"], "failed", "{u}");
            assert!(u["content"].to_string().contains(NOT_RUN), "{u}");
        })
        .collect::<Vec<_>>();
    let named = shown
        .iter()
        .filter(|u| u["locations"][0]["path"] == json!(cwd.join("half.txt")))
        .count();
    client.close().await.expect("agent exit");
    let told = server
        .request_bodies()
        .iter()
        .filter(|b| b.to_string().contains(NOT_RUN))
        .count();
    let files = ["whole.txt", "half.txt"]
        .into_iter()
        .filter(|f| cwd.join(f).exists())
        .map(str::to_owned)
        .collect();
    drop(script);
    Seen {
        ok: reply["result"].is_object(),
        files,
        told,
        shown: shown.len(),
        named,
        marked_error: reply["error"]["data"]["fuigo/notRun"] == "answer_cut",
        whole: std::fs::read_to_string(cwd.join("whole.txt")).ok(),
    }
}

async fn check(api: Api, end: &str) {
    let model = "cut-model";
    let half = write("half.txt");
    // Parses, and does not
    for last in [half.as_str(), &half[..half.len() - 3]] {
        let calls = [
            ("one", "search_replace", write("whole.txt")),
            ("two", "search_replace", last.to_owned()),
        ];
        let seen = run(api, model, vec![api.calls(model, &calls, end)]).await;
        assert!(seen.ok, "{end}: the turn goes on");
        assert_eq!(seen.files, ["whole.txt"], "{end}");
        assert_eq!(seen.told, 1, "{end}: the model is told");
        assert_eq!(
            (seen.shown, seen.named),
            (1, 1),
            "{end}: the person is shown"
        );
        assert!(!seen.marked_error);
    }
}

#[tokio::test]
async fn chat_length() {
    check(Api::Chat, "length").await;
}

#[tokio::test]
async fn chat_content_filter() {
    check(Api::Chat, "content_filter").await;
}

#[tokio::test]
async fn responses_length() {
    check(Api::Responses, "max_output_tokens").await;
}

#[tokio::test]
async fn messages_length() {
    check(Api::Messages, "max_tokens").await;
}

#[tokio::test]
async fn interrupted_edits_keep_the_first_write() {
    let model = "test-model";
    let calls = [
        ("one", "search_replace", write("whole.txt")),
        ("two", "search_replace", write("half.txt")),
    ];
    for (api, end) in [(Api::Chat, "tool_calls"), (Api::Messages, "tool_use")] {
        let mut answer = api.calls(model, &calls, end);
        let ScriptedBody::Sse(events) = &mut answer.body else {
            unreachable!()
        };
        events.pop();
        if api == Api::Chat {
            events.push(SseEvent::data("[DONE]"));
        }
        let seen = run(api, model, vec![answer]).await;
        assert!(seen.ok);
        assert_eq!(seen.whole.as_deref(), Some("half"));
        assert!(!seen.files.iter().any(|file| file == "half.txt"));
        assert!(seen.told > 0 && seen.named > 0);
    }
}

/// A patch is raw text, so nothing in it can show that it was cut.
#[tokio::test]
async fn responses_length_in_a_raw_text_patch() {
    let model = "gpt-5.6-cut";
    let patch =
        |file: &str| format!("*** Begin Patch\n*** Add File: {file}\n+half\n*** End Patch\n");
    let calls = [
        ("one", "apply_patch", patch("whole.txt")),
        ("two", "apply_patch", patch("half.txt")),
    ];
    let answer = Api::Responses.calls(model, &calls, "max_output_tokens");
    let seen = run(Api::Responses, model, vec![answer]).await;
    assert!(seen.ok);
    assert_eq!(seen.files, ["whole.txt"]);
    assert_eq!((seen.told, seen.shown), (1, 1));
}

/// Cut, then written in two parts: the file ends up whole.
#[tokio::test]
async fn a_file_written_in_parts_after_a_cut_is_whole() {
    let model = "cut-model";
    let part = |old: &str, new: &str| {
        json!({"file_path": "whole.txt", "old_string": old, "new_string": new}).to_string()
    };
    let call = |id: &'static str, arguments: String| [(id, "search_replace", arguments)];
    let answers = vec![
        Api::Chat.calls(model, &call("cut", part("", "first")), "length"),
        Api::Chat.calls(model, &call("one", part("", "first <more>")), "tool_calls"),
        Api::Chat.calls(model, &call("two", part("<more>", "second")), "tool_calls"),
    ];
    let seen = run(Api::Chat, model, answers).await;
    assert!(seen.ok);
    assert_eq!(seen.whole.as_deref(), Some("first second"));
}

/// A model that is cut again and again ends the turn with an error instead of looping.
#[tokio::test]
async fn answers_cut_again_and_again_end_the_turn() {
    let model = "cut-model";
    let calls = [("one", "search_replace", write("half.txt"))];
    let answers = (0..6)
        .map(|_| Api::Chat.calls(model, &calls, "length"))
        .collect();
    let seen = run(Api::Chat, model, answers).await;
    assert!(!seen.ok);
    assert!(seen.files.is_empty());
    assert_eq!((seen.told, seen.shown), (5, 5));
    assert!(seen.marked_error);
}
