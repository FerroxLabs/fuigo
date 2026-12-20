use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Weak;

use fuigo_tools::batch::BATCH_TOOLS;
use fuigo_tools::types::tool::ToolKind;
use fuigo_workflow::batch::{
    BatchDeadline, BatchHostRequest, BatchLimits, BatchToolCall, MAX_CALLS, MAX_DURATION,
};
use futures::FutureExt;
use tokio_util::sync::CancellationToken;

use super::*;
use tracing::Instrument;

const REPORT_PREFIX: &str = "Code Mode batch\n";
const OUTPUT_CAP: usize = fuigo_tools::DEFAULT_TOOL_OUTPUT_BYTES;

#[derive(Default)]
pub(crate) struct CodeMode {
    session: Weak<SessionActor>,
    enabled: bool,
    retained: bool,
    collision: Cell<bool>,
    active: RefCell<Option<Rc<Batch>>>,
}

impl CodeMode {
    pub(super) fn new(
        session: Weak<SessionActor>,
        enabled: bool,
        retained: bool,
        bridge: &fuigo_tools::bridge::ToolBridge,
    ) -> Self {
        let mode = Self {
            session,
            enabled,
            retained,
            ..Self::default()
        };
        mode.registry_has_name(bridge);
        mode
    }

    pub(super) fn registry_has_name(&self, bridge: &fuigo_tools::bridge::ToolBridge) -> bool {
        let exists = bridge.tool_kind(BATCH_TOOLS).is_some();
        if exists && !self.collision.replace(true) {
            tracing::info!("Code Mode is disabled because batch_tools is already registered");
        }
        exists
    }

    pub(super) fn available(&self) -> bool {
        self.enabled && !self.collision.get()
    }

    pub(super) fn wants_schema(&self) -> bool {
        !self.collision.get() && (self.enabled || self.retained)
    }

    pub(super) fn was_accepted(history: &[ConversationItem]) -> bool {
        let ids: std::collections::HashSet<_> = history
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Assistant(message) => Some(&message.tool_calls),
                _ => None,
            })
            .flatten()
            .filter(|call| call.name == BATCH_TOOLS)
            .map(|call| call.id.as_ref())
            .collect();
        !ids.is_empty()
            && history.iter().any(|item| match item {
                ConversationItem::ToolResult(result)
                    if ids.contains(result.tool_call_id.as_str()) =>
                {
                    result.content.starts_with(REPORT_PREFIX)
                }
                _ => false,
            })
    }

    pub(super) fn active(&self) -> bool {
        self.active.borrow().is_some()
    }

    pub(super) fn request_stop(&self, reason: &'static str) {
        if let Some(batch) = self.active.borrow().as_ref() {
            if batch.stop_reason.get().is_none() {
                batch.stop_reason.set(Some(reason));
            }
            batch.stop.cancel();
        }
    }

    pub(super) async fn settle(&self) {
        let active = self.active.borrow().clone();
        if let Some(batch) = active {
            batch.done.cancelled().await;
        }
    }
}

struct Batch {
    parent: String,
    calls: RefCell<Vec<InnerCall>>,
    deadline: BatchDeadline,
    stop: CancellationToken,
    stop_reason: Cell<Option<&'static str>>,
    done: CancellationToken,
}

impl Batch {
    fn new(parent: String) -> Self {
        Self {
            parent,
            calls: RefCell::new(Vec::new()),
            deadline: BatchDeadline::new(batch_duration()),
            stop: CancellationToken::new(),
            stop_reason: Cell::new(None),
            done: CancellationToken::new(),
        }
    }
}

struct InnerCall {
    id: String,
    name: String,
    target: String,
    progress: Progress,
}

enum Progress {
    Queued,
    Announced,
    Running { shell: bool },
    Settled(bool),
    Finished(Result<String, String>),
}

impl Progress {
    fn status(&self) -> &'static str {
        match self {
            Self::Queued | Self::Announced => "not started",
            Self::Running { .. } => "stopped",
            Self::Settled(true) | Self::Finished(Ok(_)) => "finished",
            Self::Settled(false) | Self::Finished(Err(_)) => "failed",
        }
    }
}

tokio::task_local! {
    static CODE_MODE_CALL: Rc<Batch>;
}

pub(super) fn inside_code_mode() -> bool {
    CODE_MODE_CALL.try_with(|_| ()).is_ok()
}

