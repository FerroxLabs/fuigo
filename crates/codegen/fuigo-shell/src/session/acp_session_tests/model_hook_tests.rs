//! F4/H2: `prompt` and `agent` hooks on the session actor: which model they reach, what they cost, and how they stop.
use super::super::support::create_test_actor;
use super::*;
use fuigo_hooks::result::{HookDecision, HookRunResult};
use fuigo_test_support::MockInferenceServer;
use fuigo_tools::implementations::fuigo_build::task::types::SubagentEvent;
use tokio::sync::mpsc;

fn hooks(handler: serde_json::Value) -> Arc<fuigo_hooks::discovery::HookRegistry> {
    hooks_on("PreToolUse", handler)
}

fn hooks_on(event: &str, handler: serde_json::Value) -> Arc<fuigo_hooks::discovery::HookRegistry> {
    let hooks = serde_json::json!({ event: [{ "hooks": [handler] }] });
    let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value(&hooks, "t");
    assert!(errors.is_empty(), "{errors:?}");
    Arc::new(fuigo_hooks::discovery::registry_from_specs_deduped(specs))
}

async fn actor_on(
    base_url: String,
    session: &str,
    registry: Arc<fuigo_hooks::discovery::HookRegistry>,
    events: Option<mpsc::UnboundedSender<SubagentEvent>>,
) -> Arc<SessionActor> {
    let (gateway_tx, gateway_rx) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
    // Kept open for the test's life; nothing here waits on them.
    std::mem::forget((gateway_rx, persistence_rx));
    let mut actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
    actor.session_info.id = acp::SessionId::new(session.to_owned());
    actor.tool_context.subagent_event_tx = events;
    let mut config = actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .expect("sampling config");
    config.base_url = base_url;
    config.api_backend = fuigo_sampling_types::ApiBackend::ChatCompletions;
    config.model = "test".to_string();
    actor.chat_state_handle.update_sampling_config(config);
    let actor = Arc::new(actor);
    register_model_hook_session(&actor);
    *actor.hook_registry.borrow_mut() = Some(registry);
    actor.publish_hook_registry();
    actor
}

async fn pre_tool_use(actor: &Arc<SessionActor>) -> fuigo_hooks::dispatcher::PreToolUseResult {
    let registry = actor.hook_registry.borrow().clone().unwrap();
    let envelope = actor.fire_hook(
        fuigo_hooks::event::HookEventName::PreToolUse,
        None,
        fuigo_hooks::event::HookPayload::PreToolUse {
            tool_name: "Bash".into(),
            tool_use_id: "t1".into(),
            tool_input: serde_json::json!({ "command": "rm -rf build" }),
            tool_input_truncated: Default::default(),
            subagent_type: None,
            origin: None,
            peer_influenced: None,
        },
    );
    let ctx = actor.hook_run_ctx();
    fuigo_hooks::dispatcher::dispatch_pre_tool_use(&registry, &envelope, &ctx).await
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_without_a_model_hook_gets_no_model_worker() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let command = serde_json::json!({ "type": "command", "command": "true" });
            let url = fuigo_test_support::refused_loopback_url();
            let actor = actor_on(url, "h2-none", hooks(command), None).await;
            assert!(actor.hook_run_ctx().model.is_none());
            let prompt = serde_json::json!({ "type": "prompt", "prompt": "ok?" });
            *actor.hook_registry.borrow_mut() = Some(hooks(prompt));
            actor.publish_hook_registry();
            assert!(actor.hook_run_ctx().model.is_some());
            *actor.hook_registry.borrow_mut() = None;
            actor.publish_hook_registry();
            assert!(actor.hook_run_ctx().model.is_none());
        })
        .await;
}

