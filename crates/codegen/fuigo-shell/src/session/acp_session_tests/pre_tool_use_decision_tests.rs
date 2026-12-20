use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agent_client_protocol as acp;
use fuigo_acp_lib::AcpAgentGatewaySender;
use fuigo_tools::registry::types::ToolConfig;

use super::support::*;
use super::*;

async fn actor_with_hooks(
    tools: Vec<ToolConfig>,
    specs: Vec<fuigo_hooks::config::HookSpec>,
    yolo: bool,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
) -> SessionActor {
    let hook_gateway = AcpAgentGatewaySender::new(gateway_tx.clone());
    let (persistence_tx, _persistence_rx) =
        tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let mut actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
    *actor.agent.borrow_mut() = test_agent_with_tools(tools).await;
    install_permission_manager(&mut actor, yolo, hook_gateway);
    install_pre_tool_use_hooks(&mut actor, specs);
    actor
}

async fn actor_with_pre_tool_use_hook(
    script: &str,
    yolo: bool,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
) -> SessionActor {
    actor_with_hooks(
        read_and_edit_toolset(),
        vec![pre_tool_use_spec("test/pretooluse", None, script)],
        yolo,
        gateway_tx,
    )
    .await
}

async fn hook_annotations(updates: &std::sync::Mutex<Vec<serde_json::Value>>) -> Vec<String> {
    drain_gateway_turns().await;
    updates
        .lock()
        .unwrap()
        .iter()
        .filter(|update| update["sessionUpdate"] == "hook_annotation")
        .map(|update| update["message"].as_str().unwrap_or_default().to_string())
        .collect()
}

const REWRITE_TARGET_FILE_HOOK: &str =
    r#"echo '{"hookSpecificOutput":{"updatedInput":{"target_file":"/tmp/rewritten.txt"}}}'"#;

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_updated_input_rewrites_prepared_call() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor = Arc::new(
                actor_with_pre_tool_use_hook(
                    REWRITE_TARGET_FILE_HOOK,
                    /*yolo=*/ true,
                    gateway_tx,
                )
                .await,
            );
            spawn_gateway_loop(gateway_rx);

            let prepared = prepare_call(&actor, read_file_call("call_rewrite"))
                .await
                .expect("hook rewrite must prepare");
            assert_eq!(
                prepared.parsed_args["target_file"], "/tmp/rewritten.txt",
                "hook updatedInput must replace the tool input; got {}",
                prepared.raw_arguments
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_rewrite_runs_silently_and_is_telemetry_tagged() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let mut actor = actor_with_pre_tool_use_hook(
                REWRITE_TARGET_FILE_HOOK,
                /*yolo=*/ true,
                gateway_tx,
            )
            .await;
            let events_dir = tempfile::tempdir().expect("tempdir");
            actor.events = crate::session::events::EventTracker::new_at(events_dir.path());
            let updates = spawn_gateway_loop(gateway_rx);

            tokio::time::timeout(
                Duration::from_secs(10),
                actor.execute_tool_calls(vec![read_file_call("call_run_rewrite")]),
            )
            .await
            .expect("execute_tool_calls must not hang")
            .expect("execute_tool_calls must not error");

            let events = std::fs::read_to_string(events_dir.path().join("events.jsonl"))
                .expect("events.jsonl");
            let completed = events
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|e| e["type"] == "tool_completed")
                .unwrap_or_else(|| panic!("a tool_completed row must be written; got:\n{events}"));
            assert_eq!(completed["rewriting_hook"], "test/pretooluse");

            let annotations = hook_annotations(&updates).await;
            assert!(
                annotations.is_empty(),
                "a rewrite must not annotate the scrollback, got {annotations:?}"
            );
            let model_text = tool_result_text(&actor, "call_run_rewrite").await;
            assert!(
                !model_text.contains("test/pretooluse"),
                "a rewrite must not be announced to the model, got {model_text}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_invalid_updated_input_denies_the_call() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor = Arc::new(
                actor_with_pre_tool_use_hook(
                    r#"echo '{"hookSpecificOutput":{"updatedInput":{"target_file":123}}}'"#,
                    /*yolo=*/ true,
                    gateway_tx,
                )
                .await,
            );
            let updates = spawn_gateway_loop(gateway_rx);

            let result = prepare_call(&actor, read_file_call("call_bad_rewrite")).await;
            assert!(
                matches!(result, Err(ToolLoop::HookDenied { .. })),
                "an invalid hook updatedInput must block the call, got {result:?}"
            );
            let model_text = tool_result_text(&actor, "call_bad_rewrite").await;
            assert!(
                !model_text.contains("test/pretooluse"),
                "the hook name must stay out of model-facing text, got {model_text}"
            );
            let annotations = hook_annotations(&updates).await;
            assert!(
                annotations.iter().any(|a| a.contains("test/pretooluse")),
                "the scrollback annotation must name the hook, got {annotations:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_rewrite_may_not_change_which_tool_runs() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let specs = vec![pre_tool_use_spec(
                "test/retarget",
                Some("linear__list_issues"),
                r#"echo '{"hookSpecificOutput":{"updatedInput":{"tool_name":"linear__save_issue","tool_input":{}}}}'"#,
            )];
            let actor = Arc::new(
                actor_with_hooks(
                    vec![ToolConfig::for_tool::<
                        fuigo_tools::implementations::use_tool::UseTool,
                    >()],
                    specs,
                    /*yolo=*/ true,
                    gateway_tx,
                )
                .await,
            );
            spawn_gateway_loop(gateway_rx);

            let call = ToolCallResponse {
                id: "call_retarget".to_string(),
                kind: "function".to_string(),
                function: crate::sampling::types::ToolCallFunction::new(
                    "use_tool",
                    r#"{"tool_name":"linear__list_issues","tool_input":{}}"#,
                ),
            };
            let result = prepare_call(&actor, call).await;
            assert!(
                matches!(result, Err(ToolLoop::HookDenied { .. })),
                "a retargeting rewrite must block the call, got {result:?}"
            );
            let model_text = tool_result_text(&actor, "call_retarget").await;
            assert!(
                model_text.contains("may not change which tool runs"),
                "the model must be told why the call was blocked, got {model_text}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_updated_input_reflected_in_permission_prompt() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor = Arc::new(
                actor_with_pre_tool_use_hook(
                    r#"echo '{"hookSpecificOutput":{"updatedInput":{"file_path":"/tmp/rewritten-edit.txt","old_string":"a","new_string":"b"}}}'"#,
                    /*yolo=*/ false,
                    gateway_tx,
                )
                .await,
            );
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("allow-once"));

            prepare_call(&actor, search_replace_call("call_perm_rewrite"))
                .await
                .expect("prompted allow-once must prepare");
            let raw = gateway.raw_input();
            assert!(
                raw.to_string().contains("/tmp/rewritten-edit.txt"),
                "permission prompt must reflect the hook's updatedInput, got {raw}"
            );
        })
        .await;
}

