//! R-17 (code round 1) failing-first tests: gate output validation on PermissionRequest and PreCompact (a), the
//! PreModelSwitch timeout across every runner phase (b), and PreModelSwitch's invalid `defer` / `updatedInput` (c).

use super::*;
use crate::config::HookSpec;
use crate::event::{HookEventEnvelope, HookEventName, HookPayload};
use crate::result::{HookRunResult, PromptDecision};

fn specs(event_key: &str, handler: serde_json::Value) -> Vec<HookSpec> {
    let json = serde_json::json!({ "hooks": { event_key: [ { "hooks": [handler] } ] } });
    let (specs, errors) =
        crate::config::parse_hook_file(&json.to_string(), std::path::Path::new("/tmp/r17.json"));
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(specs.len(), 1);
    specs
}

fn command(event_key: &str, script: &str, fail_closed: bool) -> Vec<HookSpec> {
    let mut handler = serde_json::json!({ "type": "command", "command": script });
    if fail_closed {
        handler["onFailure"] = "block".into();
    }
    specs(event_key, handler)
}

fn registry(specs: Vec<HookSpec>) -> HookRegistry {
    let (mut registry, _) = crate::discovery::load_hooks(None, None);
    registry.append_specs(specs);
    registry
}

fn ctx() -> RunContext<'static> {
    RunContext {
        session_id: "r17",
        workspace_root: "/tmp",
        process_scope: None,
        mcp: None,
        model: None,
    }
}

fn envelope(event: HookEventName, payload: HookPayload) -> HookEventEnvelope {
    HookEventEnvelope {
        hook_event_name: event,
        session_id: "r17".into(),
        cwd: "/tmp".into(),
        workspace_root: "/tmp".into(),
        timestamp: "2025-01-01T00:00:00Z".into(),
        transcript_path: None,
        client_identifier: None,
        prompt_id: None,
        permission_mode: None,
        run_kind: None,
        run_id: None,
        parent_session_id: None,
        payload,
    }
}

async fn permission(specs: Vec<HookSpec>) -> PermissionRequestResult {
    let envelope = envelope(
        HookEventName::PermissionRequest,
        HookPayload::PermissionRequest {
            tool_name: "run_terminal_cmd".into(),
            tool_input: serde_json::json!({"command": "ls"}),
            tool_input_truncated: Default::default(),
        },
    );
    dispatch_permission_request(&registry(specs), &envelope, &ctx()).await
}

async fn pre_compact(specs: Vec<HookSpec>) -> PromptGateResult {
    let envelope = envelope(
        HookEventName::PreCompact,
        HookPayload::PreCompact {
            source: "manual".into(),
            trigger: "manual".into(),
            custom_instructions: None,
        },
    );
    dispatch_pre_compact(&registry(specs), &envelope, &ctx()).await
}

async fn model_switch(specs: Vec<HookSpec>) -> SequentialGateOutcome {
    let envelope = envelope(
        HookEventName::PreModelSwitch,
        HookPayload::ModelSwitch {
            from_model: "a".into(),
            to_model: "b".into(),
            requested_model: "b".into(),
            source: "command".into(),
            context_tokens: 0,
        },
    );
    dispatch_sequential_gate(
        &registry(specs),
        HookEventName::PreModelSwitch,
        GateKind::Tool,
        "denied",
        &envelope,
        &ctx(),
    )
    .await
}

fn results_text(results: &[HookRunResult]) -> String {
    format!("{results:?}")
}

// --- (a) gate_output_flaw validates PermissionRequest and PreCompact output (Astra H1, Fable M2) ---

#[tokio::test]
async fn fail_closed_permission_request_denies_malformed_output() {
    for script in [
        // Cut-off JSON, and a typo that hides the decision.
        r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"allow"}'"#,
        r#"echo '{"hookSpecificOutput":{"decison":{"behavior":"allow"}}}'"#,
        r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"allow","updatedInputs":{}}}}'"#,
    ] {
        let result = permission(command("PermissionRequest", script, true)).await;
        assert!(
            matches!(
                result.decision,
                Some(PermissionRequestDecision::Deny { .. })
            ),
            "{script}: malformed output from a fail-closed hook must deny"
        );
        // Without onFailure nothing changes: the output is read as before, and never as a denial.
        let open = permission(command("PermissionRequest", script, false)).await;
        assert!(
            !matches!(open.decision, Some(PermissionRequestDecision::Deny { .. })),
            "{script}"
        );
    }
    // Upstream's full decision document stays valid, and plain text on exit 0 is not a decision.
    let valid = r#"echo '{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow","updatedInput":{"command":"ls"},"updatedPermissions":[]}},"suppressOutput":true}'"#;
    assert!(matches!(
        permission(command("PermissionRequest", valid, true))
            .await
            .decision,
        Some(PermissionRequestDecision::Allow { .. })
    ));
    let deny = r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"deny","message":"no","interrupt":true}}}'"#;
    assert!(matches!(
        permission(command("PermissionRequest", deny, true))
            .await
            .decision,
        Some(PermissionRequestDecision::Deny { .. })
    ));
    let text = permission(command("PermissionRequest", "echo looks fine", true)).await;
    assert!(text.decision.is_none());
}

