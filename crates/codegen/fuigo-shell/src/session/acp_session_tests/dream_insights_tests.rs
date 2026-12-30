//! What a session records for the dream to learn from, and what a dream does with the insights it gets back.

use super::support::*;
use super::*;
use crate::session::memory::MemoryStorage;
use fuigo_workspace::permission::{PermissionEvent, always_allow_rule};
use tokio::sync::mpsc;

/// A session named `id` with memory in `tmp`, whose model calls go to `base_url`.
async fn session(tmp: &tempfile::TempDir, id: &str, base_url: String) -> SessionActor {
    let (gateway_tx, gateway_rx) = mpsc::unbounded_channel();
    let (persistence_tx, persistence_rx) = mpsc::unbounded_channel();
    // Kept open for the test's life; nothing here waits on them.
    std::mem::forget((gateway_rx, persistence_rx));
    let mut actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
    actor.session_info.id = acp::SessionId::new(id.to_owned());
    let mut config = actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .expect("sampling config");
    config.base_url = base_url;
    config.api_backend = fuigo_sampling_types::ApiBackend::ChatCompletions;
    actor.chat_state_handle.update_sampling_config(config);
    let global = tmp.path().join("memory");
    let storage = MemoryStorage::with_paths(global.clone(), global.join("ws"));
    storage.ensure_initialized().unwrap();
    actor.memory.storage = std::cell::RefCell::new(Some(storage));
    actor.memory.dream_config.insights = true;
    actor
}

/// The manager's event for a prompt the user saw, or for a call approved without one.
fn event(user_prompted: bool, outcome: &str) -> PermissionEvent {
    serde_json::from_value(serde_json::json!({
        "tool_id": "t", "tool_name": "bash", "access_kind": "bash", "yolo_mode": false,
        "auto_approved": !user_prompted, "user_prompted": user_prompted, "decision": "allow",
        "prompt_outcome": outcome, "timestamp": "2026-12-01T00:00:00Z",
    }))
    .expect("a permission event")
}

fn bash(command: &str) -> AccessKind {
    AccessKind::Bash(command.to_owned())
}

fn sidecar(actor: &SessionActor) -> Option<serde_json::Value> {
    let suffix = MemoryStorage::session_suffix(&actor.session_info.id.0);
    let dir = actor.memory.storage().unwrap().sessions_dir();
    let text = std::fs::read_to_string(dir.join(format!("{suffix}.signals.json"))).ok()?;
    Some(serde_json::from_str(&text).unwrap())
}

#[test]
fn a_prompt_is_counted_by_the_rule_its_always_allow_option_stands_for() {
    let rule = |command: &str| always_allow_rule(&bash(command));
    assert_eq!(
        rule("cargo test -p fuigo-memory").as_deref(),
        Some("Bash(cargo test -p:*)")
    );
    // A grant for exactly this text has no rule: a rule would match every longer command too.
    for pinned in [
        "rm -rf build",
        "git push origin main",
        "python3 x.py",
        "sudo make",
    ] {
        assert_eq!(rule(pinned), None, "{pinned}");
    }
    assert_eq!(rule("make *"), None, "a glob would widen the rule");
    assert_eq!(rule("cargo test && rm -rf build"), None);
    let mcp = AccessKind::MCPTool {
        name: "github__get_issue".into(),
        input: Default::default(),
    };
    assert_eq!(
        always_allow_rule(&mcp).as_deref(),
        Some("mcp__github__get_issue")
    );
    let web = AccessKind::WebFetch("https://docs.example.com/a?b=c".into());
    assert_eq!(
        always_allow_rule(&web).as_deref(),
        Some("WebFetch(domain:docs.example.com)")
    );
    assert_eq!(always_allow_rule(&AccessKind::Edit("a.rs".into())), None);
}