pub(super) fn code_mode_inner(id: &str) -> bool {
    CODE_MODE_CALL
        .try_with(|batch| batch.calls.borrow().iter().any(|call| call.id == id))
        .unwrap_or(false)
}

pub(super) fn code_mode_tool_meta(id: &str, mut meta: Option<acp::Meta>) -> Option<acp::Meta> {
    if code_mode_inner(id) {
        CODE_MODE_CALL.with(|batch| {
            meta.get_or_insert_with(Default::default)
                .insert("fuigo/parentToolCallId".into(), batch.parent.clone().into());
        });
    }
    meta
}

fn update_call(id: &str, update: impl FnOnce(&mut InnerCall)) -> bool {
    CODE_MODE_CALL
        .try_with(|batch| {
            let mut calls = batch.calls.borrow_mut();
            if let Some(call) = calls.iter_mut().find(|call| call.id == id) {
                update(call);
                true
            } else {
                false
            }
        })
        .unwrap_or(false)
}

pub(super) fn announce(id: &str) {
    update_call(id, |call| call.progress = Progress::Announced);
}

pub(super) fn running(id: &str, shell: bool) {
    update_call(id, |call| call.progress = Progress::Running { shell });
}

pub(super) fn settled(id: &str, success: bool) {
    update_call(id, |call| call.progress = Progress::Settled(success));
}

pub(super) fn record_result(id: &str, item: &ConversationItem, success: bool) -> bool {
    update_call(id, |call| {
        if !matches!(call.progress, Progress::Queued) {
            let text = item.text_content();
            call.progress = Progress::Finished(if success { Ok(text) } else { Err(text) });
        }
    })
}

pub(super) fn permission_wait() -> Option<fuigo_workspace::permission::types::PromptWait> {
    CODE_MODE_CALL
        .try_with(|batch| {
            let deadline = batch.deadline.clone();
            fuigo_workspace::permission::types::PromptWait(Arc::new(move |waiting| {
                deadline.permission_wait(waiting);
            }))
        })
        .ok()
}

fn short(text: &str, cap: usize) -> String {
    let line = text.lines().next().unwrap_or_default();
    fuigo_tty_utils::scrub_unsafe_display(
        fuigo_tools::util::truncate::truncate_str(line, cap),
        Some(' '),
    )
    .into_owned()
}

fn target(args: &serde_json::Value) -> &str {
    let args = args.get("tool_input").unwrap_or(args);
    [
        "command",
        "target_file",
        "file_path",
        "path",
        "target_directory",
        "directory",
        "url",
        "query",
        "pattern",
        "description",
        "name",
    ]
    .iter()
    .find_map(|key| args.get(key).and_then(serde_json::Value::as_str))
    .unwrap_or("(no target)")
}

fn register_calls(batch: &Batch, calls: Vec<BatchToolCall>) -> Vec<ToolCallResponse> {
    let mut progress = batch.calls.borrow_mut();
    calls
        .into_iter()
        .map(|inner| {
            let id = format!("{}.{}", batch.parent, progress.len() + 1);
            progress.push(InnerCall {
                id: id.clone(),
                name: short(&inner.name, 96),
                target: short(target(&inner.args), 120),
                progress: Progress::Queued,
            });
            ToolCallResponse {
                id,
                kind: "function".into(),
                function: crate::sampling::types::ToolCallFunction::from_json(
                    inner.name,
                    &inner.args,
                ),
            }
        })
        .collect()
}

impl SessionActor {
    pub(super) async fn code_mode_refusal(
        &self,
        id: &str,
        resolved_name: &str,
        input: &ToolInput,
    ) -> Option<String> {
        use fuigo_tools::implementations::fuigo_build::bash::BashTool;
        let bridge = self.tool_bridge_handle();
        let kind = bridge.tool_kind(resolved_name);
        let mcp = matches!(input, ToolInput::MCPTool(_))
            || matches!(input, ToolInput::UseTool(_))
                && (matches!(
                    bridge
                        .try_parse(resolved_name, serde_json::Value::Null)
                        .await,
                    Ok(ToolInput::MCPTool(_))
                ) || bridge
                    .read_resource::<fuigo_tools::types::resources::ManagedGatewayToolCatalog>()
                    .await
                    .is_some_and(|catalog| catalog.get(resolved_name).is_some()));
        let access = AccessKind::from(input);
        let first = match &access {
            AccessKind::Read(path) => path.as_deref(),
            AccessKind::Edit(path)
            | AccessKind::Bash(path)
            | AccessKind::WebFetch(path)
            | AccessKind::WebSearch(path) => Some(path.as_str()),
            AccessKind::Grep { path, glob } => path.as_deref().or(glob.as_deref()),
            _ => None,
        };
        update_call(id, |call| {
            call.name = short(resolved_name, 96);
            if let Some(first) = first {
                call.target = short(first, 120);
            }
        });
        if (!allowed_kind(kind) && !mcp)
            || matches!(input, ToolInput::Bash(bash) if BashTool::requests_background_in_batch(bash))
        {
            return Some(call_directly(resolved_name));
        }
        None
    }