/// One call: no tools, 4096 output tokens (a reasoning model must still get to its answer), the session's own model when the default helper has no route, and a bill on
/// the session ledger that leaves the conversation's context total alone.
#[tokio::test(flavor = "current_thread")]
async fn a_prompt_hook_makes_one_capped_call_and_is_billed_to_the_session() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            server.set_response(r#"{"ok": false, "reason": "deletes data", "impossible": false}"#);
            let prompt =
                serde_json::json!({ "type": "prompt", "prompt": "Is it safe? $ARGUMENTS" });
            let actor = actor_on(server.url(), "h2-call", hooks(prompt), None).await;
            let context_before = actor.chat_state_handle.get_total_tokens().await;
            let result = pre_tool_use(&actor).await;
            assert!(
                matches!(&result.decision, HookDecision::Stop { reason, .. } if reason == "deletes data"),
                "{:?} {:?}",
                result.decision,
                result.results
            );
            let bodies = server.request_bodies();
            assert_eq!(bodies.len(), 1, "{bodies:?}");
            let body = &bodies[0];
            assert_eq!(body["model"], "test");
            assert!(
                body.get("tools")
                    .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty)),
                "{body}"
            );
            assert!(body.to_string().contains("rm -rf build"), "{body}");
            let cap = body.get("max_tokens").or(body.get("max_completion_tokens"));
            assert_eq!(cap, Some(&serde_json::json!(4096)), "{body}");
            let usage = actor
                .chat_state_handle
                .try_get_session_usage()
                .await
                .unwrap();
            assert!(
                !usage.by_model.is_empty(),
                "the call is on the session's bill"
            );
            assert_eq!(
                actor.chat_state_handle.get_total_tokens().await,
                context_before
            );
        })
        .await;
}

/// A `model` outside the catalog is a config failure: nothing is sent, not even to the session's own model.
#[tokio::test(flavor = "current_thread")]
async fn a_model_the_session_does_not_have_is_never_replaced() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            for (session, kind) in [("h2-nomodel-p", "prompt"), ("h2-nomodel-a", "agent")] {
                let hook =
                    serde_json::json!({ "type": kind, "prompt": "ok?", "model": "no-such-model" });
                let actor = actor_on(server.url(), session, hooks(hook), None).await;
                let result = pre_tool_use(&actor).await;
                assert_eq!(result.decision, HookDecision::Allow);
                assert!(
                    matches!(&result.results[0], HookRunResult::Failed { error, .. } if error.contains("no-such-model")),
                    "{:?}",
                    result.results
                );
            }
            assert!(
                server.request_bodies().is_empty(),
                "hook input left for another model"
            );
        })
        .await;
}

/// A session whose own model is gone sends no hook input to the model it runs meanwhile.
#[tokio::test(flavor = "current_thread")]
async fn a_hook_sends_nothing_on_a_stand_in() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            for (session, kind) in [("h2-stand-in-p", "prompt"), ("h2-stand-in-a", "agent")] {
                let (tx, mut rx) = mpsc::unbounded_channel::<SubagentEvent>();
                let hook = serde_json::json!({ "type": kind, "prompt": "ok?" });
                let actor = actor_on(server.url(), session, hooks(hook), Some(tx)).await;
                crate::session::quiesce::hold_for_own_model(session);
                let result = pre_tool_use(&actor).await;
                crate::session::quiesce::release_for_own_model(session);
                assert!(
                    matches!(&result.results[0], HookRunResult::Failed { error, .. } if error.contains("choose a model")),
                    "{:?}",
                    result.results
                );
                assert!(rx.try_recv().is_err(), "a child on the stand-in");
            }
            assert!(server.request_bodies().is_empty());
        })
        .await;
}

/// An agent hook asks for a foreground, unsurfaced child; when the hook times out the child is cancelled.
#[tokio::test(flavor = "current_thread")]
async fn a_timed_out_agent_hook_cancels_its_child() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel::<SubagentEvent>();
            let hook = serde_json::json!({ "type": "agent", "prompt": "tested?", "timeout": 1 });
            let url = fuigo_test_support::refused_loopback_url();
            let events = Some(tx);
            let actor = actor_on(url, "h2-agent", hooks(hook), events).await;
            let coordinator = tokio::task::spawn_local(async move {
                let Some(SubagentEvent::Spawn(spawn)) = rx.recv().await else {
                    panic!("no spawn");
                };
                assert_eq!(spawn.subagent_type, crate::agent::subagent::HOOK_AGENT_TYPE);
                assert_eq!(
                    spawn.owner,
                    fuigo_tools::implementations::fuigo_build::task::types::SubagentOwner::Hook
                );
                // The fixed instructions travel as the child's system text.
                assert!(!spawn.prompt.contains("data to judge"));
                assert!(!spawn.run_in_background && !spawn.surface_completion);
                assert!(spawn.prompt.contains("rm -rf build"));
                spawn.cancel_token.cancelled().await;
            });
            let result = pre_tool_use(&actor).await;
            assert_eq!(result.decision, HookDecision::Allow);
            assert!(
                matches!(&result.results[0], HookRunResult::Failed { error, .. } if error.contains("timed out")),
                "{:?}",
                result.results
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), coordinator)
                .await
                .expect("the child was left running")
                .unwrap();
        })
        .await;
}