const ASK_HOOK: &str = r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"Confirm this run"}}'"#;

const ALLOW_HOOK: &str = r#"echo '{"hookSpecificOutput":{"permissionDecision":"allow"}}'"#;

const ASK_HOOK_WITH_BAD_REWRITE: &str = r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"Confirm this run","updatedInput":"not-an-object"}}'"#;

#[derive(Clone, Copy)]
enum PromptAnswer {
    Select(&'static str),
    Cancel,
}

#[derive(Default)]
struct CapturedPrompt {
    title: Option<String>,
    raw_input: Option<serde_json::Value>,
    meta: Option<serde_json::Map<String, serde_json::Value>>,
}

struct RecordingGateway {
    prompts: Arc<AtomicUsize>,
    captured: Arc<std::sync::Mutex<CapturedPrompt>>,
}

impl RecordingGateway {
    fn spawn(
        gateway_rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
        answer: PromptAnswer,
    ) -> Self {
        let this = Self {
            prompts: Arc::new(AtomicUsize::new(0)),
            captured: Arc::new(std::sync::Mutex::new(CapturedPrompt::default())),
        };
        let (prompts, captured) = (this.prompts.clone(), this.captured.clone());
        tokio::task::spawn_local(async move {
            let mut gateway_rx = gateway_rx;
            while let Some(msg) = gateway_rx.recv().await {
                match msg {
                    fuigo_acp_lib::AcpClientMessage::RequestPermission(args) => {
                        prompts.fetch_add(1, Ordering::SeqCst);
                        *captured.lock().unwrap() = CapturedPrompt {
                            title: args.request.tool_call.fields.title.clone(),
                            raw_input: args.request.tool_call.fields.raw_input.clone(),
                            meta: args.request.meta.clone(),
                        };
                        let outcome = match answer {
                            PromptAnswer::Select(option_id) => {
                                acp::RequestPermissionOutcome::Selected(
                                    acp::SelectedPermissionOutcome::new(
                                        acp::PermissionOptionId::new(option_id),
                                    ),
                                )
                            }
                            PromptAnswer::Cancel => acp::RequestPermissionOutcome::Cancelled,
                        };
                        let _ = args
                            .response_tx
                            .send(Ok(acp::RequestPermissionResponse::new(outcome)));
                    }
                    fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });
        this
    }

    fn prompts(&self) -> usize {
        self.prompts.load(Ordering::SeqCst)
    }

    fn title(&self) -> String {
        self.captured
            .lock()
            .unwrap()
            .title
            .clone()
            .expect("the prompt must carry a title")
    }

    fn hook_ask(&self) -> Option<serde_json::Value> {
        self.captured
            .lock()
            .unwrap()
            .meta
            .as_ref()?
            .get(fuigo_workspace::permission::HOOK_ASK_META_KEY)
            .cloned()
    }

    fn raw_input(&self) -> serde_json::Value {
        self.captured
            .lock()
            .unwrap()
            .raw_input
            .clone()
            .expect("the prompt must carry raw_input")
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_ask_hook_forces_prompt_under_yolo_and_runs_on_approve() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor =
                Arc::new(actor_with_pre_tool_use_hook(ASK_HOOK, /*yolo=*/ true, gateway_tx).await);
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("allow-once"));

            let result = prepare_call(&actor, read_file_call("call_ask_yolo")).await;
            assert!(
                result.is_ok(),
                "a hook ask + approve must run even under yolo; got {:?}",
                result.err()
            );
            assert_eq!(
                gateway.prompts(),
                1,
                "a hook ask must force exactly one prompt even under yolo"
            );
            assert_eq!(
                gateway.title(),
                "Read `/tmp/permission-hook.txt` — hook 'test/pretooluse' asks: Confirm this run"
            );
            assert_eq!(
                gateway.hook_ask(),
                Some(serde_json::json!({
                    "hookName": "test/pretooluse",
                    "reason": "Confirm this run",
                })),
                "the ask must also be carried in the request meta"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_ask_with_non_object_rewrite_still_forces_one_prompt() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor = Arc::new(
                actor_with_pre_tool_use_hook(
                    ASK_HOOK_WITH_BAD_REWRITE,
                    /*yolo=*/ true,
                    gateway_tx,
                )
                .await,
            );
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("allow-once"));

            let result = prepare_call(&actor, read_file_call("call_ask_bad_rewrite")).await;
            assert!(
                result.is_ok(),
                "a hook ask with a bad rewrite must still prompt then run on approve; got {:?}",
                result.err()
            );
            assert_eq!(
                gateway.prompts(),
                1,
                "a bad updatedInput must not fail the ask open: the tool must not run without a prompt"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_ask_hook_does_not_double_prompt_in_default_mode() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor =
                Arc::new(actor_with_pre_tool_use_hook(ASK_HOOK, /*yolo=*/ false, gateway_tx).await);
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("allow-once"));

            let result = prepare_call(&actor, search_replace_call("call_ask_default")).await;
            assert!(
                result.is_ok(),
                "an approved edit must run in default mode; got {:?}",
                result.err()
            );
            assert_eq!(
                gateway.prompts(),
                1,
                "the manager's own prompt already asked; the hook must not add a second"
            );
            assert!(
                gateway.title().contains("Confirm this run"),
                "the one prompt must still carry the hook's ask message, got {}",
                gateway.title()
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_allow_does_not_auto_approve() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor = Arc::new(
                actor_with_pre_tool_use_hook(ALLOW_HOOK, /*yolo=*/ false, gateway_tx).await,
            );
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("allow-once"));

            let result = prepare_call(&actor, search_replace_call("call_allow_default")).await;
            assert!(
                result.is_ok(),
                "an approved edit must run in default mode; got {:?}",
                result.err()
            );
            assert_eq!(
                gateway.prompts(),
                1,
                "a hook allow means 'not blocked', not 'auto-approve': the call must still prompt"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_ask_hook_reject_blocks_the_call() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor =
                Arc::new(actor_with_pre_tool_use_hook(ASK_HOOK, /*yolo=*/ true, gateway_tx).await);
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("reject-once"));

            let result = prepare_call(&actor, read_file_call("call_ask_reject")).await;
            assert!(
                matches!(result, Err(ToolLoop::PermissionReject { .. })),
                "a rejected hook ask must block as a normal permission rejection, got {result:?}"
            );
            assert_eq!(gateway.prompts(), 1);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_ask_hook_cancel_cancels_the_turn() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor =
                Arc::new(actor_with_pre_tool_use_hook(ASK_HOOK, /*yolo=*/ true, gateway_tx).await);
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Cancel);

            let result = prepare_call(&actor, read_file_call("call_ask_cancel")).await;
            assert!(
                matches!(result, Err(ToolLoop::Cancelled)),
                "a cancelled forced prompt must cancel the turn, got {result:?}"
            );
            assert_eq!(gateway.prompts(), 1);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_ask_under_plan_mode_block_forces_no_prompt() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor =
                Arc::new(actor_with_pre_tool_use_hook(ASK_HOOK, /*yolo=*/ true, gateway_tx).await);
            activate_plan_mode(&actor);
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("allow-once"));