    /// Where to cut a step before its first batch that follows other calls; `None` when Code Mode is off.
    pub(super) fn code_mode_cut(&self, calls: &[ToolCallResponse]) -> Option<usize> {
        if !self.code_mode.available() || inside_code_mode() {
            return None;
        }
        calls
            .iter()
            .skip(1)
            .position(|call| call.function.name == BATCH_TOOLS)
            .map(|index| index + 1)
    }

    pub(super) async fn execute_code_mode(
        &self,
        call: &ToolCallResponse,
        id: &acp::ToolCallId,
        followups: &mut Vec<ConversationItem>,
    ) -> Result<ToolLoop, acp::Error> {
        let args = serde_json::from_str::<serde_json::Value>(&call.function.arguments).ok();
        let script = args.as_ref().and_then(|args| args.get("script")?.as_str());
        let rejection = if code_mode_inner(&call.id) {
            Some(call_directly(BATCH_TOOLS))
        } else if !self.code_mode.available() {
            Some("Code Mode is off".into())
        } else if script.is_none() {
            Some("batch_tools requires a string script".into())
        } else {
            None
        };
        if let Some(rejection) = rejection {
            self.handle_tool_not_executed(&call.id, id, rejection)
                .await?;
            return Ok(ToolLoop::Continue);
        }

        self.note_shell_ran().await;
        let Some(session) = self.code_mode.session.upgrade() else {
            self.handle_tool_not_executed(&call.id, id, "Code Mode is off".into())
                .await?;
            return Ok(ToolLoop::Continue);
        };
        let Some(script) = script.map(str::to_owned) else {
            self.handle_tool_not_executed(
                &call.id,
                id,
                "batch_tools requires a string script".into(),
            )
            .await?;
            return Ok(ToolLoop::Continue);
        };
        let batch = Rc::new(Batch::new(call.id.clone()));
        let (reply, result) = tokio::sync::oneshot::channel();
        *self.code_mode.active.borrow_mut() = Some(batch.clone());
        // The driver owns cleanup even after the turn task waiting for it is aborted.
        tokio::task::spawn_local(crate::session::prompt_scope::PromptScope::inherit(
            CODE_MODE_CALL
                .scope(batch.clone(), async move {
                    session.drive_code_mode(batch, script, reply).await;
                })
                .in_current_span(),
        ));
        let (outcome, deferred) = result.await.map_err(|_| {
            crate::acp_error::internal_error("Code Mode driver ended before delivering a result")
        })?;
        followups.extend(deferred);
        Ok(outcome)
    }

    async fn drive_code_mode(
        &self,
        batch: Rc<Batch>,
        script: String,
        mut reply: tokio::sync::oneshot::Sender<(ToolLoop, Vec<ConversationItem>)>,
    ) {
        let limits = BatchLimits {
            max_calls: MAX_CALLS,
            deadline: batch.deadline.clone(),
            max_output_bytes: OUTPUT_CAP,
        };
        let (host, mut rx) = mpsc::channel(1);
        let engine = tokio::task::spawn_blocking(move || {
            fuigo_workflow::batch::run_batch_script(&script, limits, host)
        });
        let mut outcome = None;
        let mut followups = Vec::new();
        let served = tokio::select! {
            biased;
            _ = batch.stop.cancelled() => Err(batch.stop_reason.get().unwrap_or("Code Mode interrupted").into()),
            _ = reply.closed() => Err("Code Mode turn ended".into()),
            _ = batch.deadline.expired() => Err(fuigo_workflow::batch::TIMEOUT.into()),
            result = std::panic::AssertUnwindSafe(
                self.serve_code_mode(&batch, &mut rx, &mut followups, &mut outcome),
            ).catch_unwind() => result.unwrap_or_else(|_| Err("Code Mode host failed".into())),
        };
        rx.close();
        let running_shell = batch
            .calls
            .borrow()
            .iter()
            .any(|call| matches!(call.progress, Progress::Running { shell: true }));
        if running_shell {
            // The batch owns only its own commands: subagents share this terminal and keep theirs.
            self.tool_bridge_handle()
                .settle_foreground_commands_by_owner(&self.session_info.id.0)
                .await;
        }
        let evaluated = engine
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
        while let Ok(request) = rx.try_recv() {
            register_calls(&batch, request.calls);
        }
        let result = served.and(evaluated);
        self.finish_code_mode(&batch, result).await;
        self.code_mode.active.borrow_mut().take();
        batch.done.cancel();
        let _ = reply.send((outcome.unwrap_or(ToolLoop::Continue), followups));
    }

