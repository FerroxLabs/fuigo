//! F1/E (design F1 §3.4, §9 row E): nesting policy, explicit model over fork, and workflow isolation that fails closed.

use super::*;
use fuigo_build::task::types::{SubagentOwner, SubagentRequest};
use fuigo_sampling_types::conversation::ConversationItem;
use fuigo_sampling_types::{AssistantItem, rs};
use std::collections::HashMap;

fn request(owner: SubagentOwner, fork_context: bool, model: Option<&str>) -> SubagentRequest {
    let runtime_overrides = fuigo_build::task::types::SubagentRuntimeOverrides {
        model: model.map(str::to_string),
        ..Default::default()
    };
    SubagentRequest {
        id: "f1e".into(),
        prompt: "p".into(),
        description: "d".into(),
        subagent_type: "general-purpose".into(),
        parent_session_id: "parent".into(),
        parent_prompt_id: None,
        resume_from: None,
        cwd: None,
        runtime_overrides,
        run_in_background: false,
        surface_completion: false,
        await_to_completion: false,
        fork_context,
        owner,
        cancel_token: tokio_util::sync::CancellationToken::new(),
        tool_call_id: None,
    }
}

fn reasoning() -> ConversationItem {
    ConversationItem::Reasoning(rs::ReasoningItem {
        id: "r".to_string(),
        summary: vec![],
        content: None,
        encrypted_content: Some("sig".to_string()),
        status: None,
    })
}

fn assistant(text: &str) -> ConversationItem {
    ConversationItem::Assistant(AssistantItem {
        content: text.into(),
        tool_calls: vec![],
        model_id: None,
        model_fingerprint: None,
        reasoning_effort: None,
        output_order: None,
    })
}

#[test]
fn workflow_children_never_nest_and_task_and_loop_children_are_unchanged() {
    let workflow = SubagentOwner::workflow("run-1");
    // `max_depth = 2`: a first-level task child keeps the task tool, a workflow-owned one does not.
    assert!(child_may_nest(1, 2, &SubagentOwner::Task));
    assert!(!child_may_nest(1, 2, &workflow));
    // A scheduler-loop child runs at `spawn_depth: Some(0)` and keeps the task tool as today.
    assert!(child_may_nest(0, 2, &SubagentOwner::Task));
    assert!(child_may_nest(0, 1, &SubagentOwner::Task));
    // `max_depth = 1` (the default): no first-level child nests.
    assert!(!child_may_nest(1, 1, &SubagentOwner::Task));
    assert!(!child_may_nest(1, 1, &workflow));
}

#[test]
fn explicit_model_beats_a_fork_and_a_fork_without_one_keeps_the_parent_model() {
    let workflow = SubagentOwner::workflow("run-1");
    assert!(fork_pins_parent_model(&request(
        workflow.clone(),
        true,
        None
    )));
    assert!(!fork_pins_parent_model(&request(
        workflow,
        true,
        Some("other-backend-model")
    )));
    assert!(!fork_pins_parent_model(&request(
        SubagentOwner::Task,
        false,
        None
    )));
}

#[test]
fn cross_backend_fork_drops_reasoning_and_shrinks_the_prefix() {
    let items = vec![
        assistant("a"),
        reasoning(),
        assistant("b"),
        reasoning(),
        assistant("c"),
    ];
    let (out, prefix) = strip_fork_reasoning(items, 3);
    assert_eq!(out.len(), 3);
    assert!(
        !out.iter()
            .any(|i| matches!(i, ConversationItem::Reasoning(_)))
    );
    assert_eq!(prefix, 2, "one reasoning block sat inside the prefix");
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create folders in a test-owned temp dir"
)]
#[test]
fn isolation_root_must_be_disjoint_from_the_source() {
    let temp = tempfile::tempdir().unwrap();
    for git in [true, false] {
        let base = temp.path().join(if git { "git" } else { "plain" });
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        if git {
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::create_dir_all(repo.join(".worktrees/x")).unwrap();
        }
        let outside = base.join("worktrees/candidate");
        std::fs::create_dir_all(&outside).unwrap();
        let sources: [&Path; 1] = [&repo];
        for refused in [
            repo.clone(),
            repo.join("sub"),
            repo.join(".git"),
            repo.join(".worktrees/x"),
            base.clone(),
        ] {
            if !refused.exists() {
                continue;
            }
            let msg = isolation_root_overlap(&refused, &sources)
                .unwrap_or_else(|| panic!("{} must be refused", refused.display()));
            assert!(msg.starts_with("isolated worktree unavailable:"), "{msg}");
        }
        assert_eq!(isolation_root_overlap(&outside, &sources), None);
    }
}

/// The git builder's default destination (`<fuigo_home>/worktrees/<slug>/subagent-<id>`) is not refused.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create folders in a test-owned temp dir"
)]
#[test]
fn default_worktree_destination_is_disjoint_from_the_source() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    fuigo_test_utils::git::init_git_repo(&repo);
    let dest = crate::session::worktree::worktree_base_dir_for_source(&repo)
        .unwrap()
        .join("subagent-f1e");
    assert_eq!(
        isolation_root_overlap(&dest, &[&repo]),
        None,
        "{}",
        dest.display()
    );
}

/// F1/E (R-3, §9 row E): with `max_depth = 2` a depth-1 session's 9th spawn is refused with the budget message, per
/// spawner; depth-0 spawners (top level, loop children) are never charged, so at `max_depth = 1` it never fires.
#[test]
fn nested_spawner_budget_refuses_the_ninth_spawn() {
    let limit = || 8;
    for n in 1..=8 {
        charge_spawn_budget(Some("f1e-budget-a"), 2, limit)
            .unwrap_or_else(|e| panic!("spawn {n}: {e}"))
            .keep();
    }
    let refused = charge_spawn_budget(Some("f1e-budget-a"), 2, limit)
        .err()
        .expect("9th spawn refused");
    assert!(refused.contains("spawn budget exhausted"), "{refused}");
    assert!(
        charge_spawn_budget(Some("f1e-budget-b"), 2, limit).is_ok(),
        "budgets are per spawner"
    );
    for _ in 0..20 {
        charge_spawn_budget(Some("f1e-budget-root"), 1, || unreachable!())
            .expect("depth-1 children are not charged")
            .keep();
        charge_spawn_budget(None, 3, || unreachable!())
            .expect("no spawner, no charge")
            .keep();
    }
}

/// R-18 (b): a fork changes reasoning hands when the backend differs OR the model family changes, the model switch's
/// test (`agent/handlers/model_switch.rs`); same family on the same backend keeps them, as does an unknown family.
#[test]
fn same_backend_cross_family_fork_drops_reasoning() {
    let entry = |slug: &str, family: Option<&str>| {
        let mut e = crate::agent::config::ModelEntry::fallback(slug, &Default::default());
        e.info.model_family = family.map(str::to_owned);
        (slug.to_owned(), e)
    };
    let models: indexmap::IndexMap<_, _> = [
        entry("a-1", Some("fam-a")),
        entry("a-2", Some("fam-a")),
        entry("b-1", Some("fam-b")),
        entry("x-1", None),
    ]
    .into_iter()
    .collect();
    let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(HashMap::new());
    ctx.models_manager = crate::agent::models::ModelsManager::new(
        None,
        models,
        acp::ModelId::new("a-1"),
        ctx.auth_manager.clone(),
        crate::agent::config::Config::default(),
    );
    let cfg = ctx.sampling_config.clone();
    let drops = |p: &str, c: &str, child_cfg: &fuigo_sampler::SamplerConfig| {
        let (p, c) = (
            acp::ModelId::new(p.to_owned()),
            acp::ModelId::new(c.to_owned()),
        );
        fork_drops_reasoning(&ctx, (&cfg, &p), (child_cfg, &c))
    };
    assert!(drops("a-1", "b-1", &cfg), "same backend, other family");
    assert!(!drops("a-1", "a-2", &cfg), "same backend, same family");
    assert!(
        !drops("a-1", "x-1", &cfg),
        "unknown family keeps reasoning, as the switch does"
    );
    let mut other_backend = cfg.clone();
    other_backend.api_backend = fuigo_sampling_types::ApiBackend::Messages;
    assert!(drops("a-1", "a-2", &other_backend), "other backend");
}