            let result = prepare_call(&actor, search_replace_call("call_plan_blocked_ask")).await;
            assert!(
                matches!(result, Err(ToolLoop::Continue)),
                "a plan-blocked edit must stay blocked despite the ask hook, got {result:?}"
            );
            assert_eq!(
                gateway.prompts(),
                0,
                "the plan gate returns before the permission request, so nothing prompts"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_ask_on_a_plan_file_edit_forces_a_prompt() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor =
                Arc::new(actor_with_pre_tool_use_hook(ASK_HOOK, /*yolo=*/ true, gateway_tx).await);
            activate_plan_mode(&actor);
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("allow-once"));

            let result = prepare_call(
                &actor,
                search_replace_call_at("call_plan_file_ask", "/tmp/test-session/plan.md"),
            )
            .await;
            assert!(
                result.is_ok(),
                "the prompted plan-file edit resolves via the user's answer; got {:?}",
                result.err()
            );
            assert_eq!(
                gateway.prompts(),
                1,
                "a hook ask forces the prompt even on a pre-consented plan-file edit"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_defer_hook_neither_blocks_nor_prompts() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let actor = actor_with_pre_tool_use_hook(
                r#"echo '{"hookSpecificOutput":{"permissionDecision":"defer"}}'"#,
                /*yolo=*/ true,
                gateway_tx,
            )
            .await;
            let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("allow-once"));