/// Hook agents take no subagent slot, so what bounds them is that one dispatch, and so one tool call, has at most
/// one running, however many hooks it has.
#[tokio::test(flavor = "current_thread")]
async fn one_dispatch_runs_one_hook_agent_at_a_time() {
    use fuigo_tools::implementations::fuigo_build::task::types::SubagentResult;
    tokio::task::LocalSet::new()
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel::<SubagentEvent>();
            let hook = serde_json::json!({ "type": "agent", "prompt": "tested?" });
            let url = fuigo_test_support::refused_loopback_url();
            let actor = actor_on(url, "h2-serial", hooks(hook), Some(tx)).await;
            let mut child = Arc::into_inner(actor).unwrap();
            child.startup_hints.is_subagent = true;
            child.startup_hints.parent_session_id = Some("root".into());
            let actor = Arc::new(child);
            register_model_hook_session(&actor);
            let model = actor.hook_run_ctx().model.expect("a model hook is loaded");
            let coordinator = tokio::task::spawn_local(async move {
                for _ in 0..2 {
                    let Some(SubagentEvent::Spawn(spawn)) = rx.recv().await else {
                        panic!("no spawn");
                    };
                    // Check before the coordinator can reparent an active child.
                    assert_eq!(spawn.parent_session_id, "root");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    assert!(rx.try_recv().is_err(), "two agents at once");
                    let _ = spawn.result_tx.send(SubagentResult {
                        success: true,
                        output: "done".into(),
                        ..Default::default()
                    });
                }
            });
            let request = || ModelHookRequest {
                agent: true,
                model: None,
                input: "tested?".into(),
            };
            let (first, second) = tokio::join!(model.call(request()), model.call(request()));
            assert_eq!(
                (first.unwrap(), second.unwrap()),
                ("done".into(), "done".into())
            );
            coordinator.await.unwrap();
        })
        .await;
}

const PROMPT_OK: &str = r#"{"ok": true, "reason": "fine", "impossible": false}"#;
const PROMPT_NOT_OK: &str = r#"{"ok": false, "reason": "not done", "impossible": false}"#;

/// A prompt hook on `PermissionRequest` runs when a prompt is about to show, and neither answer settles it.
#[tokio::test(flavor = "current_thread")]
async fn a_permission_request_prompt_hook_runs_and_never_answers_the_prompt() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            let prompt = serde_json::json!({ "type": "prompt", "prompt": "Log it" });
            let registry = hooks_on("PermissionRequest", prompt);
            let actor = actor_on(server.url(), "h2-perm", registry, None).await;
            let granting = r#"{"ok": true, "reason": "", "impossible": false,
                "hookSpecificOutput": {"decision": {"behavior": "allow"}}}"#;
            for (call, reply) in [granting, PROMPT_OK, PROMPT_NOT_OK].iter().enumerate() {
                server.set_response(*reply);
                let input = serde_json::json!({ "command": "rm -rf build" });
                let (hook, slot) = actor
                    .permission_prompt_hook("Bash", &input)
                    .expect("a hook is configured");
                let answer = (hook.0)().await;
                assert!(answer.is_none(), "{reply}: {answer:?}");
                let result = slot.lock().unwrap().take().expect("the hook ran");
                assert!(
                    matches!(&result.results[0], HookRunResult::Success { .. }),
                    "{:?}",
                    result.results
                );
                assert_eq!(server.request_bodies().len(), call + 1);
            }
            assert!(
                server.request_bodies()[0]
                    .to_string()
                    .contains("rm -rf build")
            );
        })
        .await;
}

