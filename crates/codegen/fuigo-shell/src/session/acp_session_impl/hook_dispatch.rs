use super::*;
use fuigo_hooks::runner::prompt::{ModelHookError, ModelHookRequest};

pub(super) fn turn_result_to_hook_outcome(
    result: &Result<TurnOutcome, acp::Error>,
) -> fuigo_tool_protocol::turn_hook::TurnHookOutcome {
    use fuigo_tool_protocol::turn_hook::TurnHookOutcome;
    match result {
        Ok(TurnOutcome::Completed { .. }) | Ok(TurnOutcome::StationarityEnded { .. }) => {
            TurnHookOutcome::Completed
        }
        Ok(TurnOutcome::Cancelled { .. }) | Ok(TurnOutcome::MaxTurnsReached { .. }) => {
            TurnHookOutcome::Cancelled
        }
        Err(_) => TurnHookOutcome::Error,
    }
}

/// Encode a [`CancellationCategory`](crate::session::events::CancellationCategory) as its bare snake_case wire string for the `after_turn` payload.
/// Deliberately `serde_json::to_value` then `as_str`, not `to_string`: that yields the quoted form and fails the workspace decode.
pub(super) fn cancellation_category_to_wire_string(
    category: Option<crate::session::events::CancellationCategory>,
) -> Option<String> {
    let category = category?;
    serde_json::to_value(category)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
}

/// The shell's granular `ToolOutcome` variants collapse to the hub protocol's three.
/// `Cancelled` means the tool never ran (permission, doom-loop, hook, followup).
pub(super) fn map_tool_outcome(
    outcome: crate::session::events::ToolOutcome,
) -> fuigo_tool_protocol::session_event::ToolCallOutcome {
    use crate::session::events::ToolOutcome;
    use fuigo_tool_protocol::session_event::ToolCallOutcome;
    match outcome {
        ToolOutcome::Success => ToolCallOutcome::Success,
        ToolOutcome::Error | ToolOutcome::InvalidTool => ToolCallOutcome::Error,
        ToolOutcome::PermissionRejected
        | ToolOutcome::PermissionCancelled
        | ToolOutcome::Followup
        | ToolOutcome::HookDenied
        | ToolOutcome::Cancelled => ToolCallOutcome::Cancelled,
    }
}

/// Returns `(notification_type, message, title, level)` when this update should trigger a vendor-compatible `Notification` hook.
///
/// Internal and high-frequency updates (hook scrollback, retry progress, config changes) are excluded.
/// Migrated hooks fire only on updates that need the user's attention.
/// `DiffReview` always waits on the user, so it is safe to fire `permission_prompt` here.
#[allow(clippy::type_complexity)]
pub(super) fn notification_hook_for_update(
    update: &FuigoSessionUpdate,
) -> Option<(String, Option<String>, Option<String>, Option<String>)> {
    match update {
        FuigoSessionUpdate::DiffReview { .. } => Some((
            "permission_prompt".into(),
            Some("Diff review requested".into()),
            None,
            Some("info".into()),
        )),
        FuigoSessionUpdate::AutoRecoveryExhausted { error, .. } => Some((
            "agent_error".into(),
            Some(error.clone()),
            None,
            Some("error".into()),
        )),
        FuigoSessionUpdate::RetryState(RetryState::Exhausted { reason, .. }) => Some((
            "agent_error".into(),
            Some(reason.clone()),
            None,
            Some("error".into()),
        )),
        FuigoSessionUpdate::RetryState(RetryState::Failed { message, .. }) => Some((
            "agent_error".into(),
            Some(message.clone()),
            None,
            Some("error".into()),
        )),
        _ => None,
    }
}

/// The session's own MCP client, lent to `mcp_tool` hooks: only servers the session already connected are reachable.
pub(crate) struct ShellMcpCaller(
    pub(crate) Arc<tokio::sync::Mutex<crate::session::mcp_servers::McpState>>,
);

impl fuigo_hooks::runner::mcp::McpToolCaller for ShellMcpCaller {
    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        arguments: serde_json::Value,
    ) -> fuigo_hooks::runner::mcp::McpCallFuture<'a> {
        Box::pin(async move {
            let response =
                crate::extensions::mcp::call_mcp_tool_typed(&self.0, server, None, tool, arguments)
                    .await?;
            Ok(fuigo_hooks::runner::mcp::McpToolReply {
                text: response
                    .content
                    .iter()
                    .filter(|block| block.kind == "text")
                    .map(|block| block.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                is_error: response.is_error == Some(true),
            })
        })
    }
}

/// The most output each model call of a `prompt` or `agent` hook may produce, in tokens. The answer itself takes about 100;
/// a reasoning model spends part of the limit before it, and with too small a limit answers nothing at all. Not above
/// 4096, which is all some models can write.
pub(super) const MODEL_HOOK_MAX_OUTPUT_TOKENS: u32 = 4096;

pub(super) fn warn_hook_output_limit(
    subscription: Option<fuigo_sampler::subscription::SubscriptionKind>,
) {
    if subscription == Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt) {
        tracing::warn!(
            "ChatGPT subscription drops the hook output token limit. The hook timeout still applies."
        );
    }
}

pub(super) const HOOK_AGENT_NOT_ALLOWED: &str = "Not allowed: an agent that checks a hook may only do what needs no \
approval. Answer from what you can read.";

/// Stands in for the permission prompt of an `agent` hook's child: every prompt is refused before it shows.
pub(super) fn hook_agent_prompt_refusal() -> (
    fuigo_workspace::permission::types::PromptHook,
    PermissionHookSlot,
) {
    use fuigo_workspace::permission::types::{PromptHook, PromptHookAnswer};
    let refuse = || -> futures::future::LocalBoxFuture<'static, Option<PromptHookAnswer>> {
        Box::pin(async { Some(PromptHookAnswer::Deny(HOOK_AGENT_NOT_ALLOWED.to_owned())) })
    };
    (PromptHook(Arc::new(refuse)), PermissionHookSlot::default())
}

/// The model of a `prompt` hook's call that was sent and whose usage is not recorded.
type UnrecordedCall = Arc<parking_lot::Mutex<Option<String>>>;

/// Records such a call as cut when the hook ends. The hook side holds it, so a timeout or a cancelled turn records it
/// at once, before the turn's usage is read.
struct RecordCutHookCall {
    call: UnrecordedCall,
    chat_state: fuigo_chat_state::ChatStateHandle,
}

impl Drop for RecordCutHookCall {
    fn drop(&mut self) {
        if let Some(model) = self.call.lock().take() {
            self.chat_state
                .record_cut_model_call(Some(model), Some(Default::default()));
        }
    }
}

type ModelHookJob = (
    ModelHookRequest,
    UnrecordedCall,
    tokio::sync::oneshot::Sender<Result<String, ModelHookError>>,
);

/// The session's models, lent to `prompt` and `agent` hooks: a channel to a worker on the session's own thread, since
/// the runner needs a `Send` handle and the actor is not one.
struct ShellModelCaller {
    jobs: tokio::sync::mpsc::UnboundedSender<ModelHookJob>,
    chat_state: fuigo_chat_state::ChatStateHandle,
}

impl fuigo_hooks::runner::prompt::HookModelCaller for ShellModelCaller {
    fn scrub(&self, text: String) -> String {
        fuigo_telemetry::sent_credentials::scrub_owned(text)
    }

    fn call(&self, request: ModelHookRequest) -> fuigo_hooks::runner::prompt::ModelHookFuture<'_> {
        Box::pin(async move {
            let gone = || ModelHookError::Failed("the session has ended".to_string());
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let call = UnrecordedCall::default();
            let _record = RecordCutHookCall {
                call: call.clone(),
                chat_state: self.chat_state.clone(),
            };
            self.jobs
                .send((request, call, reply_tx))
                .map_err(|_| gone())?;
            reply_rx.await.map_err(|_| gone())?
        })
    }
}