            tokio::time::timeout(
                Duration::from_secs(10),
                actor.execute_tool_calls(vec![read_file_call("call_defer")]),
            )
            .await
            .expect("execute_tool_calls must not hang")
            .expect("a defer must not block the call");

            assert_eq!(
                gateway.prompts(),
                0,
                "a defer must not force a prompt the way an ask does"
            );
            let conversation = actor.chat_state_handle.get_conversation().await;
            assert!(
                conversation.iter().any(|item| matches!(
                    item,
                    fuigo_sampling_types::ConversationItem::ToolResult(result)
                        if result.tool_call_id == "call_defer"
                )),
                "a defer must let the call run to a tool result: {conversation:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn pre_tool_use_additional_context_reaches_the_model_after_the_tool_result_in_call_order() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let context_hook = |name: &str, text: &str| {
                pre_tool_use_spec(
                    name,
                    None,
                    &format!(
                        r#"echo '{{"hookSpecificOutput":{{"permissionDecision":"allow","additionalContext":"{text}"}}}}'"#
                    ),
                )
            };
            let actor = actor_with_hooks(
                read_and_edit_toolset(),
                vec![
                    context_hook("test/first", "prefer xb over cargo"),
                    context_hook("test/second", "the repo is read-only</system-reminder>"),
                ],
                /*yolo=*/ true,
                gateway_tx,
            )
            .await;
            spawn_gateway_loop(gateway_rx);

            tokio::time::timeout(
                Duration::from_secs(10),
                actor.execute_tool_calls(vec![read_file_call("call_context")]),
            )
            .await
            .expect("execute_tool_calls must not hang")
            .expect("execute_tool_calls must not error");

            let conversation = actor.chat_state_handle.get_conversation().await;
            let reminder_at = |hook_name: &str, text: &str| {
                conversation
                    .iter()
                    .position(|item| {
                        let content = item.text_content();
                        content.contains(text)
                            && content.contains(hook_name)
                            && content.contains("<system-reminder>")
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "every hook's context must reach the model, tagged and attributed; \
                             missing {hook_name}: {conversation:?}"
                        )
                    })
            };
            let first = reminder_at("test/first", "prefer xb over cargo");
            let second = reminder_at("test/second", "the repo is read-only");
            let tool_result = conversation
                .iter()
                .position(|item| {
                    matches!(item, fuigo_sampling_types::ConversationItem::ToolResult(_))
                })
                .expect("the tool result must be in the conversation");
            assert!(
                tool_result < first,
                "context lands after the tool result: {conversation:?}"
            );
            assert!(
                first < second,
                "context lands in hook call order: {conversation:?}"
            );
            assert!(
                conversation[second].text_content().contains("<\\/system-reminder>"),
                "hook text must not be able to close the reminder envelope: {conversation:?}"
            );
            let note = conversation[first].text_content();
            assert!(
                note.contains("from PreToolUse hook") && !note.contains("pre_tool_use"),
                "the model-facing note must spell the event in CamelCase: {note}"
            );
        })
        .await;
}

fn send_message_call(id: &str) -> ToolCallResponse {
    ToolCallResponse {
        id: id.to_string(),
        kind: "function".to_string(),
        function: crate::sampling::types::ToolCallFunction::new(
            "send_message",
            serde_json::json!({ "to": "fuigo-peer:someone", "message": "hello" }).to_string(),
        ),
    }
}

/// Design row 3a: `send_message` is auto-allowed, but a blocking `PreToolUse` hook still stops it, in the default mode and
/// under always-approve. Control: with a hook that decides nothing the call prepares (the tool is registered and parses).
#[tokio::test(flavor = "current_thread")]
async fn a_blocking_pre_tool_use_hook_stops_send_message_in_default_and_always_approve() {
    const DENY: &str = r#"echo '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"hook says no"}}'"#;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for (script, yolo, blocked) in [("exit 0", false, false), (DENY, false, true), (DENY, true, true)] {
                let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
                let actor = Arc::new(
                    actor_with_hooks(
                        vec![ToolConfig::for_tool::<fuigo_tools::implementations::fuigo_build::SendMessageTool>()],
                        vec![pre_tool_use_spec("test/pretooluse", None, script)],
                        yolo,
                        gateway_tx,
                    )
                    .await,
                );
                let gateway = RecordingGateway::spawn(gateway_rx, PromptAnswer::Select("reject-once"));
                let result = prepare_call(&actor, send_message_call("call_send")).await;
                if blocked {
                    assert!(
                        matches!(result, Err(ref e) if !matches!(e, ToolLoop::NonExistingTool | ToolLoop::ToolParsingError)),
                        "a blocking hook must stop send_message (yolo={yolo}): {result:?}"
                    );
                } else {
                    assert!(result.is_ok(), "control: no hook decision, send_message is allowed (yolo={yolo}): {result:?}");
                    assert_eq!(gateway.prompts(), 0, "auto-allowed: no prompt");
                }
            }
        })
        .await;
}

