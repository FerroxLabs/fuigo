//! The state kept per subagent (R-274): bounded, with the counters and the denied call carried over.

use super::*;

fn call(id: &str) -> StreamEvent {
    let mut tc = tool_call_ev();
    tc.tool_call_id = id.into();
    StreamEvent::ToolCall(tc)
}

fn answer(id: &str) -> StreamEvent {
    let mut u = tool_update("completed", json!("x"));
    u.tool_call_id = id.into();
    StreamEvent::ToolCallUpdate(u)
}

/// A subagent that made one web search and one tool call that never ended, then finished.
fn run_child(r: &mut MessagesReducer, child: &str) -> Vec<Value> {
    let mut out = r.subagent_spawned(child, Some("call"), None);
    out.extend(r.subagent_event(child, StreamEvent::ToolCall(web_search_call("w"))));
    out.extend(r.subagent_event(child, StreamEvent::ToolCallUpdate(web_search_done("w"))));
    out.extend(r.subagent_event(child, call(&format!("{child}-call"))));
    if child == "kid-007" {
        r.denied_call(&acp::ToolCallUpdate::new(
            "kid-007-call",
            acp::ToolCallUpdateFields::new(),
        ));
    }
    out.extend(r.subagent_finished(child, true));
    out
}

#[test]
fn hundreds_of_finished_subagents_leave_bounded_state() {
    let mut r = messages(false);
    for i in 0..500 {
        assert!(!run_child(&mut r, &format!("kid-{i:03}")).is_empty());
    }
    assert_eq!(r.subagents.len(), IDLE_SUBAGENTS_KEPT);
    assert_eq!(r.idle_subagents.len(), IDLE_SUBAGENTS_KEPT);
    assert!(
        r.subagents
            .values()
            .all(|s| s.tool_uses.is_empty() && s.last_text.is_empty())
    );
    assert_eq!(r.web_search_requests, 500, "the counters are carried over");
    assert_eq!(r.tool_uses.len(), 1, "only the denied call's input is kept");
    assert_eq!(r.tool_uses["kid-007-call"].1, json!({"command": "ls"}));
}

#[test]
fn subagents_that_are_never_announced_are_bounded_too() {
    let mut r = messages(false);
    for i in 0..200 {
        let child = format!("kid-{i:03}");
        for n in 0..100 {
            r.subagent_event(&child, call(&format!("{child}-{n}")));
            r.subagent_event(&child, answer(&format!("{child}-{n}")));
        }
        let s = &r.subagents[&child];
        assert!(s.tool_uses.is_empty(), "no finished call's input stays");
        assert_eq!(s.held.len(), HELD_FRAMES_MAX);
        assert!(s.loss_reported, "the loss is said on stderr");
    }
    assert_eq!(r.subagents.len(), IDLE_SUBAGENTS_KEPT);
}

/// A running subagent keeps no input of a finished call; a hidden one keeps the ids, which tell what it started.
#[test]
fn a_finished_calls_input_is_dropped_while_the_subagent_runs() {
    let mut r = messages(false);
    r.subagent_spawned("shown", Some("call"), None);
    r.subagent_spawned("hidden", None, None);
    for child in ["shown", "hidden"] {
        let id = format!("{child}-1");
        r.subagent_event(child, call(&id));
        r.subagent_event(child, answer(&id));
    }
    assert!(r.subagents["shown"].tool_uses.is_empty());
    assert!(r.subagents["hidden"].tool_uses["hidden-1"].1.is_null());
    r.subagent_spawned("grandkid", Some("hidden-1"), None);
    assert_eq!(r.subagents["grandkid"].parent_tool_use_id, None);
}

/// A call the closed subagent no longer has open gets no second and no orphan result.
#[test]
fn a_late_result_after_the_finish_is_not_printed() {
    let mut r = messages(false);
    r.subagent_spawned("kid", Some("call"), None);
    r.subagent_event("kid", call("discarded"));
    r.subagent_event(
        "kid",
        StreamEvent::ResponseDiscarded {
            message_id: None,
            stream_start_ms: None,
        },
    );
    r.subagent_event("kid", call("open"));
    r.subagent_finished("kid", false);
    for id in ["discarded", "open"] {
        assert!(r.subagent_event("kid", answer(id)).is_empty());
    }
    assert!(r.subagent_finished("kid", false).is_empty());
}

/// A session that was forgotten and then resumed never repeats a stand-in message id.
#[test]
fn a_resumed_subagent_gets_new_message_ids() {
    let mut r = messages(false);
    let mut ids = std::collections::HashSet::new();
    for round in 0..3 {
        r.subagent_spawned("kid", Some("call"), None);
        r.subagent_event("kid", StreamEvent::AgentMessage("hi".into()));
        let out = r.subagent_finished("kid", true);
        assert!(ids.insert(out[0]["message"]["id"].to_string()), "{out:?}");
        for i in 0..IDLE_SUBAGENTS_KEPT {
            run_child(&mut r, &format!("other-{round}-{i}"));
        }
        assert!(!r.subagents.contains_key("kid"), "forgotten");
    }
}

/// An event after the finish notice still gets the right parent and a message id of its own.
#[test]
fn a_late_event_keeps_its_label() {
    let mut r = messages(false);
    let first = run_child(&mut r, "kid");
    r.subagent_event("kid", StreamEvent::AgentMessage("late".into()));
    let last = r.subagent_finished("kid", true);
    assert_eq!(last[0]["message"]["content"][0]["text"], "late");
    assert_eq!(last[0]["parent_tool_use_id"], "call");
    assert!(
        first
            .iter()
            .all(|l| l["message"]["id"].is_null() || l["message"]["id"] != last[0]["message"]["id"])
    );
}