thread_local! {
    /// This thread's live sessions, so a `&self` hook dispatch can give its model-hook worker an owned handle.
    static MODEL_HOOK_SESSIONS: std::cell::RefCell<Vec<std::sync::Weak<SessionActor>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Make `session` reachable for its own model hooks. It stores a weak handle only; nothing runs until such a hook does.
pub(super) fn register_model_hook_session(session: &Arc<SessionActor>) {
    MODEL_HOOK_SESSIONS.with_borrow_mut(|sessions| {
        sessions.retain(|session| session.strong_count() > 0);
        sessions.push(Arc::downgrade(session));
    });
}

/// `[hooks] prompt_model` from the merged config, which has no project tier: a repository cannot redirect hook input.
fn configured_prompt_model(config: &toml::Value) -> Option<String> {
    let model = config
        .get("hooks")?
        .get(fuigo_hooks::config::PROMPT_MODEL_KEY)?
        .as_str()?
        .trim();
    (!model.is_empty()).then(|| model.to_owned())
}

fn model_hook_reply_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "ok": { "type": "boolean", "description": "True when the condition is met." },
            "reason": { "type": "string", "description": "Why, briefly." },
            "impossible": { "type": "boolean", "description": "True only when the condition can never be met." }
        },
        "required": ["ok", "reason", "impossible"],
        "additionalProperties": false
    })
}

/// The model a hook call runs on.
struct ModelHookRoute {
    slug: String,
    choice: crate::agent::config::HelperModelChoice,
    /// The hook or `[hooks] prompt_model` names it: it is this model or a failure, never the session's model.
    named: bool,
}

/// Where a `PermissionRequest` hook run leaves its result for the tool call that asked.
pub(super) type PermissionHookSlot =
    Arc<std::sync::Mutex<Option<fuigo_hooks::dispatcher::PermissionRequestResult>>>;

pub(super) struct DeferredPostToolUseScrollback {
    tool_name: String,
    tool_call_id: String,
    results: Vec<fuigo_hooks::result::HookRunResult>,
}

impl SessionActor {
    pub(super) fn init_hook_watch(self: &Arc<Self>, caps: &mut fs_watch::FsWatchCapabilities) {
        use fuigo_hooks::event::HookEventName::FileChanged;
        let mut watch = self.hook_watch.borrow_mut();
        if self.startup_hints.is_subagent {
            return;
        }
        watch.session = Arc::downgrade(self);
        watch.cwd = self.session_info.cwd_path();
        caps.file_changed_hooks = self.has_enabled_hooks_for(FileChanged);
        if caps.file_changed_hooks {
            watch.refresh(self.hook_registry.borrow().as_deref());
        }
    }

    pub(super) fn shell_cwd_changed(&self, cwd: &std::path::Path) {
        use fuigo_hooks::event::{HookEventName::CwdChanged, HookPayload};
        let mut watch = self.hook_watch.borrow_mut();
        if watch.cwd == cwd {
            return;
        }
        let old = std::mem::replace(&mut watch.cwd, cwd.to_owned());
        let generation = watch.begin(true);
        watch.refresh(self.hook_registry.borrow().as_deref());
        drop(watch);
        if !self.has_enabled_hooks_for(CwdChanged) {
            return;
        }
        let cwd = cwd.to_owned();
        let Some(session) = self.hook_watch.borrow().session.upgrade() else {
            return;
        };
        let cancel = self.hook_watch.borrow().cancel.clone();
        tokio::task::spawn_local(async move {
            let payload = HookPayload::CwdChanged {
                old_cwd: old.to_string_lossy().into_owned(),
                new_cwd: cwd.to_string_lossy().into_owned(),
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = session.dispatch_change_hook(CwdChanged, payload, cwd, generation) => {}
            }
        });
    }

    pub(crate) async fn file_changed(&self, path: &std::path::Path, event: &str) {
        use fuigo_hooks::event::{HookEventName::FileChanged, HookPayload};
        let (cwd, generation) = {
            let mut watch = self.hook_watch.borrow_mut();
            (watch.cwd.clone(), watch.begin(false))
        };
        self.dispatch_change_hook(
            FileChanged,
            HookPayload::FileChanged {
                file_path: path.to_string_lossy().into_owned(),
                event: event.into(),
            },
            cwd,
            generation,
        )
        .await;
    }