// ---- R-18 (f): the real request path. A coordinator runs `run_shell_child` for each spawn, so every assertion below
// is on what the production function returns and writes, not on an extracted predicate.

mod real_path {
    use super::*;
    use fuigo_build::task::backend::{ChannelBackend, SubagentBackend};
    use fuigo_build::task::coordinator::{
        ChildCompletion, ChildRunOutput, ChildRunRequest, ChildRunner, CoordinatorConfig,
        LocalBoxFuture, SubagentCoordinator,
    };
    use fuigo_build::task::types::{
        SubagentDescribeOutcome, SubagentResult, SubagentValidateTypeOutcome,
    };
    use fuigo_tool_types::SubagentIsolationMode;

    const WAIT: std::time::Duration = std::time::Duration::from_secs(60);

    struct RealRunner {
        hook: Option<String>,
        mock: Option<String>,
        parent: String,
        cwd: PathBuf,
    }

    impl ChildRunner for RealRunner {
        type Control = super::super::ShellChildRuntime;
        type CompletionData = ShellCompletionData;
        type RunFuture = LocalBoxFuture<ChildRunOutput<ShellCompletionData>>;
        type ValidateFuture = LocalBoxFuture<SubagentValidateTypeOutcome>;
        type DescribeFuture = LocalBoxFuture<SubagentDescribeOutcome>;
        fn run(&self, run: ChildRunRequest<Self::Control>) -> Self::RunFuture {
            let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(HashMap::new());
            ctx.parent_session_id = self.parent.clone();
            ctx.parent_cwd = self.cwd.clone();
            if let Some(command) = &self.hook {
                let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value(
                    &serde_json::json!({"WorktreeCreate":[{"hooks":[{"type":"command","command":command}]}]}),
                    "test",
                );
                assert!(errors.is_empty(), "{errors:?}");
                let mut registry = fuigo_hooks::discovery::HookRegistry::default();
                registry.append_specs(specs);
                ctx.hook_registry = Some(Arc::new(registry));
            }
            if self.mock.is_some() && run.request.owner.is_workflow() {
                ctx.permission_handle =
                    Some(fuigo_workspace::permission::PermissionHandle::allow_all());
            }
            if let Some(url) = &self.mock {
                let mut config = crate::agent::config::Config::default();
                if ctx.hook_registry.is_some() {
                    config.feature_values.insert(
                        crate::agent::config::Feature::SubagentWorktreeSnapshot,
                        true,
                    );
                }
                if run.request.resume_from.is_none() {
                    config.toolset.disabled.push("run_terminal_cmd".into());
                }
                ctx.agent_config = Some(config);
                ctx.sampling_config.base_url.clone_from(url);
                ctx.sampling_config.model = "test".into();
                ctx.sampling_config.max_retries = Some(0);
                if run.request.fork_context {
                    ctx.parent_session_info = Some(SessionInfo {
                        id: acp::SessionId::new(self.parent.clone()),
                        cwd: self.cwd.to_string_lossy().into_owned(),
                    });
                    ctx.available_models = [("test", "parent-family"), ("other", "other-family")]
                        .into_iter()
                        .map(|(id, family)| {
                            let mut entry =
                                crate::agent::config::ModelEntry::fallback(id, &Default::default());
                            entry.info.base_url.clone_from(url);
                            entry.info.model_family = Some(family.into());
                            (id.into(), entry)
                        })
                        .collect();
                    ctx.models_manager = crate::agent::models::ModelsManager::new(
                        None,
                        ctx.available_models.clone(),
                        ctx.model_id.clone(),
                        ctx.auth_manager.clone(),
                        Default::default(),
                    );
                }
            }
            Box::pin(run_shell_child(
                run,
                ctx,
                crate::test_support::lsp_runtime::test_gateway(),
            ))
        }
        fn validate_type(&self, _: String, _: String) -> Self::ValidateFuture {
            Box::pin(std::future::pending())
        }
        fn describe_type(&self, _: String, _: Option<String>, _: String) -> Self::DescribeFuture {
            Box::pin(std::future::pending())
        }
        fn on_completed(&self, _: ChildCompletion<ShellCompletionData>) {}
        fn supports_wake(&self) -> bool {
            true
        }
    }

    /// A parent session with its own id and a plain (non-git) working folder.
    struct Parent {
        hook: Option<String>,
        id: String,
        cwd: tempfile::TempDir,
    }