#[tokio::test]
async fn fail_closed_pre_compact_blocks_malformed_output() {
    for script in [
        r#"echo '{"decision":"block"'"#,
        r#"echo '{"decison":"block"}'"#,
        r#"echo '{"decision":"blokc"}'"#,
    ] {
        let result = pre_compact(command("PreCompact", script, true)).await;
        assert!(
            matches!(result.decision, PromptDecision::Block { .. }),
            "{script}: malformed output from a fail-closed hook must block the compaction"
        );
    }
    // Plain-text compaction instructions stay valid, fail-closed or not.
    let result = pre_compact(command("PreCompact", "echo keep the todo list", true)).await;
    assert!(matches!(result.decision, PromptDecision::Allow));
    assert_eq!(result.additional_context.len(), 1);
    assert_eq!(result.additional_context[0].text, "keep the todo list");
    let block = pre_compact(command(
        "PreCompact",
        r#"echo '{"decision":"block","reason":"not now"}'"#,
        true,
    ))
    .await;
    assert!(
        matches!(block.decision, PromptDecision::Block { ref reason, .. } if reason == "not now")
    );
}

/// An HTTP answer is judged like a command's on the compact gate: plain text is instructions, JSON must parse.
#[test]
fn compact_gate_output_flaw_keeps_plain_text_and_judges_json() {
    use crate::runner::gate_output_flaw;
    assert_eq!(
        gate_output_flaw(GateKind::Compact, b"keep the todo list", true, false),
        None
    );
    assert!(gate_output_flaw(GateKind::Compact, br#"{"decision":"block""#, true, false).is_some());
    assert!(gate_output_flaw(GateKind::Permission, b"not json", true, false).is_some());
    for valid in [
        br#"{"hookSpecificOutput":{"decision":{"behavior":"allow"}}}"#.as_slice(),
        br#"{"hookEventName":"PermissionRequest","continue":true,"stopReason":"s","systemMessage":"m","suppressOutput":false,"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","message":"no","interrupt":false}}}"#,
        br#"{"hookSpecificOutput":{"decision":{"behavior":"allow","updatedInput":{"a":1},"updatedPermissions":[]}}}"#,
    ] {
        assert_eq!(
            gate_output_flaw(GateKind::Permission, valid, true, false),
            None,
            "{}",
            String::from_utf8_lossy(valid)
        );
    }
    for valid in [
        br#"{"decision":"block","reason":"r"}"#.as_slice(),
        br#"{"decision":"approve"}"#,
        br#"{"hookEventName":"PreCompact","continue":true,"stopReason":"s","systemMessage":"m","suppressOutput":true,"hookSpecificOutput":{"hookEventName":"PreCompact","additionalContext":"c"}}"#,
    ] {
        assert_eq!(
            gate_output_flaw(GateKind::Compact, valid, true, false),
            None,
            "{}",
            String::from_utf8_lossy(valid)
        );
    }
}

// --- (b) a PreModelSwitch timeout blocks in every runner phase (Astra H2, Fable M1, Grok M) ---

/// An HTTP hook whose server sends the headers and then stalls: the body read times out, and the switch is blocked.
#[allow(clippy::disallowed_methods)] // local mock-server test; no TLS policy applies
#[tokio::test]
async fn pre_model_switch_http_body_stall_blocks() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 8192];
        let _ = socket.read(&mut buf).await;
        let _ = socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\n\r\n{",
            )
            .await;
        let _ = socket.flush().await;
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    });
    let mut specs = specs(
        "PreModelSwitch",
        serde_json::json!({ "type": "http", "url": format!("http://{addr}/hook") }),
    );
    specs[0].timeout_ms = 500;
    let outcome = model_switch(specs).await;
    let text = results_text(&outcome.results);
    assert!(
        text.contains("body"),
        "the body read is what stalled: {text}"
    );
    assert!(
        outcome.block.is_some(),
        "a stalled HTTP PreModelSwitch hook blocks the switch: {text}"
    );
}