    async fn dispatch_change_hook(
        &self,
        event: fuigo_hooks::event::HookEventName,
        payload: fuigo_hooks::event::HookPayload,
        cwd: std::path::PathBuf,
        generation: u64,
    ) {
        if !self.has_enabled_hooks_for(event) {
            return;
        }
        let mut envelope = self.make_hook_envelope(event, None, payload);
        envelope.cwd = fuigo_paths::path_key(&cwd);
        self.notify_client_hooks(&envelope);
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return;
        };
        let (results, _) = self
            .run_change_hooks(&registry, &envelope, generation)
            .await;
        let name = event.to_string();
        self.send_hook_execution(&name, None, None, None, &results)
            .await;
        self.emit_hook_executed_telemetry(&name, None, &results)
            .await;
    }

    pub(super) async fn run_change_hooks(
        &self,
        registry: &fuigo_hooks::discovery::HookRegistry,
        envelope: &fuigo_hooks::event::HookEventEnvelope,
        generation: u64,
    ) -> (
        Vec<fuigo_hooks::result::HookRunResult>,
        Vec<fuigo_hooks::dispatcher::AdditionalContext>,
    ) {
        let mut output = fuigo_hooks::dispatcher::ObserveOutput::default();
        let results = fuigo_hooks::dispatcher::dispatch_observe(
            registry,
            envelope.hook_event_name,
            envelope,
            &self.hook_run_ctx(),
            &mut output,
        )
        .await;
        if let Some(paths) = output.changes.watch_paths {
            let mut watch = self.hook_watch.borrow_mut();
            if watch.replace(generation, paths) {
                watch.refresh(self.hook_registry.borrow().as_deref());
            }
        }
        if output.env_file_unavailable {
            self.note_hook_env_unavailable(
                "Hook env changes are not carried over because Fuigo could not create a private hook env file.",
            )
            .await;
        }
        let mut dropped = output.changes.exports_dropped;
        if !self.startup_hints.is_subagent
            && !output.changes.exports.is_empty()
            && self.hook_watch.borrow_mut().accept_exports(generation)
        {
            if self.commands_on_client {
                self.note_client_hook_env().await;
            } else {
                let issues = self
                    .rebuild_spec
                    .terminal_backend
                    .apply_hook_exports(self.tool_context.cwd.as_path(), output.changes.exports)
                    .await;
                dropped |= issues.dropped;
                let first_denied = issues.denied
                    && !std::mem::replace(&mut self.hook_watch.borrow_mut().denied_noted, true);
                if first_denied {
                    let note = "Hook env file contained protected variable names. Fuigo ignored those entries.";
                    self.hook_load_errors.borrow_mut().push(note.into());
                    self.send_hook_annotation(note).await;
                }
            }
        }
        let first_dropped = dropped && self.hook_watch.borrow_mut().first_dropped_export_notice();
        if first_dropped {
            self.send_hook_annotation("Fuigo ignored hook env entries that were unsupported or exceeded the 64 KiB file limit.").await;
        }
        (results, output.context)
    }

    /// A folder's hooks are skipped while the folder-trust store cannot be read: said once per session, naming the file.
    /// The hooks stay skipped. A folder that is merely not trusted gets no such notice.
    async fn note_unreadable_trust_store(&self) {
        use fuigo_workspace::folder_trust::{CommandTrust, UntrustedReason, dir_trust};
        if self.hook_watch.borrow().trust_store_noted {
            return;
        }
        let skipped = self.hook_registry.borrow().as_deref().is_some_and(|reg| {
            reg.all_hooks().iter().any(|spec| {
                spec.folder.as_deref().is_some_and(|folder| {
                    matches!(
                        dir_trust(folder),
                        CommandTrust::Untrusted(UntrustedReason::Inputs)
                    )
                })
            })
        });
        if skipped && !std::mem::replace(&mut self.hook_watch.borrow_mut().trust_store_noted, true)
        {
            let file = fuigo_workspace::folder_trust::trust_input_paths()
                .into_iter()
                .next()
                .map_or_else(
                    || "the folder trust file".to_owned(),
                    |p| p.display().to_string(),
                );
            self.send_hook_annotation(&format!(
                "Hooks of this folder are skipped: Fuigo cannot read {file}, so it cannot tell whether the folder is trusted. Fix or remove that file, then run /trust."
            ))
            .await;
        }
    }

    async fn note_client_hook_env(&self) {
        self.note_hook_env_unavailable(
            "Hook env changes are not carried over when commands run on the client.",
        )
        .await;
    }

    async fn note_hook_env_unavailable(&self, message: &str) {
        let first = self.hook_watch.borrow_mut().first_env_unavailable_notice();
        if first {
            self.send_hook_annotation(message).await;
        }
    }

    pub(super) async fn note_nonpersistent_cwd_hook_env(&self) {
        if !self.commands_on_client
            && !self.rebuild_spec.terminal_backend.tracks_shell_cwd()
            && self.has_enabled_hooks_for(fuigo_hooks::event::HookEventName::CwdChanged)
        {
            self.note_hook_env_unavailable(
                "Hook env changes are not carried over from a command's directory change. A new command starts in its requested directory.",
            )
            .await;
        }
    }

    pub(super) fn hook_run_ctx(&self) -> fuigo_hooks::runner::RunContext<'_> {
        fuigo_hooks::runner::RunContext {
            session_id: &self.session_info.id.0,
            workspace_root: &self.hook_resolved_workspace_root,
            process_scope: self.tool_context.process_scope.clone(),
            mcp: Some(Arc::new(ShellMcpCaller(self.mcp_state.clone()))),
            model: self.model_hook_caller(),
        }
    }

    /// Whether this session is an `agent` hook's child.
    pub(super) fn is_hook_agent(&self) -> bool {
        self.startup_hints.hook_agent
    }

    /// The child does not compact, so a full context ends it, and the hook fails.
    pub(super) async fn hook_agent_context_fits(&self) -> Result<(), acp::Error> {
        if !self.is_hook_agent() {
            return Ok(());
        }
        let Some(config) = self.chat_state_handle.get_sampling_config().await else {
            return Ok(());
        };
        let used = self.chat_state_handle.get_estimated_total_tokens().await;
        if used.saturating_add(u64::from(MODEL_HOOK_MAX_OUTPUT_TOKENS))
            <= config.context_window.get()
        {
            return Ok(());
        }
        Err(crate::acp_error::internal_error(
            "what the hook's agent read does not fit its model",
        ))
    }

    /// Whether a rule asks before `access`. Always-approve answers such a rule with yes; the child gets a no, since the
    /// user gave that mode to the conversation and not to an agent they do not see.
    pub(super) async fn hook_agent_would_ask(
        &self,
        access: &AccessKind,
        input: &fuigo_tools::types::ToolInput,
    ) -> bool {
        let cwd = self.session_info.cwd_path();
        let files = fuigo_workspace::permission::read_targets_for(input)
            .map(|targets| targets.paths)
            .unwrap_or_default();
        let files = files.into_iter().map(|path| AccessKind::Read(Some(path)));
        for access in std::iter::once(access.clone()).chain(files) {
            let verdict = self
                .permissions
                .configured_restriction(access, cwd.clone(), true)
                .await;
            if matches!(verdict, Some(Decision::Ask)) {
                return true;
            }
        }
        false
    }

    /// The model handle for this dispatch, `None` (and no work at all) unless a `prompt` or `agent` hook is loaded. The
    /// worker ends with the handle; a caller that stops waiting (timeout, cancelled turn) drops the call in flight.
    fn model_hook_caller(&self) -> Option<Arc<dyn fuigo_hooks::runner::prompt::HookModelCaller>> {
        if !self.hook_registry_live.has_model_hooks() {
            return None;
        }
        let session = MODEL_HOOK_SESSIONS.with_borrow(|sessions| {
            sessions
                .iter()
                .find(|session| std::ptr::eq(session.as_ptr(), self))
                .cloned()
        })?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ModelHookJob>();
        tokio::task::spawn_local(async move {
            while let Some((request, call, mut reply)) = rx.recv().await {
                let Some(session) = session.upgrade() else {
                    return;
                };
                let mut answer = tokio::select! {
                    biased;
                    () = reply.closed() => continue,
                    answer = session.run_model_hook(request, &call) => answer,
                };
                let (Ok(text)
                | Err(
                    ModelHookError::Config(text)
                    | ModelHookError::TimedOut(text)
                    | ModelHookError::Failed(text),
                )) = &mut answer;
                fuigo_telemetry::sent_credentials::scrub_in_place(text);
                let _ = reply.send(answer);
            }
        });
        Some(Arc::new(ShellModelCaller {
            jobs: tx,
            chat_state: self.chat_state_handle.clone(),
        }))
    }

    async fn run_model_hook(
        &self,
        request: ModelHookRequest,
        call: &UnrecordedCall,
    ) -> Result<String, ModelHookError> {
        let route = self.model_hook_route(request.model.as_deref()).await?;
        if request.agent {
            self.run_agent_hook(request, route).await
        } else {
            self.run_prompt_hook(request, route, call).await
        }
    }

    /// The hook's own `model`, else `[hooks] prompt_model`, else the session-summary helper model. Resolved per call, so
    /// a model switch, a catalog reload or a config edit is always seen.
    /// shortcut: a remote or command-line session-summary override is not consulted, use `prompt_model` for that.
    async fn model_hook_route(
        &self,
        explicit: Option<&str>,
    ) -> Result<ModelHookRoute, ModelHookError> {
        use crate::agent::config::HelperModelChoice;
        let (config, user_config) = crate::util::config::load_effective_config_with_campaign_free()
            .map_err(|_| {
                ModelHookError::Failed("could not load the hook model configuration".into())
            })?;
        let named = explicit
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
            .or_else(|| configured_prompt_model(&config));
        let Some(name) = named else {
            let helpers = crate::config::ModelOverrideConfig::resolve_with_user_config(
                None,
                None,
                &config,
                Some(&user_config),
                None,
            );
            let slug = helpers
                .session_summary
                .unwrap_or_else(|| crate::models::default_session_summary_model().to_owned());
            let choice = HelperModelChoice::of(helpers.explicit.session_summary.as_deref(), &slug);
            return Ok(ModelHookRoute {
                slug,
                choice,
                named: false,
            });
        };
        // The same lookup `/model` uses. A name outside the catalog would otherwise be sent to the default endpoint.
        let mut slug = self.hook_catalog_key(&name);
        if slug.is_none() {
            let loaded = self.models_manager.wait_for_first_catalog().await
                || !crate::util::config::resolve_remote_fetch_enabled();
            slug = self.hook_catalog_key(&name);
            if slug.is_none() && !loaded {
                return Err(ModelHookError::Failed(format!(
                    "model '{name}' is not known yet: the model list did not load"
                )));
            }
        }
        let slug = slug.ok_or_else(|| {
            ModelHookError::Config(format!("model '{name}' is not one this session can use"))
        })?;
        Ok(ModelHookRoute {
            slug,
            choice: HelperModelChoice::Explicit,
            named: true,
        })
    }

    /// `name` as a key of the session's catalog, if the model policy admits it.
    fn hook_catalog_key(&self, name: &str) -> Option<String> {
        let key = self.models_manager.with_helper_catalog(|_, models| {
            crate::agent::models::resolve_catalog_key(models, &acp::ModelId::new(name))
        })?;
        let key = key.0.to_string();
        self.models_manager
            .helper_model_admitted(&key)
            .then_some(key)
    }

    fn hook_model_takes_effort(&self, model: &str) -> bool {
        crate::agent::config::effective_classifier_supports_re(
            Some(model),
            model,
            &self.models_manager.models(),
        )
    }

    /// One tool-less side-model call, on the auto-mode classifier's route.
    async fn run_prompt_hook(
        &self,
        request: ModelHookRequest,
        route: ModelHookRoute,
        call: &UnrecordedCall,
    ) -> Result<String, ModelHookError> {
        let failed = |error: String| ModelHookError::Failed(error);
        self.refresh_token_if_expired().await;
        let helper = self
            .resolve_auto_classifier_sampler(&route.slug, route.choice)
            .await;
        let (client, model, context_window) = match helper {
            Some(helper) => helper,
            None => {
                let config = self.reconstruct_full_config(CallRole::Side).await;
                if route.named
                    || crate::agent::config::explicit_helper_fallback_refused(
                        None,
                        &config,
                        route.choice,
                    )
                {
                    return Err(failed(format!(
                        "model '{}' cannot be used right now (no usable sign-in or key for it)",
                        route.slug
                    )));
                }
                let (model, context_window) = (config.model.clone(), config.context_window);
                let client = fuigo_sampler::SamplingClient::new(config)
                    .map_err(|error| failed(error.to_string()))?;
                (client, model, context_window)
            }
        };
        let items = vec![
            ConversationItem::system(fuigo_hooks::runner::prompt::MODEL_HOOK_INSTRUCTIONS),
            ConversationItem::user(request.input),
        ];
        if fuigo_chat_state::estimate_conversation_tokens(&items) >= context_window {
            return Err(failed(format!(
                "the hook input does not fit model '{model}'"
            )));
        }
        let reasoning_effort = self
            .hook_model_takes_effort(&model)
            .then_some(fuigo_sampling_types::ReasoningEffort::Low);
        warn_hook_output_limit(client.subscription_kind());
        let sent = (call.clone(), model.clone());
        let response = fuigo_sampler::watch_liability(
            move |unknown| *sent.0.lock() = unknown.then(|| sent.1.clone()),
            client.conversation_collect(ConversationRequest {
                items,
                model: Some(model.clone()),
                max_output_tokens: Some(MODEL_HOOK_MAX_OUTPUT_TOKENS),
                json_schema: Some(model_hook_reply_schema()),
                reasoning_effort,
                x_fuigo_conv_id: Some(format!("hook-prompt-{}", uuid::Uuid::new_v4())),
                x_fuigo_req_id: Some(format!("fuigo-hook-{}", uuid::Uuid::new_v4())),
                x_fuigo_session_id: Some(self.session_info.id.to_string()),
                x_fuigo_agent_id: Some(fuigo_telemetry::id::agent_id()),
                ..ConversationRequest::default()
            }),
        )
        .await
        .map_err(|error| failed(error.to_string()))?;
        // Billed to the session, but never to its context totals: the call is not part of the conversation.
        if let Some(usage) = response.usage.clone() {
            self.chat_state_handle.record_model_call_usage(
                Some(model),
                usage,
                None,
                response.cost_usd_ticks,
            );
            call.lock().take();
        }
        Ok(response.assistant_text())
    }

    /// A one-shot read-only child through the subagent runtime; `run_shell_child` locks down a child this owns.
    async fn run_agent_hook(
        &self,
        request: ModelHookRequest,
        route: ModelHookRoute,
    ) -> Result<String, ModelHookError> {
        use fuigo_tools::implementations::fuigo_build::task::backend::{
            ChannelBackend, SubagentBackend as _,
        };
        use fuigo_tools::implementations::fuigo_build::task::types::{
            SubagentOwner, SubagentRequest, SubagentRuntimeOverrides,
        };
        let Some(event_tx) = self.tool_context.subagent_event_tx.clone() else {
            return Err(ModelHookError::Failed(
                "agent hooks need subagents, which this session does not have".to_string(),
            ));
        };
        // A default helper follows the session when it cannot stand in for it (see `stamp_session_local_sampler_fields`).
        let session_config = self.reconstruct_full_config(CallRole::Side).await;
        let on_subscription = session_config.subscription.is_some();
        let explicit = route.choice == crate::agent::config::HelperModelChoice::Explicit;
        let model = if route.named {
            Some(route.slug)
        } else {
            self.hook_catalog_key(&route.slug)
                .filter(|_| explicit || !on_subscription)
        };
        // Low, as for a prompt hook, so that reasoning leaves room for the answer under the output limit.
        let reasoning_effort = self
            .hook_model_takes_effort(model.as_deref().unwrap_or(&session_config.model))
            .then(|| "low".to_string());
        let parent_prompt_id = self
            .current_prompt_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // Only a top-level session can own a child: a subagent's hook starts its agent under the same parent as itself.
        let parent_session_id = self
            .startup_hints
            .parent_session_id
            .clone()
            .filter(|_| self.startup_hints.is_subagent)
            .unwrap_or_else(|| self.session_info.id.to_string());
        let id = uuid::Uuid::now_v7().to_string();
        let cancel_token = tokio_util::sync::CancellationToken::new();
        // Dropped with this future (the hook timed out, or the turn was cancelled), so no child outlives its hook.
        let _cancel_on_drop = cancel_token.clone().drop_guard();
        super::sampler_turn::check_own_model(&self.session_info.id.0)
            .map_err(|error| ModelHookError::Failed(error.to_string()))?;
        super::sampler_turn::check_refusal_dispatch(&self.session_info.id.0)
            .map_err(|error| ModelHookError::Failed(error.to_string()))?;
        let result = ChannelBackend::new(event_tx)
            .spawn(
                SubagentRequest {
                    id,
                    prompt: request.input,
                    description: "Agent hook".to_string(),
                    subagent_type: crate::agent::subagent::HOOK_AGENT_TYPE.to_string(),
                    parent_session_id,
                    parent_prompt_id,
                    resume_from: None,
                    cwd: Some(self.session_info.cwd.clone()),
                    runtime_overrides: SubagentRuntimeOverrides {
                        model,
                        reasoning_effort,
                        spawn_depth: Some(self.tool_context.subagent_depth + 1),
                        ..Default::default()
                    },
                    run_in_background: false,
                    surface_completion: false,
                    await_to_completion: true,
                    fork_context: false,
                    owner: SubagentOwner::Hook,
                    cancel_token,
                    tool_call_id: None,
                },
                None,
            )
            .await
            .map_err(|error| ModelHookError::Failed(error.to_string()))?;
        if !result.success || result.backgrounded {
            return Err(ModelHookError::Failed(format!(
                "the hook's agent did not finish: {}",
                result.error.as_deref().unwrap_or("no answer")
            )));
        }
        Ok(result.output.to_string())
    }

    /// The annotation renders inline with the preceding tool call block rather than as a separate agent message.
    pub(super) async fn send_hook_annotation(&self, message: &str) {
        self.send_fuigo_notification(FuigoSessionUpdate::HookAnnotation {
            message: message.to_string(),
        })
        .await;
    }

    /// `prompt_id` is `None` for session-level dispatches (session_start / session-end stop).
    pub(super) async fn send_hook_execution(
        &self,
        event_name: &str,
        tool_name: Option<&str>,
        tool_call_id: Option<&str>,
        prompt_id: Option<&str>,
        results: &[fuigo_hooks::result::HookRunResult],
    ) {
        use crate::extensions::notification::{HookRunEntryDto, HookRunStatusDto};
        use fuigo_hooks::result::HookRunResult;

        self.note_unreadable_trust_store().await;
        // A hook that can never start (CONFIG failure) is not a run: it is told to the user once, as one grouped notice,
        // and the dispatcher skips it silently for the rest of the session. It never reaches the transcript as a failure.
        let mut problems: Vec<fuigo_hooks::health::ConfigProblem> = Vec::new();
        let results: Vec<&HookRunResult> = results
            .iter()
            .filter(|r| match r {
                HookRunResult::Failed {
                    hook_name, error, ..
                } if fuigo_hooks::health::is_config_failure(error) => {
                    problems.push(fuigo_hooks::health::ConfigProblem {
                        hook_name: hook_name.clone(),
                        source: fuigo_hooks::health::hook_source(hook_name),
                        is_plugin: hook_name.starts_with(fuigo_hooks::config::PLUGIN_HOOK_PREFIX),
                        detail: fuigo_hooks::health::config_failure_detail(error).to_string(),
                    });
                    false
                }
                _ => true,
            })
            .collect();
        if let Some(notice) = fuigo_hooks::health::grouped_notice(&problems) {
            self.send_hook_annotation(&notice).await;
        }
        if results.is_empty()
            || results
                .iter()
                .all(|r| matches!(r, HookRunResult::Skipped { .. }))
        {
            return;
        }
        // A command hook that ran, on any event, ran a command outside the tools, so its turn is shell-unknown.
        if fuigo_hooks::event::HookEventName::parse_key(event_name)
            .is_some_and(|event| self.ran_command_hook(event, results.iter().copied()))
        {
            let mut s = self.file_state_tracker.shell_snapshots().lock().await;
            // Bound to the open prompt; between prompts, to the next one.
            if s.turn_open {
                s.hook_ran_in_turn = true;
            } else {
                s.hook_ran = true;
            }
        }

        let runs: Vec<HookRunEntryDto> = results
            .iter()
            .map(|r| {
                let (name, status) = match *r {
                    HookRunResult::Success {
                        hook_name, elapsed, ..
                    } => (
                        hook_name.clone(),
                        HookRunStatusDto::Success {
                            elapsed_ms: elapsed.as_millis() as u64,
                        },
                    ),
                    HookRunResult::Skipped { hook_name } => {
                        (hook_name.clone(), HookRunStatusDto::Skipped)
                    }
                    HookRunResult::Blocked {
                        hook_name,
                        detail,
                        elapsed,
                        ..
                    } => (
                        hook_name.clone(),
                        HookRunStatusDto::Failed {
                            error: detail.clone(),
                            elapsed_ms: elapsed.as_millis() as u64,
                            blocked: true,
                        },
                    ),
                    HookRunResult::Failed {
                        hook_name,
                        error,
                        elapsed,
                        ..
                    } => (
                        hook_name.clone(),
                        HookRunStatusDto::Failed {
                            error: error.clone(),
                            elapsed_ms: elapsed.as_millis() as u64,
                            blocked: false,
                        },
                    ),
                };
                HookRunEntryDto {
                    name,
                    status,
                    output: None,
                }
            })
            .collect();

        self.send_fuigo_notification(FuigoSessionUpdate::HookExecution {
            event_name: event_name.to_string(),
            tool_name: tool_name.map(|s| s.to_string()),
            tool_call_id: tool_call_id.map(|s| s.to_string()),
            prompt_id: prompt_id.map(|s| s.to_string()),
            runs,
        })
        .await;

        for r in results {
            let system_message = match r {
                HookRunResult::Success { system_message, .. }
                | HookRunResult::Blocked { system_message, .. }
                | HookRunResult::Failed { system_message, .. } => system_message.as_deref(),
                HookRunResult::Skipped { .. } => None,
            };
            if let Some(message) = system_message.map(str::trim).filter(|m| !m.is_empty()) {
                self.send_hook_annotation(message).await;
            }
        }
    }

    /// Validate every enabled command hook once, without running anything, and tell the user about the ones that cannot
    /// start as ONE grouped notice. Run at session start and after a hooks reload, so config failures are known before
    /// the first prompt; the dispatcher then skips those hooks silently for the session.
    pub(super) async fn check_hooks_after_load(&self) {
        self.hook_watch
            .borrow_mut()
            .refresh(self.hook_registry.borrow().as_deref());
        self.note_agent_hook_errors();
        // Imported hooks that won't run or never fire: one grouped notice per session (F4 B3), also when none loaded
        let load_notice = fuigo_hooks::health::load_notice(
            &self.session_info.id.0,
            &self.hook_load_errors.borrow(),
        );
        if let Some(notice) = load_notice {
            self.send_hook_annotation(&notice).await;
        }
        self.note_nonpersistent_cwd_hook_env().await;
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return;
        };
        if self.commands_on_client {
            use fuigo_hooks::config::HandlerType;
            use fuigo_hooks::event::HookEventName::{CwdChanged, FileChanged, SessionStart};
            let disabled = fuigo_hooks::trust::DisabledHooks::load();
            if [SessionStart, CwdChanged, FileChanged]
                .into_iter()
                .any(|event| {
                    registry.hooks_for(event).iter().any(|spec| {
                        spec.handler_type == HandlerType::Command && !disabled.blocks(spec)
                    })
                })
            {
                self.note_client_hook_env().await;
            }
        }
        let problems = fuigo_hooks::health::validate_registry(
            &registry,
            &self.hook_resolved_workspace_root,
            &self.session_info.id.0,
        );
        if let Some(notice) = fuigo_hooks::health::grouped_notice(&problems) {
            self.send_hook_annotation(&notice).await;
        }
    }

    pub(super) fn hook_workspace_root(&self) -> String {
        self.hook_resolved_workspace_root.clone()
    }

    /// Subagent type for tool-hook attribution, or `None` for the top-level session.
    /// Prefers the task `subagent_type`, falling back to the agent definition name for older spawns.
    pub(super) fn subagent_type_label(&self) -> Option<String> {
        if !self.startup_hints.is_subagent {
            return None;
        }
        Some(
            self.startup_hints
                .subagent_type
                .clone()
                .unwrap_or_else(|| self.agent.borrow().definition().name.clone()),
        )
    }

    /// The three-dimension mode report for peer admission (S4): the plan flag, the base mode and the session edit
    /// grant, each read live on every call. Plan never hides the base: shell, MCP and web still auto-approve under plan.
    /// Not reported (limit): narrower allow rules and saved per-tool grants are not modes; see `EffectivePermissionMode`.
    pub(super) fn effective_peer_mode(&self) -> fuigo_workspace::permission::EffectivePeerMode {
        self.permissions
            .effective_peer_mode(self.plan_mode.lock().is_active())
    }

    pub(super) fn permission_mode_label(&self) -> &'static str {
        if self.plan_mode.lock().is_active() {
            "plan"
        } else if self.permissions.is_yolo_mode() {
            "bypassPermissions"
        } else if self.permissions.is_auto_mode() {
            "auto"
        } else {
            "default"
        }
    }

    /// Dispatch a non-blocking hook event: build the envelope, fire observe-only client hooks, then run the on-disk registry.
    pub(super) async fn dispatch_hook(
        &self,
        event: fuigo_hooks::event::HookEventName,
        payload: fuigo_hooks::event::HookPayload,
        prompt_id: Option<&str>,
        tool_name: Option<&str>,
    ) {
        if !self.may_have_hooks_for(event) {
            return;
        }
        // Fires observe-only client hooks before (and independent of) the on-disk registry guard below.
        let envelope = self.fire_hook(event, prompt_id.map(|s| s.to_string()), payload);
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return;
        };
        let ctx = self.hook_run_ctx();
        // Prompt-gate events go through dispatch_prompt_submit_hook; dispatch_non_blocking debug-asserts observe-only
        let results =
            fuigo_hooks::dispatcher::dispatch_non_blocking(&registry, event, &envelope, &ctx).await;
        self.send_hook_execution(&event.to_string(), tool_name, None, prompt_id, &results)
            .await;
        self.emit_hook_executed_telemetry(&event.to_string(), tool_name, &results)
            .await;
    }

    /// The `PermissionRequest` hook for one permission check, run by the permission manager only when it is about to
    /// show a prompt. `None` when no such hook is configured, so the normal path is unchanged. The slot receives what the
    /// hooks answered (results for the transcript, an allowing hook's `updatedInput`).
    pub(super) fn permission_prompt_hook(
        &self,
        tool_name: &str,
        raw_input: &serde_json::Value,
    ) -> Option<(
        fuigo_workspace::permission::types::PromptHook,
        PermissionHookSlot,
    )> {
        use fuigo_hooks::dispatcher::PermissionRequestDecision as Answer;
        use fuigo_hooks::event::{HookEventName, HookPayload};
        use fuigo_workspace::permission::types::PromptHookAnswer;
        let registry = self
            .hook_registry
            .borrow()
            .clone()
            .filter(|r| r.has_enabled_hooks_for_canonical(HookEventName::PermissionRequest))?;
        let (tool_input, tool_input_truncated) =
            fuigo_hooks::event::truncate_payload(with_retired_bash_background_field(
                raw_input.clone(),
                self.bash_auto_background_enabled(),
            ));
        let envelope = self.make_hook_envelope(
            HookEventName::PermissionRequest,
            None,
            HookPayload::PermissionRequest {
                tool_name: tool_name.to_owned(),
                tool_input,
                tool_input_truncated,
            },
        );
        let ctx = self.hook_run_ctx();
        let (session_id, workspace_root, process_scope, mcp, model) = (
            ctx.session_id.to_owned(),
            ctx.workspace_root.to_owned(),
            ctx.process_scope,
            ctx.mcp,
            ctx.model,
        );
        let slot = PermissionHookSlot::default();
        let hook_slot = slot.clone();
        let hook = move || {
            let (registry, envelope, slot) =
                (registry.clone(), envelope.clone(), hook_slot.clone());
            let (session_id, workspace_root, process_scope, mcp, model) = (
                session_id.clone(),
                workspace_root.clone(),
                process_scope.clone(),
                mcp.clone(),
                model.clone(),
            );
            let run: futures::future::LocalBoxFuture<'static, Option<PromptHookAnswer>> =
                Box::pin(async move {
                    let ctx = fuigo_hooks::runner::RunContext {
                        session_id: &session_id,
                        workspace_root: &workspace_root,
                        process_scope,
                        mcp,
                        model,
                    };
                    let result = fuigo_hooks::dispatcher::dispatch_permission_request(
                        &registry, &envelope, &ctx,
                    )
                    .await;
                    let answer = match &result.decision {
                        Some(Answer::Allow { .. }) => Some(PromptHookAnswer::Allow),
                        Some(Answer::Deny { message, .. }) => {
                            Some(PromptHookAnswer::Deny(message.clone()))
                        }
                        None => None,
                    };
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                    answer
                });
            run
        };
        Some((
            fuigo_workspace::permission::types::PromptHook(Arc::new(hook)),
            slot,
        ))
    }

    /// The user's effective `auto_background_on_timeout` for the Bash tool, the same resolved `[toolset.bash]` params
    /// the tool runs with (`BashTool::auto_background_on_timeout_enabled`: the setting and background enabled).
    pub(super) fn bash_auto_background_enabled(&self) -> bool {
        self.rebuild_spec
            .tool_params_json
            .bash
            .as_ref()
            .is_some_and(|m| {
                m.get("auto_background_on_timeout")
                    .and_then(|v| v.as_bool())
                    == Some(true)
                    && m.get("enabled_background").and_then(|v| v.as_bool()) != Some(false)
            })
    }

    pub(super) async fn dispatch_post_tool_use_hook(
        &self,
        prepared: &PreparedToolCall,
        output: &ToolsToolOutput,
        duration_ms: Option<u64>,
    ) -> (PostToolUseDelivery, Option<DeferredPostToolUseScrollback>) {
        use fuigo_hooks::event::{HookEventName, HookPayload, truncate_payload};

        if !self.may_have_hooks_for(HookEventName::PostToolUse) {
            return (PostToolUseDelivery::default(), None);
        }

        let tool_result = serde_json::to_value(output).unwrap_or(serde_json::Value::Null);
        let raw_input: serde_json::Value =
            serde_json::from_str(&prepared.raw_arguments).unwrap_or(serde_json::Value::Null);
        let (tool_input_value, tool_input_truncated) = truncate_payload(
            with_retired_bash_background_field(raw_input, self.bash_auto_background_enabled()),
        );
        let (tool_result_value, tool_result_truncated) = truncate_payload(tool_result);
        let hook_tool_name = prepared.hook_tool_name().to_owned();

        let event = HookEventName::PostToolUse.to_string();
        let envelope = self.make_hook_envelope(
            HookEventName::PostToolUse,
            None,
            HookPayload::PostToolUse {
                tool_name: hook_tool_name.clone(),
                tool_use_id: prepared.call_id.clone(),
                tool_input: tool_input_value,
                tool_result: tool_result_value,
                tool_input_truncated,
                tool_result_truncated,
                duration_ms,
                is_backgrounded: false,
                subagent_type: self.subagent_type_label(),
            },
        );
        let registry = self.hook_registry.borrow().clone();
        let mut dispatch_result = if let Some(registry) = registry {
            let ctx = self.hook_run_ctx();
            fuigo_hooks::dispatcher::dispatch_post_tool_use(&registry, &envelope, &ctx).await
        } else {
            fuigo_hooks::dispatcher::PostToolUseResult::default()
        };
        // Client PostToolUse runs the awaited gate though it is not yet in
        // ADVERTISED_BLOCKING_EVENTS; SDK clients dispatch by callback id and answer.
        dispatch_result.merge(self.run_post_tool_use_client_hooks(&envelope).await);

        let mut results = std::mem::take(&mut dispatch_result.results);
        let delivery = plan_post_tool_use_delivery(
            dispatch_result,
            output,
            self.reminder_wrapper_tag(),
            &mut results,
        );

        self.emit_hook_executed_telemetry(&event, Some(&hook_tool_name), &results)
            .await;
        let deferred = DeferredPostToolUseScrollback {
            tool_name: hook_tool_name,
            tool_call_id: prepared.tool_call_id.0.to_string(),
            results,
        };
        (delivery, Some(deferred))
    }

    pub(super) async fn emit_post_tool_use_scrollback(
        &self,
        deferred: DeferredPostToolUseScrollback,
    ) {
        let event = fuigo_hooks::event::HookEventName::PostToolUse.to_string();
        self.send_hook_execution(
            &event,
            Some(&deferred.tool_name),
            Some(&deferred.tool_call_id),
            None,
            &deferred.results,
        )
        .await;
    }

    /// Build the `PostToolUseFailure` payload from a dispatched call and run the
    /// context-only failure path. Sole hook-presence gate for both failure
    /// sites (MCP error result and hard dispatch error).
    pub(super) async fn dispatch_tool_failure(
        &self,
        prepared: &PreparedToolCall,
        error_text: String,
        duration_ms: u64,
    ) -> Vec<fuigo_hooks::dispatcher::AdditionalContext> {
        if !self.may_have_hooks_for(fuigo_hooks::event::HookEventName::PostToolUseFailure) {
            return Vec::new();
        }
        let raw_input: serde_json::Value =
            serde_json::from_str(&prepared.raw_arguments).unwrap_or(serde_json::Value::Null);
        let (tool_input, tool_input_truncated) = fuigo_hooks::event::truncate_payload(
            with_retired_bash_background_field(raw_input, self.bash_auto_background_enabled()),
        );
        let hook_tool_name = prepared.hook_tool_name();
        self.dispatch_post_tool_use_failure_hook(
            fuigo_hooks::event::HookPayload::PostToolUseFailure {
                tool_name: hook_tool_name.to_owned(),
                tool_use_id: prepared.call_id.clone(),
                tool_input,
                tool_input_truncated,
                error: error_text,
                duration_ms: Some(duration_ms),
                // No clean abort/cancel signal at these dispatch sites; failures
                // here are tool-reported, never interrupts.
                is_interrupt: false,
                subagent_type: self.subagent_type_label(),
            },
            hook_tool_name,
            &prepared.tool_call_id.0,
        )
        .await
    }

    /// Dispatch a `PostToolUseFailure` event: fire observe-only client hooks,
    /// then run the on-disk registry's context-only failure path. Returns the
    /// aggregated `additionalContext` notes for the caller to deliver after the
    /// failed tool result. Context-only — no block or output replacement.
    async fn dispatch_post_tool_use_failure_hook(
        &self,
        payload: fuigo_hooks::event::HookPayload,
        tool_name: &str,
        tool_call_id: &str,
    ) -> Vec<fuigo_hooks::dispatcher::AdditionalContext> {
        let event = fuigo_hooks::event::HookEventName::PostToolUseFailure;
        let envelope = self.fire_hook(event, None, payload);
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return Vec::new();
        };
        let ctx = self.hook_run_ctx();
        let result =
            fuigo_hooks::dispatcher::dispatch_post_tool_use_failure(&registry, &envelope, &ctx)
                .await;
        self.send_hook_execution(
            &event.to_string(),
            Some(tool_name),
            Some(tool_call_id),
            None,
            &result.results,
        )
        .await;
        self.emit_hook_executed_telemetry(&event.to_string(), Some(tool_name), &result.results)
            .await;
        result.additional_context
    }

    /// Automation children enforce this gate for their model-authored file fires.
    pub(super) fn should_enforce_prompt_block(
        &self,
        origin: &crate::session::PromptOrigin,
    ) -> bool {
        if self.startup_hints.is_subagent {
            self.startup_hints.run.as_ref().is_some_and(|run| {
                run.kind == fuigo_tools::implementations::fuigo_build::task::types::RunKind::Automation
            })
        } else {
            origin.enforces_prompt_block()
        }
    }

    /// Run the `UserPromptSubmit` prompt gate: observe client hooks, then the on-disk registry, with shared scrollback and telemetry side effects.
    /// Returns the gate verdict and the allowing hooks' `additionalContext`; the caller decides whether to enforce the verdict (`Block` rejects the prompt) and whether to deliver the context.
    /// `PreCompact` (a gate since upstream lets it block): the decision and the hooks' extra summary instructions.
    pub(crate) async fn dispatch_pre_compact_hook(
        &self,
        payload: fuigo_hooks::event::HookPayload,
    ) -> (
        fuigo_hooks::result::PromptDecision,
        Vec<fuigo_hooks::dispatcher::AdditionalContext>,
    ) {
        let event = fuigo_hooks::event::HookEventName::PreCompact;
        if !self.may_have_hooks_for(event) {
            return (fuigo_hooks::result::PromptDecision::Allow, Vec::new());
        }
        let envelope = self.fire_hook(event, None, payload);
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return (fuigo_hooks::result::PromptDecision::Allow, Vec::new());
        };
        let ctx = self.hook_run_ctx();
        let gate = fuigo_hooks::dispatcher::dispatch_pre_compact(&registry, &envelope, &ctx).await;
        self.send_hook_execution(&event.to_string(), None, None, None, &gate.results)
            .await;
        self.emit_hook_executed_telemetry(&event.to_string(), None, &gate.results)
            .await;
        (gate.decision, gate.additional_context)
    }

    pub(super) async fn dispatch_prompt_submit_hook(
        &self,
        payload: fuigo_hooks::event::HookPayload,
        prompt_id: Option<&str>,
    ) -> (
        fuigo_hooks::result::PromptDecision,
        Vec<fuigo_hooks::dispatcher::AdditionalContext>,
    ) {
        let event = fuigo_hooks::event::HookEventName::UserPromptSubmit;
        if !self.may_have_hooks_for(event) {
            return (fuigo_hooks::result::PromptDecision::Allow, Vec::new());
        }
        // Fires observe-only client hooks before (and independent of) the on-disk registry guard below.
        let envelope = self.fire_hook(event, prompt_id.map(|s| s.to_string()), payload);
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return (fuigo_hooks::result::PromptDecision::Allow, Vec::new());
        };
        let ctx = self.hook_run_ctx();
        let gate = fuigo_hooks::dispatcher::dispatch_prompt_gate(&registry, &envelope, &ctx).await;
        self.send_hook_execution(&event.to_string(), None, None, prompt_id, &gate.results)
            .await;
        self.emit_hook_executed_telemetry(&event.to_string(), None, &gate.results)
            .await;
        (gate.decision, gate.additional_context)
    }

    /// Decision 35: run the blocking `UserPromptSubmit` hook on a real peer message. Returns true when the message must be refused.
    /// Only a block counts; a rewrite, extra context or an approval from the hook is ignored (the prompt gate carries none of them).
    /// A hook that FAILS (error or timeout) is fail-open for a human prompt; for a peer message it refuses (fail closed).
    /// With no hook configured nothing runs. The hook text goes to the receiver's UI only, never to the sender.
    pub(super) async fn peer_prompt_hook_refuses(
        &self,
        envelope: &fuigo_peer::Envelope,
        wrapped: &str,
        prompt_id: &str,
    ) -> bool {
        let event = fuigo_hooks::event::HookEventName::UserPromptSubmit;
        if !self.may_have_hooks_for(event) {
            return false;
        }
        let hook_envelope = self.fire_hook(
            event,
            Some(prompt_id.to_owned()),
            fuigo_hooks::event::HookPayload::UserPromptSubmit {
                prompt: Some(wrapped.to_owned()),
                shell_command: None,
                subagent_type: self.subagent_type_label(),
                origin: Some("peer_message".to_owned()),
                peer_sender: Some(envelope.from.to_string()),
                peer_claimed_mode: Some(envelope.from_mode.to_wire()),
            },
        );
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return false;
        };
        let ctx = self.hook_run_ctx();
        let gate =
            fuigo_hooks::dispatcher::dispatch_prompt_gate(&registry, &hook_envelope, &ctx).await;
        // The hook saw peer text: its block reason, error and output are not shown or logged. Names and outcome only.
        let redacted = redact_peer_hook_results(&gate.results);
        self.send_hook_execution(&event.to_string(), None, None, Some(prompt_id), &redacted)
            .await;
        self.emit_hook_executed_telemetry(&event.to_string(), None, &gate.results)
            .await;
        match gate.decision {
            fuigo_hooks::result::PromptDecision::Block { hook_name, .. } => {
                tracing::info!(%hook_name, "peer message refused by user_prompt_submit hook");
                true
            }
            fuigo_hooks::result::PromptDecision::Allow => {
                let failed = gate
                    .results
                    .iter()
                    .any(|r| matches!(r, fuigo_hooks::result::HookRunResult::Failed { .. }));
                if failed {
                    let names: Vec<&str> = redacted.iter().map(peer_hook_result_name).collect();
                    tracing::info!(hooks = ?names, "peer message refused: user_prompt_submit hook failed (fail closed)");
                }
                failed
            }
        }
    }

    pub(super) async fn emit_hook_executed_telemetry(
        &self,
        event_name: &str,
        tool_name: Option<&str>,
        results: &[fuigo_hooks::result::HookRunResult],
    ) {
        let tool = tool_name.map(|s| s.to_string());
        for r in results {
            let (hook_name, elapsed, outcome) = match r {
                fuigo_hooks::result::HookRunResult::Success {
                    hook_name, elapsed, ..
                } => (
                    hook_name,
                    elapsed,
                    fuigo_telemetry::events::HookOutcome::Success,
                ),
                fuigo_hooks::result::HookRunResult::Blocked {
                    hook_name, elapsed, ..
                } => (
                    hook_name,
                    elapsed,
                    fuigo_telemetry::events::HookOutcome::Blocked,
                ),
                fuigo_hooks::result::HookRunResult::Failed {
                    hook_name, elapsed, ..
                } => (
                    hook_name,
                    elapsed,
                    fuigo_telemetry::events::HookOutcome::Error,
                ),
                fuigo_hooks::result::HookRunResult::Skipped { .. } => continue,
            };
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::HookExecuted {
                hook_name: hook_name.clone(),
                event: event_name.to_string(),
                tool_name: tool.clone(),
                duration_ms: elapsed.as_millis() as u64,
                outcome,
            });
        }
    }
}