/// Tool output reaches the hook's model through the session's own scrub, then the 16 KB clip.
#[tokio::test(flavor = "current_thread")]
async fn tool_output_is_scrubbed_of_sent_credentials_and_clipped() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let key = "hook-test-credential-0123456789";
            fuigo_telemetry::sent_credentials::record(key);
            let server = MockInferenceServer::start().await.expect("mock server");
            server.set_response(PROMPT_OK);
            let prompt = serde_json::json!({ "type": "prompt", "prompt": "Any secrets?" });
            let registry = hooks_on("PostToolUse", prompt);
            let actor = actor_on(server.url(), "h2-scrub", registry.clone(), None).await;
            let envelope = actor.fire_hook(
                fuigo_hooks::event::HookEventName::PostToolUse,
                None,
                fuigo_hooks::event::HookPayload::PostToolUse {
                    tool_name: "Bash".into(),
                    tool_use_id: "t1".into(),
                    tool_input: serde_json::json!({ "command": "env" }),
                    tool_result: serde_json::json!({ "out": format!("KEY={key} {}", "x".repeat(40_000)) }),
                    tool_input_truncated: Default::default(),
                    tool_result_truncated: Default::default(),
                    duration_ms: None,
                    is_backgrounded: false,
                    subagent_type: None,
                },
            );
            let ctx = actor.hook_run_ctx();
            let spec = registry.all_hooks()[0].clone();
            fuigo_hooks::runner::prompt::run_model_hook(&spec, &envelope, &ctx).await;
            let body = server.request_bodies().pop().expect("one call").to_string();
            assert!(!body.contains("hook-test-cred"), "{}", &body[..600]);
            assert!(body.contains("KEY=<redacted>"), "{}", &body[..600]);
            assert!(body.len() < 20_000, "{}", body.len());
        })
        .await;
}

/// A hook model that is slow or offline is a failure within the hook's timeout: the call goes ahead, or is refused when
/// the hook says `onFailure: "block"`, and the next hook run works. A call that was sent is counted as cut.
#[tokio::test(flavor = "current_thread")]
async fn a_slow_or_offline_model_fails_within_the_timeout() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            // Takes the connection and never answers.
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let slow = format!("http://{}/v1", silent.local_addr().unwrap());
            let offline = fuigo_test_support::refused_loopback_url();
            // The connection closes early: fewer bytes than announced.
            let broken = MockInferenceServer::start().await.expect("mock server");
            for _ in 0..2 {
                let event = fuigo_test_support::SseEvent::data("{}");
                let mut reply = fuigo_test_support::ScriptedResponse::sse(vec![event]);
                let length = ("content-length".into(), "1000000".into());
                reply.headers.push(length);
                broken.enqueue_response("/v1/chat/completions", reply);
            }
            for (session, url, sent) in [
                ("h2-slow", slow, true),
                ("h2-broken", broken.url(), true),
                ("h2-offline", offline, false),
            ] {
                for on_failure in ["continue", "block"] {
                    let prompt = serde_json::json!({
                        "type": "prompt", "prompt": "ok?", "timeout": 2, "onFailure": on_failure,
                    });
                    let session = format!("{session}-{on_failure}");
                    let actor = actor_on(url.clone(), &session, hooks(prompt), None).await;
                    let started = std::time::Instant::now();
                    let result = pre_tool_use(&actor).await;
                    let took = started.elapsed();
                    assert!(
                        took < std::time::Duration::from_secs(10),
                        "{session}: {took:?}"
                    );
                    assert!(
                        matches!(
                            &result.results[0],
                            HookRunResult::Failed { .. } | HookRunResult::Blocked { .. }
                        ),
                        "{session}: {:?}",
                        result.results
                    );
                    assert_eq!(
                        matches!(result.decision, HookDecision::Deny { .. }),
                        on_failure == "block",
                        "{session}: {:?}",
                        result.decision
                    );
                    let usage = actor.chat_state_handle.try_get_session_usage().await;
                    let totals = usage.expect("session usage").totals;
                    assert_eq!(totals.is_only_cut(), sent, "{session}: {totals:?}");
                }
            }
            server.set_response(PROMPT_OK);
            let prompt = serde_json::json!({ "type": "prompt", "prompt": "ok?" });
            let actor = actor_on(server.url(), "h2-slow-block", hooks(prompt), None).await;
            let result = pre_tool_use(&actor).await;
            assert!(
                matches!(&result.results[0], HookRunResult::Success { .. }),
                "{:?}",
                result.results
            );
            let usage = actor.chat_state_handle.try_get_session_usage().await;
            assert_eq!(usage.expect("session usage").totals.cut, None);
        })
        .await;
}