    impl Parent {
        fn new() -> Self {
            Self {
                hook: None,
                id: format!("f1e-parent-{}", uuid::Uuid::new_v4()),
                cwd: tempfile::tempdir().unwrap(),
            }
        }
        fn subagent_meta(&self, id: &str) -> PathBuf {
            session::persistence::session_dir(&SessionInfo {
                id: acp::SessionId::new(self.id.clone()),
                cwd: self.cwd.path().to_string_lossy().into_owned(),
            })
            .join("subagents")
            .join(id)
            .join("meta.json")
        }
        /// A finished child on disk, the source `durable_resume_source_for` reads for a resume or a wake.
        #[allow(
            clippy::disallowed_methods,
            reason = "test code: writes a fixture meta.json under the test FUIGO_HOME"
        )]
        fn finished_child(&self, id: &str, worktree: Option<&Path>, snapshot: Option<&str>) {
            let path = self.subagent_meta(id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let meta = serde_json::json!({
                "subagent_id": id,
                "parent_session_id": self.id,
                "child_session_id": id,
                "subagent_type": "general-purpose",
                "description": "d",
                "prompt": "p",
                "status": "completed",
                "started_at": chrono::Utc::now(),
                "worktree_path": worktree,
                "snapshot_ref": snapshot,
            });
            std::fs::write(path, meta.to_string()).unwrap();
        }
        fn request(&self, id: &str, owner: SubagentOwner) -> SubagentRequest {
            let mut r = super::request(owner, false, None);
            r.id = id.to_owned();
            r.parent_session_id = self.id.clone();
            r
        }
        /// Runs each request through a coordinator whose runner is `run_shell_child`, in order.
        async fn spawn_all(&self, requests: Vec<SubagentRequest>) -> Vec<SubagentResult> {
            self.run(requests, None).await
        }

        async fn run(
            &self,
            requests: Vec<SubagentRequest>,
            mock: Option<String>,
        ) -> Vec<SubagentResult> {
            let local = tokio::task::LocalSet::new();
            let runner = RealRunner {
                hook: self.hook.clone(),
                mock,
                parent: self.id.clone(),
                cwd: self.cwd.path().to_owned(),
            };
            let parent = self.id.clone();
            tokio::time::timeout(
                WAIT,
                local.run_until(async move {
                    let (sender, receiver) = SubagentCoordinator::<RealRunner>::channel();
                    let backend = ChannelBackend::for_coordinator_session(sender, parent);
                    let config = CoordinatorConfig {
                        foreground_budget: WAIT,
                        ..Default::default()
                    };
                    let coordinator = SubagentCoordinator::from_channel(receiver, runner, config);
                    let task = tokio::task::spawn_local(coordinator.run());
                    let mut out = Vec::new();
                    for request in requests {
                        out.push(backend.spawn(request, None).await.expect("spawn result"));
                    }
                    task.abort();
                    out
                }),
            )
            .await
            .expect("run_shell_child did not finish")
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn f1g_task_cannot_resume_workflow_children_from_memory_or_disk() {
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let parent = Parent::new();
        fuigo_test_utils::git::init_git_repo(parent.cwd.path());
        fuigo_test_utils::git::run_git(
            parent.cwd.path(),
            &["commit", "--allow-empty", "-m", "seed"],
        );
        let mut results = Vec::new();
        for guard in [ChildGuard::ReadFiles, ChildGuard::StayInWorktree] {
            let id = uuid::Uuid::new_v4().to_string();
            let mut child = parent.request(&id, SubagentOwner::workflow("run"));
            child.runtime_overrides.child_guard = Some(guard);
            if guard == ChildGuard::StayInWorktree {
                child = isolated(child);
            }
            let resume = || {
                let mut task =
                    parent.request(&uuid::Uuid::new_v4().to_string(), SubagentOwner::Task);
                task.resume_from = Some(id.clone());
                task
            };
            let live = parent.run(vec![child, resume()], Some(server.url())).await;
            assert!(live[0].success, "{guard:?}: {:?}", live[0].error);
            let restarted = parent.run(vec![resume()], Some(server.url())).await;
            if let Some(path) = &live[0].worktree_path {
                fuigo_fast_worktree::remove_worktree(Path::new(path)).unwrap();
            }
            results.extend([live[1].clone(), restarted[0].clone()]);
        }
        assert_eq!(results.iter().filter(|r| r.success).count(), 0);
        for result in &results {
            assert!(error(result).contains("workflow"), "{:?}", result.error);
            assert!(!parent.subagent_meta(&result.subagent_id).exists());
        }
    }

    async fn completed_candidate(parent: &Parent, url: String) -> SessionInfo {
        fuigo_test_utils::git::init_git_repo(parent.cwd.path());
        fuigo_test_utils::git::run_git(
            parent.cwd.path(),
            &["commit", "--allow-empty", "-m", "seed"],
        );
        let id = uuid::Uuid::new_v4().to_string();
        let mut child = isolated(parent.request(&id, SubagentOwner::workflow("creator")));
        child.runtime_overrides.child_guard = Some(ChildGuard::StayInWorktree);
        let result = parent.run(vec![child], Some(url)).await.pop().unwrap();
        assert!(result.success, "{:?}", result.error);
        SessionInfo {
            id: acp::SessionId::new(result.child_session_id),
            cwd: result.worktree_path.unwrap(),
        }
    }

    async fn candidate() -> (Parent, SessionInfo) {
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let parent = Parent::new();
        let info = completed_candidate(&parent, server.url()).await;
        (parent, info)
    }

    #[tokio::test]
    async fn r334_fork_refuses_completed_candidate() {
        let (_parent, source) = candidate().await;
        let result = session::fork_session(
            session::ForkSessionRequest {
                source_session_id: source.id.to_string(),
                source_cwd: source.cwd.clone(),
                new_cwd: source.cwd.clone(),
                session_kind: Some("subagent_resume".into()),
                ..Default::default()
            },
            "test",
            None,
        )
        .await;
        fuigo_fast_worktree::remove_worktree(Path::new(&source.cwd)).unwrap();
        let err = result.expect_err("candidate forked").to_string();
        assert!(err.contains("workflow"), "{err}");
    }

    #[tokio::test]
    async fn r334_copy_refuses_completed_candidate() {
        use session::storage::{JsonlStorageAdapter, StorageAdapter};
        let (_parent, source) = candidate().await;
        let target = SessionInfo {
            id: acp::SessionId::new(uuid::Uuid::new_v4().to_string()),
            cwd: source.cwd.clone(),
        };
        let result = JsonlStorageAdapter::new()
            .copy_session_data(&source, &target, Default::default())
            .await;
        fuigo_fast_worktree::remove_worktree(Path::new(&source.cwd)).unwrap();
        let err = result.expect_err("candidate copied").to_string();
        assert!(err.contains("workflow"), "{err}");
        assert!(!session::persistence::session_dir(&target).exists());
    }

    #[tokio::test]
    async fn r334_worktree_fork_refuses_completed_candidate() {
        use session::worktree::{
            ResumeSessionInWorktreeRequest, WorktreeCopyMode, resume_session_in_worktree,
        };
        let (_parent, source) = candidate().await;
        let result = resume_session_in_worktree(
            &ResumeSessionInWorktreeRequest {
                session_id: source.id.to_string(),
                source_cwd: source.cwd.clone(),
                copy_mode: WorktreeCopyMode::Clean,
                worktree_type: None,
                restore_code: Some(false),
                git_ref: None,
                target_prompt_index: None,
                meta: None,
            },
            &Default::default(),
            &fuigo_workspace::WorkspaceOps::for_test(),
            crate::util::config::WorktreeType::Linked,
            false,
            None,
            None,
            "test",
            false,
        )
        .await;
        fuigo_fast_worktree::remove_worktree(Path::new(&source.cwd)).unwrap();
        let err = result
            .expect_err("candidate forked into worktree")
            .to_string();
        assert!(err.contains("workflow"), "{err}");
    }

    async fn refuse_candidate_attach(leader: bool) {
        use crate::agent::mvp_agent::tests::u36_launch_policy_tests::initialized_agent_with_leader;
        use crate::leader::protocol::{LEADER_CONNECTION_ID_KEY, LEADER_FOREIGN_DRIVER_KEY};
        use acp::Agent as _;
        let Some(_home) =
            fuigo_test_support::env::fresh_process_home(std::thread::current().name().unwrap())
        else {
            return;
        };
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _env = [
            fuigo_test_support::EnvGuard::set("FUIGO_CLI_CHAT_PROXY_BASE_URL", server.url()),
            fuigo_test_support::EnvGuard::set("FUIGO_API_BASE_URL", server.url()),
            fuigo_test_support::EnvGuard::set("FUIGO_API_KEY", uuid::Uuid::new_v4().to_string()),
        ];
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let parent = Parent::new();
        let source = completed_candidate(&parent, server.url()).await;
        tokio::task::LocalSet::new()
            .run_until(async {
                let agent = initialized_agent_with_leader(leader).await;
                let mut request =
                    acp::LoadSessionRequest::new(source.id.clone(), PathBuf::from(&source.cwd));
                if leader {
                    request = request.meta(
                        serde_json::json!({
                            LEADER_CONNECTION_ID_KEY: 7, LEADER_FOREIGN_DRIVER_KEY: true,
                            "fuigo/leaderClientId": 7, "workflow_run_id": "creator"
                        })
                        .as_object()
                        .cloned(),
                    );
                }
                let result = agent.load_session(request).await;
                fuigo_fast_worktree::remove_worktree(Path::new(&source.cwd)).unwrap();
                let err = result.expect_err("candidate attached");
                assert!(err.message.contains("workflow"), "{}", err.message);
                assert!(!agent.is_resident(&source.id));
            })
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn r334_cold_load_refuses_completed_candidate() {
        refuse_candidate_attach(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn r334_leader_attach_refuses_completed_candidate() {
        refuse_candidate_attach(true).await;
    }

    #[tokio::test]
    async fn r334_creator_wakes_candidate_with_guard_in_own_summary() {
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let parent = Parent::new();
        let source = completed_candidate(&parent, server.url()).await;
        let mut wake = parent.request(&source.id.0, SubagentOwner::workflow("creator"));
        wake.resume_from = Some(source.id.to_string());
        let result = parent.run(vec![wake], Some(server.url())).await;
        fuigo_fast_worktree::remove_worktree(Path::new(&source.cwd)).unwrap();
        assert!(result[0].success, "{:?}", result[0].error);
        let summary = session::storage::JsonlStorageAdapter::new()
            .read_summary_sync(&source)
            .unwrap();
        let binding = &serde_json::to_value(summary).unwrap()["workflow_child"];
        assert_eq!(binding["run_id"], "creator");
        assert_eq!(binding["child_guard"], "stay_in_worktree");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn f1g_only_creating_run_can_resume_from_memory_or_disk() {
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let parent = Parent::new();
        fuigo_test_utils::git::init_git_repo(parent.cwd.path());
        fuigo_test_utils::git::run_git(
            parent.cwd.path(),
            &["commit", "--allow-empty", "-m", "seed"],
        );
        let mut refused = Vec::new();
        for guard in [ChildGuard::StayInWorktree, ChildGuard::ReadFiles] {
            let id = uuid::Uuid::new_v4().to_string();
            let mut child = parent.request(&id, SubagentOwner::workflow("creator"));
            child.runtime_overrides.child_guard = Some(guard);
            if guard == ChildGuard::StayInWorktree {
                child = isolated(child);
            }
            let resume = |run: &str| {
                let mut request = parent.request(
                    &uuid::Uuid::new_v4().to_string(),
                    SubagentOwner::workflow(run),
                );
                request.resume_from = Some(id.clone());
                request
            };
            let live = parent
                .run(
                    vec![child, resume("other"), resume("creator")],
                    Some(server.url()),
                )
                .await;
            assert!(live[0].success, "{guard:?}: {:?}", live[0].error);
            let cold = parent
                .run(vec![resume("other"), resume("creator")], Some(server.url()))
                .await;
            if let Some(path) = &live[0].worktree_path {
                fuigo_fast_worktree::remove_worktree(Path::new(path)).unwrap();
            }
            for results in [&live[1..], &cold[..]] {
                refused.push(results[0].clone());
                assert!(results[1].success, "{guard:?}: {:?}", results[1].error);
                assert_eq!(results[1].worktree_path, live[0].worktree_path);
                let path = parent.subagent_meta(&results[1].subagent_id);
                let meta: SubagentMeta =
                    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                assert_eq!(meta.effective_context_source.as_deref(), Some("resumed"));
                assert_eq!(meta.workflow_run_id.as_deref(), Some("creator"));
                assert_eq!(meta.child_guard, Some(guard));
                let summary = session::storage::JsonlStorageAdapter::new()
                    .read_summary_sync(&SessionInfo {
                        id: acp::SessionId::new(meta.child_session_id),
                        cwd: meta.child_cwd.unwrap(),
                    })
                    .unwrap();
                let binding = summary.workflow_child.unwrap();
                assert_eq!(binding.run_id, "creator");
                assert_eq!(binding.child_guard, Some(guard));
            }
        }
        assert_eq!(refused.iter().filter(|r| r.success).count(), 0);
        for result in &refused {
            assert!(error(result).contains("workflow"), "{:?}", result.error);
            assert!(!parent.subagent_meta(&result.subagent_id).exists());
        }
    }

    #[allow(clippy::disallowed_methods, reason = "write a round 2 child fixture")]
    #[tokio::test(flavor = "current_thread")]
    async fn f1g_legacy_workflow_child_has_no_provable_owner() {
        let parent = Parent::new();
        let id = uuid::Uuid::new_v4().to_string();
        parent.finished_child(&id, None, None);
        let path = parent.subagent_meta(&id);
        let mut meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        meta["workflow_owned"] = true.into();
        std::fs::write(path, meta.to_string()).unwrap();
        for owner in [SubagentOwner::Task, SubagentOwner::workflow("other")] {
            let mut request = parent.request(&uuid::Uuid::new_v4().to_string(), owner);
            request.resume_from = Some(id.clone());
            let result = parent.spawn_all(vec![request]).await;
            assert!(error(&result[0]).contains("workflow run ID is missing"));
            assert!(!parent.subagent_meta(&result[0].subagent_id).exists());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn r330_child_spawn_wake_and_copy_keep_disabled_bash() {
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let parent = Parent::new();
        let first = uuid::Uuid::new_v4().to_string();
        let copy = uuid::Uuid::new_v4().to_string();
        for (id, resume) in [(&first, false), (&first, true), (&copy, true)] {
            let mut request = parent.request(id, SubagentOwner::Task);
            request.resume_from = resume.then(|| first.clone());
            let before = server.request_bodies().len();
            let output = parent.run(vec![request], Some(server.url())).await;
            assert!(output[0].success, "child failed: {:?}", output[0].error);
            let bodies = server.request_bodies();
            let tools = bodies[before..]
                .iter()
                .filter_map(|b| b["tools"].as_array())
                .max_by_key(|tools| tools.len())
                .expect("child model request");
            let has = |name: &str| {
                tools
                    .iter()
                    .any(|t| t["function"]["name"] == name || t["name"] == name)
            };
            assert!(has("read_file"));
            assert!(!has("run_terminal_command"));
            let child = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: parent.cwd.path().to_string_lossy().into_owned(),
            };
            let summary = crate::session::storage::JsonlStorageAdapter::with_root(
                crate::util::fuigo_home::fuigo_home(),
            )
            .read_summary_sync(&child)
            .unwrap();
            assert_eq!(
                serde_json::to_value(summary).unwrap()["session_tool_policy"]["stock"]["denied"],
                serde_json::json!(["run_terminal_cmd"])
            );
        }
    }

    #[tokio::test]
    async fn worktree_create_hook_failure_fails_the_subagent_not_the_shared_workspace() {
        let mut parent = Parent::new();
        parent.hook = Some("exit 9".into());
        let req = isolated(parent.request("failed-hook", SubagentOwner::Task));
        let result = parent.spawn_all(vec![req]).await;
        assert!(
            error(&result[0]).contains("WorktreeCreate"),
            "{:?}",
            result[0].error
        );
        assert!(!parent.subagent_meta("failed-hook").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::disallowed_methods, reason = "temporary hook worktree fixture")]
    async fn hook_worktree_path_is_in_meta_before_dispatch_and_kept_at_completion_and_resume() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let mut parent = Parent::new();
        let tree = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tree.path()).unwrap();
        git2::Repository::init(&root).unwrap();
        std::fs::write(root.join("sentinel"), "keep").unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        parent.hook = Some(format!("echo '{}'", root.display()));
        let child = isolated(parent.request(&id, SubagentOwner::Task));
        let meta = |id: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(parent.subagent_meta(id)).unwrap()).unwrap()
        };
        server.hold_agent_completions();
        let check = async {
            tokio::time::timeout(WAIT, async {
                while server.request_count() == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let running = meta(&id);
            assert_eq!(running["status"], "running");
            assert_eq!(running["hook_worktree_path"], serde_json::json!(root));
            assert!(running.get("worktree_path").is_none());
            server.release_agent_completions();
        };
        let (output, ()) = tokio::join!(parent.run(vec![child], Some(server.url())), check);
        assert!(output[0].success, "{:?}", output[0].error);
        assert!(root.join("sentinel").exists());
        assert!(meta(&id).get("snapshot_ref").is_none());
        let resumed = uuid::Uuid::new_v4().to_string();
        let mut resume = isolated(parent.request(&resumed, SubagentOwner::Task));
        resume.resume_from = Some(id);
        let output = parent.run(vec![resume], Some(server.url())).await;
        assert!(output[0].success, "{:?}", output[0].error);
        assert_eq!(
            meta(&resumed)["hook_worktree_path"],
            serde_json::json!(root)
        );
        assert!(meta(&resumed).get("worktree_path").is_none());
        assert!(root.join("sentinel").exists());
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods, reason = "temporary worktree fixture")]
    async fn r365_hook_resume_ignores_stale_snapshot() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let parent = Parent::new();
        fuigo_test_utils::git::init_git_repo(parent.cwd.path());
        fuigo_test_utils::git::run_git(
            parent.cwd.path(),
            &["commit", "--allow-empty", "-m", "seed"],
        );
        let tree = tempfile::tempdir().unwrap();
        let sentinel = tree.path().join("sentinel");
        std::fs::write(&sentinel, "keep").unwrap();
        crate::session::worktree::open_db()
            .unwrap()
            .register_hook_path(tree.path(), parent.cwd.path(), None)
            .unwrap();
        parent.finished_child("src-hook", Some(tree.path()), Some("HEAD"));
        let mut resume = isolated(parent.request("resume-hook", SubagentOwner::Task));
        resume.resume_from = Some("src-hook".into());
        let output = parent.spawn_all(vec![resume]).await;
        assert!(
            sentinel.exists(),
            "stale snapshot reached checkout: {:?}",
            output[0].error
        );
        assert!(error(&output[0]).contains("Cannot resume from subagent 'src-hook'"));
    }

    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "temporary ownership metadata failure fixture"
    )]
    async fn r365_failed_hook_ownership_write_refunds_charge() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let mut parent = Parent::new();
        let tree = tempfile::tempdir().unwrap();
        parent.hook = Some(format!("echo '{}'", tree.path().display()));
        let spawner = format!("spawner-{}", parent.id);
        seed_spawns(&spawner, 7);
        std::fs::create_dir_all(parent.subagent_meta("failed-write")).unwrap();
        let failed = nested(
            isolated(parent.request("failed-write", SubagentOwner::Task)),
            &spawner,
        );
        let output = parent.spawn_all(vec![failed]).await;
        assert!(error(&output[0]).contains("Could not save WorktreeCreate path"));
        let count = NESTED_SPAWNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&spawner);
        assert_eq!(count, Some(7));
    }

    #[tokio::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "temporary ownership metadata failure fixture"
    )]
    async fn r365_disk_fork_strips_only_cross_family_reasoning_through_spawn() {
        use crate::session::storage::{Access, JsonlStorageAdapter, StorageAdapter};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let mut parent = Parent::new();
        let tree = tempfile::tempdir().unwrap();
        let tree_path = dunce::canonicalize(tree.path()).unwrap();
        parent.hook = Some(format!("echo '{}'", tree_path.display()));
        let adapter = JsonlStorageAdapter::new();
        let source = SessionInfo {
            id: acp::SessionId::new(parent.id.clone()),
            cwd: parent.cwd.path().to_string_lossy().into_owned(),
        };
        adapter
            .init_session(&source, acp::ModelId::new("test"))
            .await
            .unwrap();
        for item in [
            ConversationItem::user("what?"),
            reasoning(),
            assistant("answer"),
        ] {
            adapter.append_chat_message(&source, &item).await.unwrap();
        }
        // Stop after the copy and before session startup can persist normalized context over it.
        for id in ["same-family", "other-family"] {
            std::fs::create_dir_all(parent.subagent_meta(id)).unwrap();
        }
        let mut same = isolated(parent.request("same-family", SubagentOwner::Task));
        same.fork_context = true;
        let mut cross = isolated(parent.request("other-family", SubagentOwner::Task));
        cross.fork_context = true;
        cross.runtime_overrides.model = Some("other".into());
        let output = parent.run(vec![same, cross], Some(server.url())).await;
        for (result, id, model, expected) in [
            (&output[0], "same-family", "test", true),
            (&output[1], "other-family", "other", false),
        ] {
            assert!(
                error(result).contains("Could not save WorktreeCreate path"),
                "{id}: {:?}",
                result.error
            );
            let info = SessionInfo {
                id: acp::SessionId::new(id.to_owned()),
                cwd: tree_path.to_string_lossy().into_owned(),
            };
            let session = adapter.load_session(&info, Access::Reader).await.unwrap();
            let summary = adapter.read_summary_sync(&info).unwrap();
            assert_eq!(summary.current_model_id.0.as_ref(), model);
            assert_eq!(summary.fork_context_source.as_deref(), Some("forked"));
            assert!(session.chat_history.iter().any(|item| matches!(
                item, ConversationItem::Assistant(assistant) if assistant.content.as_ref() == "answer"
            )), "disk copy did not contain the parent answer");
            assert_eq!(
                session.chat_history.iter().any(|item| matches!(
                    item, ConversationItem::Reasoning(r) if r.id == "r"
                )),
                expected,
                "{id}"
            );
        }
    }

    fn error(result: &SubagentResult) -> &str {
        assert!(!result.success, "expected a failed result: {result:?}");
        result.error.as_deref().unwrap_or_default()
    }

    fn isolated(mut r: SubagentRequest) -> SubagentRequest {
        r.runtime_overrides.isolation = Some(SubagentIsolationMode::Worktree);
        r
    }

    fn nested(mut r: SubagentRequest, spawner: &str) -> SubagentRequest {
        r.runtime_overrides.spawned_by = Some(spawner.to_owned());
        r.runtime_overrides.spawn_depth = Some(2);
        r
    }

    /// A host whose child `mid` stays running; every other child goes through `run_shell_child`, whose parent is the one the
    /// coordinator names, as in `spawn.rs`.
    struct LiveSpawnerRunner {
        cwd: PathBuf,
        parent_cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        mid_started: mpsc::UnboundedSender<()>,
    }

    impl ChildRunner for LiveSpawnerRunner {
        type Control = super::super::ShellChildRuntime;
        type CompletionData = ShellCompletionData;
        type RunFuture = LocalBoxFuture<ChildRunOutput<ShellCompletionData>>;
        type ValidateFuture = LocalBoxFuture<SubagentValidateTypeOutcome>;
        type DescribeFuture = LocalBoxFuture<SubagentDescribeOutcome>;
        fn run(&self, run: ChildRunRequest<Self::Control>) -> Self::RunFuture {
            if run.request.id != "mid" {
                let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(HashMap::new());
                ctx.parent_session_id = run.request.parent_session_id.clone();
                ctx.parent_cwd = self.cwd.clone();
                ctx.parent_cmd_tx = Some(self.parent_cmd_tx.clone());
                return Box::pin(run_shell_child(
                    run,
                    ctx,
                    crate::test_support::lsp_runtime::test_gateway(),
                ));
            }
            let mid_started = self.mid_started.clone();
            Box::pin(async move {
                let (child_cmd_tx, _child_cmd_rx) = mpsc::unbounded_channel();
                let (receipt_sink, _receipts) = mpsc::channel(1);
                let started = run
                    .reporter
                    .started(fuigo_build::task::coordinator::StartedChild {
                        child_guard: None,
                        child_session_id: "mid".to_owned(),
                        persona: None,
                        resumed_from: None,
                        child_cwd: String::new(),
                        worktree_path: None,
                        effective_model_id: "test-model".to_owned(),
                        capability_mode: None,
                        definition_background: false,
                        control: super::super::ShellChildRuntime {
                            message_delivery:
                                crate::session::message_delivery::MessageDeliveryHandle::new(
                                    child_cmd_tx.clone(),
                                    "mid".to_owned(),
                                ),
                            child_cmd_tx,
                            active_message_target_session_id: "mid".to_owned(),
                            child_signals: crate::session::signals::SessionSignalsHandle::new(),
                            _child_thread: None,
                            receipt_sink,
                            force_queue_envelope: false,
                            active_message_parent_session_id: String::new(),
                            active_message_parent_prompt_index: Default::default(),
                        },
                    })
                    .await;
                assert!(started, "the spawner must be running");
                let _ = mid_started.send(());
                std::future::pending().await
            })
        }
        fn validate_type(&self, _: String, _: String) -> Self::ValidateFuture {
            Box::pin(std::future::ready(SubagentValidateTypeOutcome::Ok))
        }
        fn describe_type(&self, _: String, _: Option<String>, _: String) -> Self::DescribeFuture {
            Box::pin(std::future::pending())
        }
        fn on_completed(&self, _: ChildCompletion<ShellCompletionData>) {}
    }

    /// W-TUI-84: the spawn event of a nested child names the subagent that asked for it, although the coordinator gives the
    /// child to the root session. The task tool, the coordinator and `run_shell_child` are the real ones.
    #[tokio::test(flavor = "current_thread")]
    async fn a_nested_spawn_event_names_the_subagent_that_spawned_it() {
        use fuigo_build::task::backend::SubagentBackendResource;
        use fuigo_build::task::types::{MaxSubagentDepth, SessionIdResource, SubagentDepthCounter};
        let parent = Parent::new();
        let root = parent.id.clone();
        let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
        let (mid_started, mut mid_running) = mpsc::unbounded_channel();
        let runner = LiveSpawnerRunner {
            cwd: parent.cwd.path().to_owned(),
            parent_cmd_tx,
            mid_started,
        };
        // `task` as called in `session`, at `depth`
        let call = |backend: ChannelBackend, session: &str, depth: u32, id: &str| {
            let mut resources = fuigo_tools::types::resources::Resources::new();
            resources.insert(SubagentBackendResource(std::sync::Arc::new(backend)));
            resources.insert(SubagentDepthCounter(depth));
            resources.insert(MaxSubagentDepth(2));
            resources.insert(SessionIdResource(session.to_owned()));
            let ctx = fuigo_tools::types::tool_metadata::test_ctx(resources.into_shared());
            let input: fuigo_tool_types::TaskToolInput =
                serde_json::from_value(serde_json::json!({
                    "description": "d",
                    "prompt": "p",
                    "subagent_type": "general-purpose",
                    "run_in_background": true,
                    "task_id": id,
                }))
                .unwrap();
            async move {
                fuigo_tool_runtime::Tool::run(&fuigo_build::task::TaskTool, ctx, input)
                    .await
                    .expect("the task tool accepts the spawn");
            }
        };
        let mut events = Vec::new();
        tokio::task::LocalSet::new()
            .run_until(tokio::time::timeout(WAIT, async {
                let (sender, receiver) = SubagentCoordinator::<LiveSpawnerRunner>::channel();
                let coordinator = SubagentCoordinator::from_channel(
                    receiver,
                    runner,
                    CoordinatorConfig::default(),
                );
                let task = tokio::task::spawn_local(coordinator.run());
                let of_root = ChannelBackend::for_coordinator_session(sender.clone(), root.clone());
                call(of_root.clone(), &root, 0, "mid").await;
                mid_running.recv().await.expect("mid runs");
                let of_mid = ChannelBackend::for_coordinator_session(sender, "mid");
                call(of_mid, "mid", 1, "leaf").await;
                call(of_root, &root, 0, "top").await;
                while events.len() < 2 {
                    if let Some(SessionCommand::FuigoSessionNotification { notification }) =
                        parent_cmd_rx.recv().await
                        && matches!(notification.update, SessionUpdate::SubagentSpawned { .. })
                    {
                        assert!(matches!(
                            notification.update,
                            SessionUpdate::SubagentSpawned {
                                background: true,
                                ..
                            }
                        ));
                        events.push(serde_json::to_value(&notification).unwrap());
                    }
                }
                task.abort();
            }))
            .await
            .expect("both spawn events arrive");
        let update = |id: &str| {
            let event = events
                .iter()
                .find(|e| e["update"]["subagent_id"] == id)
                .unwrap_or_else(|| panic!("no event for {id}: {events:?}"));
            assert_eq!(event["sessionId"], root.as_str(), "the root owns {id}");
            assert_eq!(event["update"]["parent_session_id"], root.as_str());
            event["update"].clone()
        };
        assert_eq!(update("leaf")["spawned_by"], "mid");
        assert!(
            update("top").get("spawned_by").is_none(),
            "a spawn by the root itself sends no extra field"
        );
    }

    /// A child with a SubagentStart hook configured and a parent channel, against the mock model server.
    struct StartContextRunner {
        url: String,
        cwd: PathBuf,
        parent_cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    }

    impl ChildRunner for StartContextRunner {
        type Control = super::super::ShellChildRuntime;
        type CompletionData = ShellCompletionData;
        type RunFuture = LocalBoxFuture<ChildRunOutput<ShellCompletionData>>;
        type ValidateFuture = LocalBoxFuture<SubagentValidateTypeOutcome>;
        type DescribeFuture = LocalBoxFuture<SubagentDescribeOutcome>;
        fn run(&self, run: ChildRunRequest<Self::Control>) -> Self::RunFuture {
            let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(HashMap::new());
            ctx.parent_session_id = run.request.parent_session_id.clone();
            ctx.parent_cwd = self.cwd.clone();
            ctx.parent_cmd_tx = Some(self.parent_cmd_tx.clone());
            let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value(
                &serde_json::json!({"SubagentStart":[{"hooks":[{"type":"command","command":"true"}]}]}),
                "test",
            );
            assert!(errors.is_empty(), "{errors:?}");
            let mut registry = fuigo_hooks::discovery::HookRegistry::default();
            registry.append_specs(specs);
            ctx.hook_registry = Some(Arc::new(registry));
            let mut config = crate::agent::config::Config::default();
            config.toolset.disabled.push("run_terminal_cmd".into());
            ctx.agent_config = Some(config);
            ctx.sampling_config.base_url.clone_from(&self.url);
            ctx.sampling_config.model = "test".into();
            ctx.sampling_config.max_retries = Some(0);
            Box::pin(run_shell_child(
                run,
                ctx,
                crate::test_support::lsp_runtime::test_gateway(),
            ))
        }
        fn validate_type(&self, _: String, _: String) -> Self::ValidateFuture {
            Box::pin(std::future::pending())
        }
        fn describe_type(&self, _: String, _: Option<String>, _: String) -> Self::DescribeFuture {
            Box::pin(std::future::pending())
        }
        fn on_completed(&self, _: ChildCompletion<ShellCompletionData>) {}
    }

    /// Runs one child whose parent answers its SubagentStart slot as `answer` says (`None`: never touches it;
    /// `Some(None)`: drops it unsent; `Some(Some(text))`: sends that note), and returns the result with the body of the
    /// child's first model request.
    async fn child_first_request(
        answer: Option<Option<&'static str>>,
    ) -> (SubagentResult, Vec<String>) {
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        server.set_keep_requests(true);
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let parent = Parent::new();
        let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
        let runner = StartContextRunner {
            url: server.url(),
            cwd: parent.cwd.path().to_owned(),
            parent_cmd_tx,
        };
        let mut request = parent.request(
            &format!("start-ctx-{}", uuid::Uuid::new_v4()),
            SubagentOwner::Task,
        );
        request.prompt = "do the task".into();
        let parent_id = parent.id.clone();
        let slot_parent_id = parent.id.clone();
        let result = tokio::time::timeout(
            WAIT,
            tokio::task::LocalSet::new().run_until(async move {
                tokio::task::spawn_local(async move {
                    while let Some(command) = parent_cmd_rx.recv().await {
                        if let SessionCommand::FuigoSessionNotification { notification } = command
                            && let SessionUpdate::SubagentSpawned { subagent_id, .. } =
                                notification.update
                            && let Some(answer) = answer
                            && let Some(slot) = crate::agent::subagent::take_start_context(
                                &slot_parent_id,
                                &subagent_id,
                            )
                            && let Some(text) = answer
                        {
                            let _ = slot
                                .send(vec![ConversationItem::system_reminder(text.to_string())]);
                        }
                    }
                });
                let (sender, receiver) = SubagentCoordinator::<StartContextRunner>::channel();
                let backend = ChannelBackend::for_coordinator_session(sender, parent_id);
                let config = CoordinatorConfig {
                    foreground_budget: WAIT,
                    ..Default::default()
                };
                let coordinator = SubagentCoordinator::from_channel(receiver, runner, config);
                let task = tokio::task::spawn_local(coordinator.run());
                let result = backend.spawn(request, None).await.expect("spawn result");
                task.abort();
                result
            }),
        )
        .await
        .expect("run_shell_child did not finish");
        let bodies: Vec<String> = server
            .requests()
            .iter()
            .filter_map(|e| e.body.as_ref().map(|b| b.to_string()))
            .filter(|body| body.contains("do the task"))
            .collect();
        assert!(!bodies.is_empty(), "the child made a model request");
        (result, bodies)
    }

    /// A SubagentStart hook's context is in the child's conversation at its first model request, ahead of its task.
    #[tokio::test(flavor = "current_thread")]
    async fn subagent_start_context_is_in_the_childs_first_model_request() {
        let (result, bodies) = child_first_request(Some(Some("use the staging db"))).await;
        assert!(result.success, "{:?}", result.error);
        let ordered = bodies.iter().any(|body| {
            matches!(
                (body.find("use the staging db"), body.find("do the task")),
                (Some(context), Some(task)) if context < task
            )
        });
        assert!(
            ordered,
            "context must come ahead of the task: {:?}",
            bodies
                .iter()
                .map(|b| b.chars().take(800).collect::<String>())
                .collect::<Vec<_>>()
        );
    }

    /// A parent that gives no context (the slot dropped unsent, as when its hooks fail) or never answers does not block
    /// the child: it runs, within the bound, without any note.
    #[tokio::test(flavor = "current_thread")]
    async fn a_silent_or_failed_subagent_start_hook_never_blocks_the_child() {
        for answer in [Some(None), None] {
            let started = std::time::Instant::now();
            let (result, bodies) = child_first_request(answer).await;
            assert!(result.success, "{answer:?}: {:?}", result.error);
            assert!(
                bodies.iter().all(|b| !b.contains("use the staging db")),
                "{answer:?}"
            );
            assert!(
                started.elapsed() < crate::session::acp_session::SESSION_START_CONTEXT_WAIT * 4,
                "{answer:?}: bounded"
            );
        }
    }

    fn seed_spawns(spawner: &str, n: u32) {
        NESTED_SPAWNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(spawner.to_owned(), n);
    }

    /// R-18 (a): a task child that gets no worktree (here: no repository) runs in the shared folder, and its result says so.
    #[tokio::test(flavor = "current_thread")]
    async fn a_task_child_without_the_worktree_it_asked_for_says_so() {
        fuigo_extra_ca::ensure_default_crypto_provider();
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        let _records = crate::agent::subagent::records_by_path_in_tests();
        let parent = Parent::new();
        let task = || parent.request(&uuid::Uuid::new_v4().to_string(), SubagentOwner::Task);
        let results = parent
            .run(vec![isolated(task()), task()], Some(server.url()))
            .await;
        let note = crate::agent::subagent::handle_request::SHARED_FOLDER_NOTE;
        for (result, noted) in results.iter().zip([true, false]) {
            assert!(result.success, "{:?}", result.error);
            assert_eq!(result.worktree_path, None);
            assert_eq!(result.output.starts_with(note), noted, "{}", result.output);
        }
    }

    /// R-18 (a): a workflow resume that asks for isolation, whose source had no worktree, never dispatches.
    #[tokio::test(flavor = "current_thread")]
    async fn workflow_resume_asking_isolation_without_a_source_worktree_never_dispatches() {
        let parent = Parent::new();
        parent.finished_child("src-a", None, None);
        let mut r = isolated(parent.request("resume-a", SubagentOwner::workflow("run-a")));
        r.resume_from = Some("src-a".into());
        let results = parent.spawn_all(vec![r]).await;
        let err = error(&results[0]);
        assert!(err.starts_with("isolated worktree unavailable:"), "{err}");
        assert!(
            !parent.subagent_meta("resume-a").exists(),
            "the child was dispatched"
        );
    }

    /// R-18 (a): a workflow resume that does NOT ask for isolation is not refused when its old worktree is gone.
    #[tokio::test(flavor = "current_thread")]
    async fn workflow_resume_without_isolation_is_not_refused_for_a_missing_worktree() {
        let parent = Parent::new();
        let gone = parent.cwd.path().join("gone-worktree");
        parent.finished_child("src-b", Some(&gone), None);
        let mut r = parent.request("resume-b", SubagentOwner::workflow("run-b"));
        r.resume_from = Some("src-b".into());
        let results = parent.spawn_all(vec![r]).await;
        let err = error(&results[0]);
        // It falls back to the shared tree and reaches the transcript copy (the fixture source has none).
        assert!(
            err.starts_with("Cannot resume from subagent 'src-b'"),
            "{err}"
        );
    }

    /// (f): a workflow isolated resume whose snapshot cannot be rehydrated fails before dispatch.
    #[tokio::test(flavor = "current_thread")]
    async fn workflow_isolated_resume_with_a_failed_rehydrate_never_dispatches() {
        let parent = Parent::new();
        let gone = crate::session::worktree::worktree_base_dir(parent.cwd.path()).join("gone");
        parent.finished_child("src-c", Some(&gone), Some("refs/fuigo/subagents/src-c"));
        let mut r = isolated(parent.request("resume-c", SubagentOwner::workflow("run-c")));
        r.resume_from = Some("src-c".into());
        let results = parent.spawn_all(vec![r]).await;
        let err = error(&results[0]);
        assert!(
            err.starts_with("isolated worktree unavailable: rehydrate failed"),
            "{err}"
        );
        assert!(!parent.subagent_meta("resume-c").exists());
    }

    /// A repository whose one commit has `a.txt`, as the state of a finished child's worktree.
    #[allow(clippy::disallowed_methods, reason = "temporary worktree fixture")]
    fn parent_with_a_commit() -> Parent {
        let parent = Parent::new();
        let repo = parent.cwd.path();
        fuigo_test_utils::git::init_git_repo(repo);
        std::fs::write(repo.join("a.txt"), "saved").unwrap();
        fuigo_test_utils::git::run_git(repo, &["add", "a.txt"]);
        fuigo_test_utils::git::run_git(repo, &["commit", "-m", "seed"]);
        parent
    }

    /// The stored path of a worktree is only used inside Fuigo's own worktree folders.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::disallowed_methods, reason = "temporary worktree fixture")]
    async fn a_stored_worktree_path_outside_is_refused_and_left_alone() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let parent = parent_with_a_commit();
        let outside = tempfile::tempdir().unwrap();
        let folder = outside.path().join("folder");
        let base = home.path().join("worktrees/repo");
        std::fs::create_dir_all(&base).unwrap();
        std::os::unix::fs::symlink(outside.path(), base.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("new"), base.join("dangling")).unwrap();
        let mut wrong = Vec::new();
        for (n, (path, snapshot, refuse)) in [
            (folder.clone(), Some("HEAD"), true),
            (folder.clone(), None, true),
            (outside.path().join("new"), Some("HEAD"), true),
            (base.join("link/folder"), Some("HEAD"), true),
            (base.join("link/folder"), None, true),
            (base.join("link/folder/.."), Some("HEAD"), true),
            (base.join("dangling/new"), Some("HEAD"), true),
            (base.clone(), Some("HEAD"), true),
            // Only the link itself is Fuigo's to replace
            (base.join("dangling"), Some("HEAD"), false),
            (base.join("link"), Some("HEAD"), false),
        ]
        .into_iter()
        .enumerate()
        {
            for kept in [&folder, &base.join("other")] {
                std::fs::create_dir_all(kept).unwrap();
                std::fs::write(kept.join("kept"), "mine").unwrap();
            }
            let source = format!("forged-{n}");
            parent.finished_child(&source, Some(&path), snapshot);
            let mut resume = parent.request(&format!("resume-{n}"), SubagentOwner::Task);
            resume.resume_from = Some(source);
            let result = parent.spawn_all(vec![resume]).await;
            let refused = error(&result[0]).contains("is not in a worktree folder of Fuigo");
            let kept = folder.join("kept").exists() && base.join("other/kept").exists();
            let count = |dir: &Path| std::fs::read_dir(dir).map_or(0, Iterator::count);
            let written = count(outside.path()) != 1 || count(&folder) != 1;
            if refused != refuse || !kept || written {
                wrong.push(format!(
                    "{} {snapshot:?}: refused {refused}, kept {kept}, written {written}",
                    path.display()
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A finished child's worktree comes back, also with the Fuigo home behind a link.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::disallowed_methods, reason = "temporary worktree fixture")]
    async fn a_stored_worktree_path_in_the_fuigo_home_is_restored() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let real = tempfile::tempdir().unwrap();
        std::fs::create_dir(real.path().join("home")).unwrap();
        std::os::unix::fs::symlink(real.path().join("home"), real.path().join("link")).unwrap();
        for home in ["home", "link"] {
            let home = real.path().join(home);
            let _home = fuigo_test_support::EnvGuard::set("FUIGO_HOME", &home);
            let parent = parent_with_a_commit();
            let base = crate::session::worktree::worktree_base_dir(parent.cwd.path());
            let resolved = std::fs::canonicalize(&home).unwrap();
            let resolved = resolved.join(base.strip_prefix(&home).unwrap());
            for (source, spelled) in [("src-1", &base), ("src-2", &resolved)] {
                let path = spelled.join("subagent-src");
                parent.finished_child(source, Some(&path), Some("HEAD"));
                let mut resume = parent.request(&format!("resume-{source}"), SubagentOwner::Task);
                resume.resume_from = Some(source.into());
                // It ends at the transcript, which this child has not got
                let result = parent.spawn_all(vec![resume]).await;
                let err = error(&result[0]);
                assert!(
                    err.starts_with("Cannot resume from subagent 'src-"),
                    "{err}"
                );
                let text = std::fs::read_to_string(path.join("a.txt"));
                assert_eq!(text.unwrap(), "saved", "{}", path.display());
                fuigo_fast_worktree::remove_worktree(&path).unwrap();
            }
        }
    }

    /// (f): a workflow child whose worktree creation errors fails before dispatch (a plain folder has no repo).
    #[tokio::test(flavor = "current_thread")]
    async fn workflow_child_whose_worktree_creation_errors_never_dispatches() {
        let parent = Parent::new();
        let r = isolated(parent.request("create-d", SubagentOwner::workflow("run-d")));
        let results = parent.spawn_all(vec![r]).await;
        let err = error(&results[0]);
        assert!(err.starts_with("isolated worktree unavailable:"), "{err}");
        assert!(!parent.subagent_meta("create-d").exists());
    }

    /// (f): the 9th spawn of one depth-1 spawner is refused by `run_shell_child`, before anything is written.
    #[tokio::test(flavor = "current_thread")]
    async fn ninth_nested_spawn_is_refused_on_the_request_path() {
        let parent = Parent::new();
        let spawner = format!("spawner-{}", parent.id);
        seed_spawns(&spawner, 8);
        let r = nested(parent.request("ninth-e", SubagentOwner::Task), &spawner);
        let results = parent.spawn_all(vec![r]).await;
        assert_eq!(
            error(&results[0]),
            "spawn budget exhausted after 8 spawns (subagents.max_spawns_per_agent); do the remaining work directly"
        );
        assert!(!parent.subagent_meta("ninth-e").exists());
    }

    /// R-18 (c): a message wake to a finished child (`resume_from == id`) after its spawner made 8 spawns is not
    /// charged; it reaches the in-place transcript load (empty in this fixture) instead of the budget refusal.
    #[tokio::test(flavor = "current_thread")]
    async fn wake_after_eight_spawns_is_not_charged() {
        let parent = Parent::new();
        let spawner = format!("spawner-{}", parent.id);
        seed_spawns(&spawner, 8);
        parent.finished_child("woken-f", None, None);
        let mut wake = nested(parent.request("woken-f", SubagentOwner::Task), &spawner);
        wake.resume_from = Some("woken-f".into());
        let results = parent.spawn_all(vec![wake]).await;
        let err = error(&results[0]);
        assert!(
            err.starts_with("Cannot resume from subagent 'woken-f'"),
            "{err}"
        );
    }

    /// R-18 (c): a charge is refunded when the worktree step then fails, so 8 failed spawns leave the budget whole.
    #[tokio::test(flavor = "current_thread")]
    async fn failed_worktree_step_refunds_the_spawn_charge() {
        let parent = Parent::new();
        let spawner = format!("spawner-{}", parent.id);
        let gone = parent.cwd.path().join("gone-worktree");
        parent.finished_child("src-g", Some(&gone), None);
        let mut requests: Vec<_> = (0..8)
            .map(|n| {
                let mut r = nested(
                    isolated(parent.request(&format!("g{n}"), SubagentOwner::workflow("run-g"))),
                    &spawner,
                );
                r.resume_from = Some("src-g".into());
                r
            })
            .collect();
        // The 9th is a charged resume that passes the worktree step and stops at the fixture's missing transcript.
        let mut last = nested(parent.request("g-last", SubagentOwner::Task), &spawner);
        last.resume_from = Some("src-g".into());
        requests.push(last);
        let results = parent.spawn_all(requests).await;
        for result in &results[..8] {
            let err = error(result);
            assert!(err.starts_with("isolated worktree unavailable:"), "{err}");
        }
        let err = error(&results[8]);
        assert!(
            err.starts_with("Cannot resume from subagent 'src-g'"),
            "the 9th spawn was refused, so the failed spawns kept their charge: {err}"
        );
    }
}

#[tokio::test]
async fn disk_fallback_fork_strips_reasoning_from_the_stored_copy_only_when_requested() {
    use crate::session::storage::{Access, JsonlStorageAdapter, StorageAdapter};
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let adapter = JsonlStorageAdapter::new();
    let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(HashMap::new());
    let info = |id: &str| SessionInfo {
        id: acp::SessionId::new(id.to_owned()),
        cwd: "/workspace".into(),
    };
    let parent = info("parent");
    adapter
        .init_session(&parent, acp::ModelId::new("test-model"))
        .await
        .unwrap();
    for item in [
        ConversationItem::user("what?"),
        reasoning(),
        assistant("answer"),
    ] {
        adapter.append_chat_message(&parent, &item).await.unwrap();
    }
    ctx.parent_session_info = Some(parent);
    ctx.parent_chat_state = None;
    for strip in [false, true] {
        let child = info(if strip { "strip" } else { "keep" });
        let result = bootstrap_initial_context(
            &request(SubagentOwner::Task, true, Some("m")),
            None,
            &ctx,
            &child,
            &session::persistence::session_dir(&child),
            None,
            "m",
            strip,
            resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
        assert!(matches!(result, BootstrapInitialContext::Ready(_)));
        let copy = adapter.load_session(&child, Access::Reader).await.unwrap();
        assert_eq!(
            copy.chat_history
                .iter()
                .any(|item| matches!(item, ConversationItem::Reasoning(_))),
            !strip
        );
    }
}
