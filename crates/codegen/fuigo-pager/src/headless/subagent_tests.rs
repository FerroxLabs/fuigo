//! HEADLESS/PARENT (R-188, R-191): a subagent's output is never part of the main answer. Every test feeds the real message handler.

use super::*;
use serde_json::{Value, json};

const MAIN: &str = "main-session";

#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Run {
    emitter: HeadlessEmitter,
    out: Captured,
    pending: HashSet<BackgroundWork>,
    completed: HashSet<BackgroundWork>,
}

impl Run {
    fn new(format: OutputFormat, partials: bool) -> Self {
        let out = Captured::default();
        let mut emitter = HeadlessEmitter::with_writer(format, false, Box::new(out.clone()));
        emitter.begin_session(SessionContext {
            session_id: MAIN.into(),
            model: Some("main-model".into()),
            cwd: "/repo".into(),
            permission_mode: None,
            mcp_servers: Vec::new(),
            include_partial_messages: partials,
            api_key_auth: true,
            context_window: None,
        });
        Self {
            emitter,
            out,
            pending: HashSet::new(),
            completed: HashSet::new(),
        }
    }

    fn handle(&mut self, msg: fuigo_acp_lib::AcpClientMessage) {
        handle_headless_acp_message(
            msg.boxed(),
            &mut self.emitter,
            Instant::now(),
            &mut false,
            false,
            &mut self.pending,
            &mut self.completed,
        );
    }

    /// A `session/update` of `session`, as it comes off the wire.
    fn update(&mut self, session: &str, update: Value) -> &mut Self {
        let request = serde_json::from_value(json!({"sessionId": session, "update": update}))
            .expect("a session/update");
        let (response_tx, _rx) = tokio::sync::oneshot::channel();
        self.handle(fuigo_acp_lib::AcpClientMessage::SessionNotification(
            fuigo_acp_lib::AcpArgs {
                request,
                response_tx,
            },
        ));
        self
    }

    /// A `fuigo/session/update` of `session`.
    fn ext(&mut self, session: &str, update: Value) -> &mut Self {
        let raw = serde_json::value::to_raw_value(&json!({"sessionId": session, "update": update}))
            .unwrap();
        let (response_tx, _rx) = tokio::sync::oneshot::channel();
        self.handle(fuigo_acp_lib::AcpClientMessage::ExtNotification(
            fuigo_acp_lib::AcpArgs {
                request: acp::ExtNotification::new("fuigo/session/update", raw.into()),
                response_tx,
            },
        ));
        self
    }

    fn text(&mut self, session: &str, text: &str) -> &mut Self {
        self.update(
            session,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
        )
    }

    fn call(&mut self, session: &str, id: &str, title: &str) -> &mut Self {
        self.update(
            session,
            json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": title, "status": "pending", "rawInput": {"of": id}}),
        )
    }

    fn result(&mut self, session: &str, id: &str, output: &str) -> &mut Self {
        self.update(
            session,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": "completed", "rawOutput": output}),
        )
    }

    /// One response is complete; `tokens` is its whole bill.
    fn done(&mut self, session: &str, reason: &str, tokens: u64) -> &mut Self {
        self.ext(
            session,
            json!({"sessionUpdate": "response_completed", "stop_reason": reason,
                   "usage": {"input_tokens": tokens, "output_tokens": 0, "cache_read_input_tokens": 0,
                             "cache_creation_input_tokens": 0, "reasoning_tokens": 0}}),
        )
    }

    fn spawned(&mut self, child: &str, call: Option<&str>) -> &mut Self {
        let mut update = json!({"sessionUpdate": "subagent_spawned", "subagent_id": child, "parent_session_id": MAIN,
            "child_session_id": child, "subagent_type": "explore", "description": "d", "model": "child-model"});
        if let Some(call) = call {
            update["tool_call_id"] = call.into();
        }
        self.ext(MAIN, update)
    }

    fn finished(&mut self, child: &str, status: &str) -> &mut Self {
        self.ext(
            MAIN,
            json!({"sessionUpdate": "subagent_finished", "subagent_id": child, "child_session_id": child,
                   "status": status, "tool_calls": 0, "turns": 1, "duration_ms": 5}),
        )
    }