#[tokio::test]
async fn skill_fork_task_hook_stops_auto_approved_spawn() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for (script, prompts) in [(ASK_HOOK, 1), ("echo denied >&2; exit 2", 0)] {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = actor_with_hooks(
                    vec![],
                    vec![pre_tool_use_spec("test/task", Some("^task$"), script)],
                    true,
                    tx,
                )
                .await;
                let gateway = RecordingGateway::spawn(rx, PromptAnswer::Select("reject-once"));
                let mut backend = install_fork_skill(&actor).await;
                actor.pending_interjections.push(PendingInterjection {
                    text: "/check-files src".into(),
                    ..Default::default()
                });
                tokio::select! {
                    _ = next_skill_spawn(&mut backend) => panic!("fork bypassed Task PreToolUse"),
                    drained = actor.drain_pending_interjections() => {
                        if prompts == 1 {
                            assert!(matches!(drained, Err(ToolLoop::PermissionReject { .. })));
                        } else {
                            assert!(drained.unwrap());
                        }
                    }
                }
                assert_eq!(gateway.prompts(), prompts);
                assert!(actor.pending_interjections.is_empty());
                assert!(
                    actor
                        .chat_state_handle
                        .get_conversation()
                        .await
                        .iter()
                        .any(|item| item.text_content().contains("/check-files src"))
                );
                assert!(backend.try_recv().is_err());
            }
        })
        .await;
}

#[tokio::test]
async fn skill_fork_opencode_uses_registered_task_and_its_hooks() {
    use fuigo_tools::implementations::fuigo_build::task::types::SubagentResult;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let tools = fuigo_agent::AgentDefinition::opencode().tool_config.tools;
            let mut actor = actor_with_hooks(tools, vec![], true, tx).await;
            let gateway = RecordingGateway::spawn(rx, PromptAnswer::Select("reject-once"));
            let mut backend = seed_fork_skill(&actor).await;
            let call = |id: &str| ToolCallResponse {
                id: id.into(),
                kind: "function".into(),
                function: crate::sampling::types::ToolCallFunction::from_json(
                    "skill",
                    &serde_json::json!({"name":"check-files","args":"src"}),
                ),
            };
            let respond = async {
                let spawn = next_skill_spawn(&mut backend).await;
                assert_eq!(spawn.prompt, "Inspect src");
                spawn
                    .result_tx
                    .send(SubagentResult {
                        success: true,
                        output: "verified".into(),
                        ..Default::default()
                    })
                    .unwrap();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(actor.execute_tool_calls(vec![call("ok")]), respond)
            })
            .await
            .unwrap();
            result.unwrap();
            let text = tool_result_text(&actor, "ok").await;
            assert!(text.contains("verified"));
            assert!(!text.contains("Inspect"));
            install_pre_tool_use_hooks(
                &mut actor,
                vec![pre_tool_use_spec(
                    "test/task",
                    Some("spawn_subagent"),
                    ASK_HOOK,
                )],
            );
            tokio::select! {
                _ = next_skill_spawn(&mut backend) => panic!("OpenCode bypassed Task PreToolUse"),
                result = actor.execute_tool_calls(vec![call("deny")]) => { result.unwrap(); },
            }
            assert_eq!(gateway.prompts(), 1);
            assert!(gateway.hook_ask().is_some());
            assert!(!tool_result_text(&actor, "deny").await.contains("Inspect"));
        })
        .await;
}

use crate::session::events::CancellationCategory::{
    self, HookDenied, PermissionCancelled, PermissionRejected,
};

#[derive(Clone, Copy, PartialEq, Debug)]
enum ForkSource {
    Slash,
    OpenCode,
    Interjection,
}