fn peer_hook_result_name(r: &fuigo_hooks::result::HookRunResult) -> &str {
    use fuigo_hooks::result::HookRunResult as R;
    match r {
        R::Success { hook_name, .. }
        | R::Skipped { hook_name }
        | R::Blocked { hook_name, .. }
        | R::Failed { hook_name, .. } => hook_name,
    }
}

/// Hook results for a peer message with the free text removed (block detail, error, system message, HTTP info).
pub(super) fn redact_peer_hook_results(
    results: &[fuigo_hooks::result::HookRunResult],
) -> Vec<fuigo_hooks::result::HookRunResult> {
    use fuigo_hooks::result::HookRunResult as R;
    results
        .iter()
        .map(|r| match r {
            R::Success {
                hook_name, elapsed, ..
            } => R::Success {
                hook_name: hook_name.clone(),
                elapsed: *elapsed,
                http_info: None,
                system_message: None,
            },
            R::Skipped { hook_name } => R::Skipped {
                hook_name: hook_name.clone(),
            },
            R::Blocked {
                hook_name, elapsed, ..
            } => R::Blocked {
                hook_name: hook_name.clone(),
                detail: String::new(),
                elapsed: *elapsed,
                http_info: None,
                system_message: None,
            },
            R::Failed {
                hook_name, elapsed, ..
            } => R::Failed {
                hook_name: hook_name.clone(),
                error: String::new(),
                elapsed: *elapsed,
                http_info: None,
                system_message: None,
            },
        })
        .collect()
}