/// A routine session writes no log, but its signals are saved. The counts come from the session's own signals, only
/// prompts the user answered count, and the synced signals never hold a rule.
#[tokio::test(flavor = "current_thread")]
async fn session_signals_are_saved_when_flush_finds_nothing_to_store() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = fuigo_test_support::MockInferenceServer::start()
                .await
                .unwrap();
            server.set_response("NO_REPLY");
            let tmp = tempfile::TempDir::new().unwrap();
            let actor = session(&tmp, "routine", server.url()).await;
            let test = bash("cargo test -p a");
            let yes = event(true, "allow_once");
            let reject = Decision::Reject("no".into());
            actor.count_permission_prompt(Some(&yes), &Decision::Allow, &test);
            actor.count_permission_prompt(Some(&yes), &Decision::Allow, &bash("cargo test -p b"));
            actor.count_permission_prompt(Some(&event(true, "reject_once")), &reject, &test);
            // None of these is an answer.
            actor.count_permission_prompt(Some(&event(false, "x")), &Decision::Allow, &test);
            actor.count_permission_prompt(Some(&event(true, "error")), &reject, &test);
            actor.count_permission_prompt(Some(&yes), &Decision::Cancelled, &test);
            actor.count_permission_prompt(None, &Decision::Allow, &test);
            actor.signals_handle().record_cancellation();
            actor.signals_handle().record_tool_failure("bash");
            actor.signals_handle().record_tool_failure("bash");
            let synced = actor.signals_handle().snapshot().await.unwrap();
            let synced = serde_json::to_string(&synced).unwrap();
            assert!(!synced.contains("cargo test"), "{synced}");

            assert!(actor.run_memory_flush("interval", None).await);
            assert!(server.request_count() > 0, "the flush asked the model");
            let expected = |allowed: u64| {
                serde_json::json!({"prompts": {"Bash(cargo test -p:*)": [allowed, 1]},
                                   "cancels": 1, "tool_errors": 2})
            };
            assert_eq!(sidecar(&actor), Some(expected(2)));
            let dir = actor.memory.storage().unwrap().sessions_dir();
            assert!(
                std::fs::read_dir(dir)
                    .unwrap()
                    .flatten()
                    .all(|e| e.path().extension().is_none_or(|x| x != "md")),
                "no log was written"
            );

            // The next save adds to it: no prompt is counted twice.
            assert!(actor.run_memory_flush("interval", None).await);
            assert_eq!(sidecar(&actor), Some(expected(2)));
            actor.count_permission_prompt(Some(&yes), &Decision::Allow, &test);
            let timer = fuigo_telemetry::session_end::SessionEndTimer::new_shared();
            actor.run_session_end_memory_pipeline("test", &timer).await;
            assert_eq!(sidecar(&actor), Some(expected(3)));
        })
        .await;
}

const MARKER: &str = crate::session::memory::dream_insights::INSIGHTS_MARKER;
const RULE: &str = "Bash(cargo test:*)";
// The other two forms a counted prompt can have.
const MCP: &str = "mcp__github__get_issue";
const WEB: &str = "WebFetch(domain:docs.example.com)";

/// One finished session's log and signals in `actor`'s memory folder. Returns the log's stem.
fn finished_session(actor: &SessionActor) -> String {
    use crate::session::memory::dream_insights::{PromptCount, Signals, write_signals};
    let storage = actor.memory.storage().unwrap();
    let path = storage
        .write_daily_log("2026-12-01", "interval", "finished", "Fact one", false)
        .unwrap();
    let seven = PromptCount {
        allowed: 7,
        denied: 0,
    };
    let signals = Signals {
        prompts: std::collections::BTreeMap::from([RULE, MCP, WEB].map(|r| (r.to_owned(), seven))),
        ..Default::default()
    };
    write_signals(&storage, "finished", &signals).unwrap();
    path.file_stem().unwrap().to_str().unwrap().to_owned()
}

fn suggestions(stem: &str) -> String {
    let permission = |rule: &str, action: &str| {
        serde_json::json!({"kind": "permission", "text": "t", "why": "w", "rule": rule,
                           "action": action, "sessions": [stem]})
    };
    serde_json::json!({
        "report": "## Friction\n\nTests ask every time.",
        "suggestions": [
            permission(RULE, "allow"),
            permission(MCP, "allow"),
            permission(WEB, "allow"),
            permission("Bash(npm test:*)", "allow"),
            permission("EnterWorktree(x)", "deny"),
            permission("rm -rf", "deny"),
            permission("Bash(*)", "ask"),
        ]
    })
    .to_string()
}

fn stored_rules(actor: &SessionActor) -> Vec<(String, bool)> {
    let queue =
        crate::session::memory::dream_insights::load_queue(&actor.memory.storage().unwrap())
            .unwrap();
    queue["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let payload = &item["payload"];
            let rule = payload["rule"].as_str().unwrap().to_owned();
            (rule, payload["broad"].as_bool().unwrap())
        })
        .collect()
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn dream_skips_linked_memory_before_contacting_the_model() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = fuigo_test_support::MockInferenceServer::start()
                .await
                .unwrap();
            server.set_response("## New memory");
            let tmp = tempfile::TempDir::new().unwrap();
            let actor = session(&tmp, "dreamer", server.url()).await;
            finished_session(&actor);
            let path = actor.memory.storage().unwrap().workspace_memory_file();
            let outside = tmp.path().join("notes.md");
            std::fs::rename(&path, &outside).unwrap();
            std::fs::write(&outside, "## Private notes").unwrap();
            std::os::unix::fs::symlink(&outside, &path).unwrap();
            let result = actor.run_dream_slash_command().await;
            assert!(result.starts_with("skipped: existing memory"), "{result}");
            assert!(server.request_bodies().is_empty());
            assert_eq!(std::fs::read_to_string(path).unwrap(), "## Private notes");
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn dream_names_an_unrecognized_report_and_keeps_it() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = fuigo_test_support::MockInferenceServer::start()
                .await
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let actor = session(&tmp, "dreamer", server.url()).await;
            let stem = finished_session(&actor);
            let path = crate::session::memory::dream_insights::report_file(
                &actor.memory.storage().unwrap(),
            );
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "My notes").unwrap();
            server.set_response(format!("NO_REPLY\n{MARKER}\n{}", suggestions(&stem)));
            let result = actor.run_dream_slash_command().await;
            assert!(result.contains(".insights/report.md"), "{result}");
            assert_eq!(std::fs::read_to_string(path).unwrap(), "My notes");
        })
        .await;
}