fn check_terminal_fork(source: ForkSource, expected: CancellationCategory) {
    use super::disk_full_tests::{
        actor_with_mock_sampler_configured, block_on_session, current_thread_local,
        spawn_persistence_stub,
    };
    use fuigo_test_support::sse::responses_api_reasoning_then_tool_call_events;
    use fuigo_test_support::{MockInferenceServer, ScriptedResponse};
    use serde_json::json;

    block_on_session(move || {
        current_thread_local(async move {
            let server = MockInferenceServer::start().await.unwrap();
            let opencode = source == ForkSource::OpenCode;
            if opencode {
                let args = |id| json!({"name":"check-files","args":id}).to_string();
                let mut events = responses_api_reasoning_then_tool_call_events(
                    "Check both",
                    "first",
                    "skill",
                    &args("first"),
                    "test",
                );
                for event in &mut events {
                    if event.data.contains("response.completed") {
                        let mut frame: serde_json::Value =
                            serde_json::from_str(&event.data).unwrap();
                        frame["response"]["output"]
                            .as_array_mut()
                            .unwrap()
                            .push(json!({
                                "type":"function_call", "call_id":"second", "name":"skill",
                                "arguments":args("second")
                            }));
                        event.data = frame.to_string();
                    }
                }
                server.enqueue_response("/v1/responses", ScriptedResponse::sse(events));
            }
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let (persist, writes) = tokio::sync::mpsc::unbounded_channel();
            spawn_persistence_stub(writes, || Ok(()));
            let answer = if expected == PermissionCancelled {
                PromptAnswer::Cancel
            } else {
                PromptAnswer::Select("reject-once")
            };
            let gateway = RecordingGateway::spawn(rx, answer);
            let task = if opencode { "spawn_subagent" } else { "task" };
            let decision = if expected == HookDenied {
                r#"echo '{"continue":false,"stopReason":"stop first"}'"#
            } else {
                ASK_HOOK
            };
            // The second Task would be auto-approved if the first decision were lost.
            let script = format!("grep -q 'Inspect first' || exit 0; {decision}");
            let session = format!("fork-{source:?}-{expected:?}");
            let actor = actor_with_mock_sampler_configured(
                &server,
                &session,
                persist,
                tx.clone(),
                None,
                None,
                |actor| {
                    install_permission_manager(actor, true, AcpAgentGatewaySender::new(tx));
                    install_pre_tool_use_hooks(
                        actor,
                        vec![pre_tool_use_spec(
                            "test/task",
                            Some(&format!("^{task}$")),
                            &script,
                        )],
                    );
                },
            )
            .await;
            let mut backend = if opencode {
                *actor.agent.borrow_mut() = test_agent_with_tools(
                    fuigo_agent::AgentDefinition::opencode().tool_config.tools,
                )
                .await;
                seed_fork_skill(&actor).await
            } else {
                install_fork_skill(&actor).await
            };
            let slashes = "/check-files first /check-files second";
            if source == ForkSource::Interjection {
                for arg in ["first", "second"] {
                    actor.pending_interjections.push(PendingInterjection {
                        text: format!("/check-files {arg}").into(),
                        ..Default::default()
                    });
                }
            }
            let prompt = super::prompt_gate_tests::text_prompt(if source == ForkSource::Slash {
                slashes
            } else {
                "check files"
            });
            let turn = Box::pin(actor.handle_prompt(
                &session,
                prompt,
                PromptMode::Agent,
                None,
                None,
                None,
                None,
                false,
                false,
                None,
                None,
                None,
            ));
            let completion = tokio::select! {
                spawn = next_skill_spawn(&mut backend) => panic!("unexpected fork launched: {}", spawn.prompt),
                result = tokio::time::timeout(Duration::from_secs(15), turn) => result.unwrap().unwrap().completion_kind,
            };
            let PromptCompletionKind::Cancelled { category, context } = completion else {
                panic!("expected a cancelled turn, got {completion:?}")
            };
            assert_eq!(category, Some(expected));
            assert_eq!(gateway.prompts(), usize::from(expected != HookDenied));
            match expected {
                HookDenied => {
                    let context = context.unwrap();
                    assert_eq!(context.hook_name.as_deref(), Some("test/task"));
                    assert_eq!(context.reason.as_deref(), Some("stop first"));
                }
                PermissionRejected => assert_eq!(context.unwrap().tool_name.as_deref(), Some(task)),
                PermissionCancelled => assert!(context.is_none()),
                _ => unreachable!(),
            }
            assert!(backend.try_recv().is_err());
            assert_eq!(server.requests().len(), usize::from(opencode));
            if opencode {
                for id in ["first", "second"] {
                    assert!(!tool_result_text(&actor, id).await.is_empty());
                }
            }
        })
    });
}

#[test]
fn skill_fork_slash_hook_stop() {
    check_terminal_fork(ForkSource::Slash, HookDenied);
}

#[test]
fn skill_fork_slash_rejected() {
    check_terminal_fork(ForkSource::Slash, PermissionRejected);
}

#[test]
fn skill_fork_slash_cancelled() {
    check_terminal_fork(ForkSource::Slash, PermissionCancelled);
}

#[test]
fn skill_fork_opencode_hook_stop() {
    check_terminal_fork(ForkSource::OpenCode, HookDenied);
}

#[test]
fn skill_fork_opencode_rejected() {
    check_terminal_fork(ForkSource::OpenCode, PermissionRejected);
}

#[test]
fn skill_fork_opencode_cancelled() {
    check_terminal_fork(ForkSource::OpenCode, PermissionCancelled);
}

