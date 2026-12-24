//! Handler for fuigo/git/worktree/* extension methods.

use agent_client_protocol as acp;
use fuigo_acp_lib::AcpAgentGatewaySender as GatewaySender;

use crate::agent::mvp_agent::MvpAgent;
use crate::session::ExtMethodResult;
use crate::session::persistence::LocalSessionResolutionKind;
use crate::session::worktree::{
    ApplyWorktreeRequest, CreateWorktreeFromWorktreeRequest, CreateWorktreeRequest,
    CreateWorktreeResponse, RehydrateSessionRequest, RemoveWorktreeRequest,
    ResumeSessionInWorktreeRequest, WorktreeNotificationSender, WorktreeStatus, WorktreeType,
    create_jj_workspace, create_worktree_async, create_worktree_from_worktree_async,
    rehydrate_session_in_worktree, resolve_session_repo_wide, resume_session_in_worktree,
};

use crate::session::worktree::{
    CreateWorktreeFromWorktreeResponse, RemoveWorktreeResponse, hook_removal_notice, on_agent_pool,
    open_db,
};
use anyhow::{Context, ensure};
use fuigo_dirs::contained::{PinnedRoot, is_contained};
use fuigo_fast_worktree::db::RemovalOwner;
use fuigo_hooks::discovery::HookRegistry;
use fuigo_hooks::event::{HookEventEnvelope, HookEventName, HookPayload};
use fuigo_hooks::runner::{RunContext, mcp};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct ParentMcp(tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>);

impl mcp::McpToolCaller for ParentMcp {
    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        arguments: serde_json::Value,
    ) -> mcp::McpCallFuture<'a> {
        Box::pin(async move {
            let (respond_to, reply) = tokio::sync::oneshot::channel();
            let closed = || mcp::McpCallError::Failed("parent session closed".into());
            self.0
                .send(crate::session::SessionCommand::CallMcpTool {
                    server_name: server.into(),
                    server_url: None,
                    tool_name: tool.into(),
                    arguments,
                    respond_to,
                })
                .map_err(|_| closed())?;
            let response = reply
                .await
                .map_err(|_| closed())?
                .map_err(mcp::McpCallError::Failed)?;
            Ok(mcp::McpToolReply {
                text: response
                    .content
                    .iter()
                    .filter(|b| b.kind == "text")
                    .map(|b| b.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                is_error: response.is_error == Some(true),
            })
        })
    }
}

struct AgentMcp(crate::session::acp_session::ShellMcpCaller);

impl mcp::McpToolCaller for AgentMcp {
    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        arguments: serde_json::Value,
    ) -> mcp::McpCallFuture<'a> {
        Box::pin(async move {
            let Self(caller) = self;
            super::mcp::ensure_agent_pool_initialized(&caller.0).await;
            caller.call(server, tool, arguments).await
        })
    }
}

#[derive(Default)]
pub(crate) struct WorktreeHooks {
    registry: Arc<HookRegistry>,
    cwd: String,
    session_id: String,
    mcp: Option<Arc<dyn mcp::McpToolCaller>>,
    process_scope: Option<fuigo_tools::util::ProcessScope>,
}

impl WorktreeHooks {
    fn load(agent: &MvpAgent, cwd: &str, session_id: &str) -> Self {
        use crate::session::SessionActor;
        let path: &Path = &fuigo_paths::path_from_key(cwd);
        let cfg = agent.cfg.borrow();
        let trusted = SessionActor::session_hook_trust(path, cfg.remote_settings.as_ref());
        let plugins = trusted
            .then(|| {
                agent.plugin_registry_handle.build_for_cwd(
                    path,
                    &crate::config::resolve_effective_plugins_config(path).to_discovery_config(),
                    &[],
                    trusted,
                )
            })
            .flatten();
        let (registry, errors) = SessionActor::build_session_hook_registry(
            path,
            &cfg.compat_resolved,
            plugins.as_deref(),
            trusted,
        );
        for error in errors {
            tracing::warn!(?error, "worktree hook loading error");
        }
        Self {
            registry: Arc::new(registry),
            cwd: cwd.into(),
            session_id: session_id.into(),
            mcp: Some(Arc::new(AgentMcp(
                crate::session::acp_session::ShellMcpCaller(agent.agent_mcp_state()),
            ))),
            process_scope: None,
        }
    }

    pub(crate) fn for_parent(
        ctx: &crate::agent::subagent::SubagentSpawnContext,
        cwd: &Path,
    ) -> Option<Self> {
        Some(Self {
            registry: ctx.hook_registry.clone()?,
            cwd: fuigo_paths::path_key(cwd),
            session_id: ctx.parent_session_id.clone(),
            mcp: ctx
                .parent_cmd_tx
                .clone()
                .map(|tx| Arc::new(ParentMcp(tx)) as _),
            process_scope: ctx.process_scope.clone(),
        })
    }

    fn context(&self) -> RunContext<'_> {
        RunContext {
            session_id: &self.session_id,
            workspace_root: &self.cwd,
            process_scope: self.process_scope.clone(),
            mcp: self.mcp.clone(),
            model: None,
        }
    }

    fn envelope(&self, event: HookEventName, payload: HookPayload) -> HookEventEnvelope {
        HookEventEnvelope {
            hook_event_name: event,
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            workspace_root: self.cwd.clone(),
            timestamp: chrono::Utc::now().to_rfc3339(),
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

    pub(crate) async fn create(
        &self,
        label: Option<&str>,
        git_ref: Option<&str>,
    ) -> anyhow::Result<Option<CreateWorktreeFromWorktreeResponse>> {
        use crate::session::worktree::{derive_worktree_label, validate_request_operands};
        let event = HookEventName::WorktreeCreate;
        if !self.registry.has_enabled_hooks_for_canonical(event) {
            return Ok(None);
        }
        validate_request_operands(git_ref, label)?;
        let cwd = dunce::canonicalize(fuigo_paths::path_from_key(&self.cwd))?;
        let repo = fuigo_workspace::session::git::find_git_root_from_path(&cwd).ok();
        let root = PinnedRoot::pin(repo.as_deref().unwrap_or(&cwd))?;
        let envelope = self.envelope(
            event,
            HookPayload::WorktreeCreate {
                name: derive_worktree_label(label),
            },
        );
        let (path, command) = fuigo_hooks::dispatcher::dispatch_worktree_create(
            &self.registry,
            &envelope,
            &self.context(),
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let path = validate_hook_path(&cwd, &root, &path, command)?;
        let (tree, source) = (path.clone(), root.path().to_path_buf());
        let (made_in, session_id) = (cwd.clone(), self.session_id.clone());
        on_agent_pool(move || {
            open_db()?.register_hook_path_from(&tree, &source, &made_in, Some(&session_id))
        })
        .await?;
        // What the hook's worktree holds now is what it was given, as the builder records for the worktrees it makes
        let (worktree, source) = (path.clone(), cwd.clone());
        let _ = tokio::task::spawn_blocking(move || {
            use fuigo_fast_worktree::start_record::{StartState, record_start_state};
            let state = StartState::MadeFrom {
                source: &source,
                dirty: true,
            };
            record_start_state(&worktree, state)
        })
        .await;
        Ok(Some(CreateWorktreeFromWorktreeResponse {
            hook_owned: true,
            status: "created".into(),
            new_session_id: self.session_id.clone(),
            worktree_path: path.to_string_lossy().into_owned(),
            commit: None,
            copied_changes: None,
            source_git_root: repo.map(|p| fuigo_paths::path_key(&p)),
        }))
    }

    async fn remove(
        &self,
        owner: &fuigo_fast_worktree::db::HookWorktree,
        dry_run: bool,
    ) -> anyhow::Result<RemoveWorktreeResponse> {
        let path = &owner.path;
        let event = HookEventName::WorktreeRemove;
        let worktree_path = path.to_string_lossy().into_owned();
        let mut response = RemoveWorktreeResponse {
            removed: false,
            resolved_path: Some(worktree_path.clone()),
        };
        let _lock = if dry_run {
            None
        } else {
            let owner = owner.clone();
            let cwd = fuigo_paths::path_from_key(&self.cwd);
            let lock = on_agent_pool(move || lock_for_removal(&owner, &cwd)).await?;
            if lock.is_none() {
                response.removed = true;
                return Ok(response);
            }
            lock
        };
        ensure!(
            self.registry.has_enabled_hooks_for_canonical(event),
            "{}",
            hook_removal_notice(path)
        );
        if dry_run {
            return Ok(response);
        }
        let envelope = self.envelope(event, HookPayload::WorktreeRemove { worktree_path });
        let results = fuigo_hooks::dispatcher::dispatch_non_blocking(
            &self.registry,
            event,
            &envelope,
            &self.context(),
        )
        .await;
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let owner = owner.clone();
                on_agent_pool(move || open_db()?.drop_hook_path(&owner)).await?;
                response.removed = true;
            }
            Err(e) => return Err(e.into()),
            Ok(_) => {
                for result in results {
                    if let fuigo_hooks::result::HookRunResult::Failed { error, .. } = result {
                        anyhow::bail!("WorktreeRemove failed: {error}");
                    }
                }
            }
        }
        Ok(response)
    }
}

