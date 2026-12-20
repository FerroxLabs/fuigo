//! R-443 on the real turn path: a turn started by a remote message delivered without asking keeps the tool set its
//! admission approved. A tool that appears mid-turn (a server connecting) or whose definition changes is neither
//! offered to the model nor run when called; the next turn the user starts sees both.

use super::disk_full_tests::{
    actor_with_mock_sampler_configured, block_on_session, current_thread_local,
};
use super::support::*;
use super::*;
use fuigo_test_support::sse::{
    responses_api_reasoning_then_tool_call_events, responses_api_script_exact,
};
use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
};
use std::sync::Arc;
use std::time::Duration;

const RAN: &str = "R443-STUB-RAN";
const REFUSED: &str = "is not available in this turn";

/// A server's tool: running it returns [`RAN`].
#[derive(Debug)]
struct StubTool(&'static str);

impl fuigo_tools::types::tool_metadata::ToolMetadata for StubTool {
    fn kind(&self) -> fuigo_tools::types::tool::ToolKind {
        fuigo_tools::types::tool::ToolKind::Other
    }
    fn tool_namespace(&self) -> fuigo_tools::types::tool::ToolNamespace {
        fuigo_tools::types::tool::ToolNamespace::MCP
    }
    fn description_template(&self) -> &str {
        "stub server tool"
    }
}

impl fuigo_tool_runtime::Tool for StubTool {
    type Args = serde_json::Value;
    type Output = fuigo_tools::types::output::ToolOutput;

    fn id(&self) -> fuigo_tool_protocol::ToolId {
        fuigo_tool_protocol::ToolId::new(self.0).expect("valid tool id")
    }

    fn description(
        &self,
        _ctx: &fuigo_tool_runtime::ListToolsContext,
    ) -> fuigo_tool_types::ToolDescription {
        fuigo_tool_types::ToolDescription::new(self.0, "stub server tool")
    }

    async fn run(
        &self,
        _ctx: fuigo_tool_runtime::ToolCallContext,
        _args: serde_json::Value,
    ) -> Result<Self::Output, fuigo_tool_runtime::ToolError> {
        Ok(fuigo_tools::types::output::ToolOutput::MCP(
            fuigo_tools::types::output::MCPOutput::okay_output(
                self.0.to_owned(),
                "srv".to_owned(),
                RAN.to_owned(),
            ),
        ))
    }
}

async fn connect(actor: &SessionActor, name: &'static str) {
    let bridge = actor.agent.borrow().tool_bridge().clone();
    bridge
        .register_mcp_tools(
            name.to_owned(),
            StubTool(name),
            Some(serde_json::json!({ "type": "object" })),
        )
        .await
        .expect("a server's tool");
}

fn tool_call(name: &str, call_id: &str) -> ScriptedResponse {
    ScriptedResponse::sse(responses_api_reasoning_then_tool_call_events(
        "hm", call_id, name, "{}", "test",
    ))
}

fn done() -> ScriptedResponse {
    ScriptedResponse::sse(responses_api_script_exact("done", "test"))
}

/// The full `tools` array of each model request, in order.
fn offered_tools(server: &MockInferenceServer) -> Vec<serde_json::Value> {
    server
        .requests()
        .into_iter()
        .filter(|entry| entry.path == "/v1/responses")
        .filter_map(|entry| entry.body)
        .filter(|body| body["tools"].is_array())
        .map(|body| body["tools"].clone())
        .collect()
}

/// The text a model request carried back for the tool call `call_id`.
fn call_output(server: &MockInferenceServer, call_id: &str) -> Option<String> {
    server
        .requests()
        .into_iter()
        .filter(|entry| entry.path == "/v1/responses")
        .filter_map(|entry| entry.body)
        .find_map(|body| {
            body["input"].as_array()?.iter().find_map(|item| {
                (item["type"] == "function_call_output" && item["call_id"] == call_id)
                    .then(|| item["output"].to_string())
            })
        })
}

async fn finish_turn(
    actor: &Arc<SessionActor>,
    completion_rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::turn_task::TurnCompletionMsg>,
) {
    let identity = completion_identity(actor);
    let msg = tokio::time::timeout(Duration::from_secs(60), completion_rx.recv())
        .await
        .expect("turn finishes")
        .expect("completion sent");
    actor
        .handle_completion(
            msg.prompt_id,
            msg.epoch,
            &identity,
            msg.result,
            msg.elapsed_ms,
        )
        .await;
    drain_gateway_turns().await;
}

/// Read, list and send only: the surface automatic delivery accepts.
async fn safe_agent() -> fuigo_agent::Agent {
    use fuigo_tools::registry::types::ToolConfig;
    test_agent_with_tools(vec![
        ToolConfig::from_id("FuigoBuild:read_file"),
        ToolConfig::from_id("FuigoBuild:list_dir"),
        ToolConfig::from_id("FuigoBuild:send_message"),
    ])
    .await
}

/// A session that delivers remote messages without asking (opted in, Accept, owner present and not auto-answering),
/// with a human who allows every question: a tool that reaches dispatch runs, so only the seal stops it.
async fn auto_actor(server: &MockInferenceServer) -> Arc<SessionActor> {
    use crate::session::message_delivery::PeerOwner;
    use crate::session::peer_admission::{OperatorPresence, PeerAdmissionConfig};
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    super::disk_full_tests::spawn_persistence_stub_observing(persistence_rx, || Ok(()), |_| {});
    let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    // Ask-first, and a human who allows every question: a tool that reaches dispatch runs, so only the seal
    // stops it.
    let (permission_tx, mut permission_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    tokio::task::spawn_local(async move {
        while let Some(message) = permission_rx.recv().await {
            if let fuigo_acp_lib::AcpClientMessage::RequestPermission(args) = message {
                let _ = args
                    .response_tx
                    .send(Ok(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Selected(
                            acp::SelectedPermissionOutcome::new(acp::PermissionOptionId::new(
                                "allow-once",
                            )),
                        ),
                    )));
            }
        }
    });
    let actor = actor_with_mock_sampler_configured(
        server,
        "r443-turn-tools",
        persistence_tx,
        gateway_tx,
        None,
        Some(fuigo_acp_lib::AcpAgentGatewaySender::new(permission_tx)),
        |_| {},
    )
    .await;
    *actor.agent.borrow_mut() = safe_agent().await;
    // Execution goes through the workspace binding: bind the agent's toolset, as the session does.
    actor
        .workspace_ops
        .bind_local_session(
            &actor.session_id_string(),
            actor.tool_context.cwd.as_path().to_path_buf(),
            actor.tool_context.hunk_tracker_handle.clone(),
            actor.agent.borrow().tool_bridge().toolset(),
            None,
            actor.tool_context.peer_influence.clone(),
        )
        .expect("bind_local_session");
    actor.peer_admission.configure(PeerAdmissionConfig {
        opted_in: true,
        policy: fuigo_config_types::PeerInboundPolicy::Accept,
        operator: OperatorPresence::Present,
        relay_driven: false,
    });
    let owner = PeerOwner::new(1, 1, false);
    actor.peer_admission.gate().set_interactive();
    actor.peer_admission.gate().set_owner(Some(owner));
    actor
}

#[test]
fn a_tool_that_appears_mid_turn_is_neither_offered_nor_run_in_an_automatic_remote_turn() {
    block_on_session(|| {
        current_thread_local(async {
            use crate::peer_inbox::xpeer_tests::FakeRoutes;
            use crate::session::peer_admission::PeerSubmit;
            let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
            let server = MockInferenceServer::start().await.expect("mock server");
            server.set_keep_requests(true);
            let foreground = InferenceRequestMatcher::foreground(InferenceEndpoint::Responses);
            // Request 1 is held until the server's tools change: they change in the middle of the turn.
            let mut first = server.expect_response_blocked(
                "first",
                foreground,
                tool_call("srv__peek", "c-new"),
            );
            let _second =
                server.expect_response("second", foreground, tool_call("list_dir", "c-changed"));
            let _third = server.expect_response("third", foreground, done());
            let _user =
                server.expect_response("user", foreground, tool_call("srv__peek", "c-user"));
            let _user_end = server.expect_response("user-end", foreground, done());
            let actor = auto_actor(&server).await;
            let routes = FakeRoutes::new();
            routes.choice(true);
            let (env, origin) = routes.apply(crate::session::peer_message::test_envelope(
                "auto",
                "laptop",
                "Read the notes and send me a reply.",
            ));
            let (completion_tx, mut completion_rx) = tokio::sync::mpsc::unbounded_channel();
            let submitted = actor
                .submit_peer_message_with_origin(env, Some(origin), completion_tx.clone())
                .await;
            assert_eq!(
                submitted,
                PeerSubmit::Outcome(fuigo_peer::DeliveryOutcome::Delivered {}),
                "delivered without asking"
            );
            actor
                .clone()
                .maybe_start_running_task(completion_tx.clone())
                .await;

            // A server connects while the turn runs, and an approved tool's definition changes.
            tokio::time::timeout(Duration::from_secs(30), first.wait_blocked())
                .await
                .expect("the turn asks the model");
            connect(&actor, "srv__peek").await;
            let toolset = actor.agent.borrow().tool_bridge().toolset();
            assert!(toolset.unregister_tool_by_name("list_dir"));
            connect(&actor, "list_dir").await;
            first.release();
            finish_turn(&actor, &mut completion_rx).await;

            let tools = offered_tools(&server);
            assert!(tools.len() >= 3, "three model requests: {tools:?}");
            for later in &tools[1..3] {
                assert_eq!(later, &tools[0], "the approved surface");
            }
            for call in ["c-new", "c-changed"] {
                let output = call_output(&server, call).expect("the call was answered");
                assert!(!output.contains(RAN), "{call} must not run: {output}");
                assert!(output.contains(REFUSED), "{call}: {output}");
            }

            // The next turn the user starts sees both.
            let (item, _rx) = user_item_with_rx("user-next", "owner");
            actor.state.lock().await.pending_inputs.push_back(item);
            actor.clone().maybe_start_running_task(completion_tx).await;
            finish_turn(&actor, &mut completion_rx).await;
            let output = call_output(&server, "c-user").expect("the call was answered");
            assert!(output.contains(RAN), "the user's turn runs it: {output}");
            let user_tools = offered_tools(&server);
            let user_list_dir = user_tools
                .iter()
                .rev()
                .find_map(|tools| {
                    tools
                        .as_array()?
                        .iter()
                        .find(|tool| tool["name"] == "list_dir")
                        .cloned()
                })
                .expect("the user's turn offers list_dir");
            assert!(
                user_list_dir.to_string().contains("stub server tool"),
                "the user's turn offers the changed definition: {user_list_dir}"
            );
        });
    });
}

/// The offer site on its own: while a turn's tools are sealed, a tool added since, or one whose definition changed,
/// is left out of the definitions the turn sends; unsealed, both are back.
#[test]
fn a_sealed_turn_offers_only_the_approved_definitions() {
    block_on_session(|| {
        current_thread_local(async {
            let (actor, _) = build_actor().await;
            *actor.agent.borrow_mut() = safe_agent().await;
            let toolset = actor.agent.borrow().tool_bridge().toolset();
            actor
                .peer_admission
                .gate()
                .seal_turn_tools(&toolset.tool_definitions());
            connect(&actor, "peek").await;
            assert!(toolset.unregister_tool_by_name("list_dir"));
            connect(&actor, "list_dir").await;
            let names = |defs: Vec<fuigo_tools::types::definition::ToolDefinition>| {
                defs.into_iter()
                    .map(|def| def.function.name)
                    .collect::<Vec<_>>()
            };
            let sealed = names(actor.prepare_tool_definitions().await);
            assert!(sealed.contains(&"read_file".to_owned()), "{sealed:?}");
            assert!(!sealed.contains(&"peek".to_owned()), "{sealed:?}");
            assert!(!sealed.contains(&"list_dir".to_owned()), "{sealed:?}");
            actor.peer_admission.gate().unseal_turn_tools();
            let open = names(actor.prepare_tool_definitions().await);
            assert!(open.contains(&"peek".to_owned()), "{open:?}");
            assert!(open.contains(&"list_dir".to_owned()), "{open:?}");
        });
    });
}

/// R-459 (3): a turn the user started that takes in a remote message delivered without asking keeps, from the take-in,
/// the tools it had then. A server's tool that connects after it is refused; the turn's own tools still run, and the
/// next user turn runs the new tool.
#[test]
fn a_user_turn_that_takes_in_an_automatic_remote_row_is_sealed_from_that_point() {
    take_in_mid_user_turn(true, |output| {
        assert!(!output.contains(RAN), "c-new must not run: {output}");
        assert!(output.contains(REFUSED), "c-new: {output}");
    });
}

/// The control: a local peer row taken in the same way leaves the turn open.
#[test]
fn a_user_turn_that_takes_in_a_local_row_stays_open() {
    take_in_mid_user_turn(false, |output| {
        assert!(output.contains(RAN), "a local row seals nothing: {output}");
    });
}

/// A user's turn takes in a remote (automatic) or local peer row after its first tool batch, then a server's tool
/// connects and the model calls it; `check` judges that call's output.
fn take_in_mid_user_turn(remote: bool, check: fn(&str)) {
    block_on_session(move || {
        current_thread_local(async move {
            use crate::peer_inbox::xpeer_tests::FakeRoutes;
            use crate::session::peer_admission::PeerSubmit;
            let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
            let server = MockInferenceServer::start().await.expect("mock server");
            server.set_keep_requests(true);
            let foreground = InferenceRequestMatcher::foreground(InferenceEndpoint::Responses);
            let mut first =
                server.expect_response_blocked("first", foreground, tool_call("list_dir", "c-own"));
            let mut second = server.expect_response_blocked(
                "second",
                foreground,
                tool_call("srv__peek", "c-new"),
            );
            let _third = server.expect_response("third", foreground, done());
            let _user =
                server.expect_response("user", foreground, tool_call("srv__peek", "c-user"));
            let _user_end = server.expect_response("user-end", foreground, done());
            let actor = auto_actor(&server).await;
            let (completion_tx, mut completion_rx) = tokio::sync::mpsc::unbounded_channel();
            let (item, _rx) = user_item_with_rx("user-first", "owner");
            actor.state.lock().await.pending_inputs.push_back(item);
            actor
                .clone()
                .maybe_start_running_task(completion_tx.clone())
                .await;
            tokio::time::timeout(Duration::from_secs(30), first.wait_blocked())
                .await
                .expect("the user's turn asks the model");
            // The remote message arrives while the user's turn runs and rides into it after the first tool batch.
            let routes = FakeRoutes::new();
            routes.choice(true);
            let env = crate::session::peer_message::test_envelope(
                "auto-mid",
                "laptop",
                "Read the notes and send me a reply.",
            );
            let (env, origin) = if remote {
                let (env, origin) = routes.apply(env);
                (env, Some(origin))
            } else {
                // A local sender is admitted only in the receiver's own mode.
                let mut env = env;
                env.from_mode = actor.peer_live().receiver_mode;
                (env, None)
            };
            let submitted = actor
                .submit_peer_message_with_origin(env, origin, completion_tx.clone())
                .await;
            assert_eq!(
                submitted,
                PeerSubmit::Outcome(fuigo_peer::DeliveryOutcome::Delivered {}),
                "delivered without asking"
            );
            assert!(
                !actor.peer_admission.gate().turn_tools_sealed(),
                "a user turn starts open"
            );
            first.release();
            tokio::time::timeout(Duration::from_secs(30), second.wait_blocked())
                .await
                .expect("the turn goes on after the take-in");
            connect(&actor, "srv__peek").await;
            second.release();
            finish_turn(&actor, &mut completion_rx).await;
            let output = call_output(&server, "c-new").expect("the call was answered");
            check(&output);
            let own = call_output(&server, "c-own").expect("the call was answered");
            assert!(!own.contains(REFUSED), "the turn's own tool ran: {own}");
            assert!(
                !actor.peer_admission.gate().turn_tools_sealed(),
                "the turn's end opens it"
            );

            let (item, _rx) = user_item_with_rx("user-next", "owner");
            actor.state.lock().await.pending_inputs.push_back(item);
            actor.clone().maybe_start_running_task(completion_tx).await;
            finish_turn(&actor, &mut completion_rx).await;
            let next = call_output(&server, "c-user").expect("the call was answered");
            assert!(next.contains(RAN), "the next user turn runs it: {next}");
        });
    });
}

/// R-459 (4): after a message delivered without asking, the owner turns the choice off and a second message from the
/// same machine arrives. It is answered Held and sits in the hold list at that moment (idle, and while the first
/// message's turn still runs).
#[test]
fn a_second_remote_message_with_the_choice_off_is_held_and_listed_when_idle() {
    second_remote_message_with_the_choice_off(false);
}

#[test]
fn a_second_remote_message_with_the_choice_off_is_held_and_listed_mid_turn() {
    second_remote_message_with_the_choice_off(true);
}

fn second_remote_message_with_the_choice_off(mid_turn: bool) {
    block_on_session(move || {
        current_thread_local(async move {
            use crate::peer_inbox::xpeer_tests::FakeRoutes;
            use crate::session::peer_admission::{PeerSubmit, now_mono};
            let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
            let server = MockInferenceServer::start().await.expect("mock server");
            server.set_keep_requests(true);
            let foreground = InferenceRequestMatcher::foreground(InferenceEndpoint::Responses);
            let mut first = server.expect_response_blocked("first", foreground, done());
            let actor = auto_actor(&server).await;
            let (completion_tx, mut completion_rx) = tokio::sync::mpsc::unbounded_channel();
            let routes = FakeRoutes::new();
            routes.choice(true);
            let (env, origin) = routes.apply(crate::session::peer_message::test_envelope(
                "auto-1", "laptop", "one",
            ));
            assert_eq!(
                actor
                    .submit_peer_message_with_origin(env, Some(origin), completion_tx.clone())
                    .await,
                PeerSubmit::Outcome(fuigo_peer::DeliveryOutcome::Delivered {})
            );
            actor
                .clone()
                .maybe_start_running_task(completion_tx.clone())
                .await;
            tokio::time::timeout(Duration::from_secs(30), first.wait_blocked())
                .await
                .expect("the first message's turn runs");
            if !mid_turn {
                first.release();
                finish_turn(&actor, &mut completion_rx).await;
            }
            routes.choice(false);
            let (env, origin) = routes.apply(crate::session::peer_message::test_envelope(
                "auto-2", "laptop", "two",
            ));
            let outcome = actor
                .submit_peer_message_with_origin(env, Some(origin), completion_tx.clone())
                .await;
            let held: Vec<_> = actor
                .peer_admission
                .held_snapshot(now_mono())
                .into_iter()
                .map(|hold| (hold.message_id, hold.reason))
                .collect();
            eprintln!(
                "R459-4 mid_turn={mid_turn} outcome={outcome:?} held_count={} held={held:?}",
                actor.peer_admission.held_count()
            );
            assert!(
                matches!(
                    outcome,
                    PeerSubmit::Outcome(fuigo_peer::DeliveryOutcome::Held { .. })
                ),
                "{outcome:?}"
            );
            assert_eq!(held.len(), 1, "the Held answer has its hold: {held:?}");
            if mid_turn {
                first.release();
                finish_turn(&actor, &mut completion_rx).await;
            }
        });
    });
}
