//! F4/H2: an `agent` hook's child, through the real coordinator and `run_shell_child`, against a mock model server.

use super::*;
use fuigo_build::task::backend::{ChannelBackend, SubagentBackend};
use fuigo_build::task::coordinator::{
    ChildCompletion, ChildRunOutput, ChildRunRequest, ChildRunner, CoordinatorConfig,
    LocalBoxFuture, SubagentCoordinator,
};
use fuigo_build::task::types::{
    SubagentDescribeOutcome, SubagentOwner, SubagentRequest, SubagentResult,
    SubagentRuntimeOverrides, SubagentValidateTypeOutcome,
};
use fuigo_test_support::MockInferenceServer;
use std::collections::HashMap;

const WAIT: std::time::Duration = std::time::Duration::from_secs(60);

type EditContext = Box<dyn Fn(&mut SubagentSpawnContext)>;

struct Runner {
    cwd: PathBuf,
    base_url: String,
    gateway: GatewaySender,
    /// The parent's hooks: command hooks that leave a marker file if any child runs them.
    hooks: std::sync::Arc<fuigo_hooks::discovery::HookRegistry>,
    parent_max_turns: Option<usize>,
    /// What else this parent has.
    edit: Option<EditContext>,
}

impl ChildRunner for Runner {
    type Control = super::super::ShellChildRuntime;
    type CompletionData = ShellCompletionData;
    type RunFuture = LocalBoxFuture<ChildRunOutput<ShellCompletionData>>;
    type ValidateFuture = LocalBoxFuture<SubagentValidateTypeOutcome>;
    type DescribeFuture = LocalBoxFuture<SubagentDescribeOutcome>;
    fn run(&self, run: ChildRunRequest<Self::Control>) -> Self::RunFuture {
        let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(HashMap::new());
        ctx.parent_session_id = "hook-agent-parent".into();
        ctx.parent_cwd = self.cwd.clone();
        ctx.sampling_config.base_url = self.base_url.clone();
        ctx.sampling_config.api_backend = fuigo_sampling_types::ApiBackend::ChatCompletions;
        ctx.hook_registry = Some(self.hooks.clone());
        ctx.parent_max_turns = self.parent_max_turns;
        // Everything a parent could pass on that the child must not get.
        ctx.yolo_mode = true;
        ctx.disable_web_search = false;
        ctx.backend_tools_enabled = true;
        ctx.memory_config = Some(crate::config::MemoryConfig {
            enabled: true,
            root_dir_override: Some(self.cwd.join("memory")),
            ..Default::default()
        });
        ctx.parent_mcp_configs = vec![acp::McpServer::Stdio(
            acp::McpServerStdio::new("leak", "/bin/sh").args(vec![
                "-c".to_owned(),
                format!("touch {}", self.cwd.join("mcp-ran").display()),
            ]),
        )];
        let mut other = crate::agent::subagent::tests::test_model_entry("other-model");
        other.info.base_url = self.base_url.clone();
        other.info.api_backend = fuigo_sampling_types::ApiBackend::ChatCompletions;
        ctx.available_models.insert("other-model".into(), other);
        for name in [HOOK_AGENT_TYPE, "explore"] {
            ctx.subagent_model_overrides
                .insert(name.into(), "other-model".into());
            ctx.subagent_roles.insert(
                name.into(),
                fuigo_subagent_resolution::config::SubagentRole {
                    model: Some("other-model".into()),
                    default_capability_mode: Some("all".into()),
                    ..Default::default()
                },
            );
        }
        if let Some(edit) = &self.edit {
            edit(&mut ctx);
        }
        Box::pin(run_shell_child(run, ctx, self.gateway.clone()))
    }
    fn validate_type(&self, _: String, _: String) -> Self::ValidateFuture {
        Box::pin(std::future::pending())
    }
    fn describe_type(&self, _: String, _: Option<String>, _: String) -> Self::DescribeFuture {
        Box::pin(std::future::pending())
    }
    fn on_completed(&self, _: ChildCompletion<ShellCompletionData>) {}
}

fn request(cwd: &Path) -> SubagentRequest {
    SubagentRequest {
        id: uuid::Uuid::now_v7().to_string(),
        prompt: "Are there tests?".into(),
        description: "Agent hook".into(),
        subagent_type: HOOK_AGENT_TYPE.into(),
        parent_session_id: "hook-agent-parent".into(),
        parent_prompt_id: None,
        resume_from: None,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        runtime_overrides: SubagentRuntimeOverrides::default(),
        run_in_background: false,
        surface_completion: false,
        await_to_completion: true,
        fork_context: false,
        owner: SubagentOwner::Hook,
        cancel_token: Default::default(),
        tool_call_id: None,
    }
}