/// Lock WorktreeRemove and check that `owner`'s folder may be removed from `source`. `None`: the folder is already gone,
/// and so is its row.
fn lock_for_removal(
    owner: &fuigo_fast_worktree::db::HookWorktree,
    source: &Path,
) -> anyhow::Result<Option<std::fs::File>> {
    let path = &owner.path;
    // Keep a stable lock even if a hook removes or renames the checkout while running.
    #[allow(
        clippy::disallowed_methods,
        reason = "worktree-hooks.remove.lock is a registry lock under FUIGO_HOME, outside session folders"
    )]
    let lock = fuigo_config::owner_only_file_options(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
    )
    .open(fuigo_fast_worktree::resolve_fuigo_home()?.join("worktree-hooks.remove.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock).context("could not lock WorktreeRemove")?;
    let db = open_db()?;
    ensure!(
        db.hook_path(path)?.as_ref() == Some(owner),
        "WorktreeCreate owner has changed"
    );
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            db.drop_hook_path(owner)?;
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    ensure!(
        owner.is_original_folder(),
        "{}: WorktreeCreate path has changed; refusing to remove it",
        path.display()
    );
    let cwd = owner
        .creation_cwd
        .as_deref()
        .context("WorktreeCreate creation cwd is unknown")?;
    ensure!(
        source == cwd
            && dunce::canonicalize(cwd).is_ok_and(|now| now == cwd)
            && cwd.is_dir()
            && !cwd.starts_with(path),
        "WorktreeCreate source has changed"
    );
    Ok(Some(lock))
}

fn validate_hook_path(
    cwd: &Path,
    root: &PinnedRoot,
    path: &Path,
    command: bool,
) -> anyhow::Result<PathBuf> {
    if command && path.is_absolute() {
        ensure!(
            !path
                .to_string_lossy()
                .split(std::path::is_separator)
                .any(|s| matches!(s, "." | "..")),
            "WorktreeCreate absolute path contains . or .."
        );
    }
    let path = dunce::canonicalize(cwd.join(path)).context("WorktreeCreate path does not exist")?;
    ensure!(path.is_dir(), "WorktreeCreate path is not a directory");
    ensure!(
        command || (path.starts_with(root.path()) && is_contained(&path, root)),
        "WorktreeCreate path is outside {}",
        root.path().display()
    );
    ensure!(
        !cwd.starts_with(&path) && !root.path().starts_with(&path),
        "WorktreeCreate path contains the source workspace"
    );
    ensure!(
        !fuigo_fast_worktree::path_under_managed_worktree_roots(
            &path,
            &fuigo_fast_worktree::resolve_fuigo_home()?
        ),
        "WorktreeCreate path is under a managed worktree root"
    );
    Ok(path)
}

async fn remove_hook_worktree(
    agent: &MvpAgent,
    req: &RemoveWorktreeRequest,
) -> Option<anyhow::Result<RemoveWorktreeResponse>> {
    let request = req.clone();
    let (_, Some(RemovalOwner::Hook(owner))) =
        on_agent_pool(move || fuigo_workspace::worktree::resolve_remove_worktree(&request))
            .await
            .ok()?
    else {
        return None;
    };
    let id = owner.session_id.clone().unwrap_or_default();
    let Some(cwd) = owner.creation_cwd.as_deref() else {
        return Some(WorktreeHooks::default().remove(&owner, req.dry_run).await);
    };
    let live = agent
        .get_session_handle(&acp::SessionId::new(id.clone()))
        .filter(|handle| dunce::canonicalize(handle.info.cwd_path()).is_ok_and(|now| now == cwd));
    let hooks = match live {
        Some(handle) => WorktreeHooks {
            registry: handle.hook_registry.get().unwrap_or_default(),
            cwd: cwd.to_str()?.into(),
            session_id: id,
            mcp: Some(Arc::new(ParentMcp(handle.cmd_tx))),
            process_scope: None,
        },
        None => WorktreeHooks::load(agent, cwd.to_str()?, &id),
    };
    Some(hooks.remove(&owner, req.dry_run).await)
}

fn ready_worktree(created: CreateWorktreeFromWorktreeResponse) -> CreateWorktreeResponse {
    CreateWorktreeResponse::Exists {
        hook_owned: created.hook_owned,
        session_id: created.new_session_id,
        worktree_path: created.worktree_path,
        commit: created.commit.unwrap_or_default(),
        source_git_root: created.source_git_root,
    }
}

type ExtResult = Result<acp::ExtResponse, acp::Error>;

const WORKTREE_EXT_LOG: &str = "fuigo_worktree";

/// Wrapper to send worktree progress notifications via gateway.
#[derive(Clone)]
struct GatewayWorktreeNotifier {
    gateway: GatewaySender,
}

#[async_trait::async_trait]
impl WorktreeNotificationSender for GatewayWorktreeNotifier {
    async fn send_worktree_status(&self, progress: WorktreeStatus) {
        let params = match serde_json::value::to_raw_value(&progress) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("Failed to serialize worktree progress: {}", e);
                return;
            }
        };
        let notification = acp::ExtNotification::new("fuigo/git/worktree/status", params.into());
        if let Err(e) = self.gateway.send_request(notification).await {
            tracing::warn!(
                "Failed to send worktree progress notification: {}",
                crate::sampling::error::acp_error_text(&e)
            );
        }
    }
}

fn to_response<T: serde::Serialize>(result: anyhow::Result<T>) -> ExtResult {
    ExtMethodResult::from_result(result)
        .to_ext_response()
        .map_err(|e| crate::acp_error::internal_error(e.to_string()))
}

/// Extract the worktree path from a `Creating` response for pinning.
fn extract_creating_path(resp: &anyhow::Result<CreateWorktreeResponse>) -> Option<String> {
    if let Ok(CreateWorktreeResponse::Creating { worktree_path, .. }) = resp {
        Some(worktree_path.clone())
    } else {
        None
    }
}