#[cfg(test)]
mod notification_hook_filter_tests {
    use super::*;
    use crate::extensions::notification::{
        FeedbackRequestNotification, HookRunEntryDto, HookRunStatusDto, RetryState,
    };

    #[test]
    fn hook_updates_do_not_fire_notification_hook() {
        let execution = FuigoSessionUpdate::HookExecution {
            event_name: "pre_tool_use".into(),
            tool_name: Some("read_file".into()),
            tool_call_id: None,
            prompt_id: None,
            runs: vec![HookRunEntryDto {
                name: "test".into(),
                status: HookRunStatusDto::Success { elapsed_ms: 1 },
                output: None,
            }],
        };
        assert!(notification_hook_for_update(&execution).is_none());

        let annotation = FuigoSessionUpdate::HookAnnotation {
            message: "running hooks".into(),
        };
        assert!(notification_hook_for_update(&annotation).is_none());
    }

    #[test]
    fn retry_in_progress_does_not_fire_notification_hook() {
        let update = FuigoSessionUpdate::RetryState(RetryState::Retrying {
            attempt: 1,
            max_retries: 3,
            reason: "timeout".into(),
            error_type: None,
            upstream: Default::default(),
            verdicts: None,
            discard_emitted: false,
            message_id: None,
            stream_start_ms: None,
        });
        assert!(notification_hook_for_update(&update).is_none());
    }