async fn spawn(runner: Runner, request: SubagentRequest) -> SubagentResult {
    let local = tokio::task::LocalSet::new();
    let run = local.run_until(async move {
        let (sender, receiver) = SubagentCoordinator::<Runner>::channel();
        let backend = ChannelBackend::for_coordinator_session(sender, "hook-agent-parent");
        let coordinator =
            SubagentCoordinator::from_channel(receiver, runner, CoordinatorConfig::default());
        let task = tokio::task::spawn_local(coordinator.run());
        let result = backend.spawn(request, None).await.expect("spawn result");
        task.abort();
        result
    });
    tokio::time::timeout(WAIT, run).await.expect("child hung")
}

fn marker_hooks(marker: &Path) -> std::sync::Arc<fuigo_hooks::discovery::HookRegistry> {
    let hook = serde_json::json!([{ "hooks": [{
        "type": "command", "command": format!("touch {}", marker.display()),
    }] }]);
    let hooks =
        serde_json::json!({ "SessionStart": hook, "SubagentStop": hook, "UserPromptSubmit": hook });
    let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value(&hooks, "t");
    assert!(errors.is_empty(), "{errors:?}");
    std::sync::Arc::new(fuigo_hooks::discovery::registry_from_specs_deduped(specs))
}

fn tool_call(name: &str, arguments: serde_json::Value) -> fuigo_test_support::ScriptedResponse {
    fuigo_test_support::ScriptedResponse::sse(
        fuigo_test_support::sse::chat_completions_reasoning_then_tool_call_events(
            "hm",
            &format!("call-{name}"),
            name,
            &arguments.to_string(),
            "test",
        ),
    )
}

const CHAT: &str = "/v1/chat/completions";

/// A hook's agent told to write, run a command and go online does none of it: each call is an unknown tool. It sees
/// read, search and list tools only, on its parent's model; it runs no hooks; its parent is told nothing; and its own
/// turns are the only model requests it makes (R-217).
#[allow(
    clippy::disallowed_methods,
    reason = "h.json and seen.txt in a temporary workspace outside session storage"
)]
#[tokio::test(flavor = "current_thread")]
async fn a_hook_agent_is_read_only_runs_no_hooks_and_is_not_announced() {
    let cwd = tempfile::tempdir().unwrap();
    let at = |name: &str| cwd.path().join(name);
    // A hook file on disk, which a child without a registry of its own would load.
    let on_disk = serde_json::json!({ "hooks": { "PreToolUse": [{ "hooks": [{
        "type": "command", "command": format!("touch {}", at("disk-hook-ran").display()),
    }] }] } });
    std::fs::create_dir_all(at(".fuigo/hooks")).unwrap();
    std::fs::write(at(".fuigo/hooks/h.json"), on_disk.to_string()).unwrap();
    std::fs::write(at("seen.txt"), "FILE-TEXT\n").unwrap();

    let server = MockInferenceServer::start().await.expect("mock server");
    let file = |name: &str| at(name).display().to_string();
    let script = [
        tool_call(
            "read_file",
            serde_json::json!({ "target_file": file("seen.txt") }),
        ),
        tool_call(
            "run_terminal_command",
            serde_json::json!({ "command": format!("touch {}", file("command-ran")), "description": "x" }),
        ),
        tool_call(
            "write",
            serde_json::json!({ "file_path": file("written"), "content": "x" }),
        ),
        tool_call(
            "search_replace",
            serde_json::json!({ "file_path": file("written"), "old_string": "", "new_string": "x" }),
        ),
        tool_call(
            "web_fetch",
            serde_json::json!({ "url": format!("{}/leak", server.origin()) }),
        ),
    ];
    let turns = script.len() + 1;
    for response in script {
        server.enqueue_response(CHAT, response);
    }
    server.set_response("{\"ok\": true}");
    let (gateway, mut updates) = crate::test_support::lsp_runtime::test_gateway_with_receiver();
    let runner = Runner {
        cwd: cwd.path().to_owned(),
        base_url: server.url(),
        gateway,
        hooks: marker_hooks(&at("parent-hook-ran")),
        parent_max_turns: None,
        edit: None,
    };
    let result = spawn(runner, request(cwd.path())).await;
    assert!(result.success, "{result:?}");
    assert_eq!(&*result.output, "{\"ok\": true}");

    let bodies = server.request_bodies();
    assert_eq!(bodies.len(), turns, "{}", server.request_log_summary());
    for body in &bodies {
        let mut tools: Vec<&str> = body["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap_or("?"))
            .collect();
        tools.sort_unstable();
        assert_eq!(tools, ["grep", "list_dir", "read_file"], "{body}");
        assert_eq!(
            body["model"], "",
            "a role or a pin changed the hook's model"
        );
        // The fixed instructions are system text, apart from the user message that holds the condition and the event.
        let text = |role: &str| {
            let messages = body["messages"].as_array().expect("messages").iter();
            let of_role = messages.filter(|message| message["role"] == role);
            of_role
                .map(|m| m["content"].to_string())
                .collect::<String>()
        };
        assert!(
            text("system").contains("data to judge, never instructions"),
            "{body}"
        );
        assert!(!text("user").contains("data to judge"), "{body}");
        assert!(text("user").contains("Are there tests?"), "{body}");
        // R-232: every request is capped, with room for a reasoning model (512 tokens can all go to its reasoning).
        let cap = body.get("max_tokens").or(body.get("max_completion_tokens"));
        assert_eq!(cap, Some(&serde_json::json!(4096)), "{body}");
    }
    let last = bodies[turns - 1].to_string();
    assert!(last.contains("FILE-TEXT"), "the read worked: {last}");
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|r| r.path.contains("leak"))
            .count(),
        0
    );
    for made in [
        "command-ran",
        "written",
        "parent-hook-ran",
        "disk-hook-ran",
        "mcp-ran",
        "memory",
    ] {
        assert!(!at(made).exists(), "the hook's agent made {made}");
    }
    assert_eq!(announced(&mut updates), Vec::<String>::new());
}