/// A failed dream comes back with the same sessions, so its insights are not saved; the retry saves them once.
#[tokio::test(flavor = "current_thread")]
async fn failed_dream_saves_no_insights() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = fuigo_test_support::MockInferenceServer::start()
                .await
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let actor = session(&tmp, "dreamer", server.url()).await;
            let storage = actor.memory.storage().unwrap();
            let stem = finished_session(&actor);
            let insights = suggestions(&stem);

            server.set_response(format!("No heading, so no memory.\n{MARKER}\n{insights}"));
            let result = actor.run_dream_slash_command().await;
            assert!(result.starts_with("failed:"), "{result}");
            assert!(!storage.workspace_dir().join(".insights").exists());

            server.set_response(format!("## Facts\n\nFact one\n\n{MARKER}\n{insights}"));
            let result = actor.run_dream_slash_command().await;
            assert!(result.starts_with("written"), "{result}");
            let memory = std::fs::read_to_string(storage.workspace_memory_file()).unwrap();
            assert_eq!(memory, "## Facts\n\nFact one");
            // Kept: the rules the user really allowed, and a restriction. The real rule parser rejects the rest.
            assert_eq!(
                stored_rules(&actor),
                [(RULE, false), (MCP, false), (WEB, false), ("Bash(*)", true)]
                    .map(|(rule, broad)| (rule.to_owned(), broad))
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn insights_never_change_the_dreams_own_result() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = fuigo_test_support::MockInferenceServer::start()
                .await
                .unwrap();
            for (reply, expected, saved) in [
                ("## Facts\n\nFact one".to_owned(), "written", false),
                (
                    format!("## Facts\n\nFact one\n{MARKER}\nnot json"),
                    "written",
                    false,
                ),
                (
                    format!("NO_REPLY\n{MARKER}\nSUGGESTIONS"),
                    "nothing to consolidate",
                    true,
                ),
            ] {
                let tmp = tempfile::TempDir::new().unwrap();
                let actor = session(&tmp, "dreamer", server.url()).await;
                let stem = finished_session(&actor);
                server.set_response(reply.replace("SUGGESTIONS", &suggestions(&stem)));
                let result = actor.run_dream_slash_command().await;
                assert!(result.starts_with(expected), "{reply}: {result}");
                assert_eq!(!stored_rules(&actor).is_empty(), saved, "{reply}");
                // The sources are recorded, so nothing is left to do.
                assert!(
                    actor
                        .run_dream_slash_command()
                        .await
                        .starts_with("skipped: no session logs")
                );
            }
        })
        .await;
}

/// With insights off the request is the one Dream always sent, byte for byte, and nothing is counted or stored.
#[tokio::test(flavor = "current_thread")]
async fn insights_off_sends_byte_identical_request() {
    use crate::session::memory::dream::DREAM_SYSTEM_PROMPT;
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = fuigo_test_support::MockInferenceServer::start()
                .await
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let mut actor = session(&tmp, "dreamer", server.url()).await;
            actor.memory.dream_config.insights = false;
            let storage = actor.memory.storage().unwrap();
            let stem = finished_session(&actor);
            let log = storage.sessions_dir().join(format!("{stem}.md"));
            std::fs::write(&log, format!("Fact one {MARKER}")).unwrap();
            let insights = suggestions(&stem);
            server.set_response(format!("## Facts\n\nFact one\n{MARKER}\n{insights}"));

            actor.count_permission_prompt(
                Some(&event(true, "allow_once")),
                &Decision::Allow,
                &bash("cargo test"),
            );
            assert!(
                actor
                    .signals_handle()
                    .take_permission_prompts()
                    .await
                    .is_empty()
            );
            actor.run_dream_slash_command().await;

            let bodies = server.request_bodies();
            assert_eq!(bodies.len(), 1, "{bodies:?}");
            let messages = bodies[0]["messages"].as_array().unwrap();
            let text = |i: usize| match &messages[i]["content"] {
                serde_json::Value::String(text) => text.clone(),
                parts => parts[0]["text"].as_str().unwrap().to_owned(),
            };
            assert_eq!(messages.len(), 2);
            assert_eq!(text(0), DREAM_SYSTEM_PROMPT);
            assert_eq!(
                text(1),
                format!("--- Session: {stem} ---\n\nFact one {MARKER}")
            );
            assert!(!storage.workspace_dir().join(".insights").exists());
        })
        .await;
}