    #[test]
    fn feedback_request_does_not_fire_notification_hook() {
        let update = FuigoSessionUpdate::FeedbackRequest(FeedbackRequestNotification {
            request_id: "req-1".into(),
            tier: "tier1".into(),
            prompt: "How was this session?".into(),
            dismissible: true,
            trigger_type: "tier1_engagement".into(),
            trigger_condition: "turns >= 10".into(),
            trigger_reason: "long session".into(),
            stars: true,
            thumbs: false,
            text: false,
        });
        assert!(notification_hook_for_update(&update).is_none());
    }

    #[test]
    fn diff_review_fires_permission_prompt() {
        let update = FuigoSessionUpdate::DiffReview { content: vec![] };
        let (ty, message, _, level) = notification_hook_for_update(&update).expect("should fire");
        assert_eq!(ty, "permission_prompt");
        assert_eq!(message.as_deref(), Some("Diff review requested"));
        assert_eq!(level.as_deref(), Some("info"));
    }

    #[test]
    fn task_completed_does_not_fire_via_filter() {
        let update = FuigoSessionUpdate::TaskCompleted {
            task_snapshot: fuigo_tools::types::TaskSnapshot {
                task_id: "task-1".into(),
                command: "echo hi".into(),
                display_command: None,
                cwd: "/tmp".into(),
                start_time: std::time::SystemTime::UNIX_EPOCH,
                end_time: None,
                output: String::new(),
                output_file: std::path::PathBuf::from("/tmp/out"),
                truncated: false,
                exit_code: Some(0),
                signal: None,
                completed: true,
                kind: Default::default(),
                block_waited: false,
                explicitly_killed: false,
                kill_result_delivered: false,
                owner_session_id: None,
                description: None,
                is_backgrounded: false,
                output_total_bytes: 0,
            },
            will_wake: false,
        };
        assert!(notification_hook_for_update(&update).is_none());
    }
}