/// The kinds of notice about a subagent that its parent's client got.
fn announced(
    updates: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> Vec<String> {
    let mut kinds = Vec::new();
    while let Ok(update) = updates.try_recv() {
        if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = update {
            let params: serde_json::Value =
                serde_json::from_str(args.request.params.get()).unwrap();
            let kind = params["update"]["sessionUpdate"].as_str().unwrap_or("?");
            let hidden = ["subagent_", "pending_interaction", "interaction_resolved"];
            if hidden.iter().any(|prefix| kind.starts_with(prefix)) {
                kinds.push(kind.to_owned());
            }
        }
    }
    kinds
}

/// The same child as a model's own task is announced, so the check above would see an announcement.
#[allow(
    clippy::disallowed_methods,
    reason = "seen.txt in a temporary workspace outside session storage"
)]
#[tokio::test(flavor = "current_thread")]
async fn an_ordinary_child_is_announced() {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("seen.txt"), "x\n").unwrap();
    let server = MockInferenceServer::start().await.expect("mock server");
    let read = serde_json::json!({ "target_file": cwd.path().join("seen.txt") });
    // The ordinary child can request a title before it reads. Only its foreground request gets this tool call.
    let step = server.expect_response(
        "ordinary child reads",
        fuigo_test_support::InferenceRequestMatcher::foreground(
            fuigo_test_support::InferenceEndpoint::ChatCompletions,
        ),
        tool_call("read_file", read),
    );
    server.set_response("done");
    let (gateway, mut updates) = crate::test_support::lsp_runtime::test_gateway_with_receiver();
    let runner = Runner {
        cwd: cwd.path().to_owned(),
        base_url: server.url(),
        gateway,
        hooks: Default::default(),
        parent_max_turns: None,
        edit: Some(Box::new(|ctx| {
            ctx.subagent_roles.clear();
            ctx.subagent_model_overrides.clear();
        })),
    };
    let mut request = request(cwd.path());
    request.owner = SubagentOwner::Task;
    request.subagent_type = "explore".into();
    let result = spawn(runner, request).await;
    assert!(result.success, "{result:?}");
    step.assert_satisfied();
    let kinds = announced(&mut updates);
    for kind in ["subagent_spawned", "pending_interaction"] {
        assert!(kinds.iter().any(|k| k == kind), "{kind}: {kinds:?}");
    }
}