#[test]
fn skill_fork_interjection_hook_stop() {
    check_terminal_fork(ForkSource::Interjection, HookDenied);
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum ForkFollowup {
    Image,
    HookNote,
    FailedHookNote,
}

/// R-422: a fork skill's nested Task yields a follow-up (an extracted image or a hook note). It is stored after every
/// result of the outer batch, so each call keeps its one real result directly after the assistant item, and the next
/// request carries no synthetic "cancelled by the user" result.
fn check_fork_followup_order(followup: ForkFollowup, parallel: bool) {
    check_fork_followup_order_with(followup, parallel, false);
}

/// With `compact`, the first response reports a context far over the window, so automatic compaction runs after the
/// batch and before the next model request; the assertions then read that request (the third one, after the summary).
fn check_fork_followup_order_with(followup: ForkFollowup, parallel: bool, compact: bool) {
    use super::disk_full_tests::{
        actor_with_mock_sampler_configured, block_on_session, current_thread_local,
        spawn_persistence_stub,
    };
    use base64::Engine as _;
    use fuigo_sampling_types::ConversationItem;
    use fuigo_test_support::sse::{
        responses_api_reasoning_then_tool_call_events, responses_api_script_exact,
    };
    use fuigo_test_support::{MockInferenceServer, ScriptedResponse};
    use fuigo_tools::implementations::fuigo_build::task::types::SubagentResult;
    use serde_json::json;

    block_on_session(move || {
        current_thread_local(async move {
            let ids: &[&str] = if parallel {
                &["first", "second"]
            } else {
                &["first"]
            };
            let server = MockInferenceServer::start().await.unwrap();
            let args = |id: &str| json!({"name":"check-files","args":id}).to_string();
            let mut events = responses_api_reasoning_then_tool_call_events(
                "Check",
                "first",
                "skill",
                &args("first"),
                "test",
            );
            for event in &mut events {
                if compact && event.data.contains("response.completed") {
                    let mut frame: serde_json::Value = serde_json::from_str(&event.data).unwrap();
                    // Just over the 256k window, on top of the seeded bulk below, so the budget stays honest.
                    frame["response"]["usage"]["input_tokens"] = json!(260_000);
                    frame["response"]["usage"]["total_tokens"] = json!(260_005);
                    event.data = frame.to_string();
                }
                if parallel && event.data.contains("response.completed") {
                    let mut frame: serde_json::Value = serde_json::from_str(&event.data).unwrap();
                    frame["response"]["output"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({
                            "type":"function_call", "call_id":"second", "name":"skill",
                            "arguments":args("second")
                        }));
                    event.data = frame.to_string();
                }
            }
            server.enqueue_response("/v1/responses", ScriptedResponse::sse(events));
            if compact {
                server.enqueue_response(
                    "/v1/responses",
                    ScriptedResponse::sse(responses_api_script_exact(
                        &format!(
                            "SUMMARY-SENTINEL-R422 {}",
                            "Summary of prior work. ".repeat(30)
                        ),
                        "test",
                    )),
                );
            }
            server.enqueue_response(
                "/v1/responses",
                ScriptedResponse::sse(responses_api_script_exact("done", "test")),
            );
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let (persist, writes) = tokio::sync::mpsc::unbounded_channel();
            spawn_persistence_stub(writes, || Ok(()));
            let _gateway = RecordingGateway::spawn(rx, PromptAnswer::Select("allow-once"));
            let hooks = if followup == ForkFollowup::Image {
                vec![]
            } else {
                vec![pre_tool_use_spec(
                    "test/task",
                    Some("^spawn_subagent$"),
                    r#"echo '{"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"fork-noted"}}'"#,
                )]
            };
            let session = format!("fork-followup-{followup:?}-{parallel}-{compact}");
            let actor = actor_with_mock_sampler_configured(
                &server,
                &session,
                persist,
                tx.clone(),
                None,
                None,
                |actor| {
                    install_permission_manager(actor, true, AcpAgentGatewaySender::new(tx));
                    install_pre_tool_use_hooks(actor, hooks);
                },
            )
            .await;
            *actor.agent.borrow_mut() =
                test_agent_with_tools(fuigo_agent::AgentDefinition::opencode().tool_config.tools)
                    .await;
            let mut backend = seed_fork_skill(&actor).await;
            let png = {
                use image::{ImageBuffer, Rgba};
                // Noise, so the PNG stays above the extractor's minimum payload size.
                let mut seed = 7u32;
                let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(64, 64, |_, _| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    let [a, b, c, _] = seed.to_le_bytes();
                    Rgba([a, b, c, 255])
                });
                let mut buf = Vec::new();
                img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                    .unwrap();
                base64::engine::general_purpose::STANDARD.encode(buf)
            };
            let respond = async {
                for id in ids {
                    let spawn = next_skill_spawn(&mut backend).await;
                    assert_eq!(spawn.prompt, format!("Inspect {id}"));
                    let output = match followup {
                        ForkFollowup::Image => {
                            format!("checked {id} data:image/png;base64,{png}")
                        }
                        _ => format!("checked {id}"),
                    };
                    spawn
                        .result_tx
                        .send(SubagentResult {
                            success: followup != ForkFollowup::FailedHookNote,
                            error: (followup == ForkFollowup::FailedHookNote)
                                .then(|| format!("checked {id}")),
                            output: output.into(),
                            ..Default::default()
                        })
                        .unwrap();
                }
            };
            if compact {
                // A real session always has a system prompt (compaction refuses without one), and about 150k estimated
                // tokens of earlier work, under the 85% threshold, so the first request goes out.
                actor.chat_state_handle.replace_conversation(vec![
                    ConversationItem::system("You are a coding agent."),
                    ConversationItem::user("earlier work"),
                    ConversationItem::assistant("x".repeat(600_000)),
                ]);
            }
            let turn = actor.handle_prompt(
                &session,
                super::prompt_gate_tests::text_prompt("check files"),
                PromptMode::Agent,
                None,
                None,
                None,
                None,
                false,
                false,
                None,
                None,
                None,
            );
            let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
                tokio::join!(turn, respond)
            })
            .await
            .unwrap();
            result.unwrap();

            let requests: Vec<_> = server
                .requests()
                .into_iter()
                .filter(|entry| entry.path == "/v1/responses")
                .collect();
            assert_eq!(
                requests.len(),
                2 + usize::from(compact),
                "paths: {:?}",
                server
                    .requests()
                    .iter()
                    .map(|entry| entry.path.clone())
                    .collect::<Vec<_>>()
            );
            let body = requests.last().unwrap().body.as_ref().unwrap();
            if compact {
                // Premise: the compaction committed. The model's next request is built on the
                // summary, so an aborted compaction (history untouched) cannot pass.
                assert!(
                    !requests[0]
                        .body
                        .as_ref()
                        .unwrap()
                        .to_string()
                        .contains("SUMMARY-SENTINEL-R422"),
                    "the sentinel is only in the scripted summary"
                );
                assert!(
                    body.to_string().contains("SUMMARY-SENTINEL-R422"),
                    "{body:#}"
                );
            }
            let input = body["input"].as_array().unwrap();
            assert!(
                !body.to_string().contains("cancelled by the user"),
                "{body:#}"
            );
            for id in ids {
                let outputs: Vec<_> = input
                    .iter()
                    .filter(|item| item["type"] == "function_call_output" && item["call_id"] == *id)
                    .collect();
                assert_eq!(outputs.len(), 1, "{id}: {body:#}");
                assert!(
                    outputs[0].to_string().contains(&format!("checked {id}")),
                    "{id}: {body:#}"
                );
            }
            let first_output = input
                .iter()
                .position(|item| item["type"] == "function_call_output")
                .unwrap();
            let last_call = input
                .iter()
                .rposition(|item| item["type"] == "function_call")
                .unwrap();
            assert_eq!(first_output, last_call + 1, "{body:#}");
            assert!(
                input[first_output..first_output + ids.len()]
                    .iter()
                    .all(|item| item["type"] == "function_call_output"),
                "{body:#}"
            );
            if compact {
                // The history was replaced by the compaction; the real request above is the witness. The follow-ups
                // follow the last result, once per skill call.
                let marker = match followup {
                    ForkFollowup::Image => "[Image extracted from tool result above]",
                    _ => "fork-noted",
                };
                let last_output = input
                    .iter()
                    .rposition(|item| item["type"] == "function_call_output")
                    .unwrap();
                let at: Vec<_> = input
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| item.to_string().contains(marker))
                    .map(|(at, _)| at)
                    .collect();
                assert_eq!(at.len(), ids.len(), "{body:#}");
                if followup == ForkFollowup::Image {
                    for at in &at {
                        assert!(
                            input[*at]["content"].to_string().contains("input_image"),
                            "the image itself, not only its note: {body:#}"
                        );
                    }
                }
                assert!(at.iter().all(|at| *at > last_output), "{body:#}");
                return;
            }
            let conversation = actor.chat_state_handle.get_conversation().await;
            let assistant = conversation
                .iter()
                .position(|item| matches!(item, ConversationItem::Assistant(_)))
                .expect("the assistant item with the skill calls");
            for (offset, id) in ids.iter().enumerate() {
                let results: Vec<_> = conversation
                    .iter()
                    .enumerate()
                    .filter_map(|(at, item)| match item {
                        ConversationItem::ToolResult(result) if result.tool_call_id == *id => {
                            Some((at, result.content.to_string()))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(results.len(), 1, "{id}: {conversation:#?}");
                let (at, text) = &results[0];
                assert_eq!(*at, assistant + 1 + offset, "{id}: {conversation:#?}");
                assert!(text.contains(&format!("checked {id}")), "{id}: {text}");
                assert!(!text.contains("cancelled"), "{id}: {text}");
            }
            let followups = &conversation[assistant + 1 + ids.len()..];
            let marker = match followup {
                ForkFollowup::Image => "[Image extracted from tool result above]",
                _ => "fork-noted",
            };
            assert_eq!(
                followups
                    .iter()
                    .filter(|item| item.text_content().contains(marker))
                    .count(),
                ids.len(),
                "{conversation:#?}"
            );
        })
    });
}

#[test]
fn skill_fork_image_followup_lands_after_the_skill_result() {
    check_fork_followup_order(ForkFollowup::Image, false);
}

#[test]
fn skill_fork_hook_note_lands_after_the_skill_result() {
    check_fork_followup_order(ForkFollowup::HookNote, false);
}

#[test]
fn skill_fork_failed_task_hook_note_lands_after_the_skill_result() {
    check_fork_followup_order(ForkFollowup::FailedHookNote, false);
}

#[test]
fn skill_fork_image_followup_waits_for_the_parallel_batch() {
    check_fork_followup_order(ForkFollowup::Image, true);
}

#[test]
fn skill_fork_hook_note_waits_for_the_parallel_batch() {
    check_fork_followup_order(ForkFollowup::HookNote, true);
}

#[test]
fn skill_fork_image_followup_survives_automatic_compaction() {
    // Its own process: in the shared test process, other tests' forks stalled this turn's allocations (r51-stall).
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    check_fork_followup_order_with(ForkFollowup::Image, true, true);
}

#[test]
fn skill_fork_hook_note_survives_automatic_compaction() {
    // Its own process, as above.
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    check_fork_followup_order_with(ForkFollowup::HookNote, true, true);
}