/// Hook payload for the Bash tool's background fields.
///
/// The tool input carries `block_until_ms` (0 means background) instead of `is_background`, but hooks written against the
/// old shape (some deny background commands) still read `tool_input.is_background`. For a shell-command input (a string
/// `command` plus any of `block_until_ms`, `is_background`, `background`) two fields are therefore set, always overriding
/// whatever the model sent:
///
/// - `is_background`: `true` exactly when the call runs as a background task, computed by the runner's own decision
///   ([`fuigo_tools::implementations::fuigo_build::bash::raw_input_requests_background`], the rule `BashTool::execute`
///   uses): `block_until_ms: 0`, or the retired boolean when there is no `block_until_ms`. A model sending
///   `block_until_ms: 0` with `is_background: false` therefore reaches hooks as `true`.
/// - `may_background_after_wait`: `true` for a foreground call (a positive wait, or none) when the user's
///   `auto_background_on_timeout` setting is on, meaning the command moves to the background if it outlives the wait.
///   With the setting off the command is stopped at the wait and this is `false`. It is `false` for a background task.
///
/// Other inputs are passed through unchanged.
pub(super) fn with_retired_bash_background_field(
    mut input: serde_json::Value,
    auto_background_on_timeout: bool,
) -> serde_json::Value {
    let Some(obj) = input.as_object_mut() else {
        return input;
    };
    let is_bash_shape = obj.get("command").is_some_and(serde_json::Value::is_string)
        && ["block_until_ms", "is_background", "background"]
            .iter()
            .any(|k| obj.contains_key(*k));
    if !is_bash_shape {
        return input;
    }
    let is_background =
        fuigo_tools::implementations::fuigo_build::bash::raw_input_requests_background(
            &serde_json::Value::Object(obj.clone()),
        );
    obj.insert(
        "is_background".to_string(),
        serde_json::Value::Bool(is_background),
    );
    obj.insert(
        "may_background_after_wait".to_string(),
        serde_json::Value::Bool(!is_background && auto_background_on_timeout),
    );
    input
}