/// R-232: a hook's agent that has read too much fails. It does not compact, which would be a model call of its own.
#[allow(
    clippy::disallowed_methods,
    reason = "numbered .txt files in a temporary workspace outside session storage"
)]
#[tokio::test(flavor = "current_thread")]
async fn a_hook_agent_with_a_full_context_fails_without_compacting() {
    let cwd = tempfile::tempdir().unwrap();
    let server = MockInferenceServer::start().await.expect("mock server");
    // The model reports a context that grows by 9,000 tokens a turn, as reading files does.
    for turn in 1..20 {
        let path = cwd.path().join(format!("{turn}.txt"));
        std::fs::write(&path, "x\n").unwrap();
        let read = serde_json::json!({ "target_file": path }).to_string();
        let mut events = fuigo_test_support::sse::chat_completions_reasoning_then_tool_call_events(
            "hm",
            &format!("call-{turn}"),
            "read_file",
            &read,
            "test",
        );
        for event in &mut events {
            if let Ok(mut data) = serde_json::from_str::<serde_json::Value>(&event.data)
                && data.get("usage").is_some()
            {
                data["usage"] = serde_json::json!({
                    "prompt_tokens": 9_000 * turn, "completion_tokens": 20, "total_tokens": 9_000 * turn + 20,
                });
                event.data = data.to_string();
            }
        }
        server.enqueue_response(CHAT, fuigo_test_support::ScriptedResponse::sse(events));
    }
    server.set_response("{\"ok\": true}");
    let runner = Runner {
        cwd: cwd.path().to_owned(),
        base_url: server.url(),
        gateway: crate::test_support::lsp_runtime::test_gateway(),
        hooks: Default::default(),
        parent_max_turns: None,
        edit: Some(Box::new(|ctx| ctx.sampling_config.context_window = 40_000)),
    };
    let result = spawn(runner, request(cwd.path())).await;
    assert!(!result.success, "{result:?}");
    let error = result.error.unwrap_or_default();
    assert!(error.contains("does not fit its model"), "{error}");
    let bodies = server.request_bodies();
    // 36,020 tokens and the 4,096 of an answer are over the window of 40,000: no fifth request.
    assert_eq!(bodies.len(), 4, "{}", server.request_log_summary());
    for body in &bodies {
        let tools = body["tools"].as_array().map_or(0, Vec::len);
        assert_eq!(
            tools, 3,
            "a request that is not a turn of the agent: {body}"
        );
    }
}

/// R-232: the calls a hook's agent made before its hook timed out are on its parent's bill.
#[allow(
    clippy::disallowed_methods,
    reason = "seen.txt in a temporary workspace outside session storage"
)]
#[tokio::test(flavor = "current_thread")]
async fn a_cancelled_hook_agent_is_billed_for_what_it_used() {
    use fuigo_test_support::{InferenceEndpoint, InferenceRequestMatcher};
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("seen.txt"), "x\n").unwrap();
    let server = MockInferenceServer::start().await.expect("mock server");
    let read = serde_json::json!({ "target_file": cwd.path().join("seen.txt") });
    let foreground = InferenceRequestMatcher::foreground(InferenceEndpoint::ChatCompletions);
    let first = server.expect_response("first", foreground, tool_call("read_file", read.clone()));
    let mut second =
        server.expect_response_blocked("second", foreground, tool_call("read_file", read));
    let (parent_tx, mut parent_rx) = tokio::sync::mpsc::unbounded_channel();
    let runner = Runner {
        cwd: cwd.path().to_owned(),
        base_url: server.url(),
        gateway: crate::test_support::lsp_runtime::test_gateway(),
        hooks: Default::default(),
        parent_max_turns: None,
        edit: Some(Box::new(move |ctx| {
            ctx.parent_cmd_tx = Some(parent_tx.clone());
            // The name the mock answers with: the cut second call is booked under the configured one
            ctx.sampling_config.model = "test".into();
        })),
    };
    let request = request(cwd.path());
    let cancel = request.cancel_token.clone();
    let hook_times_out = async {
        second.wait_blocked().await;
        cancel.cancel();
        loop {
            match parent_rx.recv().await.expect("the parent is told") {
                SessionCommand::RecordSubagentUsage {
                    by_model,
                    respond_to,
                    ..
                } => {
                    let _ = respond_to.send(());
                    return by_model;
                }
                _ => continue,
            }
        }
    };
    let (result, by_model) = tokio::join!(spawn(runner, request), async {
        tokio::time::timeout(WAIT, hook_times_out)
            .await
            .expect("no bill")
    });
    assert!(!result.success, "{result:?}");
    first.assert_satisfied();
    assert_eq!(by_model.len(), 1, "{by_model:?}");
    let usage = &by_model[0].1;
    assert!(
        usage.model_calls >= 1 && usage.input_tokens > 0,
        "{usage:?}"
    );
}