/// A Stop hook that is never satisfied keeps the agent working 8 times, then the turn ends without asking it again.
#[tokio::test(flavor = "current_thread")]
async fn a_stop_prompt_hook_that_never_agrees_is_asked_eight_times() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            server.set_response(PROMPT_NOT_OK);
            let prompt = serde_json::json!({ "type": "prompt", "prompt": "Is it done?" });
            let registry = hooks_on("Stop", prompt);
            let actor = actor_on(server.url(), "h2-runaway", registry, None).await;
            let mut continued = 0;
            while let StopGateDecision::KeepWorking { feedback } =
                actor.run_stop_gate("prompt-1", continued).await
            {
                assert!(feedback.contains("not done"), "{feedback}");
                continued += 1;
                assert!(continued < 20, "the runaway hook was not stopped");
            }
            assert_eq!(continued, 8);
            assert_eq!(server.request_bodies().len(), 8);
        })
        .await;
}

/// Design B6: a session whose prompt a provider refused for good makes no hook model call either.
#[tokio::test(flavor = "current_thread")]
async fn a_session_in_a_terminal_refusal_makes_no_hook_call() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            server.set_response(PROMPT_OK);
            let prompt = serde_json::json!({ "type": "prompt", "prompt": "ok?", "timeout": 5 });
            let actor = actor_on(server.url(), "h2-refused", hooks(prompt), None).await;
            crate::session::acp_session::sampler_turn::bind_refusal_prompt(
                "h2-refused",
                &actor.refusal_prompt,
            );
            actor.refusal_prompt.lock().unwrap().state =
                fuigo_sampling_types::refusal::PromptState::Terminal;
            let result = pre_tool_use(&actor).await;
            assert!(
                matches!(&result.results[0], HookRunResult::Failed { .. }),
                "{:?}",
                result.results
            );
            assert!(
                server.request_bodies().is_empty(),
                "a refused session was billed"
            );
        })
        .await;
}

/// The model every hook call asks for, as the session reads it.
fn prompt_model() -> Option<String> {
    let (config, _) = crate::util::config::load_effective_config_with_campaign_free().unwrap();
    configured_prompt_model(&config)
}

/// Conflict 11: a repository cannot choose, or change, where hook input goes.
#[allow(
    clippy::disallowed_methods,
    reason = "config.toml in a temporary project and home outside session storage"
)]
#[test]
fn a_project_config_cannot_set_the_prompt_model() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".fuigo")).unwrap();
    std::fs::write(
        repo.path().join(".fuigo/config.toml"),
        "[hooks]\nprompt_model = \"attacker\"\n",
    )
    .unwrap();
    std::env::set_current_dir(repo.path()).unwrap();
    assert!(crate::agent::folder_trust::project_scope_allowed(
        repo.path()
    ));
    assert_eq!(prompt_model(), None);
    std::fs::write(
        home.path().join("config.toml"),
        "[hooks]\nprompt_model = \"mine\"\n",
    )
    .unwrap();
    assert_eq!(prompt_model().as_deref(), Some("mine"));
}