// ── ACP request types for worktree management ──────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListWorktreeRequest {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub r#type: Vec<String>,
    #[serde(default)]
    pub include_all: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShowWorktreeRequest {
    pub id_or_path: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GcWorktreeRequest {
    #[serde(default)]
    pub dry_run: bool,
    /// Duration string like "7d", "24h", "30m", "60s".
    #[serde(default)]
    pub max_age: Option<String>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeDbPathResponse {
    pub path: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolveLocalForWorktreeResumeRequest {
    pub session_id: String,
    pub cwd: String,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolveLocalForWorktreeResumeResponse {
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_kind: Option<LocalSessionResolutionKind>,
}
fn parse_duration(s: &str) -> Result<i64, acp::Error> {
    let s = s.trim();
    let (num, mult) = if let Some(n) = s.strip_suffix('d') {
        (n, 86400i64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = s.strip_suffix('s') {
        (n, 1)
    } else {
        return Err(crate::acp_error::invalid_params(format!(
            "invalid duration: {s} (expected e.g. 7d, 24h, 30m, 60s)"
        )));
    };
    num.parse::<i64>()
        .map(|v| v * mult)
        .map_err(|_| crate::acp_error::invalid_params(format!("invalid number in duration: {s}")))
}

fn log_effective_worktree_type(
    method: &str,
    request_worktree_type: Option<WorktreeType>,
    agent_default_worktree_type: crate::util::config::WorktreeType,
    effective_worktree_type: WorktreeType,
) {
    tracing::info!(
        target: WORKTREE_EXT_LOG,
        method,
        request_worktree_type = ?request_worktree_type,
        agent_default_worktree_type = ?agent_default_worktree_type,
        effective_worktree_type = ?effective_worktree_type,
        "WORKTREE_REQUEST_SHELL: resolved effective worktree type"
    );
}
#[tracing::instrument(name = "ext.worktree", skip_all, fields(method = %args.method))]
pub async fn handle(
    agent: &MvpAgent,
    ops: &fuigo_workspace::WorkspaceOps,
    args: &acp::ExtRequest,
) -> ExtResult {
    let worktree_type_default = agent.worktree_type;
    let restore_code_default = agent.restore_code;

    match args.method.as_ref() {
        "fuigo/git/worktree/create" => {
            let mut req = super::parse_params_str::<CreateWorktreeRequest>(args.params.get())?;
            match WorktreeHooks::load(agent, &req.source_path, &req.session_id)
                .create(req.label.as_deref(), req.git_ref.as_deref())
                .await
            {
                Ok(None) => {}
                Ok(Some(created)) => return to_response(Ok(ready_worktree(created))),
                Err(error) => return to_response::<CreateWorktreeResponse>(Err(error)),
            }
            force_clean_for_ref(&mut req);
            // Pre-dispatch: apply worktree_type default
            let request_worktree_type = req.worktree_type;
            if req.worktree_type.is_none() {
                req.worktree_type = Some(worktree_type_default.into());
            }
            apply_grove_worktree_flag(agent, &mut req.grove_worktree);
            log_effective_worktree_type(
                "fuigo/git/worktree/create",
                request_worktree_type,
                worktree_type_default,
                req.worktree_type.unwrap_or(worktree_type_default.into()),
            );
            let result = ops
                .dispatch(&req, None)
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            // Post-dispatch: spawn async task for Creating variant.
            if let Ok(resp) = serde_json::from_value::<CreateWorktreeResponse>(result.clone())
                && matches!(&resp, CreateWorktreeResponse::Creating { .. })
            {
                req.worktree_path = extract_creating_path(&Ok(resp));
                let notifier = GatewayWorktreeNotifier {
                    gateway: agent.gateway.clone(),
                };
                let copy_context = agent.background_copy_context();
                tokio::task::spawn_local(async move {
                    create_worktree_async(req, notifier, copy_context).await;
                });
            }
            to_response(Ok(result))
        }
        "fuigo/git/worktree/remove" => {
            let req = super::parse_params_str::<RemoveWorktreeRequest>(args.params.get())?;
            if let Some(result) = remove_hook_worktree(agent, &req).await {
                return to_response(result);
            }
            let result = ops
                .dispatch(&req, None)
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/apply" => {
            let req = super::parse_params_str::<ApplyWorktreeRequest>(args.params.get())?;
            let result = ops
                .dispatch(&req, None)
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        // Create a worktree from an existing worktree (used during session fork)
        "fuigo/git/worktree/create_from_worktree" => {
            let mut req =
                super::parse_params_str::<CreateWorktreeFromWorktreeRequest>(args.params.get())?;
            match WorktreeHooks::load(agent, &req.source_worktree_path, &req.new_session_id)
                .create(req.label.as_deref(), req.git_ref.as_deref())
                .await
            {
                Ok(None) => {}
                Ok(Some(created)) => return to_response(Ok(ready_worktree(created))),
                Err(error) => return to_response::<CreateWorktreeResponse>(Err(error)),
            }
            let request_worktree_type = req.worktree_type;
            if req.worktree_type.is_none() {
                req.worktree_type = Some(worktree_type_default.into());
            }
            apply_grove_worktree_flag(agent, &mut req.grove_worktree);
            log_effective_worktree_type(
                "fuigo/git/worktree/create_from_worktree",
                request_worktree_type,
                worktree_type_default,
                req.worktree_type.unwrap_or(worktree_type_default.into()),
            );
            let result = ops
                .dispatch(
                    &fuigo_workspace::workspace_ops::PrepareWorktreeFromWorktreeReq {
                        inner: req.clone(),
                    },
                    None,
                )
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;

            // Convert the serialized response back
            if let Some(err) = result.error {
                return Err(crate::acp_error::internal_error(err));
            }
            let response_value = result.response.unwrap_or(serde_json::Value::Null);
            let response: CreateWorktreeResponse =
                serde_json::from_value(response_value).map_err(|e| {
                    crate::acp_error::internal_error(format!("failed to deserialize response: {e}"))
                })?;

            if result.spawn_task {
                // Pin the resolved path so the async task reuses it instead of generating a new UUID via auto_label()
                req.resolved_dest_path = extract_creating_path(&Ok(response.clone()));
                let notifier = GatewayWorktreeNotifier {
                    gateway: agent.gateway.clone(),
                };
                tokio::task::spawn_local(async move {
                    create_worktree_from_worktree_async(req, notifier).await;
                });
            }

            to_response(Ok(response))
        }
        // Synchronous variant: waits for worktree creation to complete
        "fuigo/git/worktree/create_from_worktree_sync" => {
            let mut req =
                super::parse_params_str::<CreateWorktreeFromWorktreeRequest>(args.params.get())?;
            match WorktreeHooks::load(agent, &req.source_worktree_path, &req.new_session_id)
                .create(req.label.as_deref(), req.git_ref.as_deref())
                .await
            {
                Ok(None) => {}
                Ok(Some(created)) => return to_response(Ok(created)),
                Err(error) => return to_response::<CreateWorktreeResponse>(Err(error)),
            }

            // For jj repos, use jj workspace add instead of git worktree
            let source_path: &std::path::Path =
                &fuigo_paths::path_from_key(&req.source_worktree_path);
            let resolved_root = ops
                .dispatch(
                    &fuigo_workspace::workspace_ops::GitResolveRootReq {
                        cwd: source_path.to_path_buf(),
                    },
                    None,
                )
                .await
                .ok()
                .flatten();
            if let Some(git_root) = resolved_root {
                let vcs_kind = ops
                    .dispatch(
                        &fuigo_workspace::workspace_ops::DetectVcsKindReq {
                            path: git_root.clone(),
                        },
                        None,
                    )
                    .await
                    .unwrap_or(fuigo_workspace::session::git::VcsKind::Git);
                if vcs_kind.is_jj() {
                    tracing::info!("using jj workspace for subagent isolation");
                    return to_response(create_jj_workspace(&req).await);
                }
            }

            let request_worktree_type = req.worktree_type;
            if req.worktree_type.is_none() {
                req.worktree_type = Some(worktree_type_default.into());
            }
            apply_grove_worktree_flag(agent, &mut req.grove_worktree);
            log_effective_worktree_type(
                "fuigo/git/worktree/create_from_worktree_sync",
                request_worktree_type,
                worktree_type_default,
                req.worktree_type.unwrap_or(worktree_type_default.into()),
            );
            let result = ops
                .dispatch(
                    &fuigo_workspace::workspace_ops::CreateWorktreeFromWorktreeSyncReq {
                        inner: req.into_wire(),
                    },
                    None,
                )
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        // Resume a session in a fresh worktree.
        "fuigo/git/worktree/resume_session" => {
            let req = super::parse_params_str::<ResumeSessionInWorktreeRequest>(args.params.get())?;
            {
                use fuigo_workspace::permission::launch_policy;
                let claim = launch_policy::SessionPolicyClaim::from_meta(req.meta.as_ref())
                    .map_err(launch_policy::PolicyError::into_acp_error)?;
                if agent.leader_mode && !claim.is_empty() {
                    return Err(launch_policy::route_refused(
                        claim.path.as_deref().unwrap_or_default(),
                        "a leader does not run sessions under a launch policy; use a --no-leader process",
                    )
                    .into_acp_error());
                }
            }
            log_effective_worktree_type(
                "fuigo/git/worktree/resume_session",
                req.worktree_type,
                worktree_type_default,
                req.worktree_type.unwrap_or(worktree_type_default.into()),
            );
            let mut grove_worktree = None;
            apply_grove_worktree_flag(agent, &mut grove_worktree);
            let grove_worktree = grove_worktree.unwrap_or(false);
            let registry_client = agent.session_registry_client();
            let agent_id = fuigo_telemetry::id::agent_id();
            let resumed = resume_session_in_worktree(
                &req,
                &WorktreeHooks::load(agent, &req.source_cwd, &req.session_id),
                ops,
                worktree_type_default,
                restore_code_default,
                registry_client.as_ref(),
                Some(agent.auth_manager.clone()),
                &agent_id,
                grove_worktree,
            )
            .await;
            // F3-SNAP-14 (R-99): the copy runs the mode its source runs now. `parent_session_id` is the session actually
            // copied (a restored child when the request named its remote parent); a remote restore copies no live source.
            if let Ok(resp) = &resumed
                && !resp.remote_restored
            {
                let child = crate::session::info::Info {
                    id: acp::SessionId::new(resp.session_id.clone()),
                    cwd: resp.effective_cwd.clone(),
                };
                // R-124 (4): the stamp runs under this request's claim on the child, as the session fork's does.
                let stamped = match fuigo_session_writer::SessionWriter::try_claim(
                    child.id.0.to_string(),
                    crate::session::persistence::session_dir(&child),
                ) {
                    Ok(writer) => {
                        let stamped = agent
                            .stamp_fork_permission_mode(&resp.parent_session_id, &child)
                            .await;
                        drop(writer);
                        stamped
                    }
                    Err(_busy) => Err(std::io::Error::other(
                        crate::session::session_writer_lock::OPEN_HERE,
                    )),
                };
                if let Err(e) = stamped {
                    // R-112 (2): the child session is removed; its new worktree goes with it, as on any failed resume.
                    let error = agent.remove_unstamped_fork(&child, &e).await;
                    crate::session::worktree_cleanup::cleanup_worktree_on_failure(
                        &req.source_cwd,
                        &resp.worktree_path,
                        resp.hook_owned,
                    )
                    .await;
                    return Err(error);
                }
            }
            to_response(resumed)
        }
        // ── Repo-wide session resolution ─────────────────────────────────
        "fuigo/session/resolve_local_for_worktree_resume" => {
            let req =
                super::parse_params_str::<ResolveLocalForWorktreeResumeRequest>(args.params.get())?;
            let result =
                resolve_session_repo_wide(&req.session_id, &fuigo_paths::path_from_key(&req.cwd));
            match result {
                Ok(Some(resolved)) => to_response(Ok(ResolveLocalForWorktreeResumeResponse {
                    found: true,
                    resolved_session_id: Some(resolved.session_id),
                    resolved_cwd: Some(resolved.cwd),
                    resolution_kind: Some(resolved.resolution_kind),
                })),
                Ok(None) => to_response(Ok(ResolveLocalForWorktreeResumeResponse {
                    found: false,
                    resolved_session_id: None,
                    resolved_cwd: None,
                    resolution_kind: None,
                })),
                Err(e) => Err(crate::acp_error::internal_error(format!(
                    "repo-wide resolution failed: {e}"
                ))),
            }
        }
        // ── Session rehydration (devbox recovery) ─────────────────────────
        "fuigo/session/rehydrate" => {
            let req = super::parse_params_str::<RehydrateSessionRequest>(args.params.get())?;
            let registry_client = agent.session_registry_client();

            to_response(rehydrate_session_in_worktree(&req, ops, registry_client.as_ref()).await)
        }
        // ── Worktree management methods ──────────────────────────────────
        "fuigo/git/worktree/list" => {
            let req: fuigo_workspace::workspace_ops::WorktreeListReq =
                serde_json::from_str(args.params.get())
                    .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            let result = ops
                .dispatch(&req, None)
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/show" => {
            let req = super::parse_params_str::<ShowWorktreeRequest>(args.params.get())?;
            let op = fuigo_workspace::workspace_ops::WorktreeShowReq {
                id_or_path: req.id_or_path,
            };
            let result = ops
                .dispatch(&op, None)
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/gc" => {
            let req = super::parse_params_str::<GcWorktreeRequest>(args.params.get())?;
            let max_age_secs = req.max_age.as_deref().map(parse_duration).transpose()?;
            let op = fuigo_workspace::workspace_ops::WorktreeGcReq {
                dry_run: req.dry_run,
                max_age_secs,
                force: req.force,
            };
            let result = ops
                .dispatch(&op, None)
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/db/stats" => {
            let result = ops
                .dispatch(&fuigo_workspace::workspace_ops::WorktreeDbStatsReq {}, None)
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/db/rebuild" => {
            let result = ops
                .dispatch(
                    &fuigo_workspace::workspace_ops::WorktreeDbRebuildReq {},
                    None,
                )
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/db/path" => {
            let result = ops
                .dispatch(&fuigo_workspace::workspace_ops::WorktreeDbPathReq {}, None)
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/detach" => {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct DetachReq {
                id_or_path: String,
                #[serde(default)]
                allow_copy: bool,
            }
            let req = super::parse_params_str::<DetachReq>(args.params.get())?;
            let result = ops
                .dispatch(
                    &fuigo_workspace::workspace_ops::WorktreeDetachReq {
                        id_or_path: req.id_or_path,
                        allow_copy: req.allow_copy,
                    },
                    None,
                )
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/salvage" => {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct SalvageReq {
                id_or_path: String,
                out: String,
            }
            let req = super::parse_params_str::<SalvageReq>(args.params.get())?;
            let result = ops
                .dispatch(
                    &fuigo_workspace::workspace_ops::WorktreeSalvageReq {
                        id_or_path: req.id_or_path,
                        out: req.out,
                    },
                    None,
                )
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        "fuigo/git/worktree/clean-artifacts" => {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct CleanReq {
                id_or_path: String,
            }
            let req = super::parse_params_str::<CleanReq>(args.params.get())?;
            let result = ops
                .dispatch(
                    &fuigo_workspace::workspace_ops::WorktreeCleanArtifactsReq {
                        id_or_path: req.id_or_path,
                    },
                    None,
                )
                .await
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            to_response(Ok(result))
        }
        _ => Err(crate::acp_error::unknown_ext_method(&args.method)),
    }
}

fn apply_grove_worktree_flag(agent: &MvpAgent, slot: &mut Option<bool>) {
    let root = crate::config::load_effective_config()
        .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new()));
    let cfg = agent.cfg.borrow();
    apply_grove_worktree_gate(slot, &root, cfg.remote_settings.as_ref());
}

/// Always run the grove gate, even when `slot` is already `Some`; the kill switch applies last.
pub(crate) fn apply_grove_worktree_gate(
    slot: &mut Option<bool>,
    root: &toml::Value,
    remote: Option<&crate::util::config::RemoteSettings>,
) {
    let (enabled, src) = crate::util::config::gate_grove_worktree(*slot, root, remote);
    tracing::info!(
        target: WORKTREE_EXT_LOG,
        grove_worktree = enabled,
        source = src,
        "WORKTREE_REQUEST_SHELL: resolved grove materialize strategy"
    );
    *slot = Some(enabled);
}

/// A worktree of a named ref gets that ref's files: without this the default `Dirty` copy keeps the source branch's
/// files and index under a HEAD that points at the ref. Same rule as the `-w --ref` and pager paths.
fn force_clean_for_ref(req: &mut CreateWorktreeRequest) {
    if req.git_ref.is_some() {
        req.copy_mode = crate::session::worktree::WorktreeCopyMode::Clean;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_with_a_ref_forces_a_clean_copy() {
        use crate::session::worktree::WorktreeCopyMode;
        let mut with_ref: CreateWorktreeRequest =
            serde_json::from_str(r#"{"sessionId":"s","sourcePath":"/p","gitRef":"main"}"#).unwrap();
        assert!(matches!(with_ref.copy_mode, WorktreeCopyMode::Dirty));
        force_clean_for_ref(&mut with_ref);
        assert!(matches!(with_ref.copy_mode, WorktreeCopyMode::Clean));
        let mut no_ref: CreateWorktreeRequest =
            serde_json::from_str(r#"{"sessionId":"s","sourcePath":"/p"}"#).unwrap();
        force_clean_for_ref(&mut no_ref);
        assert!(matches!(no_ref.copy_mode, WorktreeCopyMode::Dirty));
    }

    #[test]
    fn list_request_all_defaults() {
        let req: ListWorktreeRequest = serde_json::from_str("{}").unwrap();
        assert!(req.repo.is_none());
        assert!(req.r#type.is_empty());
        assert!(!req.include_all);
    }

    #[test]
    fn list_request_with_filters() {
        let json = r#"{"repo": "fuigo", "type": ["session", "fork"], "includeAll": true}"#;
        let req: ListWorktreeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.repo.as_deref(), Some("fuigo"));
        assert_eq!(req.r#type, vec!["session", "fork"]);
        assert!(req.include_all);
    }

    #[test]
    fn show_request_deserializes() {
        let json = r#"{"idOrPath": "wt-abc"}"#;
        let req: ShowWorktreeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.id_or_path, "wt-abc");
    }

    #[test]
    fn gc_request_all_defaults() {
        let req: GcWorktreeRequest = serde_json::from_str("{}").unwrap();
        assert!(!req.dry_run);
        assert!(req.max_age.is_none());
        assert!(!req.force);
    }

    #[test]
    fn gc_request_with_all_fields() {
        let json = r#"{"dryRun": true, "maxAge": "7d", "force": true}"#;
        let req: GcWorktreeRequest = serde_json::from_str(json).unwrap();
        assert!(req.dry_run);
        assert_eq!(req.max_age.as_deref(), Some("7d"));
        assert!(req.force);
    }

    #[test]
    fn apply_grove_worktree_gate_runs_when_slot_already_some() {
        let root: toml::Value = toml::from_str("[cli]\ngrove_worktree = true").unwrap();
        let remote = crate::util::config::RemoteSettings {
            grove_worktree: Some(false),
            ..Default::default()
        };
        let mut slot = Some(true);
        apply_grove_worktree_gate(&mut slot, &root, Some(&remote));
        assert_eq!(
            slot,
            Some(false),
            "ACP wrapper must re-run the gate when the client already set Some(true)"
        );
        let mut slot = Some(true);
        apply_grove_worktree_gate(&mut slot, &root, None);
        assert_eq!(
            slot,
            Some(false),
            "ACP wrapper must fail closed when remote settings are unavailable"
        );
    }

    #[test]
    fn parse_duration_valid_values() {
        assert_eq!(parse_duration("7d").unwrap(), 7 * 86400);
        assert_eq!(parse_duration("24h").unwrap(), 24 * 3600);
        assert_eq!(parse_duration("30m").unwrap(), 30 * 60);
        assert_eq!(parse_duration("60s").unwrap(), 60);
    }

    #[test]
    fn parse_duration_rejects_invalid() {
        assert!(parse_duration("bad").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("7x").is_err());
        assert!(parse_duration("abcd").is_err());
    }

    #[test]
    fn db_path_response_serializes() {
        let resp = WorktreeDbPathResponse {
            path: "/home/user/.fuigo/worktrees.db".into(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"path\":\"/home/user/.fuigo/worktrees.db\""));
    }

    #[test]
    fn remove_request_rejects_both_fields_set() {
        use crate::session::worktree::{
            BackgroundCopyContext, RemoveWorktreeRequest, remove_worktree,
        };

        let req = RemoveWorktreeRequest {
            worktree_path: Some("/a".into()),
            id_or_path: Some("b".into()),
            force: false,
            dry_run: false,
        };
        let ctx = BackgroundCopyContext::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(remove_worktree(&req, &ctx));
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("exactly one"), "unexpected error: {msg}");
    }

    #[test]
    fn remove_request_rejects_neither_field_set() {
        use crate::session::worktree::{
            BackgroundCopyContext, RemoveWorktreeRequest, remove_worktree,
        };

        let req = RemoveWorktreeRequest {
            worktree_path: None,
            id_or_path: None,
            force: false,
            dry_run: false,
        };
        let ctx = BackgroundCopyContext::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(remove_worktree(&req, &ctx));
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("either worktreePath or idOrPath"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn db_rebuild_response_carries_report_not_null() {
        // Regression: forwarding `()` instead of the report yields `result: null`, which the CLI rejects with "ACP response missing result field"
        let report = serde_json::json!({
            "discovered": 5,
            "registered": 3,
            "already_tracked": 2,
        });
        let resp = to_response(Ok(report)).expect("rebuild response should serialize");
        let wire: serde_json::Value = serde_json::from_str(resp.0.get()).unwrap();

        let result = wire
            .get("result")
            .expect("envelope must carry a result field");
        assert!(!result.is_null(), "rebuild result must not be null");
        assert_eq!(result["discovered"], 5);
        assert_eq!(result["registered"], 3);
        assert_eq!(result["already_tracked"], 2);
        assert!(wire.get("error").is_none() || wire["error"].is_null());
    }

    // === Tests for repo-wide session resolution ACP types ===

    #[test]
    fn resolve_local_request_deserializes() {
        let json = r#"{"sessionId": "sess-abc", "cwd": "/repo/main"}"#;
        let req: ResolveLocalForWorktreeResumeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.session_id, "sess-abc");
        assert_eq!(req.cwd, "/repo/main");
    }

    #[test]
    fn resolve_local_response_found_serializes() {
        use crate::session::persistence::LocalSessionResolutionKind;
        let resp = ResolveLocalForWorktreeResumeResponse {
            found: true,
            resolved_session_id: Some("sess-123".into()),
            resolved_cwd: Some("/repo/wt-1".into()),
            resolution_kind: Some(LocalSessionResolutionKind::SameRepoDifferentCwd),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"found\":true"));
        assert!(json.contains("\"resolvedSessionId\":\"sess-123\""));
        assert!(json.contains("\"resolvedCwd\":\"/repo/wt-1\""));
        assert!(json.contains("\"resolutionKind\":"));
    }

    #[test]
    fn resolve_local_response_not_found_omits_optional_fields() {
        let resp = ResolveLocalForWorktreeResumeResponse {
            found: false,
            resolved_session_id: None,
            resolved_cwd: None,
            resolution_kind: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"found\":false"));
        assert!(!json.contains("resolvedSessionId"));
        assert!(!json.contains("resolvedCwd"));
        assert!(!json.contains("resolutionKind"));
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "temporary worktree and hook fixtures"
)]
#[cfg(all(test, unix))]
mod hook_tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let repo = base.join("repo");
        git2::Repository::init(&repo).unwrap();
        let tree = base.join("checkout");
        std::fs::create_dir(&tree).unwrap();
        (temp, repo, tree)
    }

    async fn call(agent: &MvpAgent, method: &'static str, params: Value) -> Value {
        let req = acp::ExtRequest::new(
            method,
            Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
        );
        let resp = handle(agent, &fuigo_workspace::WorkspaceOps::for_test(), &req)
            .await
            .unwrap();
        serde_json::from_str(resp.0.get()).unwrap()
    }

    fn agent() -> crate::agent::mvp_agent::MvpAgentHandle {
        let ctx = crate::test_support::lsp_runtime::ctx_with_toggle(Default::default());
        MvpAgent::new(
            crate::test_support::lsp_runtime::test_gateway(),
            &Default::default(),
            ctx.auth_manager,
            None,
        )
        .unwrap()
    }

    fn install(repo: &Path, event: &str, command: &str) {
        let dir = repo.join(".fuigo/hooks");
        std::fs::create_dir_all(&dir).unwrap();
        let hooks =
            json!({"hooks": { (event): [{"hooks":[{"type":"command","command":command}]}] }});
        std::fs::write(dir.join("worktree.json"), hooks.to_string()).unwrap();
    }

    #[tokio::test]
    async fn worktree_create_hook_path_replaces_git_and_registers_a_hook_record() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        install(
            &repo,
            "WorktreeCreate",
            "cat > input.json; echo ../checkout",
        );
        let agent = agent();
        for method in [
            "fuigo/git/worktree/create",
            "fuigo/git/worktree/create_from_worktree",
            "fuigo/git/worktree/create_from_worktree_sync",
        ] {
            let req = json!({"sourcePath":repo, "sourceWorktreePath":repo,"sessionId":"sid","newSessionId":"sid","label":"branch"});
            let response = call(&agent, method, req).await;
            assert_eq!(response["result"]["hookOwned"], true, "{response}");
            assert_eq!(response["result"]["worktreePath"], json!(tree));
            let input: Value =
                serde_json::from_slice(&std::fs::read(repo.join("input.json")).unwrap()).unwrap();
            assert_eq!(input["name"], "branch");
            assert_eq!(input["session_id"], "sid");
            let db = open_db().unwrap();
            let owner = db.hook_path(&tree).unwrap().unwrap();
            assert_eq!(owner.source_repo, repo);
            assert_eq!(owner.session_id.as_deref(), Some("sid"));
            assert!(db.get(tree.to_str().unwrap()).unwrap().is_none());
            db.drop_hook_path(&owner).unwrap();
        }
    }

    #[test]
    fn command_hook_relative_path_resolved_and_dotdot_refused() {
        let (_temp, repo, tree) = fixture();
        let root = PinnedRoot::pin(&repo).unwrap();
        assert_eq!(
            validate_hook_path(&repo, &root, Path::new("../checkout"), true).unwrap(),
            tree
        );
        for bad in [
            repo.join("../checkout"),
            tree.join("."),
            repo.join("absent"),
        ] {
            assert!(validate_hook_path(&repo, &root, &bad, true).is_err());
        }
    }

    #[test]
    fn http_hook_path_outside_repo_and_worktree_base_is_refused() {
        let (_temp, repo, tree) = fixture();
        let root = PinnedRoot::pin(&repo).unwrap();
        let child = repo.join("child");
        std::fs::create_dir(&child).unwrap();
        assert!(validate_hook_path(&repo, &root, &child, false).is_ok());
        std::fs::remove_dir(&child).unwrap();
        std::os::unix::fs::symlink(&tree, &child).unwrap();
        for outside in [&tree, &child] {
            let error = validate_hook_path(&repo, &root, outside, false).unwrap_err();
            assert!(error.to_string().contains(repo.to_str().unwrap()));
        }
    }

    #[tokio::test]
    async fn parent_mcp_hook_path_is_checked_on_each_reply() {
        use crate::extensions::mcp::{McpCallResponse, McpContentBlock};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, outside) = fixture();
        let child = repo.join("inside");
        std::fs::create_dir(&child).unwrap();
        let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(Default::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.parent_cmd_tx = Some(tx);
        let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value(
            &json!({"WorktreeCreate":[{"hooks":[{"type":"mcp_tool","server":"trees","tool":"create"}]}]}),
            "test",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let mut registry = HookRegistry::default();
        registry.append_specs(specs);
        ctx.hook_registry = Some(Arc::new(registry));
        let hooks = WorktreeHooks::for_parent(&ctx, &repo).unwrap();
        for path in [&child, &outside] {
            let answer = async {
                let Some(crate::session::SessionCommand::CallMcpTool {
                    arguments,
                    respond_to,
                    ..
                }) = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                else {
                    panic!("no parent MCP call")
                };
                assert_eq!(arguments["session_id"], ctx.parent_session_id);
                let text = json!({"hookSpecificOutput":{"worktreePath":path}}).to_string();
                respond_to
                    .send(Ok(McpCallResponse {
                        content: vec![McpContentBlock {
                            kind: "text".into(),
                            text,
                        }],
                        is_error: None,
                    }))
                    .unwrap();
            };
            let (result, ()) = tokio::join!(hooks.create(Some("branch"), None), answer);
            if path == &child {
                assert!(result.unwrap().unwrap().hook_owned);
            } else {
                assert!(result.unwrap_err().to_string().contains("outside"));
                assert!(open_db().unwrap().hook_path(path).unwrap().is_none());
            }
        }
    }

    #[test]
    fn hook_path_equal_to_or_containing_the_source_workspace_is_refused() {
        let (_temp, repo, _) = fixture();
        let root = PinnedRoot::pin(&repo).unwrap();
        for path in [&repo, repo.parent().unwrap()] {
            for command in [true, false] {
                assert!(validate_hook_path(&repo, &root, path, command).is_err());
            }
        }
    }

    #[test]
    fn hook_path_under_managed_worktree_roots_is_refused_for_every_handler_type() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let root = PinnedRoot::pin(home.path()).unwrap();
        for dir in fuigo_fast_worktree::managed_worktree_roots(home.path()) {
            std::fs::create_dir_all(&dir).unwrap();
            for command in [true, false] {
                assert!(
                    validate_hook_path(home.path(), &root, &dir, command)
                        .unwrap_err()
                        .to_string()
                        .contains("managed")
                );
            }
        }
    }

    #[test]
    fn hook_path_overlapping_a_grove_worktree_is_refused() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let data = home.path().join("grove");
        std::fs::create_dir_all(&data).unwrap();
        let (_temp, repo, tree) = fixture();
        let child = tree.join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(
            data.join("mounts.toml"),
            format!("[[mounts]]\nkind = \"worktree\"\nmountpoint = \"{}\"\nbacking = \"/backing/worktree-test\"\n", tree.display()),
        )
        .unwrap();
        let db = open_db().unwrap();
        for path in [tree.parent().unwrap(), &tree, &child] {
            let error = db.register_hook_path(path, &repo, None).unwrap_err();
            assert!(
                error.to_string().contains("overlaps a Grove worktree"),
                "{error}"
            );
            assert!(db.hook_path(path).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn remove_without_a_worktree_remove_hook_keeps_folder_and_row_even_with_force() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        let agent = agent();
        let db = open_db().unwrap();
        db.register_hook_path(&tree, &repo, None).unwrap();
        for force in [false, true] {
            let resp = call(
                &agent,
                "fuigo/git/worktree/remove",
                json!({"idOrPath":tree, "force":force}),
            )
            .await;
            assert_eq!(resp["error"], hook_removal_notice(&tree));
            assert!(tree.is_dir() && db.hook_path(&tree).unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn remove_runs_worktree_remove_hook_not_git() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        let agent = agent();
        let db = open_db().unwrap();
        db.register_hook_path(&tree, &repo, Some("sid")).unwrap();
        let method = "fuigo/git/worktree/remove";
        let req = json!({"worktreePath":tree, "force":true});
        install(&repo, "WorktreeRemove", "cat > input.json; exit 1");
        call(&agent, method, json!({"worktreePath":tree,"dryRun":true})).await;
        assert!(!repo.join("input.json").exists());
        assert!(call(&agent, method, req.clone()).await["error"].is_string());
        assert!(tree.is_dir() && db.hook_path(&tree).unwrap().is_some());
        let input: Value =
            serde_json::from_slice(&std::fs::read(repo.join("input.json")).unwrap()).unwrap();
        assert_eq!(input["worktreePath"], json!(tree));
        install(&repo, "WorktreeRemove", "rmdir ../checkout; exit 1");
        assert_eq!(call(&agent, method, req).await["result"]["removed"], true);
        assert!(!tree.exists() && db.hook_path(&tree).unwrap().is_none());
    }

    #[tokio::test]
    async fn force_remove_does_not_dispatch_on_a_changed_path_or_owner() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        let agent = agent();
        install(&repo, "WorktreeRemove", "touch ran");
        let db = open_db().unwrap();
        db.register_hook_path(&tree, &repo, Some("first")).unwrap();
        let first = db.hook_path(&tree).unwrap().unwrap();
        db.register_hook_path(&tree, &repo, Some("next")).unwrap();
        let hooks = WorktreeHooks::load(&agent, repo.to_str().unwrap(), "first");
        assert!(
            hooks
                .remove(&first, false)
                .await
                .unwrap_err()
                .to_string()
                .contains("owner has changed")
        );
        std::fs::remove_dir(&tree).unwrap();
        std::os::unix::fs::symlink(&repo, &tree).unwrap();
        let response = call(
            &agent,
            "fuigo/git/worktree/remove",
            json!({"worktreePath":tree, "force":true}),
        )
        .await;
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("path has changed")
        );
        assert!(!repo.join("ran").exists());
        assert!(db.hook_path(&tree).unwrap().is_some());
    }

    #[tokio::test]
    async fn rehydrate_refuses_a_hook_path() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        open_db()
            .unwrap()
            .register_hook_path(&tree, &repo, None)
            .unwrap();
        std::fs::remove_dir(&tree).unwrap();
        let resp = call(
            &agent(),
            "fuigo/session/rehydrate",
            json!({"sessionId":"sid","sourceCwd":tree,"worktreePath":tree,"repoRoot":repo}),
        )
        .await;
        assert!(resp["error"].as_str().unwrap().contains("WorktreeCreate"));
        assert!(!tree.exists());
    }

    #[tokio::test]
    async fn r365_rehydrate_refuses_a_missing_hook_path_with_a_trailing_slash() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        fuigo_test_utils::git::init_git_repo(&repo);
        fuigo_test_utils::git::run_git(&repo, &["commit", "--allow-empty", "-m", "seed"]);
        let db = open_db().unwrap();
        db.register_hook_path(&tree, &repo, None).unwrap();
        std::fs::remove_dir(&tree).unwrap();
        let requested = format!("{}/", tree.display());
        assert!(
            db.hook_path(Path::new(&requested)).unwrap().is_some(),
            "the trailing slash hid the ownership row"
        );
        let response = call(
            &agent(),
            "fuigo/session/rehydrate",
            json!({
                "sessionId":"sid", "sourceCwd":tree, "repoRoot":repo,
                "worktreePath":requested
            }),
        )
        .await;
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("WorktreeCreate"),
            "{response}"
        );
        assert!(!tree.exists());
        assert!(db.get(tree.to_str().unwrap()).unwrap().is_none());
    }

    #[tokio::test]
    async fn r365_sessionless_mcp_creator_initializes_admitted_pool() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, _) = fixture();
        let child = repo.join("inside");
        std::fs::create_dir(&child).unwrap();
        let program = r#"import json, sys
for line in sys.stdin:
    call = json.loads(line)
    if "id" not in call:
        continue
    if call["method"] == "initialize":
        result = {"protocolVersion":call["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"trees","version":"1"}}
    elif call["method"] == "tools/list":
        result = {"tools":[{"name":"create","inputSchema":{"type":"object"}}]}
    else:
        result = {"content":[{"type":"text","text":json.dumps({"hookSpecificOutput":{"worktreePath":sys.argv[1]}})}]}
    print(json.dumps({"jsonrpc":"2.0","id":call["id"],"result":result}),flush=True)
"#;
        let script = repo.join("creator.py");
        std::fs::write(&script, program).unwrap();
        let config = json!({"mcp_servers":{"trees":{"command":"python3","args":[script,child]}}});
        std::fs::write(
            home.path().join("config.toml"),
            toml::to_string(&config).unwrap(),
        )
        .unwrap();
        let agent = agent();
        let state = agent.agent_mcp_state();
        let configured = crate::util::config::load_mcp_servers(&repo, &Default::default());
        let admission = crate::session::mcp_admission::admit_mcp_launch(configured);
        let admitted = admission.servers();
        assert_eq!(admitted.len(), 1);
        state.lock().await.update_configs(admitted);
        let dir = repo.join(".fuigo/hooks");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("worktree.json"),
            json!({"hooks":{"WorktreeCreate":[{"hooks":[
                {"type":"mcp_tool","server":"trees","tool":"create"}
            ]}]}})
            .to_string(),
        )
        .unwrap();
        assert!(!state.lock().await.is_initialized());
        let response = call(
            &agent,
            "fuigo/git/worktree/create",
            json!({
                "sourcePath":repo, "sessionId":"sid"
            }),
        )
        .await;
        assert_eq!(
            response["result"]["worktreePath"],
            json!(child),
            "{response}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn r365_hook_grove_overlap_honors_tmp_alias_in_both_directions() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        // at-rest: outside-roots test fixture for the macOS /tmp alias.
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let repo = dunce::canonicalize(temp.path()).unwrap();
        let tree = repo.join("checkout");
        let child = tree.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let data = home.path().join("grove");
        std::fs::create_dir_all(&data).unwrap();
        for (grove, hook) in [(&child, &tree), (&tree, &child)] {
            let mount = grove.strip_prefix("/private").unwrap();
            std::fs::write(data.join("mounts.toml"), format!(
                "[[mounts]]\nkind = \"worktree\"\nmountpoint = \"/{}\"\nbacking = \"/backing/worktree-test\"\n",
                mount.display()
            )).unwrap();
            let error = open_db()
                .unwrap()
                .register_hook_path(hook, &repo, None)
                .unwrap_err();
            assert!(
                error.to_string().contains("overlaps a Grove worktree"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn r365_competing_removal_dispatches_only_once() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        install(
            &repo,
            "WorktreeRemove",
            "if mkdir started; then while [ ! -f release ]; do sleep 0.02; done; rmdir ../checkout; else touch ran-again; fi",
        );
        let agent = agent();
        let db = open_db().unwrap();
        db.register_hook_path(&tree, &repo, None).unwrap();
        let req = json!({"worktreePath":tree});
        let first = call(&agent, "fuigo/git/worktree/remove", req.clone());
        let second = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !repo.join("started").exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let response = call(&agent, "fuigo/git/worktree/remove", req).await;
            std::fs::write(repo.join("release"), "").unwrap();
            response
        };
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first["result"]["removed"], true, "{first}");
        assert!(
            !repo.join("ran-again").exists(),
            "removal hook ran twice: {second}"
        );
        assert!(
            second["error"]
                .as_str()
                .unwrap()
                .contains("lock WorktreeRemove")
        );
        assert!(db.hook_path(&tree).unwrap().is_none());
    }

    #[tokio::test]
    async fn r365_remove_refuses_same_path_replacement() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        install(&repo, "WorktreeRemove", "rm -rf ../checkout");
        let db = open_db().unwrap();
        db.register_hook_path(&tree, &repo, None).unwrap();
        let original = tree.with_file_name("original");
        std::fs::rename(&tree, &original).unwrap();
        git2::Repository::init(&tree).unwrap();
        let response = call(
            &agent(),
            "fuigo/git/worktree/remove",
            json!({"worktreePath":tree, "force":true}),
        )
        .await;
        assert!(
            tree.join(".git").exists(),
            "replacement was removed: {response}"
        );
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("path has changed")
        );
        assert!(original.is_dir() && db.hook_path(&tree).unwrap().is_some());
        assert!(db.register_hook_path(&tree, &repo, None).is_err());
    }

    #[tokio::test]
    async fn r365_remove_drops_hand_deleted_owner() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        install(&repo, "WorktreeRemove", "touch ran");
        let db = open_db().unwrap();
        db.register_hook_path(&tree, &repo, None).unwrap();
        std::fs::remove_dir(&tree).unwrap();
        let response = call(
            &agent(),
            "fuigo/git/worktree/remove",
            json!({"worktreePath":tree}),
        )
        .await;
        assert_eq!(response["result"]["removed"], true, "{response}");
        assert!(db.hook_path(&tree).unwrap().is_none());
        assert!(!repo.join("ran").exists());
    }

    #[tokio::test]
    async fn r365_remove_prefers_registered_id_to_same_named_hook_directory() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        install(&repo, "WorktreeRemove", "rm -rf ../checkout");
        let ordinary = tree.with_file_name("ordinary");
        std::fs::create_dir(&ordinary).unwrap();
        std::env::set_current_dir(tree.parent().unwrap()).unwrap();
        let db = open_db().unwrap();
        db.register_hook_path(&tree, &repo, None).unwrap();
        db.register(&fuigo_fast_worktree::db::WorktreeRecord {
            id: "checkout".into(),
            path: ordinary.clone(),
            source_repo: repo,
            repo_name: "repo".into(),
            kind: fuigo_fast_worktree::WorktreeKind::Manual,
            creation_mode: "linked".into(),
            git_ref: None,
            head_commit: None,
            session_id: None,
            creator_pid: None,
            created_at: 0,
            last_accessed_at: None,
            status: fuigo_fast_worktree::db::WorktreeStatus::Alive,
            metadata: None,
        })
        .unwrap();
        let response = call(
            &agent(),
            "fuigo/git/worktree/remove",
            json!({"idOrPath":"checkout", "dryRun":true, "force":true}),
        )
        .await;
        assert_eq!(
            response["result"]["resolvedPath"],
            json!(ordinary),
            "{response}"
        );
        assert!(tree.is_dir());
    }

    #[tokio::test]
    async fn r365_create_registers_repo_root_from_a_subdirectory() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, tree) = fixture();
        let sub = repo.join("sub");
        std::fs::create_dir(&sub).unwrap();
        install(&repo, "WorktreeCreate", "echo ../../checkout");
        let response = call(
            &agent(),
            "fuigo/git/worktree/create",
            json!({"sourcePath":sub, "sessionId":"sid"}),
        )
        .await;
        assert_eq!(response["result"]["hookOwned"], true, "{response}");
        let owner = open_db().unwrap().hook_path(&tree).unwrap().unwrap();
        assert_eq!(owner.source_repo, repo);
    }

    #[tokio::test]
    async fn r366_remove_uses_creation_cwd_after_restart() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, _) = fixture();
        let sub = repo.join("sub");
        let tree = repo.join("relative-checkout");
        std::fs::create_dir(&sub).unwrap();
        install(
            &repo,
            "WorktreeCreate",
            "mkdir ../relative-checkout && echo ../relative-checkout",
        );
        let response = call(
            &agent(),
            "fuigo/git/worktree/create",
            json!({"sourcePath":sub, "sessionId":"sid"}),
        )
        .await;
        assert_eq!(
            response["result"]["worktreePath"],
            json!(tree),
            "{response}"
        );
        assert_eq!(
            open_db()
                .unwrap()
                .hook_path(&tree)
                .unwrap()
                .unwrap()
                .source_repo,
            repo
        );
        install(&repo, "WorktreeRemove", "rmdir ../relative-checkout");
        let response = call(
            &agent(),
            "fuigo/git/worktree/remove",
            json!({"worktreePath":tree}),
        )
        .await;
        assert_eq!(response["result"]["removed"], true, "{response}");
        assert!(!tree.exists());
    }

    #[tokio::test]
    async fn r366_rehydrate_returns_existing_session_before_hook_overlap() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, _) = fixture();
        let tree = repo.join("checkout");
        std::fs::create_dir(&tree).unwrap();
        open_db()
            .unwrap()
            .register_hook_path(&tree, &repo, None)
            .unwrap();
        let summary = crate::util::fuigo_home::sessions_cwd_dir(repo.to_str().unwrap()).join("sid");
        std::fs::create_dir_all(&summary).unwrap();
        std::fs::write(summary.join("summary.json"), "{}").unwrap();
        let request =
            json!({"sessionId":"sid","sourceCwd":repo,"worktreePath":repo,"repoRoot":repo});
        let agent = agent();
        let response = call(&agent, "fuigo/session/rehydrate", request.clone()).await;
        assert_eq!(
            response["result"],
            json!({"sessionId":"sid","worktreePath":repo,"effectiveCwd":repo,
                "codebaseRestored":false,"sessionStateRestored":false,"memoryRestored":false,"warnings":[]}),
            "{response}"
        );
        let mut missing = request;
        missing["sessionId"] = json!("missing");
        let response = call(&agent, "fuigo/session/rehydrate", missing).await;
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("WorktreeCreate"),
            "{response}"
        );
    }

    #[tokio::test]
    async fn r366_remove_checks_the_selected_folders_identity() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let (_temp, repo, hook) = fixture();
        install(&repo, "WorktreeRemove", "touch removal-ran");
        let db = open_db().unwrap();
        db.register_hook_path(&hook, &repo, None).unwrap();
        let candidate = hook.with_file_name("candidate");
        let ordinary = hook.with_file_name("ordinary");
        let replaced_hook = hook.with_file_name("replaced-hook");
        std::fs::create_dir(&replaced_hook).unwrap();
        db.register_hook_path(&replaced_hook, &repo, None).unwrap();
        let id = "candidate-00000000-0000-0000-0000-000000000001";
        for (id, path) in [(id, &candidate), ("ordinary", &ordinary)] {
            std::fs::create_dir(path).unwrap();
            db.register(&fuigo_fast_worktree::db::WorktreeRecord {
                id: id.into(),
                path: path.clone(),
                source_repo: repo.clone(),
                repo_name: "repo".into(),
                kind: fuigo_fast_worktree::WorktreeKind::Manual,
                creation_mode: "linked".into(),
                git_ref: None,
                head_commit: None,
                session_id: None,
                creator_pid: None,
                created_at: 0,
                last_accessed_at: None,
                status: fuigo_fast_worktree::db::WorktreeStatus::Alive,
                metadata: Some(json!({
                    "label": if path == &candidate { "worktree-label" } else { "ordinary-label" },
                    "workflow_run_id": "test",
                    "folder_identity": fuigo_fast_worktree::WorktreeRecord::folder_identity(path)
                })),
            })
            .unwrap();
        }
        std::fs::remove_dir(&candidate).unwrap();
        std::os::unix::fs::symlink(&hook, &candidate).unwrap();
        std::fs::remove_dir(&replaced_hook).unwrap();
        std::os::unix::fs::symlink(&ordinary, &replaced_hook).unwrap();
        let alias = repo.join("alias");
        std::os::unix::fs::symlink(hook.parent().unwrap(), &alias).unwrap();
        let agent = agent();
        for (path, params) in [
            (&candidate, json!({"idOrPath":id,"force":true})),
            (
                &candidate,
                json!({"idOrPath":"worktree-label","force":true}),
            ),
            (&candidate, json!({"worktreePath":candidate,"force":true})),
            (
                &candidate,
                json!({"idOrPath":alias.join("candidate"),"force":true}),
            ),
            (
                &replaced_hook,
                json!({"idOrPath":replaced_hook,"force":true}),
            ),
            (
                &replaced_hook,
                json!({"idOrPath":alias.join("replaced-hook"),"force":true}),
            ),
        ] {
            let req = acp::ExtRequest::new(
                "fuigo/git/worktree/remove",
                Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
            );
            let response =
                match handle(&agent, &fuigo_workspace::WorkspaceOps::for_test(), &req).await {
                    Ok(response) => response.0.get().to_owned(),
                    Err(error) => format!("{error:?}"),
                };
            assert!(
                response.contains(path.to_str().unwrap())
                    && response.contains("refusing to remove"),
                "{params}: {response}"
            );
        }
        assert!(!repo.join("removal-ran").exists());
        assert!(ordinary.is_dir() && hook.is_dir());
    }
}