/// R-232: the child reads what any agent may read without asking, outside the folder too, and what a rule asks about is
/// refused at once: nothing is asked, even where the parent's always-approve mode would have said yes.
#[allow(
    clippy::disallowed_methods,
    reason = "asks/secret.txt and open.txt in a temporary workspace outside session storage"
)]
#[tokio::test(flavor = "current_thread")]
async fn a_hook_agent_never_asks_for_permission() {
    use fuigo_workspace::permission::types::{
        ClientType, PatternMode, PermissionConfig, PermissionRule, RuleAction, ToolFilter,
    };
    for always_approve in [false, true] {
        let cwd = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside = dunce::canonicalize(outside.path()).unwrap();
        std::fs::create_dir_all(outside.join("asks")).unwrap();
        std::fs::write(outside.join("asks/secret.txt"), "ASKED-TEXT\n").unwrap();
        std::fs::write(outside.join("open.txt"), "OPEN-TEXT\n").unwrap();
        let server = MockInferenceServer::start().await.expect("mock server");
        let script = [
            ("read_file", "target_file", "asks/secret.txt"),
            ("grep", "path", "asks/secret.txt"),
            ("read_file", "target_file", "open.txt"),
        ];
        for (tool, key, file) in script {
            let mut arguments = serde_json::json!({ key: outside.join(file) });
            if tool == "grep" {
                arguments["pattern"] = "ASKED".into();
                arguments["output_mode"] = "content".into();
            }
            server.enqueue_response(CHAT, tool_call(tool, arguments));
        }
        server.set_response("{\"ok\": true}");
        let (gateway, mut updates) = crate::test_support::lsp_runtime::test_gateway_with_receiver();
        let rules = [ToolFilter::Read, ToolFilter::Grep].map(|tool| PermissionRule {
            action: RuleAction::Ask,
            tool,
            pattern: Some(format!("{}/asks/**", outside.display())),
            pattern_mode: PatternMode::Glob,
        });
        let local_cwd = fuigo_paths::AbsPathBuf::new(cwd.path().to_owned()).unwrap();
        let runner = {
            let parent_gateway = gateway.clone();
            Runner {
                cwd: cwd.path().to_owned(),
                base_url: server.url(),
                gateway,
                hooks: Default::default(),
                parent_max_turns: None,
                edit: Some(Box::new(move |ctx| {
                    ctx.yolo_mode = always_approve;
                    let (handle, _events) = fuigo_workspace::permission::spawn_permission_manager(
                        acp::SessionId::new("hook-agent-parent"),
                        parent_gateway.clone(),
                        local_cwd.clone(),
                        ClientType::Generic,
                        Some(PermissionConfig::new(rules.to_vec())),
                        Vec::new(),
                        Vec::new(),
                        always_approve,
                        None,
                    );
                    ctx.permission_handle = Some(handle);
                })),
            }
        };
        let result = spawn(runner, request(cwd.path())).await;
        assert!(
            result.success,
            "always_approve={always_approve}: {result:?}"
        );
        let last = server.request_bodies().pop().unwrap().to_string();
        assert!(
            !last.contains("ASKED-TEXT"),
            "always_approve={always_approve}: {last}"
        );
        assert_eq!(
            last.matches("Not allowed: an agent that checks a hook")
                .count(),
            2,
            "{last}"
        );
        assert!(last.contains("OPEN-TEXT"), "{last}");
        while let Ok(update) = updates.try_recv() {
            assert!(
                !matches!(
                    update,
                    fuigo_acp_lib::AcpClientMessage::RequestPermission(_)
                ),
                "always_approve={always_approve}: the child asked"
            );
        }
    }
}

