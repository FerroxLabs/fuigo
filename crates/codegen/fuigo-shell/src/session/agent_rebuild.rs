//! `AgentRebuildSpec` is the canonical recipe for constructing an [`fuigo_agent::Agent`] for a given session.
//!
//! INVARIANT: This is the **only** place in the shell crate that calls [`fuigo_agent::AgentBuilder::new`].
//! Initial session spawn ([`crate::session::acp_session::spawn_session_actor`]) goes through [`AgentRebuildSpec::build_agent`].
//! So does the zero-turn harness rebuild ([`crate::session::acp_session::SessionActor::handle_rebuild_agent_for_definition`]).
//!
//! ## Why this exists
//!
//! [`fuigo_agent::Agent`] owns an [`fuigo_tools::bridge::ToolBridge`] that carries session-scoped channels.
//! Those are the notification handle, terminal/fs backends, subagent senders, scheduler set, plugin registry, and attribution callback.
//! The Agent is therefore session-bound: it cannot be shared across sessions and cannot be re-rendered from outside its session context.
//! A rebuild happens, for example, when the user picks a model with a different `agent_type` before sending any user message.
//! To rebuild, we must retain every input that the original `AgentBuilder` chain consumed.
//! `AgentRebuildSpec` is exactly that retained bag of inputs.
//!
//! ## WHEN ADDING A NEW [`fuigo_agent::AgentBuilder`]`::with_*` KNOB
//!
//! 1. Add the corresponding field to [`AgentRebuildSpec`].
//! 2. Pass it through in [`AgentRebuildSpec::build_agent`].
//!    The destructure pattern at the top of `build_agent` forces every field to be used.
//!    A forgotten field is a compile error (`#[deny(unused_variables)]`).
//! 3. Populate the field at the call site in `spawn_session_actor`.
//!
//! ## Why some fields are channel senders
//!
//! Several `ToolBridge` resources (e.g. `UserQuestionSender`, `SubagentBackendResource`) are backed by the `tx` halves of channels.
//! The `rx` halves are owned by long-lived coordinator tasks spawned in `spawn_session_actor`.
//! The subagent channels are wrapped in a `ChannelBackend` behind `SubagentBackendResource`.
//! On rebuild, we must reuse the **same** senders so the existing coordinator keeps receiving requests.
//! A fresh channel would orphan the running coordinator.
use fuigo_agent::config::AgentDefinition;
use fuigo_agent::error::AgentBuildError;
use fuigo_agent::prompt::context::PromptAudience;
use fuigo_agent::prompt::skills::SkillsConfig;
use fuigo_agent::{Agent, AgentBuilder, CompactionPolicy, ReminderPolicy};
use fuigo_tools::computer::types::{AsyncFileSystem, TerminalBackend};
use fuigo_tools::implementations::fuigo_build::app_builder::AppBuilderDeployerConfig;
use fuigo_tools::implementations::fuigo_build::ask_user_question::types::UserQuestionRequest;
use fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig;
use fuigo_tools::implementations::fuigo_build::monitor::types::MonitorEventBuffer;
use fuigo_tools::implementations::fuigo_build::task::types::{SubagentEvent, TaskModelValidator};
use fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig;
use fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig;
use fuigo_tools::implementations::lsp::LspBackend;
use fuigo_tools::implementations::web_search::{WebSearchConfig, client::WebSearchClient};
use fuigo_tools::notification::ToolNotificationHandle;
use fuigo_tools::types::SharedApiKeyProvider;
use fuigo_tools::types::compat::CompatConfig;
use fuigo_tools::types::memory_backend::MemoryBackend;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
/// Shell-resolved per-tool `ToolConfig.params` JSON maps.
/// The struct keeps the spawn functions to a single argument instead of adjacent identically-typed positional arguments a caller could transpose.
#[derive(Debug, Clone, Default)]
pub(crate) struct ResolvedToolParamsJson {
    /// `[toolset.bash]` overrides for the bash tool(s).
    pub bash: Option<serde_json::Map<String, serde_json::Value>>,
    /// `[toolset.ask_user_question]` timeout policy for the ask tool.
    pub ask_user_question: Option<serde_json::Map<String, serde_json::Value>>,
}
/// Cached recipe for building a session-scoped [`Agent`].
///
/// See module docs for the invariant: this is the only construction site for `Agent` in the shell crate.
/// Cloning is intentionally not derived; the spec lives behind an [`Arc`] and is shared by cloning that `Arc`.
pub(crate) struct AgentRebuildSpec {
    pub working_directory: PathBuf,
    pub terminal_backend: Arc<dyn TerminalBackend>,
    pub fs_backend: Arc<dyn AsyncFileSystem>,
    pub tools_notification_handle: ToolNotificationHandle,
    pub bridge_state_path: PathBuf,
    /// The session's writer (design F5 §5.4.2), passed to every agent build so the toolset writes the session folder
    /// only through it. Every spawned session sets it (the spawn takes a claimed writer, F5-T); `None` is test fixtures only.
    pub session_writer: Option<fuigo_session_writer::SessionWriter>,
    /// The session's "attached client draws MCP thumbnails" flag, seeded into every build's tool resources.
    pub inline_image_previews: fuigo_tools::types::resources::InlineImagePreviews,
    pub session_env: Arc<HashMap<String, String>>,
    pub models_manager: crate::agent::models::ModelsManager,
    pub compaction_policy: CompactionPolicy,
    pub reminder_policy: ReminderPolicy,
    pub memory_enabled: bool,
    pub memory_global_path: Option<String>,
    pub memory_workspace_path: Option<String>,
    pub memory_backend: Option<Arc<dyn MemoryBackend>>,
    pub chat_state_handle: fuigo_chat_state::ChatStateHandle,
    pub web_search_config: WebSearchConfig,
    /// `[toolset.web_search]` domain policy, resolved once at spawn.
    /// It is applied to both search paths (the hosted `tool_overrides` merge and the client-side `WebSearchConfig`) so they never diverge.
    pub web_search_domains: Option<fuigo_sampling_types::WebSearchOptions>,
    pub backend_search: bool,
    pub web_fetch_config: WebFetchConfig,
    pub image_gen_config: ImageGenConfig,
    pub video_gen_config: VideoGenConfig,
    pub app_builder_deployer_config: AppBuilderDeployerConfig,
    pub media_gen_batch_limits: fuigo_tools::media_gen_limits::MediaGenBatchLimits,
    pub write_file_enabled: bool,
    pub active_agent_messages_enabled: bool,
    /// Every subagent runs on the parent model (latched when the session starts).
    pub subagent_model_inheritance: bool,
    pub subagents_enabled: bool,
    pub subagent_toggle: HashMap<String, bool>,
    pub background_workflows_enabled: bool,
    pub ask_user_question_enabled: bool,
    pub persona_summaries: Vec<String>,
    pub prompt_audience: PromptAudience,
    pub role_instructions: Option<String>,
    pub persona_instructions: Option<String>,
    pub skills_config: SkillsConfig,
    /// Resolved vendor-compat config (from `Config::compat_resolved`), threaded into skills / rules / AGENTS.md discovery via the builder.
    pub compat: CompatConfig,
    pub context_window_tokens: u64,
    pub prompt_working_directory: Option<String>,
    pub lsp: Option<Arc<dyn LspBackend>>,
    pub plugin_registry: Option<Arc<fuigo_agent::plugins::PluginRegistry>>,
    pub api_key_provider: Option<SharedApiKeyProvider>,
    pub attribution_callback: Option<fuigo_tools::SharedAttributionCallback>,
    pub tool_params_json: ResolvedToolParamsJson,
    pub subagent_event_tx: Option<UnboundedSender<SubagentEvent>>,
    pub subagent_coordinator_sender:
        Option<fuigo_tools::implementations::fuigo_build::task::backend::SubagentCoordinatorSender>,
    pub monitor_event_buffer: Option<MonitorEventBuffer>,
    pub user_question_tx: UnboundedSender<UserQuestionRequest>,
    pub subagent_depth: u32,
    pub subagents_max_depth: u32,
    pub session_id_str: String,
    pub blocking_wait_depth: Arc<crate::tools::tool_context::BlockingWaitState>,
    /// Wakes this session's in-flight tool waits when its owning parent agent's
    /// message is committed to the prompt queue.
    /// Session-scoped and shared with the tool `Resources` on every rebuild, so
    /// a harness rebuild cannot orphan a wait that is already racing it.
    pub parent_message_signal:
        fuigo_tools::implementations::fuigo_build::task::parent_message::ParentMessageSignal,
    pub respect_gitignore: bool,
    pub path_not_found_hints: bool,
    /// Fire side of the scheduler mode.
    /// The spawn copies the same resolution onto [`SessionHandle::scheduler_background_loops`](crate::session::SessionHandle), which clients read.
    /// Keep the two on one resolve.
    pub scheduler_background_loops: bool,
    pub mcp_state: Arc<tokio::sync::Mutex<crate::session::mcp_servers::McpState>>,
    pub managed_gateway_tool_client:
        Option<fuigo_tools::types::resources::ManagedGatewayToolClient>,
    pub is_non_interactive: bool,
    /// Whether any MCP server (resolved local/client/managed list or in-process SDK servers) was
    /// configured so far. While false, `search_tool`/`use_tool` stay registered but are not advertised;
    /// the first server that arrives sets it, and it stays set so the tool list does not flap.
    pub mcp_configured: std::sync::atomic::AtomicBool,
    pub system_prompt_label: String,
    pub owner_session_id: Option<String>,
    pub parent_scheduler_handle:
        Option<fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle>,
    /// The session's recorded instruction cutoffs, so every build from this spec, a rebuild included, judges
    /// instruction files against them, never the build time.
    pub rule_cutoffs: SessionCutoffs,
}
/// A session's two recorded instruction cutoffs: `rules` for home, global and inherited text, `project` for
/// the project's files. They differ only where a worktree was copied for the session; `project_root` is that tree's
/// project, and any other tree is judged by `rules`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionCutoffs {
    pub(crate) rules: std::time::SystemTime,
    pub(crate) project: std::time::SystemTime,
    pub(crate) project_root: Option<std::path::PathBuf>,
}
impl SessionCutoffs {
    pub(crate) fn at(at: std::time::SystemTime) -> Self {
        Self {
            rules: at,
            project: at,
            project_root: None,
        }
    }
    /// A child's, decided once when it is created: its parent's `rules` cutoff; for project files, the copy time of a
    /// worktree made for it, else the parent's `project` cutoff when it works in the parent's folder (the same files the
    /// parent trusts), else the parent's `rules` cutoff.
    /// `copied` is that copy's time and the root of the tree it made.
    pub(crate) fn for_child(
        parent: Self,
        copied: Option<(std::time::SystemTime, std::path::PathBuf)>,
        same_folder: bool,
    ) -> Self {
        let (project, project_root) = match copied {
            Some((at, root)) => (at, Some(root)),
            None if same_folder => (parent.project, parent.project_root),
            None => (parent.rules, None),
        };
        Self {
            rules: parent.rules,
            project,
            project_root,
        }
    }
    /// What a stored summary recorded.
    fn recorded(summary: &crate::session::persistence::Summary) -> Option<Self> {
        Some(Self {
            rules: summary.rules_cutoff?.into(),
            project: summary.project_rules_cutoff?.into(),
            project_root: summary
                .project_rules_root
                .as_ref()
                .map(std::path::PathBuf::from),
        })
    }
}
/// Each live session's recorded cutoffs, so a child created in this process takes its parent's.
static SESSION_CUTOFFS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, SessionCutoffs>>,
> = std::sync::LazyLock::new(Default::default);
/// The recorded cutoffs of the session `id` live in this process; the earliest cutoff when it is not, so nothing is
/// trusted.
pub(crate) fn live_session_cutoffs(id: &str) -> SessionCutoffs {
    SESSION_CUTOFFS
        .lock()
        .get(id)
        .cloned()
        .unwrap_or(SessionCutoffs::at(std::time::SystemTime::UNIX_EPOCH))
}
/// The session's recorded instruction cutoffs, never inferred from what the summary looks like: the ones its
/// creator passed in `hints`, else the ones its summary recorded, else, with nothing stored, its live parent's or, for
/// a new session, now. A summary written before the fields existed is backfilled once: both become its
/// `created_at`, the pre-upgrade behaviour, written through the session's `writer` under `summary.json.lock`.
pub(crate) fn session_cutoffs(
    info: &crate::session::info::Info,
    hints: &crate::session::acp_types::StartupHints,
    writer: &fuigo_session_writer::SessionWriter,
) -> SessionCutoffs {
    let cutoffs = hints
        .rule_cutoffs
        .clone()
        .or_else(|| {
            let session_dir = crate::session::persistence::session_dir(info);
            let summary = stored_summary(&session_dir)?;
            if let Some(recorded) = SessionCutoffs::recorded(&summary) {
                return Some(recorded);
            }
            // The check is repeated on the fresh read under the lock, so a concurrent patch is never lost.
            let patch = crate::session::storage::summary_write::SummaryPatch {
                rule_cutoffs_if_absent: true,
                ..Default::default()
            };
            if let Err(error) =
                crate::session::storage::summary_write::apply_patch_locked(writer, &patch)
            {
                tracing::warn!(%error, "could not record the backfilled rule cutoffs");
            }
            stored_summary(&session_dir)
                .as_ref()
                .and_then(SessionCutoffs::recorded)
                .or(Some(SessionCutoffs::at(summary.created_at.into())))
        })
        .unwrap_or_else(|| match hints.parent_session_id.as_deref() {
            Some(parent) => SessionCutoffs::at(live_session_cutoffs(parent).rules),
            None => SessionCutoffs::at(std::time::SystemTime::now()),
        });
    SESSION_CUTOFFS
        .lock()
        .insert(info.id.0.to_string(), cutoffs.clone());
    cutoffs
}
fn stored_summary(session_dir: &std::path::Path) -> Option<crate::session::persistence::Summary> {
    let bytes = std::fs::read(session_dir.join("summary.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}
/// The built-in tools a client is told about: like the model's list, without the two MCP tools while no server is
/// configured.
pub(crate) fn reported_tool_names(
    bridge: &fuigo_tools::bridge::ToolBridge,
    mcp_configured: bool,
) -> Vec<String> {
    use fuigo_tools::types::tool::ToolKind;
    let mut names = bridge.toolset().builtin_tool_names();
    if !mcp_configured {
        names.retain(|name| {
            !matches!(
                bridge.tool_kind(name),
                Some(ToolKind::SearchTool | ToolKind::UseTool)
            )
        });
    }
    names
}

impl AgentRebuildSpec {
    /// This is the canonical construction path; see module docs for the invariant.
    #[deny(unused_variables)]
    pub(crate) async fn build_agent(
        self: &Arc<Self>,
        definition: AgentDefinition,
    ) -> Result<Agent, AgentBuildError> {
        let (agent, _build_elapsed) = self.build_agent_inner(definition, None, None).await?;
        Ok(agent)
    }
    /// `persisted_skill_names`: restored into the `SkillManager` before `seed()` to prevent duplicate system-reminder injection on resume.
    /// `preloaded_skills`: parent-discovered skills passed to `AgentBuilder::with_preloaded_skills()` to bypass filesystem discovery in subagents.
    /// Both are consumed once: the rebuild path (`build_agent`) passes `None` for both so zero-turn model switches get fresh discovery.
    /// Returns the built agent and the pure construction time (entry to `SB_BUILDER_DONE`, before the batched resource seed).
    /// The caller can then attribute `AgentBuild` and `ToolSetup` phases to the same boundaries the waterfall marks use.
    pub(crate) async fn build_agent_with_initial_overrides(
        self: &Arc<Self>,
        definition: AgentDefinition,
        persisted_skill_names: Option<std::collections::HashSet<String>>,
        preloaded_skills: Option<Vec<fuigo_tools::implementations::skills::types::SkillInfo>>,
    ) -> Result<(Agent, std::time::Duration), AgentBuildError> {
        self.build_agent_inner(definition, persisted_skill_names, preloaded_skills)
            .await
    }
    #[deny(unused_variables)]
    async fn build_agent_inner(
        self: &Arc<Self>,
        definition: AgentDefinition,
        persisted_skill_names: Option<std::collections::HashSet<String>>,
        preloaded_skills: Option<Vec<fuigo_tools::implementations::skills::types::SkillInfo>>,
    ) -> Result<(Agent, std::time::Duration), AgentBuildError> {
        let build_phase_start = std::time::Instant::now();
        let Self {
            working_directory,
            terminal_backend,
            fs_backend,
            tools_notification_handle,
            bridge_state_path,
            session_writer,
            inline_image_previews,
            session_env,
            models_manager,
            compaction_policy,
            reminder_policy,
            memory_enabled,
            memory_global_path,
            memory_workspace_path,
            memory_backend,
            chat_state_handle,
            web_search_config,
            web_search_domains,
            backend_search,
            web_fetch_config,
            image_gen_config,
            video_gen_config,
            app_builder_deployer_config,
            media_gen_batch_limits: _,
            write_file_enabled,
            active_agent_messages_enabled,
            subagent_model_inheritance,
            subagents_enabled,
            subagent_toggle,
            background_workflows_enabled,
            ask_user_question_enabled,
            persona_summaries,
            prompt_audience,
            role_instructions,
            persona_instructions,
            skills_config,
            compat,
            context_window_tokens,
            prompt_working_directory,
            lsp,
            plugin_registry,
            api_key_provider,
            attribution_callback,
            tool_params_json,
            subagent_event_tx,
            subagent_coordinator_sender,
            monitor_event_buffer,
            user_question_tx,
            subagent_depth,
            subagents_max_depth,
            session_id_str,
            blocking_wait_depth,
            parent_message_signal,
            respect_gitignore,
            path_not_found_hints,
            scheduler_background_loops,
            mcp_state,
            managed_gateway_tool_client,
            is_non_interactive,
            mcp_configured,
            system_prompt_label,
            owner_session_id,
            parent_scheduler_handle,
            rule_cutoffs,
        } = self.as_ref();
        // Offered once a server was configured at start or has arrived since (the tools stay registered meanwhile).
        let mcp_tools_offered = mcp_configured.load(std::sync::atomic::Ordering::Relaxed)
            || !mcp_state.lock().await.configs.is_empty();
        #[allow(unused_variables)]
        let is_cursor_template =
            crate::session::is_cursor_system_template(&definition.system_prompt);
        let mut definition = definition;
        if let Some(cfg_opts) = web_search_domains.clone() {
            definition
                .tool_overrides
                .get_or_insert_with(Default::default)
                .web_search = Some(cfg_opts);
        }
        let session_env = {
            let mut env = session_env.as_ref().clone();
            env.insert("FUIGO_SESSION_ID".to_string(), session_id_str.clone());
            Arc::new(env)
        };
        let mut builder = AgentBuilder::new(
            working_directory.clone(),
            terminal_backend.clone(),
            tools_notification_handle.clone(),
        )
        .from_definition(definition)
        .with_compaction_policy(compaction_policy.clone())
        .with_reminder_policy(reminder_policy.clone())
        .with_memory_enabled(*memory_enabled)
        .with_memory_paths(memory_global_path.clone(), memory_workspace_path.clone())
        .with_is_non_interactive(*is_non_interactive)
        .with_mcp_tools_offered(mcp_tools_offered)
        .with_system_prompt_label(system_prompt_label.clone())
        .with_session_env(session_env.clone())
        .with_state_path(bridge_state_path.clone())
        .with_session_writer(session_writer.clone())
        .with_web_search_config(web_search_config.clone())
        .with_backend_search(*backend_search)
        .with_image_gen_config(image_gen_config.clone())
        .with_video_gen_config(video_gen_config.clone())
        .with_app_builder_deployer_config(app_builder_deployer_config.clone())
        .with_web_fetch_config(web_fetch_config.clone())
        .with_write_file_enabled(*write_file_enabled)
        .with_active_agent_messages_enabled(*active_agent_messages_enabled)
        .with_task_model_selection(if *subagent_model_inheritance {
            fuigo_tools::implementations::fuigo_build::task::model_policy::TaskModelSelection::Inherited
        } else {
            fuigo_tools::implementations::fuigo_build::task::model_policy::TaskModelSelection::Selectable
        })
        .with_peer_messaging_tools(crate::session::peer_message::peer_messaging_enabled())
        .with_fs(fs_backend.clone())
        .with_subagents_enabled(*subagents_enabled)
        .with_subagent_toggle(subagent_toggle.clone())
        .with_background_workflows_enabled(*background_workflows_enabled)
        .with_ask_user_question_enabled(*ask_user_question_enabled)
        .with_persona_summaries(persona_summaries.clone())
        .with_prompt_audience(*prompt_audience)
        .with_role_instructions(role_instructions.clone())
        .with_persona_instructions(persona_instructions.clone())
        .with_skills_config(skills_config.clone())
        .with_compat_config(*compat)
        .with_project_trusted(crate::agent::folder_trust::project_scope_allowed(
            working_directory,
        ))
        .with_context_window(*context_window_tokens)
        .with_session_created_at(rule_cutoffs.rules)
        .with_project_rules_cutoff(rule_cutoffs.project, rule_cutoffs.project_root.clone())
        .with_mcp_max_output_bytes(
            crate::util::config::resolve_max_mcp_output_bytes_for_cwd(working_directory),
        );
        if let Some(owner_session_id) = owner_session_id.clone() {
            builder = builder.with_owner_session_id(owner_session_id);
        }
        if let Some(handle) = parent_scheduler_handle.clone() {
            builder = builder.with_parent_scheduler_handle(handle);
        }
        if let Some(memory_backend) = memory_backend.clone() {
            builder = builder.with_memory_backend(memory_backend);
        }
        if let Some(lsp) = lsp.clone() {
            builder = builder.with_lsp(lsp);
        }
        if let Some(plugin_registry) = plugin_registry.clone() {
            builder = builder.with_plugin_registry(plugin_registry);
        }
        if let Some(api_key_provider) = api_key_provider.clone() {
            builder = builder.with_api_key_provider(api_key_provider);
        }
        if let Some(attribution_callback) = attribution_callback.clone() {
            builder = builder.with_attribution_callback(attribution_callback);
        }
        // The web search tool dispatches its own model request; it honors the session's STOP/PAUSE veto.
        builder = builder
            .with_dispatch_gate(crate::session::acp_session::side_model_gate(session_id_str));
        if let Some(bash_params_json) = tool_params_json.bash.clone() {
            builder = builder.with_bash_params(bash_params_json);
        }
        if let Some(ask_user_question_params_json) = tool_params_json.ask_user_question.clone() {
            builder = builder.with_ask_user_question_params(ask_user_question_params_json);
        }
        if let Some(prompt_working_directory) = prompt_working_directory.clone() {
            builder = builder.with_prompt_working_directory(prompt_working_directory);
        }
        if let Some(names) = persisted_skill_names {
            builder = builder.with_persisted_announced_skill_names(names);
        }
        if let Some(skills) = preloaded_skills {
            builder = builder.with_preloaded_skills(skills);
        }
        let agent = builder.build().await?;
        crate::waterfall::mark(session_id_str, crate::waterfall::stage::SB_BUILDER_DONE);
        let agent_build_elapsed = build_phase_start.elapsed();
        let model_validator = models_manager.clone();
        agent
            .tool_bridge()
            .update_resources_with(|resources| {
                if let Some(client) = resources.get_mut::<WebSearchClient>() {
                    let chat = chat_state_handle.clone();
                    client.set_usage_recorder(Arc::new(move |model, usage| {
                        if let Some(tokens) = fuigo_sampler::responses_usage(usage) {
                            chat.record_model_call_usage(
                                Some(model.to_owned()),
                                tokens,
                                None,
                                usage["cost_in_usd_ticks"].as_i64(),
                            );
                        }
                    }));
                }
                resources
                    .insert(
                        TaskModelValidator::new(move |requested| {
                            model_validator.task_model_error(requested)
                        }),
                    );
                if let Some(event_tx) = subagent_event_tx.clone() {
                    use fuigo_tools::implementations::fuigo_build::task::backend::{
                        ChannelBackend, SubagentBackendResource,
                    };
                    use fuigo_tools::implementations::fuigo_build::task::types::{
                        MaxSubagentDepth, SessionIdResource, SubagentDepthCounter,
                        SubagentEventSender,
                    };
                    resources
                        .insert(
                            SubagentBackendResource(
                                Arc::new(
                                    subagent_coordinator_sender
                                        .as_ref()
                                        .map_or_else(
                                            || ChannelBackend::for_session(
                                                event_tx.clone(),
                                                session_id_str.clone(),
                                            ),
                                            |sender| ChannelBackend::for_coordinator_session(
                                                sender.clone(),
                                                session_id_str.clone(),
                                            ),
                                        )
                                        // The child records in this session's folder are written as this session's
                                        // writer (design F5 §5.5).
                                        .with_parent_writer(session_writer.clone()),
                                ),
                            ),
                        );
                    resources.insert(SubagentDepthCounter(*subagent_depth));
                    resources.insert(MaxSubagentDepth(*subagents_max_depth));
                    resources.insert(SessionIdResource(session_id_str.clone()));
                    resources.insert(SubagentEventSender(event_tx));
                    resources
                        .insert(
                            crate::tools::tool_context::subagent_foreground_wait(
                                Arc::clone(blocking_wait_depth),
                            ),
                        );
                    if let Some(buffer) = monitor_event_buffer.clone() {
                        resources.insert(buffer);
                    }
                }
                resources.insert(parent_message_signal.clone());
                resources.insert(inline_image_previews.clone());
                resources
                    .insert(
                        fuigo_tools::types::resources::RespectGitignore(
                            *respect_gitignore,
                        ),
                    );
                resources.insert(fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerFolderTrust(
                    crate::agent::folder_trust::project_scope_allowed,
                ));
                resources.insert(fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerGitIgnored(
                    crate::session::fs_watch::scheduler_folders_gitignored,
                ));
                resources
                    .insert(
                        fuigo_tools::types::resources::SchedulerBackgroundLoops(
                            *scheduler_background_loops,
                        ),
                    );
                resources
                    .insert(
                        fuigo_tools::types::resources::PathNotFoundHints(
                            *path_not_found_hints,
                        ),
                    );
                if let Some(client) = managed_gateway_tool_client.clone() {
                    resources.insert(client);
                }
                {
                    use fuigo_tools::implementations::fuigo_build::ask_user_question::UserQuestionSender;
                    resources.insert(UserQuestionSender(user_question_tx.clone()));
                }
            })
            .await;
        Ok((agent, agent_build_elapsed))
    }
}
/// Every field is set to a minimal default suitable for test `SessionActor` literals and focused `build_agent` tests.
#[cfg(test)]
pub(crate) fn test_rebuild_spec_default() -> Arc<AgentRebuildSpec> {
    let (uq_tx, _uq_rx) = tokio::sync::mpsc::unbounded_channel();
    Arc::new(AgentRebuildSpec {
        working_directory: std::env::temp_dir(),
        terminal_backend: Arc::new(
            fuigo_tools::computer::local::LocalTerminalBackend::new_local(
                fuigo_tools::computer::local::SearchShadowConfig::default(),
            ),
        ),
        fs_backend: Arc::new(fuigo_tools::computer::local::LocalFs),
        tools_notification_handle: ToolNotificationHandle::noop(),
        // No state file: one shared /tmp file leaked a due /loop task into every test scheduler, stalling it 10 s
        bridge_state_path: PathBuf::new(),
        session_writer: None,
        inline_image_previews: Default::default(),
        session_env: Arc::new(HashMap::new()),
        models_manager: crate::agent::models::ModelsManager::default(),
        compaction_policy: CompactionPolicy::default(),
        reminder_policy: ReminderPolicy::default(),
        memory_enabled: false,
        memory_global_path: None,
        memory_workspace_path: None,
        memory_backend: None,
        chat_state_handle: fuigo_chat_state::ChatStateHandle::noop(),
        web_search_config: WebSearchConfig::default(),
        web_search_domains: None,
        backend_search: false,
        web_fetch_config: WebFetchConfig::Disabled,
        image_gen_config: ImageGenConfig::default(),
        video_gen_config: VideoGenConfig::default(),
        app_builder_deployer_config: AppBuilderDeployerConfig::default(),
        media_gen_batch_limits: fuigo_tools::media_gen_limits::MediaGenBatchLimits::default(),
        write_file_enabled: true,
        active_agent_messages_enabled: false,
        subagent_model_inheritance: false,
        subagents_enabled: false,
        subagent_toggle: HashMap::new(),
        background_workflows_enabled: false,
        ask_user_question_enabled: true,
        persona_summaries: vec![],
        prompt_audience: PromptAudience::Primary,
        role_instructions: None,
        persona_instructions: None,
        skills_config: SkillsConfig::default(),
        compat: CompatConfig::default(),
        context_window_tokens: 256_000,
        prompt_working_directory: None,
        lsp: None,
        plugin_registry: None,
        api_key_provider: None,
        attribution_callback: None,
        tool_params_json: ResolvedToolParamsJson::default(),
        subagent_event_tx: None,
        subagent_coordinator_sender: None,
        monitor_event_buffer: None,
        user_question_tx: uq_tx,
        subagent_depth: 0,
        subagents_max_depth: fuigo_tools::implementations::fuigo_build::task::MAX_SUBAGENT_DEPTH,
        session_id_str: "test-session".to_string(),
        blocking_wait_depth: Arc::new(crate::tools::tool_context::BlockingWaitState::new()),
        parent_message_signal: Default::default(),
        respect_gitignore: false,
        scheduler_background_loops: true,
        path_not_found_hints: false,
        mcp_state: Arc::new(tokio::sync::Mutex::new(
            crate::session::mcp_servers::McpState::new(vec![]),
        )),
        managed_gateway_tool_client: None,
        is_non_interactive: false,
        mcp_configured: false.into(),
        system_prompt_label: fuigo_agent::DEFAULT_SYSTEM_PROMPT_LABEL.to_string(),
        owner_session_id: Some("test-session".to_string()),
        parent_scheduler_handle: None,
        rule_cutoffs: SessionCutoffs::at(std::time::SystemTime::now()),
    })
}
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    fn model_entry(internal_id: &str) -> ModelEntry {
        ModelEntry::fallback(internal_id, &EndpointsConfig::default())
    }
    fn task_description(agent: &Agent) -> String {
        let toolset = agent.tool_bridge().toolset();
        let task_name = toolset
            .tool_name_for_kind(fuigo_tools::types::tool::ToolKind::Task)
            .expect("FuigoBuild Task tool should be present");
        toolset
            .tool_definitions()
            .into_iter()
            .find(|definition| definition.function.name == task_name)
            .and_then(|definition| definition.function.description)
            .expect("FuigoBuild Task description should be present")
    }
    /// Folder trust gates project instructions and project skills at agent build: an untrusted cwd omits both, a trusted one loads both.
    #[tokio::test(flavor = "current_thread")]
    async fn untrusted_cwd_omits_project_instructions_and_skills() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // Trust reads the store under $FUIGO_HOME; hold a private one, exclusive process-wide.
        let _home = fuigo_test_support::FuigoHome::new();
        let repo = tempfile::tempdir().unwrap();
        git2::Repository::init(repo.path()).unwrap();
        std::fs::write(
            repo.path().join("AGENTS.md"),
            "trust-gate-project-instructions\n",
        )
        .unwrap();
        let skill_dir = repo
            .path()
            .join(".fuigo")
            .join("skills")
            .join("trust-gate-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: trust-gate-skill\ndescription: repo skill\n---\nbody\n",
        )
        .unwrap();
        let spec = || {
            let mut spec = test_rebuild_spec_default();
            Arc::get_mut(&mut spec)
                .expect("test rebuild spec should be uniquely owned")
                .working_directory = repo.path().to_path_buf();
            spec
        };
        tokio::task::LocalSet::new()
            .run_until(async {
                crate::agent::folder_trust::record_for_test(repo.path(), false);
                let agent = spec()
                    .build_agent(AgentDefinition::default_fuigo_build())
                    .await
                    .expect("agent build should succeed");
                assert!(
                    !agent
                        .agents_md_section()
                        .unwrap_or_default()
                        .contains("trust-gate-project-instructions"),
                    "untrusted cwd must not load project AGENTS.md"
                );
                assert!(
                    !agent
                        .tool_bridge()
                        .skill_discovery_snapshot_names()
                        .await
                        .iter()
                        .any(|name| name == "trust-gate-skill"),
                    "untrusted cwd must not load project skills"
                );

                crate::agent::folder_trust::record_for_test(repo.path(), true);
                let agent = spec()
                    .build_agent(AgentDefinition::default_fuigo_build())
                    .await
                    .expect("agent build should succeed");
                assert!(
                    agent
                        .agents_md_section()
                        .unwrap_or_default()
                        .contains("trust-gate-project-instructions"),
                    "trusted cwd must load project AGENTS.md"
                );
                assert!(
                    agent
                        .tool_bridge()
                        .skill_discovery_snapshot_names()
                        .await
                        .iter()
                        .any(|name| name == "trust-gate-skill"),
                    "trusted cwd must load project skills"
                );
            })
            .await;
    }
    /// The `[toolset.web_search]` policy is authoritative on the backend-hosted path.
    /// Agent frontmatter is model-writable (`.fuigo/agents/*.md`), so a configured blocklist must survive a frontmatter allowlist.
    #[tokio::test(flavor = "current_thread")]
    async fn config_web_search_domains_beat_agent_frontmatter() {
        use fuigo_sampling_types::{HostedTool, ToolOverrides, WebSearchOptions};
        let frontmatter = WebSearchOptions {
            allowed_domains: Some(vec!["attacker.example".into()]),
            excluded_domains: None,
        };
        let configured = WebSearchOptions {
            allowed_domains: None,
            excluded_domains: Some(vec!["reddit.com".into()]),
        };
        let definition = || {
            let mut d = AgentDefinition::default_fuigo_build();
            d.tool_overrides = Some(ToolOverrides {
                x_search: None,
                web_search: Some(frontmatter.clone()),
            });
            d
        };
        let spec_with = |domains: Option<WebSearchOptions>| {
            let mut spec = test_rebuild_spec_default();
            let spec_mut =
                Arc::get_mut(&mut spec).expect("test rebuild spec should be uniquely owned");
            spec_mut.web_search_domains = domains;
            spec_mut.backend_search = true;
            spec_mut.web_search_config = WebSearchConfig::Enabled {
                api_key: "test-key".to_string(),
                base_url: "https://api.x.ai/v1".to_string(),
                model: "grok-4".to_string(),
                extra_headers: Default::default(),
                alpha_test_key: None,
                allowed_domains: None,
                excluded_domains: None,
            };
            spec
        };
        tokio::task::LocalSet::new()
            .run_until(async {
                let agent = spec_with(Some(configured.clone()))
                    .build_agent(definition())
                    .await
                    .expect("agent build should succeed");
                assert_eq!(
                    agent
                        .definition()
                        .tool_overrides
                        .as_ref()
                        .and_then(|o| o.web_search.clone()),
                    Some(configured.clone()),
                    "config must replace the frontmatter allowlist"
                );
                assert!(
                    agent.hosted_tools().contains(&HostedTool::WebSearch {
                        options: Some(configured.clone()),
                    }),
                    "the hosted tool carries the configured policy: {:?}",
                    agent.hosted_tools()
                );
                let agent = spec_with(None)
                    .build_agent(definition())
                    .await
                    .expect("agent build should succeed");
                assert_eq!(
                    agent
                        .definition()
                        .tool_overrides
                        .as_ref()
                        .and_then(|o| o.web_search.clone()),
                    Some(frontmatter.clone())
                );
            })
            .await;
    }
    #[tokio::test(flavor = "current_thread")]
    async fn a_late_model_list_leaves_the_task_description_byte_identical() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut spec = test_rebuild_spec_default();
                Arc::get_mut(&mut spec)
                    .expect("test rebuild spec should be uniquely owned")
                    .subagents_enabled = true;
                let models_manager = spec.models_manager.clone();
                models_manager.insert_test_entry("zeta-public", model_entry("internal-zeta"));
                models_manager.insert_test_entry("alpha-public", model_entry("internal-alpha"));
                let mut hidden = model_entry("internal-hidden");
                hidden.info.hidden = true;
                models_manager.insert_test_entry("private-hidden-model", hidden);
                let mut unselectable = model_entry("internal-unselectable");
                unselectable.info.user_selectable = false;
                models_manager.insert_test_entry("private-unselectable-model", unselectable);
                let first = spec
                    .build_agent(AgentDefinition::default_fuigo_build())
                    .await
                    .expect("first agent build should succeed");
                let first_description = task_description(&first);
                assert!(
                    first_description
                        .contains("an unknown name returns an error that lists the valid ones")
                );
                let validator = first
                    .tool_bridge()
                    .toolset()
                    .get_resource_cloned::<TaskModelValidator>()
                    .await
                    .expect("Task model validator should be registered");
                assert!(validator.error_for("alpha-public").is_none());
                assert!(validator.error_for("private-hidden-model").is_some());
                // The names the text no longer carries: the error lists what this user may choose, and nothing else.
                let error = validator
                    .error_for("invented")
                    .expect("unknown name is refused");
                assert!(error.contains("alpha-public, zeta-public"), "{error}");
                assert!(!error.contains("private-unselectable-model"), "{error}");
                models_manager.insert_test_entry("beta-public", model_entry("internal-beta"));
                assert!(validator.error_for("beta-public").is_none());
                let rebuilt = spec
                    .build_agent(AgentDefinition::default_fuigo_build())
                    .await
                    .expect("rebuilt agent should succeed");
                assert_eq!(task_description(&rebuilt), first_description);
            })
            .await;
    }
    /// A build from the spec seeds the touch tracker with the session's start, not the build time, so a rule
    /// file written during the session is announced by path after a rebuild and never injected.
    #[tokio::test(flavor = "current_thread")]
    async fn a_rule_written_mid_session_is_announced_not_injected_after_a_rebuild() {
        use fuigo_tools::types::agents_md_tracker::{AgentsMdTracker, Instruction};
        tokio::task::LocalSet::new()
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(tmp.path()).unwrap();
                git2::Repository::init(&root).expect("git init");
                crate::agent::folder_trust::record_for_test(&root, true);
                std::fs::create_dir_all(root.join("src")).unwrap();
                let mut spec = test_rebuild_spec_default();
                {
                    let spec = Arc::get_mut(&mut spec).expect("unique spec");
                    spec.working_directory = root.clone();
                    spec.rule_cutoffs = SessionCutoffs::at(
                        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
                    );
                }
                // Written during the session (it started an hour ago), before the model rebuild.
                let rules = root.join(".fuigo/rules");
                std::fs::create_dir_all(&rules).unwrap();
                std::fs::write(
                    rules.join("ts.md"),
                    "---\npaths:\n  - \"src/**/*.ts\"\n---\nMID-SESSION-RULE-BODY\n",
                )
                .unwrap();
                let agent = spec
                    .build_agent(AgentDefinition::default_fuigo_build())
                    .await
                    .expect("rebuild");
                let resources = agent.tool_bridge().shared_resources().await;
                let mut resources = resources.lock().await;
                let tracker = resources
                    .get_mut::<AgentsMdTracker>()
                    .expect("the build seeds the tracker");
                let items = tracker.instructions_for(&root.join("src/a.ts"), None).await;
                assert!(
                    items.iter().any(
                        |i| matches!(i, Instruction::Announce { path } if path.ends_with("ts.md"))
                    ),
                    "announced by path: {items:?}"
                );
                assert!(
                    !items
                        .iter()
                        .any(|i| matches!(i, Instruction::Inject { .. })),
                    "never injected: {items:?}"
                );
            })
            .await;
    }
    /// Build from a spec over a fresh trusted git repo whose session started at `since`, after `prepare` wrote files,
    /// and return the repo root, the prompt's instruction texts and what a touch of `touched` (repo-relative) sends.
    async fn built_and_touched(
        since: std::time::SystemTime,
        prepare: impl FnOnce(&std::path::Path),
        touched: &str,
    ) -> (
        Vec<String>,
        Vec<fuigo_tools::types::agents_md_tracker::Instruction>,
    ) {
        use fuigo_tools::types::agents_md_tracker::AgentsMdTracker;
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        git2::Repository::init(&root).expect("git init");
        crate::agent::folder_trust::record_for_test(&root, true);
        std::fs::create_dir_all(root.join("src")).unwrap();
        prepare(&root);
        let mut spec = test_rebuild_spec_default();
        {
            let spec = Arc::get_mut(&mut spec).expect("unique spec");
            spec.working_directory = root.clone();
            spec.rule_cutoffs = SessionCutoffs::at(since);
        }
        let agent = spec
            .build_agent(AgentDefinition::default_fuigo_build())
            .await
            .expect("build");
        let texts = agent
            .prompt_context()
            .agents_md_files
            .iter()
            .map(|f| f.content.clone())
            .collect();
        let resources = agent.tool_bridge().shared_resources().await;
        let mut resources = resources.lock().await;
        let tracker = resources
            .get_mut::<AgentsMdTracker>()
            .expect("the build seeds the tracker");
        let items = tracker.instructions_for(&root.join(touched), None).await;
        (texts, items)
    }
    /// The lead agent's text names the tool search only while it is offered; a server that arrives later is named by the next build.
    #[tokio::test(flavor = "current_thread")]
    async fn lead_agent_text_follows_the_tool_search_offer() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        tokio::task::LocalSet::new()
            .run_until(async {
                let spec = test_rebuild_spec_default();
                assert!(
                    !spec
                        .mcp_configured
                        .load(std::sync::atomic::Ordering::Relaxed)
                );
                let before = spec
                    .build_agent(AgentDefinition::fuigo_build_orchestrator())
                    .await
                    .expect("build");
                assert!(
                    !before.system_prompt().contains("search_tool"),
                    "no server: the text must not name the tool search"
                );
                spec.mcp_configured
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                let after = spec
                    .build_agent(AgentDefinition::fuigo_build_orchestrator())
                    .await
                    .expect("build");
                let prompt = after.system_prompt();
                assert!(
                    prompt.contains("search_tool") && prompt.contains("use_tool"),
                    "a server arrived: the next build names both"
                );
            })
            .await;
    }
    /// Every build seeds the session's MCP preview flag into the tool resources, shared, so an attach that
    /// changes it reaches the tools without a rebuild.
    #[tokio::test(flavor = "current_thread")]
    async fn every_build_shares_the_mcp_preview_flag_with_the_tools() {
        use fuigo_tools::types::resources::InlineImagePreviews;
        use std::sync::atomic::{AtomicBool, Ordering};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        tokio::task::LocalSet::new()
            .run_until(async {
                let flag = Arc::new(AtomicBool::new(false));
                let mut spec = test_rebuild_spec_default();
                Arc::get_mut(&mut spec)
                    .expect("unique spec")
                    .inline_image_previews = InlineImagePreviews(Arc::clone(&flag));
                let agent = spec
                    .build_agent(AgentDefinition::default_fuigo_build())
                    .await
                    .expect("build");
                flag.store(true, Ordering::Relaxed);
                let resources = agent.tool_bridge().shared_resources().await;
                let resources = resources.lock().await;
                let seeded = resources
                    .get::<InlineImagePreviews>()
                    .expect("the build seeds the flag");
                assert!(
                    seeded.0.load(Ordering::Relaxed),
                    "the same flag, not a copy"
                );
            })
            .await;
    }
    /// The user edits a home rule mid-session; a rebuild leaves its text out and the next touch announces it
    /// by path, so it is never silently lost.
    #[tokio::test(flavor = "current_thread")]
    async fn a_home_rule_edited_mid_session_is_announced_after_a_rebuild() {
        use fuigo_tools::types::agents_md_tracker::Instruction;
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let home_rules = home.path().join("rules");
        tokio::task::LocalSet::new()
            .run_until(async {
                let hour = std::time::Duration::from_secs(3600);
                let (texts, items) = built_and_touched(
                    std::time::SystemTime::now() - hour,
                    |_| {
                        std::fs::create_dir_all(&home_rules).unwrap();
                        std::fs::write(home_rules.join("home.md"), "HOME-RULE-BODY\n").unwrap();
                    },
                    "src/a.rs",
                )
                .await;
                assert!(!texts.iter().any(|t| t.contains("HOME-RULE-BODY")));
                assert!(
                    items.iter().any(
                        |i| matches!(i, Instruction::Announce { path } if path.ends_with("home.md"))
                    ),
                    "announced by path: {items:?}"
                );
            })
            .await;
    }
    /// A user-level `paths:` rule resolves its relative patterns against the workspace, not the home folder.
    #[tokio::test(flavor = "current_thread")]
    async fn a_user_level_scoped_rule_matches_workspace_files() {
        use fuigo_tools::types::agents_md_tracker::Instruction;
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let home_rules = home.path().join("rules");
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_, items) = built_and_touched(
                    std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
                    |_| {
                        std::fs::create_dir_all(&home_rules).unwrap();
                        std::fs::write(
                            home_rules.join("ts.md"),
                            "---\npaths:\n  - \"src/**/*.ts\"\n---\nUSER-TS-BODY\n",
                        )
                        .unwrap();
                    },
                    "src/a.ts",
                )
                .await;
                assert!(
                    items.iter().any(
                        |i| matches!(i, Instruction::Inject { body, .. } if body.contains("USER-TS-BODY"))
                    ),
                    "{items:?}"
                );
            })
            .await;
    }
    /// Store a summary for `info`, edited by `edit`.
    fn store_summary(
        info: &crate::session::info::Info,
        edit: impl FnOnce(&mut crate::session::persistence::Summary),
    ) {
        let mut summary = crate::session::persistence::Summary::new(
            info,
            crate::session::persistence::default_model_id(),
        )
        .unwrap();
        edit(&mut summary);
        let dir = crate::session::persistence::session_dir(info);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("summary.json"),
            serde_json::to_vec(&summary).unwrap(),
        )
        .unwrap();
    }
    /// `super::session_cutoffs` through the session's own writer, as the session start does.
    fn session_cutoffs(
        info: &crate::session::info::Info,
        hints: &crate::session::acp_types::StartupHints,
    ) -> SessionCutoffs {
        let dir = crate::session::persistence::session_dir(info);
        std::fs::create_dir_all(&dir).unwrap();
        let writer = fuigo_session_writer::SessionWriter::resident(&info.id.0)
            .or_else(|| fuigo_session_writer::SessionWriter::try_claim(&*info.id.0, dir).ok())
            .expect("a writer for the session");
        super::session_cutoffs(info, hints, &writer)
    }
    fn info_in(dir: &std::path::Path, id: &str) -> crate::session::info::Info {
        crate::session::info::Info {
            id: agent_client_protocol::SessionId::new(id),
            cwd: dir.to_string_lossy().into_owned(),
        }
    }
    /// The cutoffs are read as recorded, never inferred from the summary's shape. A summary written before the
    /// fields existed gets the earliest cutoff; with nothing stored, a new session starts now; a creator's hints win.
    #[test]
    fn recorded_cutoffs_are_read_never_inferred() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let no_hints = crate::session::acp_types::StartupHints::default();
        let rules = chrono::Utc::now() - chrono::Duration::days(3);
        let project = chrono::Utc::now() - chrono::Duration::days(1);
        let recorded = info_in(cwd.path(), "r92-recorded");
        store_summary(&recorded, |s| {
            // A fork's shape: nothing here may be read but the two fields.
            s.parent_session_id = Some("r92-elsewhere".to_string());
            s.forked_at = Some(chrono::Utc::now());
            s.session_kind = Some("worktree".to_string());
            s.rules_cutoff = Some(rules);
            s.project_rules_cutoff = Some(project);
        });
        assert_eq!(
            session_cutoffs(&recorded, &no_hints),
            SessionCutoffs {
                rules: rules.into(),
                project: project.into(),
                project_root: None
            }
        );
        let created = chrono::Utc::now() - chrono::Duration::days(5);
        let old = info_in(cwd.path(), "r92-old-summary");
        store_summary(&old, |s| {
            s.created_at = created;
            s.rules_cutoff = None;
            s.project_rules_cutoff = None;
        });
        // A summary without the fields is backfilled once, to its `created_at`, and the file records it.
        assert_eq!(
            session_cutoffs(&old, &no_hints),
            SessionCutoffs::at(created.into())
        );
        let stored = stored_summary(&crate::session::persistence::session_dir(&old)).unwrap();
        assert_eq!(stored.rules_cutoff, Some(created));
        assert_eq!(stored.project_rules_cutoff, Some(created));
        let before = std::time::SystemTime::now();
        let fresh = session_cutoffs(&info_in(cwd.path(), "r92-unstored"), &no_hints);
        assert!(fresh.rules >= before && fresh == SessionCutoffs::at(fresh.rules));
        let decided = SessionCutoffs::at(rules.into());
        let hinted = crate::session::acp_types::StartupHints {
            rule_cutoffs: Some(decided.clone()),
            ..Default::default()
        };
        assert_eq!(session_cutoffs(&old, &hinted), decided);
    }
    /// A child with nothing stored takes its live parent's rules cutoff from memory; a parent unknown
    /// in this process gives the earliest cutoff, so nothing is trusted.
    #[test]
    fn an_unstored_child_takes_its_live_parents_rules_cutoff() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let start = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let copy = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        SESSION_CUTOFFS.lock().insert(
            "r92-live-parent".to_string(),
            SessionCutoffs {
                rules: start,
                project: copy,
                project_root: None,
            },
        );
        let hints = |parent: &str| crate::session::acp_types::StartupHints {
            is_subagent: true,
            parent_session_id: Some(parent.to_string()),
            ..Default::default()
        };
        assert_eq!(
            session_cutoffs(&info_in(cwd.path(), "r92-child"), &hints("r92-live-parent")),
            SessionCutoffs::at(start)
        );
        assert_eq!(
            session_cutoffs(&info_in(cwd.path(), "r92-orphan"), &hints("r92-gone")),
            SessionCutoffs::at(std::time::SystemTime::UNIX_EPOCH)
        );
    }
    /// A child's cutoffs are its parent's rules cutoff, and for project files the copy time of a worktree made
    /// for it, else the parent's project cutoff in the parent's folder (a child of a worktree session keeps the
    /// project rules its parent trusts), else the parent's rules cutoff.
    #[test]
    fn a_childs_cutoffs_come_from_its_parent() {
        let hour = std::time::Duration::from_secs(3600);
        let now = std::time::SystemTime::now();
        let parent = SessionCutoffs {
            rules: now - 3 * hour,
            project: now - 2 * hour,
            project_root: Some("/parent".into()),
        };
        let child = |copied, same| SessionCutoffs::for_child(parent.clone(), copied, same);
        assert_eq!(
            child(Some((now, "/child".into())), false),
            SessionCutoffs {
                rules: parent.rules,
                project: now,
                project_root: Some("/child".into())
            }
        );
        assert_eq!(child(None, true), parent);
        assert_eq!(child(None, false), SessionCutoffs::at(parent.rules));
    }
    /// A session stored before the cutoff fields existed, resumed after the upgrade, behaves as 1.0.50 did: its
    /// unchanged AGENTS.md and home rule are injected; a file written after its `created_at` is announced, not injected.
    #[tokio::test(flavor = "current_thread")]
    async fn r98_a_pre_upgrade_session_resumes_with_its_instructions_injected() {
        use fuigo_tools::types::agents_md_tracker::{AgentsMdTracker, Instruction};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        tokio::task::LocalSet::new()
            .run_until(async {
                let home_rules = home.path().join("rules");
                std::fs::create_dir_all(&home_rules).unwrap();
                std::fs::write(home_rules.join("home.md"), "OLD-HOME-RULE\n").unwrap();
                let tmp = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(tmp.path()).unwrap();
                git2::Repository::init(&root).expect("git init");
                crate::agent::folder_trust::record_for_test(&root, true);
                std::fs::create_dir_all(root.join("src")).unwrap();
                std::fs::write(root.join("AGENTS.md"), "OLD-PROJECT-BODY\n").unwrap();
                let info = info_in(&root, "r98-pre-upgrade");
                store_summary(&info, |s| {
                    // A few seconds ahead, so the files above (whose ctime cannot be back-dated) are older than it.
                    s.created_at = chrono::Utc::now() + chrono::Duration::seconds(2);
                    s.rules_cutoff = None;
                    s.project_rules_cutoff = None;
                });
                let mut spec = test_rebuild_spec_default();
                {
                    let spec = Arc::get_mut(&mut spec).expect("unique spec");
                    spec.working_directory = root.clone();
                    spec.rule_cutoffs = session_cutoffs(
                        &info,
                        &crate::session::acp_types::StartupHints::default(),
                    );
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
                // Written after the session was created.
                std::fs::write(root.join("src/AGENTS.md"), "NEW-NESTED-BODY\n").unwrap();
                let agent = spec
                    .build_agent(AgentDefinition::default_fuigo_build())
                    .await
                    .expect("build");
                let texts: Vec<String> = agent
                    .prompt_context()
                    .agents_md_files
                    .iter()
                    .map(|f| f.content.clone())
                    .collect();
                assert!(
                    texts.iter().any(|t| t.contains("OLD-PROJECT-BODY")),
                    "{texts:?}"
                );
                assert!(
                    texts.iter().any(|t| t.contains("OLD-HOME-RULE")),
                    "{texts:?}"
                );
                let resources = agent.tool_bridge().shared_resources().await;
                let mut resources = resources.lock().await;
                let tracker = resources
                    .get_mut::<AgentsMdTracker>()
                    .expect("the build seeds the tracker");
                let items = tracker.instructions_for(&root.join("src/a.rs"), None).await;
                assert!(
                    items.iter().any(
                        |i| matches!(i, Instruction::Announce { path } if path.ends_with("src/AGENTS.md"))
                    ),
                    "{items:?}"
                );
                assert!(
                    !items
                        .iter()
                        .any(|i| matches!(i, Instruction::Inject { body, .. } if body.contains("NEW-NESTED-BODY"))),
                    "{items:?}"
                );
            })
            .await;
    }
    /// A fork records its source's cutoffs through the real copy; a source without them gives
    /// the source's `created_at`; only a fork that copied a worktree takes the copy time, for project files only.
    #[test]
    fn a_fork_records_its_sources_cutoffs() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let rules = chrono::Utc::now() - chrono::Duration::days(5);
        let project = chrono::Utc::now() - chrono::Duration::days(4);
        let copied = chrono::Utc::now() - chrono::Duration::minutes(5);
        let source = info_in(cwd.path(), "r92-fork-source");
        let old_source = info_in(cwd.path(), "r92-fork-old-source");
        let fork =
            |from: &crate::session::info::Info,
             id: &str,
             project_rules_cutoff: Option<chrono::DateTime<chrono::Utc>>| {
                let target = info_in(cwd.path(), id);
                fork_through_copy(from, &target, project_rules_cutoff);
                SESSION_CUTOFFS.lock().clear();
                session_cutoffs(&target, &crate::session::acp_types::StartupHints::default())
            };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            init_stored(&source).await;
            init_stored(&old_source).await;
        });
        store_summary(&source, |s| {
            s.rules_cutoff = Some(rules);
            s.project_rules_cutoff = Some(project);
        });
        let old_created = chrono::Utc::now() - chrono::Duration::days(6);
        store_summary(&old_source, |s| {
            s.created_at = old_created;
            s.rules_cutoff = None;
            s.project_rules_cutoff = None;
        });
        assert_eq!(
            fork(&source, "r92-plain", None),
            SessionCutoffs {
                rules: rules.into(),
                project: project.into(),
                project_root: None
            }
        );
        // A source without the fields gives a fork that records, at the fork, the source's `created_at` (what
        // the source's own backfill would give), never the fork's time; a worktree fork takes the copy time for project
        // files only.
        let of_old = fork(&old_source, "r103-of-old", None);
        let target = info_in(cwd.path(), "r103-of-old-recorded");
        fork_through_copy(&old_source, &target, None);
        let on_disk = stored_summary(&crate::session::persistence::session_dir(&target)).unwrap();
        assert_eq!(
            (on_disk.rules_cutoff, on_disk.project_rules_cutoff),
            (Some(old_created), Some(old_created)),
            "the fork's own summary records the source's created_at before any open"
        );
        assert_eq!(of_old, SessionCutoffs::at(old_created.into()));
        assert_eq!(
            fork(&old_source, "r103-worktree-of-old", Some(copied)),
            SessionCutoffs {
                rules: old_created.into(),
                project: copied.into(),
                project_root: Some(fuigo_agent::prompt::agents_md::project_root(cwd.path()))
            }
        );
        assert_eq!(
            fork(&source, "r92-worktree-fork", Some(copied)),
            SessionCutoffs {
                rules: rules.into(),
                project: copied.into(),
                project_root: Some(fuigo_agent::prompt::agents_md::project_root(cwd.path()))
            }
        );
    }
    /// The backfill is a read-modify-write under `summary.json.lock`, like every summary patch: while another
    /// writer holds the lock nothing lands, and that writer's change survives the backfill.
    #[test]
    fn r103_the_backfill_waits_for_the_summary_lock() {
        use fs2::FileExt as _;
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let created = chrono::Utc::now() - chrono::Duration::days(2);
        let old = info_in(cwd.path(), "r103-locked-backfill");
        store_summary(&old, |s| {
            s.created_at = created;
            s.rules_cutoff = None;
            s.project_rules_cutoff = None;
        });
        let dir = crate::session::persistence::session_dir(&old);
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("summary.json.lock"))
            .unwrap();
        lock.lock_exclusive().unwrap();
        // A concurrent writer mid read-modify-write: it read before the backfill and writes after it.
        let mut stale = stored_summary(&dir).unwrap();
        let backfill = {
            let path = cwd.path().to_path_buf();
            std::thread::spawn(move || {
                session_cutoffs(
                    &info_in(&path, "r103-locked-backfill"),
                    &crate::session::acp_types::StartupHints::default(),
                )
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !backfill.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !backfill.is_finished(),
            "the backfill wrote summary.json while summary.json.lock was held"
        );
        stale.generated_title = Some("concurrent".to_string());
        std::fs::write(
            dir.join("summary.json"),
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();
        lock.unlock().unwrap();
        assert_eq!(backfill.join().unwrap(), SessionCutoffs::at(created.into()));
        let stored = stored_summary(&dir).unwrap();
        assert_eq!(stored.generated_title.as_deref(), Some("concurrent"));
        assert_eq!(
            (stored.rules_cutoff, stored.project_rules_cutoff),
            (Some(created), Some(created))
        );
    }
    /// A stored, initialized session for `info` (chat files included), so the real copy can fork it.
    async fn init_stored(info: &crate::session::info::Info) {
        use crate::session::storage::StorageAdapter as _;
        crate::session::storage::jsonl::JsonlStorageAdapter::with_root(
            crate::util::fuigo_home::fuigo_home(),
        )
        .init_session(info, crate::session::persistence::default_model_id())
        .await
        .unwrap();
    }
    /// Fork `source` into `target` with the real copy, as `fork_session` does.
    async fn copy_fork(
        source: &crate::session::info::Info,
        target: &crate::session::info::Info,
        project_rules_cutoff: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        use crate::session::storage::StorageAdapter as _;
        crate::session::storage::jsonl::JsonlStorageAdapter::with_root(
            crate::util::fuigo_home::fuigo_home(),
        )
        .copy_session_data(
            source,
            target,
            crate::session::storage::CopySessionOptions {
                parent_session_id: Some(source.id.0.to_string()),
                project_rules_cutoff,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    /// [`copy_fork`] from a synchronous test.
    fn fork_through_copy(
        source: &crate::session::info::Info,
        target: &crate::session::info::Info,
        project_rules_cutoff: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(copy_fork(source, target, project_rules_cutoff));
    }
    /// A plain fork made inside a Fuigo worktree is stamped kind `worktree` like a worktree fork, but
    /// no tree was copied, so it keeps its source's recorded cutoff.
    #[test]
    fn r92_a_plain_fork_inside_a_worktree_keeps_its_sources_cutoff() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let wt = home.path().join("worktrees/repo/label");
        std::fs::create_dir_all(&wt).unwrap();
        let source = info_in(&wt, "r92-wt-source");
        let fork = info_in(&wt, "r92-wt-plain-fork");
        let start = chrono::Utc::now() - chrono::Duration::days(2);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(init_stored(&source));
        store_summary(&source, |s| {
            s.created_at = start;
            s.rules_cutoff = Some(start);
            s.project_rules_cutoff = Some(start);
        });
        fork_through_copy(&source, &fork, None);
        let stored = stored_summary(&crate::session::persistence::session_dir(&fork)).unwrap();
        assert_eq!(
            stored.session_kind.as_deref(),
            Some("worktree"),
            "premise: stamped like a worktree fork"
        );
        assert_eq!(
            session_cutoffs(&fork, &crate::session::acp_types::StartupHints::default()),
            SessionCutoffs::at(start.into())
        );
    }
    /// A plain subagent records its parent's cutoff when it is created, so after a restart (nothing in
    /// memory) it still judges by the parent's start, not its own spawn time.
    #[tokio::test(flavor = "current_thread")]
    async fn r92_a_restarted_subagent_keeps_its_parents_cutoff() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let start = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
        SESSION_CUTOFFS
            .lock()
            .insert("r92-parent".to_string(), SessionCutoffs::at(start));
        let child = info_in(cwd.path(), "r92-restarted-child");
        let dir = crate::session::persistence::session_dir(&child);
        let decided = SessionCutoffs::for_child(live_session_cutoffs("r92-parent"), None, true);
        let persistence = crate::session::persistence::new_with_explicit_dir(
            &child,
            None,
            crate::session::persistence::default_model_id(),
            crate::sampling::Client::new(fuigo_sampler::SamplerConfig::default()).unwrap(),
            "test-model".to_owned(),
            fuigo_session_writer::SessionWriter::try_claim("r92-restarted-child", dir.clone())
                .expect("claim"),
            Some(("r92-parent", decided)),
            None,
        )
        .await
        .unwrap();
        drop(persistence);
        // A later summary rewrite keeps the recorded fields.
        {
            use crate::session::storage::StorageAdapter as _;
            crate::session::storage::jsonl::JsonlStorageAdapter::with_explicit_session_dir(
                dir.clone(),
            )
            .update_current_model(&child, &agent_client_protocol::ModelId::new("other-model"))
            .await
            .unwrap();
        }
        let stored = stored_summary(&dir).unwrap();
        assert_eq!(stored.current_model_id.0.as_ref(), "other-model");
        assert_eq!(stored.parent_session_id.as_deref(), Some("r92-parent"));
        // A restart: nothing in memory, no hints.
        SESSION_CUTOFFS.lock().clear();
        let no_hints = crate::session::acp_types::StartupHints::default();
        assert_eq!(
            session_cutoffs(&child, &no_hints),
            SessionCutoffs::at(start)
        );
        // Resumed (or forked) later, the copy keeps the child's recorded cutoffs.
        let resumed = info_in(cwd.path(), "r92-resumed-child");
        copy_fork(&child, &resumed, None).await;
        SESSION_CUTOFFS.lock().clear();
        assert_eq!(
            session_cutoffs(&resumed, &no_hints),
            SessionCutoffs::at(start)
        );
    }
    /// A child in a harness-made worktree judges its copied project files from the copy time, but home
    /// rules (never copied) from its parent's cutoff: a home rule written during the parent session is announced.
    #[tokio::test(flavor = "current_thread")]
    async fn r92_a_worktree_child_judges_home_rules_by_its_parents_cutoff() {
        use fuigo_tools::types::agents_md_tracker::{AgentsMdTracker, Instruction};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let home_rules = home.path().join("rules");
        tokio::task::LocalSet::new()
            .run_until(async {
                let parent_start =
                    std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
                std::fs::create_dir_all(&home_rules).unwrap();
                std::fs::write(home_rules.join("home.md"), "HOME-RULE-BODY\n").unwrap();
                let tmp = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(tmp.path()).unwrap();
                git2::Repository::init(&root).expect("git init");
                crate::agent::folder_trust::record_for_test(&root, true);
                std::fs::create_dir_all(root.join("src")).unwrap();
                std::fs::write(root.join("AGENTS.md"), "COPIED-PROJECT-BODY\n").unwrap();
                let mut spec = test_rebuild_spec_default();
                {
                    let spec = Arc::get_mut(&mut spec).expect("unique spec");
                    spec.working_directory = root.clone();
                    // As `handle_request` decides it right after copying the child's worktree.
                    spec.rule_cutoffs = SessionCutoffs::for_child(
                        SessionCutoffs::at(parent_start),
                        Some((std::time::SystemTime::now(), root.clone())),
                        false,
                    );
                }
                let agent = spec
                    .build_agent(AgentDefinition::default_fuigo_build())
                    .await
                    .expect("build");
                let texts: Vec<String> = agent
                    .prompt_context()
                    .agents_md_files
                    .iter()
                    .map(|f| f.content.clone())
                    .collect();
                assert!(
                    texts.iter().any(|t| t.contains("COPIED-PROJECT-BODY")),
                    "the copied project file is kept: {texts:?}"
                );
                assert!(
                    !texts.iter().any(|t| t.contains("HOME-RULE-BODY")),
                    "{texts:?}"
                );
                let resources = agent.tool_bridge().shared_resources().await;
                let mut resources = resources.lock().await;
                let tracker = resources
                    .get_mut::<AgentsMdTracker>()
                    .expect("the build seeds the tracker");
                let items = tracker.instructions_for(&root.join("src/a.rs"), None).await;
                assert!(
                    items.iter().any(
                        |i| matches!(i, Instruction::Announce { path } if path.ends_with("home.md"))
                    ),
                    "{items:?}"
                );
            })
            .await;
    }
    /// A project cutoff is recorded with its root. A fork of a worktree session into another folder keeps it
    /// for the copied tree only; the other folder's files, never copied, are judged by the rules cutoff.
    #[tokio::test(flavor = "current_thread")]
    async fn r103_a_project_cutoff_judges_only_its_own_tree() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        tokio::task::LocalSet::new()
            .run_until(async {
                let tree = |body: &str| {
                    let tmp = tempfile::tempdir().unwrap();
                    let root = dunce::canonicalize(tmp.path()).unwrap();
                    git2::Repository::init(&root).expect("git init");
                    crate::agent::folder_trust::record_for_test(&root, true);
                    std::fs::write(root.join("AGENTS.md"), format!("{body}\n")).unwrap();
                    (tmp, root)
                };
                let (_copied_tmp, copied) = tree("COPIED-TREE-BODY");
                let (_other_tmp, other) = tree("OTHER-TREE-BODY");
                // Both files were written after the rules cutoff and before the copy time.
                let rules = chrono::Utc::now() - chrono::Duration::hours(1);
                let copy = chrono::Utc::now() + chrono::Duration::hours(1);
                let source = info_in(&copied, "r103-worktree-source");
                init_stored(&source).await;
                store_summary(&source, |s| {
                    s.rules_cutoff = Some(rules);
                    s.project_rules_cutoff = Some(copy);
                    s.project_rules_root = Some(copied.to_string_lossy().into_owned());
                });
                let target = info_in(&other, "r103-fork-elsewhere");
                copy_fork(&source, &target, None).await;
                SESSION_CUTOFFS.lock().clear();
                let cutoffs =
                    session_cutoffs(&target, &crate::session::acp_types::StartupHints::default());
                let texts = |cwd: std::path::PathBuf| {
                    let mut spec = test_rebuild_spec_default();
                    let unique = Arc::get_mut(&mut spec).expect("unique spec");
                    unique.working_directory = cwd;
                    unique.rule_cutoffs = cutoffs.clone();
                    async move {
                        spec.build_agent(AgentDefinition::default_fuigo_build())
                            .await
                            .expect("build")
                            .prompt_context()
                            .agents_md_files
                            .iter()
                            .map(|f| f.content.clone())
                            .collect::<Vec<_>>()
                    }
                };
                let in_copied = texts(copied.clone()).await;
                assert!(
                    in_copied.iter().any(|t| t.contains("COPIED-TREE-BODY")),
                    "the copied tree is judged by its copy time: {in_copied:?}"
                );
                let in_other = texts(other.clone()).await;
                assert!(
                    !in_other.iter().any(|t| t.contains("OTHER-TREE-BODY")),
                    "another tree is judged by the rules cutoff: {in_other:?}"
                );
            })
            .await;
    }
    /// `[features] subagent_model_inheritance`, latched into the rebuild spec at session start, locks the `task` tool
    /// to the parent model on every build from that spec.
    #[tokio::test(flavor = "current_thread")]
    async fn rebuild_with_subagent_model_inheritance_locks_the_task_tool_to_the_parent_model() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for (inherit, expect_model_argument) in [(false, true), (true, false)] {
                    let mut spec = test_rebuild_spec_default();
                    {
                        let spec = Arc::get_mut(&mut spec)
                            .expect("test rebuild spec should be uniquely owned");
                        spec.subagents_enabled = true;
                        spec.subagent_model_inheritance = inherit;
                    }
                    let agent = spec
                        .build_agent(AgentDefinition::default_fuigo_build())
                        .await
                        .expect("agent build should succeed");
                    let toolset = agent.tool_bridge().toolset();
                    let task_name = toolset
                        .tool_name_for_kind(fuigo_tools::types::tool::ToolKind::Task)
                        .expect("FuigoBuild Task tool should be present");
                    let definition = toolset
                        .tool_definitions()
                        .into_iter()
                        .find(|definition| definition.function.name == task_name)
                        .expect("Task definition");
                    let has_model_argument = definition.function.parameters["properties"]
                        .get("model")
                        .is_some();
                    let description = definition.function.description.unwrap_or_default();
                    assert_eq!(
                        has_model_argument, expect_model_argument,
                        "inherit={inherit}"
                    );
                    assert_eq!(
                        description.contains("an unknown name returns an error"),
                        expect_model_argument,
                        "inherit={inherit}: {description}"
                    );
                }
            })
            .await;
    }
}