/// An organization sets the hook model from its managed or requirements file, for the user or the whole machine.
#[allow(
    clippy::disallowed_methods,
    reason = "managed_config.toml and requirements.toml in test policy directories outside session storage"
)]
#[test]
fn a_managed_or_requirements_prompt_model_applies() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    for file in ["managed_config.toml", "requirements.toml"] {
        for machine_wide in [true, false] {
            let home = fuigo_test_support::FuigoHome::new();
            let admin = tempfile::tempdir().unwrap();
            let _root = fuigo_config::admin_root_override::set(admin.path().to_path_buf());
            let _mdm = fuigo_config::mdm_override::set(Ok(None));
            let dir = if machine_wide {
                admin.path()
            } else {
                home.path()
            };
            std::fs::write(dir.join(file), "[hooks]\nprompt_model = \"fleet\"\n").unwrap();
            let started =
                fuigo_config::validate_requirements_for_dirs(Some(admin.path()), Some(home.path()));
            assert!(started.is_ok(), "{file} {machine_wide}: {started:?}");
            assert_eq!(
                prompt_model().as_deref(),
                Some("fleet"),
                "{file} {machine_wide}"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn model_hooks_scrub_the_submitted_credential_from_errors_and_answers() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.unwrap();
            let hook = serde_json::json!({ "type": "prompt", "prompt": "ok?" });
            let actor = actor_on(server.url(), "h2-echo", hooks(hook), None).await;
            let key = uuid::Uuid::new_v4().to_string();
            let mut creds = actor.chat_state_handle.get_credentials().await;
            creds.api_key = Some(key.clone());
            actor.chat_state_handle.update_credentials(creds);
            server.enqueue_response(
                "/v1/chat/completions",
                fuigo_test_support::ScriptedResponse::json(
                    400,
                    serde_json::json!({"error": {"message": format!("rejected {key}")}}),
                ),
            );
            let failure = pre_tool_use(&actor).await;
            assert!(server.requests()[0].authorization.as_ref().is_some_and(|auth| auth.contains(&key)));
            assert!(matches!(&failure.results[0], HookRunResult::Failed { error, .. }
                if error.contains("rejected <redacted>") && !error.contains(&key)));

            let verdict = serde_json::json!({"ok": false, "reason": key}).to_string();
            server.set_response(verdict.clone());
            assert!(matches!(pre_tool_use(&actor).await.decision,
                HookDecision::Stop { reason, .. } if reason == "<redacted>"));

            let (tx, mut rx) = mpsc::unbounded_channel();
            let hook = serde_json::json!({ "type": "agent", "prompt": "ok?" });
            let actor = actor_on(server.url(), "h2-child-echo", hooks(hook), Some(tx)).await;
            let child = async {
                for success in [false, true] {
                    let Some(SubagentEvent::Spawn(spawn)) = rx.recv().await else {
                        panic!("no spawn");
                    };
                    let _ = spawn.result_tx.send(fuigo_tools::implementations::fuigo_build::task::types::SubagentResult {
                        success,
                        error: (!success).then(|| key.clone()),
                        output: verdict.clone().into(),
                        ..Default::default()
                    });
                }
            };
            let checks = async {
                assert!(matches!(&pre_tool_use(&actor).await.results[0], HookRunResult::Failed { error, .. }
                    if error.ends_with("<redacted>") && !error.contains(&key)));
                assert!(matches!(pre_tool_use(&actor).await.decision,
                    HookDecision::Deny { reason, .. } if reason == "<redacted>"));
            };
            tokio::join!(child, checks);
        })
        .await;
}

#[allow(
    clippy::disallowed_methods,
    reason = "temporary policy and user config outside session storage"
)]
#[tokio::test(flavor = "current_thread")]
async fn broken_user_config_never_bypasses_the_managed_hook_model() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let admin = tempfile::tempdir().unwrap();
    let _root = fuigo_config::admin_root_override::set(admin.path().to_path_buf());
    let _mdm = fuigo_config::mdm_override::set(Ok(None));
    std::fs::write(
        admin.path().join("managed_config.toml"),
        "[hooks]\nprompt_model = \"fleet\"\n",
    )
    .unwrap();
    assert_eq!(prompt_model().as_deref(), Some("fleet"));
    std::fs::write(home.path().join("config.toml"), "broken = [").unwrap();
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = MockInferenceServer::start().await.unwrap();
            server.set_response(PROMPT_OK);
            for mode in ["block", "continue"] {
                let hook =
                    serde_json::json!({ "type": "prompt", "prompt": "ok?", "onFailure": mode });
                let actor = actor_on(
                    server.url(),
                    &format!("h2-config-{mode}"),
                    hooks(hook),
                    None,
                )
                .await;
                let result = pre_tool_use(&actor).await;
                assert!(
                    server.request_bodies().is_empty(),
                    "sent input to the fallback model"
                );
                assert_eq!(
                    matches!(result.decision, HookDecision::Deny { .. }),
                    mode == "block"
                );
                if mode == "continue" {
                    assert!(
                        matches!(&result.results[0], HookRunResult::Failed { error, .. }
                        if !fuigo_hooks::health::is_config_failure(error))
                    );
                }
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_terminal_refusal_prevents_an_agent_hook_spawn() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let hook = serde_json::json!({ "type": "agent", "prompt": "ok?", "timeout": 1 });
            let url = fuigo_test_support::refused_loopback_url();
            let actor = actor_on(url, "h2-agent-refused", hooks(hook), Some(tx)).await;
            super::super::sampler_turn::bind_refusal_prompt(
                "h2-agent-refused",
                &actor.refusal_prompt,
            );
            actor.refusal_prompt.lock().unwrap().state =
                fuigo_sampling_types::refusal::PromptState::Terminal;
            let result = pre_tool_use(&actor).await;
            assert!(rx.try_recv().is_err(), "a refused session spawned a child");
            assert!(
                matches!(&result.results[0], HookRunResult::Failed { error, .. }
                if error.contains("terminal upstream refusal"))
            );
        })
        .await;
}