/// An HTTP hook whose URL validation (the name lookup) outlasts the timeout blocks the switch. The lookup runs on the
/// blocking pool; holding its only thread makes the stall deterministic, network or not.
#[test]
fn pre_model_switch_url_validation_timeout_blocks() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (started, wait) = tokio::sync::oneshot::channel();
        let _hold = tokio::task::spawn_blocking(move || {
            let _ = started.send(());
            std::thread::sleep(std::time::Duration::from_secs(3));
        });
        wait.await.unwrap();
        let mut specs = specs(
            "PreModelSwitch",
            serde_json::json!({ "type": "http", "url": "http://localhost:9/hook" }),
        );
        specs[0].timeout_ms = 300;
        let outcome = model_switch(specs).await;
        let text = results_text(&outcome.results);
        assert!(
            text.contains("URL validation timed out"),
            "the lookup is what stalled: {text}"
        );
        assert!(
            outcome.block.is_some(),
            "a PreModelSwitch hook whose URL validation times out blocks the switch: {text}"
        );
    });
    runtime.shutdown_background();
}

// --- (c) PreModelSwitch: `defer`, or an allow or ask carrying `updatedInput`, is invalid output (Grok H, B2) ---

#[tokio::test]
async fn pre_model_switch_defer_or_updated_input_is_a_failure() {
    let invalid = [
        r#"echo '{"hookSpecificOutput":{"hookEventName":"PreModelSwitch","permissionDecision":"defer"}}'"#,
        r#"echo '{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"model":"c"}}}'"#,
        r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","updatedInput":{"model":"c"}}}'"#,
    ];
    for script in invalid {
        let outcome = model_switch(command("PreModelSwitch", script, true)).await;
        assert!(
            outcome.block.is_some(),
            "{script}: invalid output from a fail-closed hook blocks the switch"
        );
        // Fail-open: the failure is recorded and nothing it asked for is applied.
        let open = model_switch(command("PreModelSwitch", script, false)).await;
        assert!(open.block.is_none(), "{script}");
        assert!(open.deferring_hook.is_none(), "{script}");
        assert!(open.updated_input.is_none(), "{script}");
        assert!(open.pending_ask.is_none(), "{script}");
        assert!(
            matches!(open.results.as_slice(), [HookRunResult::Failed { .. }]),
            "{script}: {:?}",
            open.results
        );
    }
    // allow, deny and ask without a rewrite stay valid.
    let allow = model_switch(command(
        "PreModelSwitch",
        r#"echo '{"hookSpecificOutput":{"permissionDecision":"allow"}}'"#,
        true,
    ))
    .await;
    assert!(allow.block.is_none());
    assert!(allow.allowed_by.is_some());
    let ask = model_switch(command(
        "PreModelSwitch",
        r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"sure?"}}'"#,
        true,
    ))
    .await;
    assert!(ask.block.is_none());
    assert!(ask.pending_ask.is_some());
    let deny = model_switch(command(
        "PreModelSwitch",
        r#"echo '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"no"}}'"#,
        false,
    ))
    .await;
    assert!(deny.block.is_some());
}

/// R-49: an `updatedInput` that is not an object was dropped while parsing, so the switch went through.
#[tokio::test]
async fn a_model_switch_hook_with_a_non_object_rewrite_fails() {
    for decision in ["allow", "ask"] {
        for rewrite in [r#""opus""#, "[1]", "7", "false", "null"] {
            let script = format!(
                r#"echo '{{"hookSpecificOutput":{{"permissionDecision":"{decision}","updatedInput":{rewrite}}}}}'"#
            );
            let open = model_switch(command("PreModelSwitch", &script, false)).await;
            let text = results_text(&open.results);
            assert!(text.contains("updatedInput"), "{script}: {text}");
            assert!(
                open.pending_ask.is_none(),
                "{script}: a failed hook asks nothing"
            );
            let closed = model_switch(command("PreModelSwitch", &script, true)).await;
            assert!(closed.block.is_some(), "{script}: onFailure block denies");
        }
    }
}