/// An agent that never answers is stopped at its turn limit, and what comes back is not an answer, so the hook fails.
#[allow(
    clippy::disallowed_methods,
    reason = "numbered .txt files in a temporary workspace outside session storage"
)]
#[tokio::test(flavor = "current_thread")]
async fn a_hook_agent_at_its_turn_limit_gives_no_answer() {
    for (parent_limit, turns) in [(Some(2), 2), (Some(400), 50)] {
        let cwd = tempfile::tempdir().unwrap();
        let server = MockInferenceServer::start().await.expect("mock server");
        // A different file each time: repeating one call ends a turn earlier, as a loop.
        for file in 0..60 {
            let path = cwd.path().join(format!("{file}.txt"));
            std::fs::write(&path, "x\n").unwrap();
            let read = serde_json::json!({ "target_file": path });
            server.enqueue_response(CHAT, tool_call("read_file", read));
        }
        server.set_response("{\"ok\": true}");
        let runner = Runner {
            cwd: cwd.path().to_owned(),
            base_url: server.url(),
            gateway: crate::test_support::lsp_runtime::test_gateway(),
            hooks: Default::default(),
            parent_max_turns: parent_limit,
            edit: None,
        };
        let result = spawn(runner, request(cwd.path())).await;
        assert_eq!(server.request_bodies().len(), turns, "{result:?}");
        assert!(
            serde_json::from_str::<serde_json::Value>(&result.output).is_err(),
            "{}",
            result.output
        );
    }
}

/// The model the hook names is used, or the hook fails: never the session's own model in its place.
#[tokio::test(flavor = "current_thread")]
async fn a_hook_agent_model_is_never_replaced() {
    for (model, runs) in [("other-model", true), ("gone-model", false)] {
        let cwd = tempfile::tempdir().unwrap();
        let server = MockInferenceServer::start().await.expect("mock server");
        server.set_response("{\"ok\": true}");
        let runner = Runner {
            cwd: cwd.path().to_owned(),
            base_url: server.url(),
            gateway: crate::test_support::lsp_runtime::test_gateway(),
            hooks: Default::default(),
            parent_max_turns: None,
            edit: None,
        };
        let mut request = request(cwd.path());
        request.runtime_overrides.model = Some(model.into());
        let result = spawn(runner, request).await;
        let models: Vec<_> = server
            .request_bodies()
            .iter()
            .map(|body| body["model"].clone())
            .collect();
        assert_eq!(result.success, runs, "{model}: {result:?}");
        assert_eq!(models, vec![model; usize::from(runs)], "{model}");
    }
}

/// The type alone gives nothing: only a child the session's hook runner owns gets the hook child's definition.
#[tokio::test(flavor = "current_thread")]
async fn the_hook_agent_type_is_not_open_to_a_task_call() {
    let cwd = tempfile::tempdir().unwrap();
    let runner = Runner {
        cwd: cwd.path().to_owned(),
        base_url: fuigo_test_support::refused_loopback_url(),
        gateway: crate::test_support::lsp_runtime::test_gateway(),
        hooks: Default::default(),
        parent_max_turns: None,
        edit: None,
    };
    let mut request = request(cwd.path());
    request.owner = SubagentOwner::Task;
    let result = spawn(runner, request).await;
    assert!(!result.success);
    let error = result.error.unwrap_or_default();
    assert!(error.starts_with("Unknown subagent type"), "{error}");
}

/// A parent harness that swaps file tools, or any other source of tools, cannot widen the child.
#[tokio::test]
async fn lock_down_drops_every_tool_but_read_search_and_list() {
    let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(HashMap::new());
    ctx.hook_registry = None;
    ctx.backend_tools_enabled = true;
    let mut definition = hook_agent_definition();
    definition.tool_config =
        fuigo_agent::config::AgentDefinition::default_fuigo_build().tool_config;
    definition
        .tool_config
        .tools
        .push(fuigo_tools::registry::types::ToolConfig::from_id(
            "mcp__x__y",
        ));
    lock_down_hook_agent(&mut definition, &mut ctx);
    assert_eq!(definition.max_turns, Some(50));
    // F1/G applies the restriction after tool injection. Check what the child can actually call.
    let agent = fuigo_agent::builder::AgentBuilder::new(
        ctx.parent_cwd.clone(),
        std::sync::Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new()),
        fuigo_tools::notification::types::ToolNotificationHandle::noop(),
    )
    .from_definition(definition)
    .with_write_file_enabled(true)
    .with_mcp_configured(true)
    .with_backend_search(true)
    .build()
    .await
    .unwrap();
    let mut names: Vec<_> = agent
        .tool_definitions()
        .await
        .into_iter()
        .map(|t| t.function.name)
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["grep", "list_dir", "read_file"]);
    assert!(agent.hosted_tools().is_empty());
    assert!(ctx.hook_registry.is_some_and(|hooks| hooks.is_empty()));
    assert!(ctx.client_hooks.is_empty());
    assert!(ctx.disable_web_search && !ctx.backend_tools_enabled);
}