#[cfg(test)]
mod retired_bash_background_field_tests {
    use super::with_retired_bash_background_field as compat;
    use serde_json::json;

    fn fields(input: serde_json::Value, auto_bg: bool) -> (serde_json::Value, serde_json::Value) {
        let out = compat(input, auto_bg);
        (
            out["is_background"].clone(),
            out["may_background_after_wait"].clone(),
        )
    }

    /// The hook payload must equal the runner's decision for every combination of the two fields.
    #[test]
    fn is_background_equals_the_runner_decision_in_every_combination() {
        use fuigo_tools::implementations::fuigo_build::bash::BashToolInput;
        let blocks = [
            None,
            Some(json!(0)),
            Some(json!("0")),
            Some(json!(1)),
            Some(json!(5000)),
            Some(json!("5000")),
        ];
        let bools = [
            None,
            Some(json!(true)),
            Some(json!(false)),
            Some(json!("true")),
            Some(json!("false")),
            Some(json!("yes")),
            Some(json!(1)),
        ];
        for block in &blocks {
            for flag in &bools {
                let mut input = json!({"command": "x", "description": "d"});
                if let Some(b) = block {
                    input["block_until_ms"] = b.clone();
                }
                if let Some(f) = flag {
                    input["is_background"] = f.clone();
                }
                let runner =
                    fuigo_tools::implementations::fuigo_build::BashTool::requests_background(
                        &serde_json::from_value::<BashToolInput>(input.clone()).unwrap(),
                    );
                for auto_bg in [false, true] {
                    if block.is_none() && flag.is_none() {
                        assert_eq!(compat(input.clone(), auto_bg), input);
                        continue;
                    }
                    let (is_bg, may) = fields(input.clone(), auto_bg);
                    assert_eq!(is_bg, json!(runner), "{input} auto_bg={auto_bg}");
                    assert_eq!(may, json!(!runner && auto_bg), "{input} auto_bg={auto_bg}");
                }
            }
        }
    }

    #[test]
    fn a_hostile_false_cannot_hide_a_background_task() {
        let (is_bg, may) = fields(
            json!({"command": "x", "block_until_ms": 0, "is_background": false}),
            true,
        );
        assert_eq!((is_bg, may), (json!(true), json!(false)));
        let (is_bg, _) = fields(
            json!({"command": "x", "block_until_ms": 0, "background": "false"}),
            false,
        );
        assert_eq!(is_bg, json!(true));
    }

    #[test]
    fn a_positive_wait_is_foreground_and_may_background_only_under_the_setting() {
        assert_eq!(
            fields(json!({"command": "x", "block_until_ms": 1}), true),
            (json!(false), json!(true))
        );
        assert_eq!(
            fields(json!({"command": "x", "block_until_ms": 1}), false),
            (json!(false), json!(false))
        );
        assert_eq!(
            fields(
                json!({"command": "x", "block_until_ms": 1, "is_background": true}),
                false
            ),
            (json!(false), json!(false))
        );
    }

    #[test]
    fn leaves_other_inputs_alone() {
        for input in [
            json!({"command": "x"}),
            json!({"path": "p", "block_until_ms": 0}),
            json!("text"),
        ] {
            assert_eq!(compat(input.clone(), true), input);
        }
    }
}

#[cfg(test)]
#[path = "../acp_session_tests/model_hook_tests.rs"]
mod model_hook_tests;