    fn end(&mut self) -> String {
        self.emitter.on_end("end_turn", MAIN, "req", None);
        self.printed()
    }

    fn printed(&self) -> String {
        String::from_utf8(self.out.0.lock().unwrap().clone()).unwrap()
    }
}

fn lines(out: &str) -> Vec<Value> {
    out.lines()
        .map(|l| serde_json::from_str(l).expect("a JSON line"))
        .collect()
}

/// `(parent_tool_use_id, text)` of every text block in an `assistant` frame.
fn assistant_texts(lines: &[Value]) -> Vec<(Option<String>, String)> {
    lines
        .iter()
        .filter(|l| l["type"] == "assistant")
        .flat_map(|l| {
            let parent = l["parent_tool_use_id"].as_str().map(str::to_owned);
            l["message"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(move |b| Some((parent.clone(), b["text"].as_str()?.to_owned())))
        })
        .collect()
}

fn some(s: &str) -> Option<String> {
    Some(s.to_owned())
}

/// Two children of one response, their deltas interleaved with each other.
fn two_parallel_children(format: OutputFormat, partials: bool, with_ids: bool) -> String {
    let id = |s| with_ids.then_some(s);
    let mut r = Run::new(format, partials);
    r.text(MAIN, "Looking.")
        .done(MAIN, "tool_use", 10)
        .call(MAIN, "call-a", "spawn_subagent")
        .call(MAIN, "call-b", "spawn_subagent")
        .spawned("kid-a", id("call-a"))
        .spawned("kid-b", id("call-b"))
        .text("kid-a", "A1 ")
        .text("kid-b", "B1 ")
        .text("kid-a", "A2")
        .call("kid-b", "b-read", "read_file")
        .result("kid-b", "b-read", "file")
        .text("kid-b", "B2")
        .done("kid-a", "end_turn", 100)
        .done("kid-b", "end_turn", 100)
        .finished("kid-b", "completed")
        .finished("kid-a", "completed")
        .result(MAIN, "call-a", "A1 A2")
        .result(MAIN, "call-b", "B1 B2")
        .text(MAIN, "Answer.")
        .done(MAIN, "end_turn", 10);
    r.end()
}

#[test]
fn parallel_children_are_not_in_the_plain_or_json_answer() {
    for with_ids in [true, false] {
        let plain = two_parallel_children(OutputFormat::Plain, false, with_ids);
        assert_eq!(plain, "Looking.\n\nAnswer.\n");
        let doc: Value =
            serde_json::from_str(&two_parallel_children(OutputFormat::Json, false, with_ids))
                .unwrap();
        assert_eq!(doc["text"], "Looking.\n\nAnswer.");
    }
}

#[test]
fn parallel_children_are_not_in_the_streaming_json_text() {
    for with_ids in [true, false] {
        let out = lines(&two_parallel_children(
            OutputFormat::StreamingJson,
            false,
            with_ids,
        ));
        let text: String = out
            .iter()
            .filter(|l| l["type"] == "text")
            .map(|l| l["data"].as_str().unwrap())
            .collect();
        assert_eq!(text, "Looking.Answer.");
        // A `usage` line closes a main response only
        assert_eq!(out.iter().filter(|l| l["type"] == "usage").count(), 2);
        let field = |l: &Value, k: &str| l.get(k).and_then(Value::as_str).map(str::to_owned);
        let calls: Vec<_> = out
            .iter()
            .filter(|l| l["type"] == "tool_call" || l["type"] == "tool_call_update")
            .map(|l| {
                (
                    l["toolCallId"].as_str().unwrap(),
                    field(l, "subagentSessionId"),
                    field(l, "parentToolCallId"),
                )
            })
            .collect();
        // No tool call of a child is missing, whether the shell named its parent call or not
        let child = (
            "b-read",
            some("kid-b"),
            with_ids.then(|| "call-b".to_owned()),
        );
        let want = [
            ("call-a", None, None),
            ("call-b", None, None),
            child.clone(),
            child,
            ("call-a", None, None),
            ("call-b", None, None),
        ];
        assert_eq!(calls, want);
    }
}

#[test]
fn parallel_children_keep_their_own_messages_frames() {
    for partials in [false, true] {
        let out = lines(&two_parallel_children(
            OutputFormat::StreamingMessagesJson,
            partials,
            true,
        ));
        let mut texts = assistant_texts(&out);
        texts.sort();
        assert_eq!(
            texts,
            [
                (None, "Answer.".into()),
                (None, "Looking.".into()),
                (some("call-a"), "A1 A2".into()),
                (some("call-b"), "B1 ".into()),
                (some("call-b"), "B2".into()),
            ]
        );
        assert_eq!(out[0]["subtype"], "init");
        assert_eq!(out.iter().filter(|l| l["subtype"] == "init").count(), 1);
        assert_eq!(out[0]["model"], "main-model");
        assert_eq!(out.last().unwrap()["result"], "Answer.");
        for frame in out.iter().filter(|l| l["type"] == "assistant") {
            let child = !frame["parent_tool_use_id"].is_null();
            let want = if child { "child-model" } else { "main-model" };
            assert_eq!(frame["message"]["model"], want, "{frame}");
            assert_eq!(frame["session_id"], MAIN);
        }
        // Frames of different messages never share an id
        let ids: Vec<&Value> = out
            .iter()
            .filter(|l| l["type"] == "assistant")
            .map(|l| &l["message"]["id"])
            .collect();
        assert_eq!(
            ids.iter()
                .map(|i| i.to_string())
                .collect::<HashSet<_>>()
                .len(),
            ids.len()
        );
        // The call that started a child is in the stream before anything that names it
        let at = |p: &dyn Fn(&Value) -> bool| out.iter().position(p).unwrap();
        let call = at(&|l| {
            l["type"] == "assistant"
                && l["message"]["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|b| b["id"] == "call-a")
        });
        assert!(call < at(&|l| l["parent_tool_use_id"] == "call-a"));
    }
}

/// Partial events are the main conversation's: they rebuild its text, and none is a child's.
#[test]
fn children_have_no_partial_events() {
    let out = lines(&two_parallel_children(
        OutputFormat::StreamingMessagesJson,
        true,
        true,
    ));
    let mut text = String::new();
    for l in out.iter().filter(|l| l["type"] == "stream_event") {
        assert!(l["parent_tool_use_id"].is_null(), "{l}");
        text.push_str(l["event"]["delta"]["text"].as_str().unwrap_or_default());
    }
    assert_eq!(text, "Looking.Answer.");
}

/// A child's output that overtakes its spawn notice, as a leader that buffers the parent's notices can send it.
#[test]
fn text_before_the_spawn_notice_gets_the_right_parent() {
    for partials in [false, true] {
        for spawned_after in 1..5 {
            let mut r = Run::new(OutputFormat::StreamingMessagesJson, partials);
            r.call(MAIN, "call-1", "spawn_subagent");
            for step in 0..5 {
                if step == spawned_after {
                    r.spawned("kid", Some("call-1"));
                }
                match step {
                    0 => r.text("kid", "one "),
                    1 => r.text("kid", "two"),
                    2 => r.call("kid", "kid-read", "read_file"),
                    3 => r.result("kid", "kid-read", "file"),
                    _ => r.text("kid", "three"),
                };
            }
            r.finished("kid", "completed")
                .result(MAIN, "call-1", "three")
                .text(MAIN, "Answer.");
            let out = lines(&r.end());
            assert_eq!(
                assistant_texts(&out),
                [
                    (some("call-1"), "one two".into()),
                    (some("call-1"), "three".into()),
                    (None, "Answer.".into()),
                ],
                "spawn notice after {spawned_after} events"
            );
            assert!(
                out.iter()
                    .filter(|l| l["type"] == "stream_event")
                    .all(|l| l["parent_tool_use_id"].is_null())
            );
            assert_eq!(out[0]["subtype"], "init");
        }
    }
}

/// A child's resent request: only the resend is printed, and no notice a reader could take for the main agent's.
#[test]
fn a_child_retry_prints_no_notice_and_no_dead_text() {
    let mut r = Run::new(OutputFormat::StreamingMessagesJson, true);
    r.call(MAIN, "call-1", "spawn_subagent")
        .spawned("kid", Some("call-1"))
        .text("kid", "dead attempt")
        .ext(
            "kid",
            json!({"sessionUpdate": "retry_state", "type": "retrying", "attempt": 1, "max_retries": 3,
                   "reason": "x", "discardEmitted": true}),
        )
        .text("kid", "resend")
        .finished("kid", "completed")
        .result(MAIN, "call-1", "resend")
        .text(MAIN, "Answer.");
    let printed = r.end();
    assert!(!printed.contains("response_discarded"), "{printed}");
    assert_eq!(
        assistant_texts(&lines(&printed)),
        [(some("call-1"), "resend".into()), (None, "Answer.".into())]
    );
}

/// A workflow agent is not in the Messages stream, so neither is what it starts; `streaming-json` logs the calls of both.
#[test]
fn what_a_hidden_agent_starts_is_hidden_too() {
    let run = |format| {
        let mut r = Run::new(format, false);
        r.spawned("agent", None)
            .call("agent", "call-n", "spawn_subagent")
            .spawned("grandkid", Some("call-n"))
            .call("grandkid", "deep-call", "bash")
            .spawned("great-grandkid", Some("deep-call"))
            .text("great-grandkid", "deepest")
            .finished("great-grandkid", "completed")
            .finished("grandkid", "completed")
            .finished("agent", "completed")
            .text(MAIN, "Answer.");
        lines(&r.end())
    };
    let out = run(OutputFormat::StreamingMessagesJson);
    assert_eq!(assistant_texts(&out), [(None, "Answer.".into())]);
    assert!(out.iter().all(|l| l["parent_tool_use_id"].is_null()));

    let logged: Vec<(String, Option<String>)> = run(OutputFormat::StreamingJson)
        .iter()
        .filter(|l| l["type"] == "tool_call")
        .map(|l| {
            (
                l["subagentSessionId"].as_str().unwrap().to_owned(),
                l["parentToolCallId"].as_str().map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(
        logged,
        [("agent".into(), None), ("grandkid".into(), some("call-n"))]
    );
}

/// An older leader sends no `tool_call_id`: the child cannot be named, so its frames are left out, not shown as the main agent's.
#[test]
fn a_child_without_the_new_field_is_left_out_of_the_messages_stream() {
    for partials in [false, true] {
        let out = lines(&two_parallel_children(
            OutputFormat::StreamingMessagesJson,
            partials,
            false,
        ));
        assert_eq!(
            assistant_texts(&out),
            [(None, "Looking.".into()), (None, "Answer.".into())]
        );
        assert!(out.iter().all(|l| !l.to_string().contains("b-read")));
        assert_eq!(out.last().unwrap()["result"], "Answer.");
    }
}

#[test]
fn a_nested_child_names_the_call_of_the_child_that_started_it() {
    let run = |format| {
        let mut r = Run::new(format, false);
        r.call(MAIN, "call-1", "spawn_subagent")
            .spawned("kid", Some("call-1"))
            .text("kid", "kid asks")
            .call("kid", "call-2", "spawn_subagent")
            .spawned("grandkid", Some("call-2"))
            .text("grandkid", "deep")
            .finished("grandkid", "completed")
            .result("kid", "call-2", "deep")
            .text("kid", "kid ends")
            .finished("kid", "completed")
            .result(MAIN, "call-1", "kid ends")
            .text(MAIN, "Answer.");
        r.end()
    };
    let out = lines(&run(OutputFormat::StreamingMessagesJson));
    assert_eq!(
        assistant_texts(&out),
        [
            (some("call-1"), "kid asks".into()),
            (some("call-2"), "deep".into()),
            (some("call-1"), "kid ends".into()),
            (None, "Answer.".into()),
        ]
    );
    let doc: Value = serde_json::from_str(&run(OutputFormat::Json)).unwrap();
    assert_eq!(doc["text"], "Answer.");
}

/// A child that is cancelled, or still runs when the main turn ends, has its open message closed before `result`.
#[test]
fn an_unfinished_child_is_closed_before_the_result() {
    for status in [Some("cancelled"), Some("failed"), None] {
        let mut r = Run::new(OutputFormat::StreamingMessagesJson, true);
        r.call(MAIN, "call-1", "spawn_subagent")
            .spawned("kid", Some("call-1"))
            .text("kid", "half an ans");
        if let Some(status) = status {
            r.finished("kid", status);
        }
        r.result(MAIN, "call-1", "started").text(MAIN, "Answer.");
        let out = lines(&r.end());
        let kid = out
            .iter()
            .find(|l| l["type"] == "assistant" && l["parent_tool_use_id"] == "call-1")
            .expect("the child's frame");
        assert_eq!(kid["message"]["content"][0]["text"], "half an ans");
        assert_eq!(kid["message"]["stop_reason"], Value::Null);
        assert_eq!(out.last().unwrap()["type"], "result");
        assert_eq!(out.last().unwrap()["result"], "Answer.");

        // Nothing follows the terminal line
        let before = r.printed();
        r.text("kid", "late").finished("kid", "completed");
        assert_eq!(r.printed(), before);
    }
}

/// A child's resent request cuts the child's own text, never the main agent's.
#[test]
fn a_child_retry_leaves_the_main_text_alone() {
    for format in [OutputFormat::Plain, OutputFormat::Json] {
        let mut r = Run::new(format, false);
        r.text(MAIN, "Main text.");
        r.spawned("kid", Some("call-1")).ext(
            "kid",
            json!({"sessionUpdate": "retry_state", "type": "retrying", "attempt": 1, "max_retries": 3,
                   "reason": "x", "discardEmitted": true}),
        );
        assert!(r.end().contains("Main text."));
    }
}

/// A child's bill counts, its model rounds do not (`num_turns` is the main agent's).
#[test]
fn a_failed_run_bills_the_child_and_counts_only_main_turns() {
    let mut r = Run::new(OutputFormat::Json, false);
    r.done(MAIN, "tool_use", 10)
        .spawned("kid", Some("call-1"))
        .text("kid", "child text")
        .done("kid", "end_turn", 100)
        .done("kid", "end_turn", 100);
    r.emitter.on_error("stream failed", None);
    let doc: Value = serde_json::from_str(&r.printed()).unwrap();
    assert_eq!(doc["num_turns"], 1);
    assert_eq!(doc["usage"]["input_tokens"], 210);
    assert_eq!(doc.get("text"), None, "{doc}");
}

/// After the prompt returned, a child's finished turn does not end the wait for the main agent's follow-up turn.
#[test]
fn a_childs_turn_end_is_not_the_follow_up_turns_end() {
    let mut r = Run::new(OutputFormat::Json, false);
    r.emitter.residual.prompt_returned();
    r.spawned("kid-a", Some("a"))
        .spawned("kid-b", Some("b"))
        .finished("kid-a", "completed")
        .text(MAIN, "Follow-up")
        .ext("kid-b", json!({"sessionUpdate": "turn_completed"}));
    assert!(r.emitter.residual.is_waiting(Instant::now()));
    r.ext(MAIN, json!({"sessionUpdate": "turn_completed"}));
    assert!(!r.emitter.residual.is_waiting(Instant::now()));
}

/// The denial record still repeats the input of the tool call a child made, when the child finishes after the denial and
/// when it finished before.
#[test]
fn a_childs_denied_call_keeps_its_input() {
    for finished_first in [false, true] {
        let mut r = Run::new(OutputFormat::StreamingMessagesJson, false);
        r.call(MAIN, "call-1", "spawn_subagent")
            .spawned("kid", Some("call-1"))
            .call("kid", "kid-write", "write");
        if finished_first {
            r.finished("kid", "cancelled");
        }
        let request = serde_json::from_value(json!({
            "sessionId": "kid",
            "toolCall": {"toolCallId": "kid-write", "title": "write", "rawInput": {"of": "kid-write"}},
            "options": [],
        }))
        .unwrap();
        let (response_tx, _rx) = tokio::sync::oneshot::channel();
        r.handle(fuigo_acp_lib::AcpClientMessage::RequestPermission(
            fuigo_acp_lib::AcpArgs {
                request,
                response_tx,
            },
        ));
        r.finished("kid", "completed");
        for i in 0..100 {
            let child = format!("other-{i}");
            r.spawned(&child, Some("call-1"))
                .finished(&child, "completed");
        }
        let out = lines(&r.end());
        assert_eq!(
            out.last().unwrap()["permission_denials"],
            json!([{"tool_name": "write", "tool_use_id": "kid-write", "tool_input": {"of": "kid-write"}}])
        );
    }
}