    async fn serve_code_mode(
        &self,
        batch: &Batch,
        rx: &mut mpsc::Receiver<BatchHostRequest>,
        followups: &mut Vec<ConversationItem>,
        outcome: &mut Option<ToolLoop>,
    ) -> Result<(), String> {
        while let Some(request) = rx.recv().await {
            let calls = register_calls(batch, request.calls);
            let bridge = self.tool_bridge_handle();
            let parallel = calls.iter().all(|call| {
                bridge
                    .tool_kind(&call.function.name)
                    .is_some_and(ToolKind::is_read_only)
            });
            let group_size = if parallel { calls.len().max(1) } else { 1 };
            let mut calls = calls.into_iter().peekable();
            let mut outputs = Vec::new();
            while calls.peek().is_some() {
                if batch.deadline.elapsed() {
                    return Err(fuigo_workflow::batch::TIMEOUT.into());
                }
                let group: Vec<_> = calls.by_ref().take(group_size).collect();
                let ids: Vec<_> = group.iter().map(|call| call.id.clone()).collect();
                Box::pin(self.execute_tool_calls_batch(group, followups, outcome, None))
                    .await
                    .map_err(|error| error.message.to_string())?;
                if let Some(outcome) = outcome.as_ref() {
                    return Err(match outcome {
                        ToolLoop::PermissionReject { reason, .. } => {
                            format!("Code Mode stopped after permission was rejected. {reason}")
                        }
                        ToolLoop::Cancelled => {
                            "Code Mode stopped after permission was cancelled".into()
                        }
                        ToolLoop::FollowupMessage(_) => {
                            "Code Mode stopped for a user follow-up".into()
                        }
                        ToolLoop::HookStop { hook_name, reason } => format!(
                            "Code Mode stopped by hook {hook_name}. {}",
                            reason.as_deref().unwrap_or_default(),
                        ),
                        _ => "Code Mode stopped with the inner tool".into(),
                    });
                }
                let mut progress = batch.calls.borrow_mut();
                for id in ids {
                    let Some(call) = progress.iter_mut().find(|call| call.id == id) else {
                        return Err("Code Mode lost track of an inner call".into());
                    };
                    match &mut call.progress {
                        Progress::Finished(result) => outputs.push(match result {
                            Ok(text) => Ok(std::mem::take(text)),
                            Err(text) => Err(std::mem::take(text)),
                        }),
                        _ => return Err(format!("{} returned no result", call.name)),
                    }
                }
            }
            if request.reply.send(outputs).is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn finish_code_mode(&self, batch: &Batch, result: Result<serde_json::Value, String>) {
        let (calls, interrupted): (Vec<_>, Vec<_>) = {
            let calls = batch.calls.borrow();
            (
                calls
                    .iter()
                    .map(|call| {
                        serde_json::json!({
                            "name": call.name,
                            "target": call.target,
                            "status": call.progress.status(),
                        })
                    })
                    .collect(),
                calls
                    .iter()
                    .filter(|call| {
                        matches!(
                            call.progress,
                            Progress::Announced | Progress::Running { .. }
                        )
                    })
                    .map(|call| call.id.clone())
                    .collect(),
            )
        };
        let (mut success, reason, value) = match result {
            Ok(value) => (true, "Code Mode completed".to_owned(), value),
            Err(error) => (false, short(&error, 2000), serde_json::Value::Null),
        };
        let mut report = serde_json::json!({"calls": calls, "reason": reason, "result": value});
        let mut text = format!("{REPORT_PREFIX}{report}");
        if text.len() > OUTPUT_CAP {
            success = false;
            report["reason"] = "Code Mode result exceeds the tool-output cap".into();
            report["result"] = serde_json::Value::Null;
            text = format!("{REPORT_PREFIX}{report}");
        }
        self.record_tool_result(
            &batch.parent,
            ConversationItem::tool_result(&batch.parent, &text),
            success,
        );
        for id in interrupted {
            self.send_tool_call_update(code_mode_update(&id, false, &reason))
                .await;
        }
        self.send_tool_call_update(code_mode_update(&batch.parent, success, &text))
            .await;
    }
}

pub(super) fn allowed_kind(kind: Option<ToolKind>) -> bool {
    matches!(
        kind,
        Some(
            ToolKind::Read
                | ToolKind::ListDir
                | ToolKind::List
                | ToolKind::Search
                | ToolKind::Lsp
                | ToolKind::Edit
                | ToolKind::Write
                | ToolKind::Move
                | ToolKind::Delete
                | ToolKind::Execute
                | ToolKind::WebSearch
                | ToolKind::WebFetch
                | ToolKind::SearchTool
        )
    )
}

pub(super) fn call_directly(name: &str) -> String {
    format!("`{name}` cannot run inside batch_tools; call it directly")
}

fn code_mode_update(id: &str, success: bool, text: &str) -> acp::ToolCallUpdate {
    acp::ToolCallUpdate::new(
        acp::ToolCallId::new(id.to_owned()),
        acp::ToolCallUpdateFields::new()
            .status(Some(if success {
                acp::ToolCallStatus::Completed
            } else {
                acp::ToolCallStatus::Failed
            }))
            .content(Some(vec![
                acp::ContentBlock::Text(acp::TextContent::new(text)).into(),
            ])),
    )
}

fn batch_duration() -> std::time::Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("FUIGO_TEST_CODE_MODE_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return std::time::Duration::from_millis(ms);
    }
    MAX_DURATION
}

#[cfg(test)]
mod tests {
    use super::super::support::{build_actor, test_agent_with_tools};
    use super::*;
    use fuigo_tools::registry::types::ToolConfig;

    /// The recorded request is the real default toolset: every call in the description's example must use its argument names.
    #[test]
    fn the_description_example_uses_real_tool_arguments() {
        let request: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/code_mode/r51-main-chat-completions.json"
        ))
        .unwrap();
        let description = fuigo_tools::batch::definition()
            .function
            .description
            .unwrap();
        let (mut rest, mut seen) = (description.as_str(), 0);
        while let Some(at) = rest.find("tool(\"") {
            rest = &rest[at + 6..];
            let name = &rest[..rest.find('"').unwrap()];
            let args = &rest[rest.find("#{").unwrap() + 2..];
            let args = &args[..args.find('}').unwrap()];
            let tool = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["function"]["name"] == name)
                .unwrap_or_else(|| panic!("example calls unknown tool {name}"));
            for key in args.split(',').filter_map(|pair| pair.split(':').next()) {
                let key = key.trim();
                assert!(
                    tool["function"]["parameters"]["properties"][key].is_object(),
                    "example passes {key} to {name}, which has no such argument"
                );
                seen += 1;
            }
        }
        assert!(seen > 0, "no example call found in the description");
    }

    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test writes a temporary read target"
    )]
    async fn a_registry_collision_keeps_the_native_schema_and_prepare_path() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (mut actor, _) = build_actor().await;
                let configured = ToolConfig::from_id("FuigoBuild:read_file").with_name(BATCH_TOOLS);
                *actor.agent.borrow_mut() = test_agent_with_tools(vec![configured]).await;
                Arc::get_mut(&mut actor).unwrap().code_mode.enabled = true;
                let defs = actor.prepare_tool_definitions_inner().await;
                let mut named = defs.iter().filter(|def| def.function.name == BATCH_TOOLS);
                let def = named.next().expect("native declaration");
                assert!(named.next().is_none());
                assert!(def.function.parameters["properties"]["target_file"].is_object());
                let workspace = tempfile::tempdir().unwrap();
                let file = workspace.path().join("notes.txt");
                std::fs::write(&file, "native tool owns the name").unwrap();
                actor
                    .workspace_ops
                    .bind_local_session(
                        &actor.session_id_string(),
                        workspace.path().to_path_buf(),
                        actor.tool_context.hunk_tracker_handle.clone(),
                        actor.tool_bridge_handle().toolset(),
                        None,
                        actor.tool_context.peer_influence.clone(),
                    )
                    .unwrap();
                let prepared = actor
                    .prepare_tool_call(
                        ToolCallResponse {
                            id: "native-batch-name".into(),
                            kind: "function".into(),
                            function: crate::sampling::types::ToolCallFunction::from_json(
                                BATCH_TOOLS,
                                &serde_json::json!({"target_file": file}),
                            ),
                        },
                        &mut Vec::new(),
                    )
                    .await
                    .unwrap()
                    .expect("native dispatch");
                assert_eq!(prepared.tool_name, BATCH_TOOLS);
                assert!(prepared.is_read_only);
                let output = super::super::tool_dispatch::dispatch_tool(
                    &actor.workspace_ops,
                    &prepared,
                    &actor.session_id_string(),
                )
                .await
                .unwrap();
                assert!(output.prompt_text.contains("native tool owns the name"));
                assert!(!actor.code_mode.available());
            })
            .await;
    }

    #[tokio::test]
    async fn disallowed_registered_kinds_and_background_commands_are_refused() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _) = build_actor().await;
                let mut image = ToolConfig::from_id("FuigoBuild:image_gen");
                image.name_override = Some("draw".into());
                *actor.agent.borrow_mut() = test_agent_with_tools(vec![
                    image,
                    ToolConfig::from_id("FuigoBuild:memory_search"),
                    ToolConfig::from_id("FuigoBuild:workflow"),
                    ToolConfig::from_id("OpenCode:skill"),
                    ToolConfig::from_id("FuigoBuild:run_terminal_cmd")
                        .with_name("run_terminal_command"),
                    ToolConfig::from_id("FuigoBuild:get_task_output"),
                    ToolConfig::from_id("FuigoBuild:kill_task"),
                    ToolConfig::from_id("FuigoBuild:use_tool"),
                ])
                .await;
                let cases = [
                    (
                        "draw",
                        Some(ToolKind::ImageGen),
                        json!({"prompt": "tree"}),
                        "draw",
                    ),
                    (
                        "memory_search",
                        Some(ToolKind::MemorySearch),
                        json!({"query": "check"}),
                        "memory_search",
                    ),
                    (
                        "workflow",
                        Some(ToolKind::Workflow),
                        json!({"script": "complete(1)"}),
                        "workflow",
                    ),
                    (
                        "skill",
                        Some(ToolKind::Skill),
                        json!({"name": "sample"}),
                        "skill",
                    ),
                    (
                        "run_terminal_command",
                        Some(ToolKind::Execute),
                        json!({"command": "echo background", "block_until_ms": 0}),
                        "run_terminal_command",
                    ),
                    (
                        "use_tool",
                        Some(ToolKind::UseTool),
                        json!({"tool_name":"draw","tool_input":{"prompt":"tree"}}),
                        "draw",
                    ),
                    (
                        "not_registered__tool",
                        None,
                        json!({}),
                        "not_registered__tool",
                    ),
                ];
                let batch = Rc::new(Batch::new("admission".into()));
                CODE_MODE_CALL
                    .scope(batch.clone(), async {
                        for (name, kind, args, resolved) in cases {
                            let bridge = actor.tool_bridge_handle();
                            assert_eq!(bridge.tool_kind(name), kind);
                            if kind.is_some() {
                                assert!(
                                    bridge.try_parse(name, args.clone()).await.is_ok(),
                                    "{name}"
                                );
                            }
                            let mut calls = register_calls(
                                &batch,
                                vec![BatchToolCall {
                                    name: name.into(),
                                    args,
                                }],
                            );
                            let call = calls.pop().unwrap();
                            let id = call.id.clone();
                            assert!(
                                actor
                                    .prepare_tool_call(call, &mut Vec::new())
                                    .await
                                    .unwrap()
                                    .is_err(),
                                "{name}"
                            );
                            let entries = batch.calls.borrow();
                            let entry = entries.iter().find(|call| call.id == id).unwrap();
                            let Progress::Finished(Err(text)) = &entry.progress else {
                                panic!("{name} did not return a refusal");
                            };
                            assert_eq!(text, &call_directly(resolved));
                        }
                    })
                    .await;
            })
            .await;
    }
}
