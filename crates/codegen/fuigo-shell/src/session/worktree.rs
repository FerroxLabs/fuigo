//! Core worktree lifecycle logic lives in [`fuigo_workspace::worktree`].
//! This module re-exports everything from there and adds session-aware functions.
//! Those functions depend on shell-specific infrastructure (persistence, auth, registry client, storage client, session restore).
use crate::extensions::worktree::WorktreeHooks;
use crate::session::worktree_cleanup::cleanup_worktree_on_failure;
use crate::util::config::WorktreeType as ShellWorktreeType;
use anyhow::{Context, Result};
use fuigo_workspace::session::git::find_git_root_from_path;
pub use fuigo_workspace::worktree::*;
use std::path::Path;
const WORKTREE_LOG: &str = "fuigo_worktree";
tokio::task_local! {
    /// The agent's runtime, for work on the subagent runtime: every thread of that one has the sandbox's limits.
    pub(crate) static AGENT_RUNTIME: tokio::runtime::Handle;
}
/// Run `work`, which opens the worktree registry, on the agent's blocking pool: under a strict profile the threads that
/// run the agent and its subagents may not write the registry.
pub(crate) async fn on_agent_pool<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let agent = AGENT_RUNTIME
        .try_with(Clone::clone)
        .unwrap_or_else(|_| tokio::runtime::Handle::current());
    agent
        .spawn_blocking(work)
        .await
        .context("the worktree registry task failed")?
}
/// Whether `root` is still the folder its WorktreeCreate hook made.
async fn is_original_hook_folder(root: &Path) -> Result<bool> {
    let root = root.to_path_buf();
    on_agent_pool(move || {
        Ok(open_db()?
            .hook_path(&root)?
            .is_some_and(|owner| owner.is_original_folder()))
    })
    .await
}
impl From<ShellWorktreeType> for WorktreeType {
    fn from(t: ShellWorktreeType) -> Self {
        match t {
            ShellWorktreeType::Linked => WorktreeType::Linked,
            ShellWorktreeType::Standalone => WorktreeType::Standalone,
            ShellWorktreeType::Git => WorktreeType::Git,
        }
    }
}
impl From<WorktreeType> for ShellWorktreeType {
    fn from(t: WorktreeType) -> Self {
        match t {
            WorktreeType::Linked => ShellWorktreeType::Linked,
            WorktreeType::Standalone => ShellWorktreeType::Standalone,
            WorktreeType::Git => ShellWorktreeType::Git,
        }
    }
}
/// Create a worktree for the resume-session flow, detecting jj vs git automatically.
///
/// When `git_ref` is set, forces a clean checkout of that ref (same as the manual `create_from_worktree_sync` path used by `fuigo -w --ref`).
#[tracing::instrument(skip_all)]
async fn create_worktree_for_resume(
    hooks: &WorktreeHooks,
    source_cwd: &str,
    copy_mode: WorktreeCopyMode,
    worktree_type: ShellWorktreeType,
    git_ref: Option<String>,
    grove_worktree: bool,
) -> Result<CreateWorktreeFromWorktreeResponse> {
    if let Some(created) = hooks.create(None, git_ref.as_deref()).await? {
        return Ok(created);
    }
    let copy_mode = if git_ref.is_some() {
        WorktreeCopyMode::Clean
    } else {
        copy_mode
    };
    let wt_req = CreateWorktreeFromWorktreeRequest {
        source_worktree_path: source_cwd.to_owned(),
        new_session_id: uuid::Uuid::now_v7().to_string(),
        copy_mode,
        git_ref,
        worktree_type: Some(WorktreeType::from(worktree_type)),
        label: None,
        grove_worktree: Some(grove_worktree),
        cancellation_token: None,
        resolved_dest_path: None,
    };
    let source: &Path = &fuigo_paths::path_from_key(source_cwd);
    if find_git_root_from_path(source)
        .ok()
        .is_some_and(|root| fuigo_workspace::session::git::detect_vcs_kind(&root).is_jj())
    {
        create_jj_workspace(&wt_req).await
    } else {
        create_worktree_from_worktree_sync(&wt_req).await
    }
}
/// Check out a persisted HEAD commit in a worktree, with fetch fallback.
///
/// Always stashes any dirty state before invoking `git checkout`, so the caller can show the stash ref to the user.
/// (Under `copy_mode: dirty` the worktree may carry copies of the source's uncommitted changes.)
pub(crate) async fn checkout_persisted_head_in_worktree(
    worktree_path: &str,
    head_commit: Option<&str>,
    session_id: &str,
) -> fuigo_workspace::session::git::CheckoutSessionOutcome {
    let sha = match head_commit {
        Some(s) if !s.is_empty() => s,
        _ => return fuigo_workspace::session::git::CheckoutSessionOutcome::default(),
    };
    let path = Path::new(worktree_path);
    let git_root =
        fuigo_workspace::session::git::git_cli(path, &["rev-parse", "--show-toplevel"]).await;
    if git_root
        .ok()
        .and_then(|root| dunce::canonicalize(root).ok())
        .zip(dunce::canonicalize(path).ok())
        .is_none_or(|(root, dest)| root != dest)
    {
        tracing::warn!(%worktree_path, "refusing to restore HEAD outside a Git working tree root");
        return fuigo_workspace::session::git::CheckoutSessionOutcome::default();
    }
    fuigo_workspace::session::git::checkout_session_commit(
        Path::new(worktree_path),
        sha,
        true,
        session_id,
    )
    .await
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorktreeRestoreDecision {
    pub code_restored: bool,
    pub restore_summary: Option<String>,
    pub restore_degree: Option<fuigo_workspace::session::git::RestoreDegree>,
}
/// Thin wire-format adapter over the shared [`fuigo_workspace::session::git::build_restore_decision`] helper.
pub(crate) fn build_worktree_restore_outcome(
    head_commit: Option<&str>,
    outcome: &fuigo_workspace::session::git::CheckoutSessionOutcome,
    kind: fuigo_workspace::session::git::RestoreKind,
) -> WorktreeRestoreDecision {
    let d = fuigo_workspace::session::git::build_restore_decision(head_commit, outcome, kind);
    WorktreeRestoreDecision {
        code_restored: d.restored,
        restore_summary: d.summary,
        restore_degree: d.degree,
    }
}
use crate::session::persistence::{ResolvedLocalSession, resolve_local_session_for_repo};
/// Resolve a session across all worktree roots belonging to the same repo as `current_cwd`.
pub(crate) fn resolve_session_repo_wide(
    session_id: &str,
    current_cwd: &std::path::Path,
) -> Result<Option<ResolvedLocalSession>> {
    let candidates = candidate_worktree_cwds_for_same_repo(current_cwd)?;
    let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    Ok(resolve_local_session_for_repo(session_id, &refs))
}
pub(crate) fn remote_worktree_restores_codebase(
    restore_code: Option<bool>,
    restore_code_default: bool,
) -> bool {
    restore_code.unwrap_or(restore_code_default)
}
/// The shell composes client ops (session persistence, auth, registry) with server ops (worktree creation, git, fetch and extract).
/// Server ops are dispatched through `WorkspaceOps`.
pub(crate) async fn resume_session_in_worktree(
    req: &ResumeSessionInWorktreeRequest,
    hooks: &WorktreeHooks,
    ops: &fuigo_workspace::WorkspaceOps,
    worktree_type_default: ShellWorktreeType,
    restore_code_default: bool,
    registry_client: Option<&crate::agent::session_registry_client::SessionRegistryClient>,
    auth_manager: Option<std::sync::Arc<crate::auth::AuthManager>>,
    agent_id: &str,
    grove_worktree: bool,
) -> Result<ResumeSessionInWorktreeResponse> {
    tracing::info!(
        target: WORKTREE_LOG,
        session_id = %req.session_id,
        restore_code = ?req.restore_code,
        restore_code_default,
        effective_restore_code = req.restore_code.unwrap_or(restore_code_default),
        "RESTORE_CODE_DEBUG: resume_session_in_worktree entry"
    );
    let cwd_path: &Path = &fuigo_paths::path_from_key(&req.source_cwd);
    let local_resolution = if crate::session::persistence::is_pinned_local_resume(req.meta.as_ref())
    {
        crate::session::persistence::check_pinned_local_resume(&req.session_id, &req.source_cwd)?;
        Ok(Some(ResolvedLocalSession {
            session_id: req.session_id.clone(),
            cwd: req.source_cwd.clone(),
            resolution_kind: crate::session::persistence::LocalSessionResolutionKind::ExactCwd,
        }))
    } else {
        resolve_session_repo_wide(&req.session_id, cwd_path)
    };
    if let Ok(Some(resolved)) = local_resolution {
        tracing::info!(
            target: WORKTREE_LOG,
            session_id = %req.session_id,
            resolved_cwd = %resolved.cwd,
            kind = ?resolved.resolution_kind,
            "RESUME_LOCAL_RESOLVED: session found via repo-wide lookup"
        );
        return resume_local_session_in_worktree(
            req,
            hooks,
            ops,
            &resolved.session_id,
            &resolved.cwd,
            worktree_type_default,
            restore_code_default,
            registry_client,
            auth_manager,
            agent_id,
            grove_worktree,
        )
        .await;
    }
    // The remote restore copies the whole session; refuse rather than silently fork everything
    if req.target_prompt_index.is_some() {
        anyhow::bail!("`--at` isn't supported for remote sessions yet");
    }
    let client = registry_client.ok_or_else(|| {
        anyhow::anyhow!(
            "Session {} not found locally and session registry is not available \
             (auth may be missing or registry is disabled)",
            req.session_id,
        )
    })?;
    let record = client
        .get_session(&req.session_id)
        .await
        .context("fetching session record for remote restore")?;
    let turn = crate::session::restore::resolve_restore_turn(&record, None);
    tracing::info!(
        session_id = %req.session_id,
        "Restoring remote session: creating worktree after registry lookup"
    );
    let worktree_type = req
        .worktree_type
        .map(ShellWorktreeType::from)
        .unwrap_or(worktree_type_default);
    let wt_resp = create_worktree_for_resume(
        hooks,
        &req.source_cwd,
        req.copy_mode,
        worktree_type,
        req.git_ref.clone(),
        grove_worktree,
    )
    .await?;
    let hook_owned = wt_resp.hook_owned;
    let dest = wt_resp.worktree_path.clone();
    let source_cwd = req.source_cwd.clone();
    match restore_remote_session_into_worktree(
        req,
        ops,
        client,
        restore_code_default,
        turn,
        wt_resp,
    )
    .await
    {
        Ok(resp) => Ok(resp),
        Err(e) => {
            cleanup_worktree_on_failure(&source_cwd, &dest, hook_owned).await;
            Err(e)
        }
    }
}
async fn restore_remote_session_into_worktree(
    req: &ResumeSessionInWorktreeRequest,
    #[allow(unused_variables)] ops: &fuigo_workspace::WorkspaceOps,
    client: &crate::agent::session_registry_client::SessionRegistryClient,
    restore_code_default: bool,
    turn: i32,
    wt_resp: CreateWorktreeFromWorktreeResponse,
) -> Result<ResumeSessionInWorktreeResponse> {
    let restore_code = remote_worktree_restores_codebase(req.restore_code, restore_code_default);
    let memory_dl_future = crate::session::restore::download_to_tempfile(
        client,
        &req.session_id,
        "memory.tar.gz",
        turn,
    );
    let effective_cwd = resume_worktree_cwd(&wt_resp, &req.source_cwd).await?;
    let state_dl_future = async {
        Err(anyhow::anyhow!(
            "session-state archive restore unavailable in this build"
        ))
    };
    let (memory_dl, state_dl) = {
        let _ = restore_code;
        tokio::join!(memory_dl_future, state_dl_future)
    };
    let codebase_ok = false;
    let _memory_result =
        crate::session::restore::apply_memory_download(memory_dl, &wt_resp.worktree_path).await;
    let (session_state_result, local_session_id) =
        crate::session::restore::apply_session_state_download(
            state_dl,
            &req.session_id,
            &wt_resp.worktree_path,
        )
        .await;
    if session_state_result.is_skipped() {
        anyhow::bail!(
            "Session {} session-state archive was unavailable -- \
             conversation history cannot be recovered. Retry in a few moments.",
            req.session_id,
        );
    }

    let wt_copy_warnings = wt_resp
        .copied_changes
        .as_ref()
        .map(|c| c.warnings.clone())
        .unwrap_or_default();
    let restore_summary = None;
    let restore_degree = if codebase_ok {
        Some(fuigo_workspace::session::git::RestoreDegree::Full)
    } else {
        None
    };
    Ok(ResumeSessionInWorktreeResponse {
        hook_owned: wt_resp.hook_owned,
        session_id: local_session_id,
        worktree_path: wt_resp.worktree_path,
        effective_cwd,
        remote_restored: true,
        parent_session_id: req.session_id.clone(),
        chat_messages_copied: session_state_result.files_copied as usize,
        updates_copied: if session_state_result.updates_restored {
            1
        } else {
            0
        },
        code_restored: codebase_ok,
        restore_summary,
        restore_degree,
        copy_warnings: wt_copy_warnings,
        meta: None,
    })
}
/// Local-session resume: create worktree from source, fork session into it.
async fn resume_local_session_in_worktree(
    req: &ResumeSessionInWorktreeRequest,
    hooks: &WorktreeHooks,
    #[allow(unused_variables)] ops: &fuigo_workspace::WorkspaceOps,
    resolved_session_id: &str,
    resolved_source_cwd: &str,
    worktree_type_default: ShellWorktreeType,
    restore_code_default: bool,
    registry_client: Option<&crate::agent::session_registry_client::SessionRegistryClient>,
    auth_manager: Option<std::sync::Arc<crate::auth::AuthManager>>,
    agent_id: &str,
    grove_worktree: bool,
) -> Result<ResumeSessionInWorktreeResponse> {
    use crate::session::fork::{ForkSessionRequest, fork_session};
    let worktree_type = req
        .worktree_type
        .map(ShellWorktreeType::from)
        .unwrap_or(worktree_type_default);
    use crate::session::persistence::{Activation, check_activation};
    let info = crate::session::info::Info {
        id: agent_client_protocol::SessionId::new(resolved_session_id.to_owned()),
        cwd: resolved_source_cwd.to_owned(),
    };
    let summary = crate::session::storage::JsonlStorageAdapter::new().read_summary_sync(&info)?;
    check_activation(summary.workflow_child.as_ref(), Activation::Fork)?;
    let wt_resp = create_worktree_for_resume(
        hooks,
        resolved_source_cwd,
        req.copy_mode,
        worktree_type,
        req.git_ref.clone(),
        grove_worktree,
    )
    .await?;
    tracing::info!(
        target: WORKTREE_LOG,
        restore_code = ?req.restore_code,
        restore_code_default,
        effective = req.restore_code.unwrap_or(restore_code_default),
        git_ref = req.git_ref.as_deref(),
        resolved_session_id,
        worktree_path = %wt_resp.worktree_path,
        "RESTORE_CODE_DEBUG: resume_local_session_in_worktree, about to check restore_code"
    );
    let mut decision = WorktreeRestoreDecision {
        code_restored: false,
        restore_summary: None,
        restore_degree: None,
    };
    if req.restore_code.unwrap_or(restore_code_default) {
        let is_jj = find_git_root_from_path(&fuigo_paths::path_from_key(resolved_source_cwd))
            .ok()
            .is_some_and(|root| fuigo_workspace::session::git::detect_vcs_kind(&root).is_jj());
        if !is_jj {
            if fuigo_workspace::session::git::should_warn_registry_disabled(
                is_jj,
                registry_client.is_some(),
            ) {
                fuigo_workspace::session::git::warn_registry_disabled_restore(resolved_session_id);
            }
            let head_commit = summary.head_commit;
            tracing::info!(
                target: WORKTREE_LOG,
                head_commit = ?head_commit,
                summary_path = %crate::session::persistence::session_dir(&info).join("summary.json").display(),
                "RESTORE_CODE_DEBUG: loaded head_commit from summary"
            );
            if wt_resp.hook_owned {
                anyhow::ensure!(
                    is_original_hook_folder(Path::new(&wt_resp.worktree_path)).await?,
                    "WorktreeCreate folder missing or changed"
                );
            }
            let outcome = checkout_persisted_head_in_worktree(
                &wt_resp.worktree_path,
                head_commit.as_deref(),
                resolved_session_id,
            )
            .await;
            use fuigo_workspace::session::git::RestoreKind;
            let kind = if !outcome.checked_out {
                RestoreKind::CheckoutFailed
            } else {
                match registry_client {
                    None => RestoreKind::RegistryOff,
                    Some(client) => {
                        let _ = (client, ops);
                        RestoreKind::RegistryOff
                    }
                }
            };
            decision = build_worktree_restore_outcome(head_commit.as_deref(), &outcome, kind);
        }
    }
    let WorktreeRestoreDecision {
        code_restored,
        restore_summary,
        restore_degree,
    } = decision;

    let wt_copy_warnings = wt_resp
        .copied_changes
        .as_ref()
        .map(|c| c.warnings.clone())
        .unwrap_or_default();
    let effective_cwd = resume_worktree_cwd(&wt_resp, resolved_source_cwd).await?;
    let fork_req = ForkSessionRequest {
        source_session_id: resolved_session_id.to_owned(),
        source_cwd: resolved_source_cwd.to_owned(),
        new_cwd: effective_cwd.clone(),
        session_kind: Some("worktree".to_string()),
        target_prompt_index: req.target_prompt_index,
        source_workspace_dir: Some(resolved_source_cwd.to_owned()),
        // R-92(A): the tree was copied (and checked out) above, so its files are judged from now.
        project_rules_cutoff: Some(chrono::Utc::now()),
        // 1.0.36 item a: the client's launch policy claim; `fork_session` refuses a governed source without a matching
        // one before anything is copied, and binds the new id when it matches.
        meta: req.meta.clone(),
        ..Default::default()
    };
    let forked = fork_session(fork_req, agent_id, auth_manager).await;
    let (fork_resp, policy_meta) =
        finish_worktree_fork(resolved_source_cwd, &wt_resp, forked).await?;
    Ok(ResumeSessionInWorktreeResponse {
        hook_owned: wt_resp.hook_owned,
        session_id: fork_resp.new_session_id,
        worktree_path: wt_resp.worktree_path,
        effective_cwd,
        remote_restored: false,
        parent_session_id: resolved_session_id.to_owned(),
        chat_messages_copied: fork_resp.chat_messages_copied,
        updates_copied: fork_resp.updates_copied,
        code_restored,
        restore_summary,
        restore_degree,
        copy_warnings: wt_copy_warnings,
        meta: policy_meta,
    })
}
async fn resume_worktree_cwd(
    tree: &CreateWorktreeFromWorktreeResponse,
    source_cwd: &str,
) -> Result<String> {
    use fuigo_workspace::session::git::{contained_hook_worktree_cwd, effective_worktree_path};
    let root = Path::new(&tree.worktree_path);
    let cwd = effective_worktree_path(
        root,
        &fuigo_paths::path_from_key(source_cwd),
        tree.source_git_root
            .as_deref()
            .map(fuigo_paths::path_from_key)
            .as_deref(),
    );
    let cwd = if tree.hook_owned {
        anyhow::ensure!(
            is_original_hook_folder(root).await?,
            "WorktreeCreate folder missing or changed"
        );
        contained_hook_worktree_cwd(root, &cwd)?
    } else {
        cwd
    };
    Ok(fuigo_paths::path_key(&cwd))
}

async fn finish_worktree_fork(
    source: &str,
    tree: &CreateWorktreeFromWorktreeResponse,
    forked: std::io::Result<crate::session::fork::ForkSessionResponse>,
) -> Result<(
    crate::session::fork::ForkSessionResponse,
    Option<serde_json::Value>,
)> {
    let result = async {
        let response =
            forked.map_err(|e| anyhow::anyhow!("Failed to fork session into worktree: {e}"))?;
        let meta = crate::session::fork::finish_fork_policy(&response)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to store the fork's launch policy marker: {e}"))?;
        Ok((response, meta))
    }
    .await;
    if result.is_err() {
        cleanup_worktree_on_failure(source, &tree.worktree_path, tree.hook_owned).await;
    }
    result
}
/// R-103(3): a stored session whose worktree was just recreated judges that tree's project files from now, the copy time
/// of this tree, never from the copy time of the tree it replaced. `source_cwd` only locates the summary; the root
/// recorded is the created tree's. Best effort: unrecorded, the files are announced.
fn record_recreated_tree(source_cwd: &str, worktree_path: &Path, session_id: &str) {
    let dir = crate::util::fuigo_home::sessions_cwd_dir(source_cwd).join(session_id);
    let root = fuigo_agent::prompt::agents_md::project_root(worktree_path);
    let patch = crate::session::storage::summary_write::SummaryPatch {
        project_rules_copied: Some((chrono::Utc::now(), root.to_string_lossy().into_owned())),
        ..Default::default()
    };
    let written = fuigo_session_writer::SessionWriter::try_claim(session_id, dir)
        .map_err(|_busy| std::io::Error::other("the session is open elsewhere"))
        .and_then(|writer| {
            crate::session::storage::summary_write::apply_patch_locked(&writer, &patch)
        });
    if let Err(error) = written {
        tracing::warn!(%error, session_id, "rehydrate: could not record the recreated tree's rule cutoff");
    }
}
/// Run session rehydration: recreate the git worktree at the exact path and restore all session state using the original session ID.
#[allow(
    clippy::disallowed_methods,
    reason = "worktree dir creation; not inside a session folder"
)]
pub(crate) async fn rehydrate_session_in_worktree(
    req: &RehydrateSessionRequest,
    #[allow(unused_variables)] ops: &fuigo_workspace::WorkspaceOps,
    registry_client: Option<&crate::agent::session_registry_client::SessionRegistryClient>,
) -> Result<RehydrateSessionResponse> {
    let worktree_path_str = req.worktree_path.as_deref().unwrap_or(&req.source_cwd);
    let repo_root = Path::new(&req.repo_root);
    let worktree_path = Path::new(worktree_path_str);
    if !repo_root.exists() {
        anyhow::bail!(
            "Repository root '{}' does not exist. \
             Ensure the repo is cloned before calling rehydrate.",
            req.repo_root
        );
    }
    let session_summary_exists = crate::util::fuigo_home::sessions_cwd_dir(&req.source_cwd)
        .join(&req.session_id)
        .join("summary.json")
        .exists();
    if worktree_path.exists() && session_summary_exists {
        tracing::info!(
            session_id = %req.session_id,
            worktree_path = %worktree_path_str,
            "rehydrate: worktree and session state already exist, skipping"
        );
        return Ok(RehydrateSessionResponse {
            session_id: req.session_id.clone(),
            worktree_path: worktree_path_str.to_string(),
            effective_cwd: req.source_cwd.clone(),
            codebase_restored: false,
            session_state_restored: false,
            memory_restored: false,
            warnings: vec![],
        });
    }
    let checked = worktree_path.to_path_buf();
    on_agent_pool(move || open_db()?.ensure_no_hook_overlap(&checked)).await?;
    if !worktree_path.exists() {
        tracing::info!(session_id = %req.session_id, %worktree_path_str, "rehydrate: creating worktree");
        if let Some(parent) = worktree_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let source = req.repo_root.clone();
        let dest = worktree_path_str.to_string();
        let session_id = req.session_id.clone();
        let btrfs_delegate = btrfs_delegate_from_env();
        tokio::task::spawn_blocking(move || {
            use fuigo_fast_worktree::{
                CreationMode, IgnoredFilesMode, WorkingTreeMode, WorktreeBuilder,
            };
            let mut builder = WorktreeBuilder::new(&source, &dest)
                .working_tree_mode(WorkingTreeMode::CleanAll)
                .ignored_files_mode(IgnoredFilesMode::Skip)
                .creation_mode(CreationMode::Linked)
                .worktree_kind(fuigo_fast_worktree::WorktreeKind::Fork)
                .session_id(session_id);
            if let Some(delegate) = btrfs_delegate {
                builder = builder.btrfs_delegate(delegate);
            }
            builder.create()
        })
        .await
        .map_err(|e| anyhow::anyhow!("worktree creation task failed: {e}"))??;
        if session_summary_exists {
            record_recreated_tree(&req.source_cwd, worktree_path, &req.session_id);
        }
    }
    let client = registry_client.ok_or_else(|| {
        anyhow::anyhow!(
            "Session registry client is required for rehydration \
             (auth may be missing or registry is disabled)"
        )
    })?;
    let record = client
        .get_session(&req.session_id)
        .await
        .context("fetching session record for rehydration")?;
    let turn = crate::session::restore::resolve_restore_turn(&record, None);
    let memory_dl_future = crate::session::restore::download_to_tempfile(
        client,
        &req.session_id,
        "memory.tar.gz",
        turn,
    );
    let state_dl_future = async {
        Err(anyhow::anyhow!(
            "session-state archive restore unavailable in this build"
        ))
    };
    let (memory_dl, state_dl) = tokio::join!(memory_dl_future, state_dl_future);
    let _ = ops;
    let mut warnings: Vec<String> = Vec::new();
    let codebase_restored = false;
    let memory_result =
        crate::session::restore::apply_memory_download(memory_dl, &req.source_cwd).await;
    let session_state_result = crate::session::restore::apply_session_state_in_place(
        state_dl,
        &req.session_id,
        &req.source_cwd,
    )
    .await;
    if session_state_result.is_skipped() {
        warnings.push(
            "Session state archive was unavailable; conversation history not restored.".to_string(),
        );
    }
    Ok(RehydrateSessionResponse {
        session_id: req.session_id.clone(),
        worktree_path: worktree_path_str.to_string(),
        effective_cwd: req.source_cwd.clone(),
        codebase_restored,
        session_state_restored: !session_state_result.is_skipped(),
        memory_restored: memory_result.sessions_copied > 0,
        warnings,
    })
}
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serial_test::serial;
    async fn hook_tree(source: &Path) -> CreateWorktreeFromWorktreeResponse {
        let path = source.parent().unwrap().join("checkout");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("sentinel"), "keep").unwrap();
        let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(Default::default());
        let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value(
            &serde_json::json!({"WorktreeCreate":[{"hooks":[{"type":"command","command":"echo ../checkout"}]}]}),
            "test",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let mut registry = fuigo_hooks::discovery::HookRegistry::default();
        registry.append_specs(specs);
        ctx.hook_registry = Some(std::sync::Arc::new(registry));
        let hooks = WorktreeHooks::for_parent(&ctx, source).unwrap();
        let result = create_worktree_for_resume(
            &hooks,
            source.to_str().unwrap(),
            WorktreeCopyMode::Clean,
            ShellWorktreeType::Linked,
            None,
            false,
        )
        .await
        .unwrap();
        assert!(result.hook_owned);
        result
    }

    #[tokio::test]
    async fn hook_worktree_survives_fork_failure() {
        use crate::session::fork::{ForkSessionRequest, fork_session};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let tree = hook_tree(&source).await;
        let req = ForkSessionRequest {
            source_session_id: "missing-parent".into(),
            source_cwd: source.display().to_string(),
            new_cwd: tree.worktree_path.clone(),
            ..Default::default()
        };
        let result = fork_session(req, "test", None).await;
        let error = finish_worktree_fork(source.to_str().unwrap(), &tree, result)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Failed to fork"), "{error}");
        assert!(Path::new(&tree.worktree_path).join("sentinel").exists());
    }

    #[tokio::test]
    async fn r365_hook_checkout_survives_remote_archive_failure() {
        use axum::{Json, Router, http::StatusCode, routing::get};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        fuigo_extra_ca::ensure_default_crypto_provider();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        std::fs::create_dir(&source).unwrap();
        init_git_repo(&source);
        std::fs::write(source.join("sentinel"), "keep").unwrap();
        git_commit_all(&source, "first");
        let tree = temp.path().join("checkout");
        assert!(
            std::process::Command::new("git")
                .current_dir(&source)
                .args(["worktree", "add", "--detach", tree.to_str().unwrap()])
                .output()
                .unwrap()
                .status
                .success()
        );
        let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(Default::default());
        let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value(
            &serde_json::json!({"WorktreeCreate":[{"hooks":[{"type":"command","command":"echo ../checkout"}]}]}),
            "test",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let mut registry = fuigo_hooks::discovery::HookRegistry::default();
        registry.append_specs(specs);
        ctx.hook_registry = Some(std::sync::Arc::new(registry));
        let hooks = WorktreeHooks::for_parent(&ctx, &source).unwrap();
        let router = Router::new()
            .route(
                "/sessions/remote/replicas",
                get(|| async {
                    Json(serde_json::json!({
                        "sessionId":"remote", "summary":"", "createdAt":"", "updatedAt":"",
                        "lastTurnNumber":1, "cwd":"/remote", "status":"active",
                        "gcsTracePrefix":"", "gcsBucket":""
                    }))
                }),
            )
            .route(
                "/sessions/remote/download",
                get(|| async { StatusCode::NOT_FOUND }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = crate::agent::session_registry_client::SessionRegistryClient::new(
            format!("http://{addr}"),
            "test",
        );
        let req = serde_json::from_value(serde_json::json!({
            "sessionId":"remote", "sourceCwd":source, "restoreCode":false
        }))
        .unwrap();
        let result = resume_session_in_worktree(
            &req,
            &hooks,
            &fuigo_workspace::WorkspaceOps::for_test(),
            ShellWorktreeType::Linked,
            false,
            Some(&client),
            None,
            "test",
            false,
        )
        .await;
        server.abort();
        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("session-state archive was unavailable"),
            "{error:#}"
        );
        assert!(tree.join("sentinel").is_file());
        assert!(open_db().unwrap().hook_path(&tree).unwrap().is_some());
    }

    #[tokio::test]
    async fn hook_worktree_survives_policy_marker_failure() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let tree = hook_tree(&source).await;
        let mut response: crate::session::fork::ForkSessionResponse =
            serde_json::from_value(serde_json::json!({
                "newSessionId":"policy-test", "chatMessagesCopied":0, "updatesCopied":0,
                "planStateCopied":false, "newCwd":tree.worktree_path, "parentSessionId":"parent"
            }))
            .unwrap();
        response.launch_policy = Some(
            fuigo_workspace::permission::launch_policy::LaunchPolicy::for_test("policy", vec![]),
        );
        let dir = crate::session::persistence::session_dir(&crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("policy-test"),
            cwd: tree.worktree_path.clone(),
        });
        std::fs::create_dir_all(dir.join("summary.json")).unwrap();
        let error = finish_worktree_fork(source.to_str().unwrap(), &tree, Ok(response))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("policy marker"), "{error}");
        assert!(Path::new(&tree.worktree_path).join("sentinel").exists());
    }

    #[tokio::test]
    async fn hook_worktree_in_a_jj_repo_survives_failure_cleanup() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        git2::Repository::init(&source).unwrap();
        std::fs::create_dir(source.join(".jj")).unwrap();
        let tree = hook_tree(&source).await;
        cleanup_worktree_on_failure(
            source.to_str().unwrap(),
            &tree.worktree_path,
            tree.hook_owned,
        )
        .await;
        assert!(Path::new(&tree.worktree_path).join("sentinel").exists());
    }

    #[test]
    fn resume_request_carries_target_prompt_index() {
        let json = r#"{"sessionId":"s1","sourceCwd":"/p","targetPromptIndex":1}"#;
        let req: ResumeSessionInWorktreeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.target_prompt_index, Some(1));
        let json = r#"{"sessionId":"s1","sourceCwd":"/p"}"#;
        let req: ResumeSessionInWorktreeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.target_prompt_index, None);
    }
    #[test]
    fn resume_request_deserializes_with_defaults() {
        let json = r#"{"sessionId":"s1","sourceCwd":"/project"}"#;
        let req: ResumeSessionInWorktreeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.session_id, "s1");
        assert_eq!(req.source_cwd, "/project");
        assert!(matches!(req.copy_mode, WorktreeCopyMode::Dirty));
        assert!(req.worktree_type.is_none());
        assert!(req.git_ref.is_none());
    }
    #[test]
    fn resume_request_deserializes_explicit_fields() {
        let json = r#"{
            "sessionId": "abc",
            "sourceCwd": "/work",
            "copyMode": "clean",
            "worktreeType": "standalone",
            "gitRef": "main"
        }"#;
        let req: ResumeSessionInWorktreeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.session_id, "abc");
        assert!(matches!(req.copy_mode, WorktreeCopyMode::Clean));
        assert_eq!(req.worktree_type, Some(WorktreeType::Standalone));
        assert_eq!(req.git_ref.as_deref(), Some("main"));
    }
    #[test]
    fn resume_response_round_trips() {
        let resp = ResumeSessionInWorktreeResponse {
            hook_owned: false,
            copy_warnings: vec![],
            meta: None,
            session_id: "forked-id".into(),
            worktree_path: "/wt/root".into(),
            effective_cwd: "/wt/root/sub".into(),
            remote_restored: true,
            parent_session_id: "original-id".into(),
            chat_messages_copied: 42,
            updates_copied: 100,
            code_restored: true,
            restore_summary: Some(
                "checked out abc12345, staged: true, unstaged: false, untracked: 3".into(),
            ),
            restore_degree: Some(fuigo_workspace::session::git::RestoreDegree::Full),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let deser: ResumeSessionInWorktreeResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(deser.session_id, "forked-id");
        assert_eq!(deser.effective_cwd, "/wt/root/sub");
        assert!(deser.remote_restored);
        assert_eq!(deser.parent_session_id, "original-id");
        assert_eq!(deser.chat_messages_copied, 42);
        assert_eq!(deser.updates_copied, 100);
        assert!(deser.code_restored);
        assert_eq!(
            deser.restore_summary.as_deref(),
            Some("checked out abc12345, staged: true, unstaged: false, untracked: 3")
        );
        assert_eq!(
            deser.restore_degree,
            Some(fuigo_workspace::session::git::RestoreDegree::Full)
        );
    }
    fn ck_outcome(
        checked_out: bool,
        stash_ref: Option<&str>,
        skipped: Option<&str>,
    ) -> fuigo_workspace::session::git::CheckoutSessionOutcome {
        fuigo_workspace::session::git::CheckoutSessionOutcome {
            checked_out,
            stash_ref: stash_ref.map(str::to_owned),
            stash_skipped_reason: skipped.map(str::to_owned),
        }
    }
    #[test]
    fn worktree_restore_outcome_checkout_failed_surfaces_stash_skipped_reason() {
        use fuigo_workspace::session::git::RestoreKind;
        let d = build_worktree_restore_outcome(
            Some("0123456789abcdef"),
            &ck_outcome(false, None, Some("MERGE_HEAD present")),
            RestoreKind::RegistryOff,
        );
        assert!(!d.code_restored);
        assert!(d.restore_degree.is_none());
        let s = d.restore_summary.unwrap();
        assert!(s.contains("restore aborted"));
        assert!(s.contains("; stash skipped: MERGE_HEAD present"));
    }
    #[test]
    fn worktree_restore_outcome_surfaces_stash_skipped_reason_on_success() {
        use fuigo_workspace::session::git::RestoreKind;
        let d = build_worktree_restore_outcome(
            Some("0123456789abcdef"),
            &ck_outcome(true, None, Some("MERGE_HEAD present")),
            RestoreKind::RegistryOff,
        );
        let s = d.restore_summary.unwrap();
        assert!(s.contains("; stash skipped: MERGE_HEAD present"));
    }
    #[test]
    fn resume_response_serializes_degree_when_set() {
        let resp = ResumeSessionInWorktreeResponse {
            hook_owned: false,
            copy_warnings: vec![],
            meta: None,
            session_id: "s".into(),
            worktree_path: "w".into(),
            effective_cwd: "e".into(),
            remote_restored: false,
            parent_session_id: "p".into(),
            chat_messages_copied: 0,
            updates_copied: 0,
            code_restored: true,
            restore_summary: Some("checked out abc".into()),
            restore_degree: Some(fuigo_workspace::session::git::RestoreDegree::HeadOnly),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"restoreDegree\":\"head_only\""));
        assert!(json.contains("\"restoreSummary\":\"checked out abc\""));
        let deser: ResumeSessionInWorktreeResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(
            deser.restore_degree,
            Some(fuigo_workspace::session::git::RestoreDegree::HeadOnly)
        );
        assert_eq!(deser.restore_summary.as_deref(), Some("checked out abc"));
    }
    #[test]
    fn resume_response_rejects_unknown_degree_string() {
        let json = r#"{
            "sessionId": "s",
            "worktreePath": "w",
            "effectiveCwd": "e",
            "remoteRestored": false,
            "parentSessionId": "p",
            "chatMessagesCopied": 0,
            "updatesCopied": 0,
            "codeRestored": true,
            "restoreDegree": "full_"
        }"#;
        let r: Result<ResumeSessionInWorktreeResponse, _> = serde_json::from_str(json);
        assert!(r.is_err(), "typo \"full_\" must fail to deserialise");
    }
    #[test]
    fn resume_response_camel_case_keys() {
        let resp = ResumeSessionInWorktreeResponse {
            hook_owned: false,
            copy_warnings: vec![],
            meta: None,
            session_id: "s".into(),
            worktree_path: "w".into(),
            effective_cwd: "e".into(),
            remote_restored: false,
            parent_session_id: "p".into(),
            chat_messages_copied: 0,
            updates_copied: 0,
            code_restored: false,
            restore_summary: None,
            restore_degree: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("sessionId"));
        assert!(json.contains("worktreePath"));
        assert!(json.contains("effectiveCwd"));
        assert!(json.contains("remoteRestored"));
        assert!(json.contains("parentSessionId"));
        assert!(json.contains("chatMessagesCopied"));
        assert!(json.contains("updatesCopied"));
        assert!(json.contains("codeRestored"));
        assert!(!json.contains("restoreSummary"));
        assert!(!json.contains("restoreDegree"));
        assert!(!json.contains("copyWarnings"));
        assert!(!json.contains("session_id"));
        assert!(!json.contains("worktree_path"));
    }
    #[test]
    fn test_dirty_summary_serialization() {
        let summary = DirtyStateSummary {
            staged_count: 3,
            modified_count: 5,
            deleted_count: 1,
            untracked_count: 12,
            has_partially_staged: true,
            skipped_dirs: vec!["node_modules".to_string(), "target".to_string()],
        };
        let json = serde_json::to_string(&summary).unwrap();
        assert!(json.contains("\"stagedCount\":3"));
        assert!(json.contains("\"modifiedCount\":5"));
        assert!(json.contains("\"hasPartiallyStaged\":true"));
        assert!(json.contains("\"skippedDirs\":["));
    }
    #[test]
    fn test_copy_mode_default_is_dirty() {
        let mode: WorktreeCopyMode = Default::default();
        assert_eq!(mode, WorktreeCopyMode::Dirty);
    }
    #[test]
    fn test_copy_mode_deserialization() {
        let clean: WorktreeCopyMode = serde_json::from_str("\"clean\"").unwrap();
        assert_eq!(clean, WorktreeCopyMode::Clean);
        let dirty: WorktreeCopyMode = serde_json::from_str("\"dirty\"").unwrap();
        assert_eq!(dirty, WorktreeCopyMode::Dirty);
    }
    #[test]
    fn test_created_status_without_copied_changes() {
        let status = WorktreeStatus::Created {
            session_id: "test-123".to_string(),
            worktree_path: "/path/to/worktree".to_string(),
            commit: "abc123".to_string(),
            source_git_root: None,
            copied_changes: None,
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("copiedChanges"));
        assert!(json.contains("\"status\":\"created\""));
        assert!(json.contains("\"sessionId\":\"test-123\""));
    }
    #[test]
    fn test_created_status_with_copied_changes() {
        let status = WorktreeStatus::Created {
            session_id: "test-123".to_string(),
            worktree_path: "/path/to/worktree".to_string(),
            commit: "abc123".to_string(),
            source_git_root: Some("/path/to/source".to_string()),
            copied_changes: Some(CopiedChangesSummary {
                staged_copied: 3,
                modified_copied: 5,
                untracked_copied: 12,
                deletions_applied: 1,
                warnings: vec![],
            }),
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.contains("copiedChanges"));
        assert!(json.contains("\"stagedCopied\":3"));
    }
    #[test]
    fn remove_request_legacy_worktree_path_only() {
        let json = r#"{"worktreePath": "/path/to/wt", "force": true}"#;
        let req: RemoveWorktreeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.worktree_path.as_deref(), Some("/path/to/wt"));
        assert!(req.id_or_path.is_none());
        assert!(req.force);
        assert!(!req.dry_run);
    }
    #[test]
    fn remove_request_new_id_or_path_only() {
        let json = r#"{"idOrPath": "wt-abc123", "dryRun": true}"#;
        let req: RemoveWorktreeRequest = serde_json::from_str(json).unwrap();
        assert!(req.worktree_path.is_none());
        assert_eq!(req.id_or_path.as_deref(), Some("wt-abc123"));
        assert!(!req.force);
        assert!(req.dry_run);
    }
    #[test]
    fn remove_request_both_fields_deserializes_but_handler_rejects() {
        let json = r#"{"worktreePath": "/explicit", "idOrPath": "fallback"}"#;
        let req: RemoveWorktreeRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.worktree_path.as_deref(), Some("/explicit"));
        assert_eq!(req.id_or_path.as_deref(), Some("fallback"));
    }
    #[test]
    fn remove_response_omits_resolved_path_when_none() {
        let resp = RemoveWorktreeResponse {
            removed: true,
            resolved_path: None,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("resolvedPath"));
    }
    #[test]
    fn remove_response_includes_resolved_path_when_present() {
        let resp = RemoveWorktreeResponse {
            removed: true,
            resolved_path: Some("/resolved/path".into()),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"resolvedPath\":\"/resolved/path\""));
    }
    #[test]
    #[serial]
    fn resolve_worktree_by_id_or_path_nonexistent_returns_none() {
        let result = resolve_worktree_by_id_or_path("/nonexistent/path/xyz123").unwrap();
        assert!(result.is_none());
    }
    #[test]
    #[serial]
    fn resolve_worktree_by_id_or_path_existing_dir_returns_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().to_str().unwrap();
        let result = resolve_worktree_by_id_or_path(path).unwrap();
        assert_eq!(result.unwrap(), tmp.path());
    }
    fn make_wt_record(path: &str, source_repo: &str) -> fuigo_fast_worktree::WorktreeRecord {
        fuigo_fast_worktree::WorktreeRecord {
            id: format!("wt-{}", path.replace('/', "-")),
            path: std::path::PathBuf::from(path),
            source_repo: std::path::PathBuf::from(source_repo),
            repo_name: "repo".into(),
            kind: fuigo_fast_worktree::WorktreeKind::Session,
            creation_mode: "linked".into(),
            git_ref: None,
            head_commit: None,
            session_id: None,
            creator_pid: None,
            created_at: 0,
            last_accessed_at: None,
            status: fuigo_fast_worktree::WorktreeStatus::Alive,
            metadata: None,
        }
    }
    #[test]
    fn build_candidate_list_cwd_equals_main_root() {
        let result = build_candidate_list("/repo/main", "/repo/main", &[], &[]);
        assert_eq!(result, vec!["/repo/main"]);
    }
    #[test]
    fn build_candidate_list_cwd_differs_from_main_root() {
        let result = build_candidate_list("/repo/wt-1", "/repo/main", &[], &[]);
        assert_eq!(result, vec!["/repo/wt-1", "/repo/main"]);
    }
    #[test]
    fn build_candidate_list_includes_db_records_sorted() {
        let records = vec![
            make_wt_record("/repo/wt-c", "/repo/main"),
            make_wt_record("/repo/wt-a", "/repo/main"),
            make_wt_record("/repo/wt-b", "/repo/main"),
        ];
        let result = build_candidate_list("/repo/main", "/repo/main", &records, &[]);
        assert_eq!(
            result,
            vec!["/repo/main", "/repo/wt-a", "/repo/wt-b", "/repo/wt-c"]
        );
    }
    #[test]
    fn build_candidate_list_dedupes_cwd_and_main_root() {
        let records = vec![
            make_wt_record("/repo/main", "/repo/main"),
            make_wt_record("/repo/wt-1", "/repo/main"),
            make_wt_record("/repo/wt-1", "/repo/main"),
        ];
        let result = build_candidate_list("/repo/wt-1", "/repo/main", &records, &[]);
        assert_eq!(result, vec!["/repo/wt-1", "/repo/main"]);
    }
    #[test]
    fn repo_wide_resolve_finds_session_in_sibling_cwd_skipping_remote() {
        use crate::session::persistence::LocalSessionResolutionKind;
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let exact_cwd = "/project/main";
        let sibling_cwd = "/project/worktree-1";
        let encoded = crate::util::fuigo_home::encode_cwd_dirname(sibling_cwd);
        let session_dir = root.join(&encoded).join("sess-remote-123");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(session_dir.join("summary.json"), b"{}").unwrap();
        let candidates: &[&str] = &[exact_cwd, sibling_cwd];
        let result = crate::session::persistence::resolve_local_session_for_repo_in_root(
            "sess-remote-123",
            candidates,
            root,
        );
        let resolved = result.expect("should find session in sibling cwd");
        assert_eq!(resolved.session_id, "sess-remote-123");
        assert_eq!(resolved.cwd, sibling_cwd);
        assert_eq!(
            resolved.resolution_kind,
            LocalSessionResolutionKind::SameRepoDifferentCwd
        );
    }
    #[test]
    fn remote_worktree_codebase_follows_request_then_default() {
        assert!(!remote_worktree_restores_codebase(Some(false), true));
        assert!(!remote_worktree_restores_codebase(None, false));
        assert!(remote_worktree_restores_codebase(None, true));
        assert!(remote_worktree_restores_codebase(Some(true), false));
    }
    #[tokio::test]
    async fn resume_in_worktree_falls_through_to_remote_when_not_found_locally() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // An exclusive `FUIGO_HOME` of this test's own; see
        // `create_worktree_for_resume_produces_independent_worktree`.
        let _home = fuigo_test_support::FuigoHome::new();
        let req = ResumeSessionInWorktreeRequest {
            session_id: "nonexistent-session-id".to_string(),
            source_cwd: "/tmp/definitely-not-a-repo".to_string(),
            copy_mode: WorktreeCopyMode::Dirty,
            worktree_type: None,
            restore_code: Some(true),
            git_ref: None,
            target_prompt_index: None,
            meta: None,
        };
        let ops = fuigo_workspace::WorkspaceOps::for_test();
        let result = resume_session_in_worktree(
            &req,
            &WorktreeHooks::default(),
            &ops,
            ShellWorktreeType::Linked,
            false,
            None,
            None,
            "test-agent",
            false,
        )
        .await;
        let err = result.expect_err("should fail when session not found and no registry");
        let msg = err.to_string();
        assert!(
            msg.contains("not found locally") && msg.contains("registry"),
            "expected registry-unavailable error, got: {msg}"
        );
    }
    /// `/fork --at 2` in a worktree of a 4-turn local session keeps exactly turns 1 and 2 (prompt indices 0 and 1).
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: fixtures write a session into a test-owned FUIGO_HOME"
    )]
    #[tokio::test]
    async fn worktree_fork_at_turn_two_keeps_exactly_turns_one_and_two() {
        use crate::session::info::Info;
        use crate::session::storage::{Access, JsonlStorageAdapter, SessionUpdate, StorageAdapter};
        use agent_client_protocol as acp;
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir(&repo_path).unwrap();
        init_git_repo(&repo_path);
        std::fs::write(repo_path.join("file.txt"), "original").unwrap();
        git_commit_all(&repo_path, "initial");
        let source_cwd = repo_path.to_string_lossy().to_string();

        let adapter = JsonlStorageAdapter::with_root(crate::util::fuigo_home::fuigo_home());
        let parent = Info {
            id: acp::SessionId::new("parent-four-turns"),
            cwd: source_cwd.clone(),
        };
        adapter
            .init_session(&parent, crate::session::persistence::default_model_id())
            .await
            .unwrap();
        for i in 0..4usize {
            let user = acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                format!("turn {}", i + 1),
            )))
            .meta(serde_json::json!({ "promptIndex": i }).as_object().cloned());
            let agent = acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                format!("answer {}", i + 1),
            )));
            for u in [
                acp::SessionUpdate::UserMessageChunk(user),
                acp::SessionUpdate::AgentMessageChunk(agent),
            ] {
                adapter
                    .append_update(
                        &parent,
                        &SessionUpdate::Acp(Box::new(acp::SessionNotification::new(
                            parent.id.clone(),
                            u,
                        ))),
                    )
                    .await
                    .unwrap();
            }
        }

        let req = ResumeSessionInWorktreeRequest {
            session_id: "parent-four-turns".to_string(),
            source_cwd: source_cwd.clone(),
            copy_mode: WorktreeCopyMode::Clean,
            worktree_type: None,
            restore_code: Some(false),
            git_ref: None,
            target_prompt_index: Some(1),
            meta: None,
        };
        let ops = fuigo_workspace::WorkspaceOps::for_test();
        let resp = resume_session_in_worktree(
            &req,
            &WorktreeHooks::default(),
            &ops,
            ShellWorktreeType::Linked,
            false,
            None,
            None,
            "test-agent",
            false,
        )
        .await
        .expect("worktree fork at turn 2 should succeed");
        let child = Info {
            id: acp::SessionId::new(resp.session_id.clone()),
            cwd: resp.effective_cwd.clone(),
        };
        let loaded = adapter.load_session(&child, Access::Reader).await.unwrap();
        let users: Vec<String> = loaded
            .updates
            .iter()
            .filter_map(|u| match u {
                SessionUpdate::Acp(n) => match &n.update {
                    acp::SessionUpdate::UserMessageChunk(c) => match &c.content {
                        acp::ContentBlock::Text(t) => Some(t.text.clone()),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(users, vec!["turn 1".to_string(), "turn 2".to_string()]);
    }
    #[tokio::test]
    async fn resume_in_worktree_refuses_at_for_remote_sessions() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let req = ResumeSessionInWorktreeRequest {
            session_id: "nonexistent-session-id".to_string(),
            source_cwd: "/tmp/definitely-not-a-repo".to_string(),
            copy_mode: WorktreeCopyMode::Dirty,
            worktree_type: None,
            restore_code: Some(true),
            git_ref: None,
            target_prompt_index: Some(1),
            meta: None,
        };
        let ops = fuigo_workspace::WorkspaceOps::for_test();
        let err = resume_session_in_worktree(
            &req,
            &WorktreeHooks::default(),
            &ops,
            ShellWorktreeType::Linked,
            false,
            None,
            None,
            "test-agent",
            false,
        )
        .await
        .expect_err("--at on a non-local session must be refused");
        assert!(
            err.to_string()
                .contains("isn't supported for remote sessions"),
            "got: {err}"
        );
    }
    fn init_git_repo(path: &std::path::Path) {
        crate::test_support::ensure_hermetic_git_on_path();
        std::process::Command::new("git")
            .current_dir(path)
            .args(["init"])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .current_dir(path)
            .args(["config", "user.email", "test@test.com"])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .current_dir(path)
            .args(["config", "user.name", "Test"])
            .output()
            .unwrap();
    }
    fn git_commit_all(path: &std::path::Path, message: &str) {
        std::process::Command::new("git")
            .current_dir(path)
            .args(["add", "."])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .current_dir(path)
            .args(["commit", "-m", message])
            .output()
            .unwrap();
    }
    #[tokio::test]
    async fn create_worktree_for_resume_produces_independent_worktree() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // `create_worktree_for_resume` resolves its destination to
        // `$FUIGO_HOME/worktrees/<slug>/<label>`, reading `FUIGO_HOME` fresh from the
        // process environment. Without an exclusive home of its own this test wrote its
        // worktree inside a concurrently-running `worktree_heal_tests` temp dir and the
        // directory vanished under it when that test's `TempDir` dropped: measured as
        // +3/-1 churn between two identical full runs at 8e11724, and reproduced in
        // 0.15s by running this module alongside `worktree_heal_tests` alone.
        // The guard is exclusive process-wide (`fuigo_test_support::env::PROCESS_ANCHORS`).
        let _home = fuigo_test_support::FuigoHome::new();
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir(&repo_path).unwrap();
        init_git_repo(&repo_path);
        std::fs::write(repo_path.join("file.txt"), "original").unwrap();
        git_commit_all(&repo_path, "initial");
        let source_cwd = repo_path.to_string_lossy().to_string();
        let wt_resp = create_worktree_for_resume(
            &WorktreeHooks::default(),
            &source_cwd,
            WorktreeCopyMode::Clean,
            ShellWorktreeType::Linked,
            None,
            false,
        )
        .await
        .expect("worktree creation should succeed");
        let wt_path = std::path::Path::new(&wt_resp.worktree_path);
        assert!(wt_path.exists(), "worktree directory should exist");
        std::fs::write(wt_path.join("worktree_only.txt"), "from worktree").unwrap();
        assert!(
            !repo_path.join("worktree_only.txt").exists(),
            "file written in worktree must not appear in source repo",
        );
        assert!(wt_path.join("file.txt").exists());
        assert!(repo_path.join("file.txt").exists());
    }
    /// R-103(3): a worktree recreated for a stored session records its own copy time and root, so its project files are
    /// judged by this tree, never by the copy time of the tree it replaced.
    #[tokio::test]
    async fn r103_a_rehydrated_worktree_records_its_own_copy_time() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir(&repo_path).unwrap();
        init_git_repo(&repo_path);
        std::fs::write(repo_path.join("AGENTS.md"), "rules").unwrap();
        git_commit_all(&repo_path, "initial");
        let wt = tmp.path().join("wt");
        let wt_str = wt.to_string_lossy().to_string();
        let id = "r103-rehydrated";
        // The stored session of the tree that was removed.
        let old_copy = chrono::Utc::now() - chrono::Duration::days(3);
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new(id),
            cwd: wt_str.clone(),
        };
        let mut summary = crate::session::persistence::Summary::new(
            &info,
            crate::session::persistence::default_model_id(),
        )
        .unwrap();
        summary.rules_cutoff = Some(old_copy - chrono::Duration::days(1));
        summary.project_rules_cutoff = Some(old_copy);
        let dir = crate::util::fuigo_home::sessions_cwd_dir(&wt_str).join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("summary.json"),
            serde_json::to_vec(&summary).unwrap(),
        )
        .unwrap();
        let before = chrono::Utc::now();
        let req = RehydrateSessionRequest {
            session_id: id.to_string(),
            source_cwd: wt_str.clone(),
            repo_root: repo_path.to_string_lossy().to_string(),
            worktree_path: None,
        };
        // No registry: the tree is recreated, then the call stops before any download.
        let _ =
            rehydrate_session_in_worktree(&req, &fuigo_workspace::WorkspaceOps::for_test(), None)
                .await;
        assert!(wt.exists(), "premise: the tree was recreated");
        let stored: crate::session::persistence::Summary =
            serde_json::from_slice(&std::fs::read(dir.join("summary.json")).unwrap()).unwrap();
        assert!(
            stored.project_rules_cutoff.is_some_and(|at| at >= before),
            "{:?}",
            stored.project_rules_cutoff
        );
        assert_eq!(
            stored.project_rules_root.map(std::path::PathBuf::from),
            Some(fuigo_agent::prompt::agents_md::project_root(&wt))
        );
    }
    /// R-110: `source_cwd` only locates the summary; the recorded root is the CREATED tree's, even when the two differ.
    #[tokio::test]
    async fn r110_a_recreated_tree_records_its_own_root_not_the_sources() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir(&repo_path).unwrap();
        init_git_repo(&repo_path);
        std::fs::write(repo_path.join("AGENTS.md"), "rules").unwrap();
        git_commit_all(&repo_path, "initial");
        // A distinct source tree with its own root.
        let src = tmp.path().join("src_tree");
        std::fs::create_dir(&src).unwrap();
        init_git_repo(&src);
        let src_str = src.to_string_lossy().to_string();
        let wt = tmp.path().join("wt");
        let id = "r110-rehydrated";
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new(id),
            cwd: src_str.clone(),
        };
        let summary = crate::session::persistence::Summary::new(
            &info,
            crate::session::persistence::default_model_id(),
        )
        .unwrap();
        let dir = crate::util::fuigo_home::sessions_cwd_dir(&src_str).join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("summary.json"),
            serde_json::to_vec(&summary).unwrap(),
        )
        .unwrap();
        let req = RehydrateSessionRequest {
            session_id: id.to_string(),
            source_cwd: src_str,
            repo_root: repo_path.to_string_lossy().to_string(),
            worktree_path: Some(wt.to_string_lossy().to_string()),
        };
        let _ =
            rehydrate_session_in_worktree(&req, &fuigo_workspace::WorkspaceOps::for_test(), None)
                .await;
        assert!(wt.exists(), "premise: the tree was recreated");
        let stored: crate::session::persistence::Summary =
            serde_json::from_slice(&std::fs::read(dir.join("summary.json")).unwrap()).unwrap();
        let want = fuigo_agent::prompt::agents_md::project_root(&wt);
        assert_ne!(want, fuigo_agent::prompt::agents_md::project_root(&src));
        assert_eq!(
            stored.project_rules_root.map(std::path::PathBuf::from),
            Some(want)
        );
    }
    #[tokio::test]
    async fn create_worktree_for_resume_honors_git_ref() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // An exclusive `FUIGO_HOME` of this test's own; see
        // `create_worktree_for_resume_produces_independent_worktree`.
        let _home = fuigo_test_support::FuigoHome::new();
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir(&repo_path).unwrap();
        init_git_repo(&repo_path);
        std::process::Command::new("git")
            .current_dir(&repo_path)
            .args(["checkout", "-b", "main"])
            .output()
            .unwrap();
        std::fs::write(repo_path.join("file.txt"), "on-main").unwrap();
        git_commit_all(&repo_path, "initial");
        std::process::Command::new("git")
            .current_dir(&repo_path)
            .args(["checkout", "-b", "feature"])
            .output()
            .unwrap();
        std::fs::write(repo_path.join("file.txt"), "on-feature").unwrap();
        git_commit_all(&repo_path, "feature commit");
        std::fs::write(repo_path.join("dirty.txt"), "uncommitted").unwrap();
        let source_cwd = repo_path.to_string_lossy().to_string();
        let wt_resp = create_worktree_for_resume(
            &WorktreeHooks::default(),
            &source_cwd,
            WorktreeCopyMode::Dirty,
            ShellWorktreeType::Linked,
            Some("main".into()),
            false,
        )
        .await
        .expect("worktree creation with git_ref should succeed");
        let wt_path = std::path::Path::new(&wt_resp.worktree_path);
        let contents = std::fs::read_to_string(wt_path.join("file.txt")).unwrap();
        assert_eq!(
            contents, "on-main",
            "worktree should be checked out at the requested ref"
        );
        assert!(
            !wt_path.join("dirty.txt").exists(),
            "dirty overlay must not apply when git_ref is set"
        );
    }
    #[tokio::test]
    async fn cleanup_worktree_on_failure_removes_created_worktree() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // An exclusive `FUIGO_HOME` of this test's own; see
        // `create_worktree_for_resume_produces_independent_worktree`.
        let _home = fuigo_test_support::FuigoHome::new();
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir(&repo_path).unwrap();
        init_git_repo(&repo_path);
        std::fs::write(repo_path.join("file.txt"), "original").unwrap();
        git_commit_all(&repo_path, "initial");
        let source_cwd = repo_path.to_string_lossy().to_string();
        let wt_resp = create_worktree_for_resume(
            &WorktreeHooks::default(),
            &source_cwd,
            WorktreeCopyMode::Clean,
            ShellWorktreeType::Linked,
            None,
            false,
        )
        .await
        .expect("worktree creation should succeed");
        let wt_path = std::path::Path::new(&wt_resp.worktree_path);
        assert!(wt_path.exists(), "worktree should exist before cleanup");
        cleanup_worktree_on_failure(&source_cwd, &wt_resp.worktree_path, wt_resp.hook_owned).await;
        assert!(
            !wt_path.exists(),
            "worktree directory should be removed after cleanup",
        );
        assert!(repo_path.join("file.txt").exists());
    }
    #[test]
    fn worktree_base_dir_extracts_repo_name() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // An exclusive `FUIGO_HOME` of this test's own; see
        // `create_worktree_for_resume_produces_independent_worktree`.
        let _home = fuigo_test_support::FuigoHome::new();
        let base = worktree_base_dir(Path::new("/home/user/projects/my-repo"));
        assert!(base.ends_with("worktrees/projects-my-repo"));
    }
    fn git_head_sha(path: &std::path::Path) -> String {
        let out = std::process::Command::new("git")
            .current_dir(path)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
    #[tokio::test]
    async fn checkout_persisted_head_checks_out_older_commit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir(&repo_path).unwrap();
        init_git_repo(&repo_path);
        std::fs::write(repo_path.join("a.txt"), "first").unwrap();
        git_commit_all(&repo_path, "first commit");
        let first_sha = git_head_sha(&repo_path);
        std::fs::write(repo_path.join("b.txt"), "second").unwrap();
        git_commit_all(&repo_path, "second commit");
        let second_sha = git_head_sha(&repo_path);
        assert_ne!(first_sha, second_sha);
        let wt_path = tmp.path().join("wt");
        std::process::Command::new("git")
            .current_dir(&repo_path)
            .args(["worktree", "add", "--detach", wt_path.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(git_head_sha(&wt_path), second_sha);
        let wt_str = wt_path.to_string_lossy().to_string();
        let result =
            checkout_persisted_head_in_worktree(&wt_str, Some(&first_sha), "sess-ck").await;
        assert!(result.checked_out, "should have performed checkout");
        assert_eq!(git_head_sha(&wt_path), first_sha);
    }

    #[tokio::test]
    async fn r365_http_hook_restore_refuses_source_subdirectory_before_stash() {
        use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
        use axum::{Json, Router, routing::post};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        fuigo_extra_ca::ensure_default_crypto_provider();
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        init_git_repo(root);
        let sub = root.join("subdirectory");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("tracked"), "first").unwrap();
        git_commit_all(root, "first");
        let first = git_head_sha(root);
        std::fs::write(sub.join("tracked"), "second").unwrap();
        git_commit_all(root, "second");
        let second = git_head_sha(root);
        std::fs::write(sub.join("tracked"), "dirty").unwrap();
        let parent = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("source"),
            cwd: root.to_string_lossy().into_owned(),
        };
        let adapter = JsonlStorageAdapter::new();
        adapter
            .init_session(&parent, agent_client_protocol::ModelId::new("test"))
            .await
            .unwrap();
        adapter
            .append_chat_message(
                &parent,
                &fuigo_sampling_types::conversation::ConversationItem::user("seed"),
            )
            .await
            .unwrap();
        let mut summary = adapter.read_summary_sync(&parent).unwrap();
        summary.head_commit = Some(first);
        std::fs::write(
            crate::session::persistence::session_dir(&parent).join("summary.json"),
            serde_json::to_vec(&summary).unwrap(),
        )
        .unwrap();

        let reply = serde_json::json!({"hookSpecificOutput":{"worktreePath":sub}});
        let router = Router::new().route("/", post(move || async move { Json(reply) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut ctx = crate::test_support::lsp_runtime::ctx_with_toggle(Default::default());
        let (specs, errors) = fuigo_hooks::config::parse_hooks_from_value(
            &serde_json::json!({"WorktreeCreate":[{"hooks":[{"type":"http","url":format!("http://{addr}/")}]}]}),
            "test",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let mut registry = fuigo_hooks::discovery::HookRegistry::default();
        registry.append_specs(specs);
        ctx.hook_registry = Some(std::sync::Arc::new(registry));
        let hooks = WorktreeHooks::for_parent(&ctx, root).unwrap();
        let req = serde_json::from_value(serde_json::json!({
            "sessionId":"source", "sourceCwd":root, "restoreCode":true
        }))
        .unwrap();
        let result = resume_session_in_worktree(
            &req,
            &hooks,
            &fuigo_workspace::WorkspaceOps::for_test(),
            ShellWorktreeType::Linked,
            true,
            None,
            None,
            "test",
            false,
        )
        .await;
        server.abort();
        assert_eq!(
            std::fs::read_to_string(sub.join("tracked")).unwrap(),
            "dirty"
        );
        assert_eq!(git_head_sha(root), second);
        let outcome = result.unwrap();
        assert!(outcome.hook_owned && !outcome.code_restored);
        assert!(open_db().unwrap().hook_path(&sub).unwrap().is_some());
    }

    #[tokio::test]
    async fn checkout_persisted_head_noop_when_none() {
        let outcome = checkout_persisted_head_in_worktree("/tmp/irrelevant", None, "sess").await;
        assert!(!outcome.checked_out, "None head_commit should be a no-op",);
    }
    #[tokio::test]
    async fn checkout_persisted_head_noop_on_empty_string() {
        let outcome =
            checkout_persisted_head_in_worktree("/tmp/irrelevant", Some(""), "sess").await;
        assert!(
            !outcome.checked_out,
            "empty string head_commit should be a no-op",
        );
    }
    /// Mirrors `copy_mode: dirty` worktree creation where the worktree inherits the source's uncommitted changes.
    #[tokio::test]
    async fn checkout_persisted_head_stashes_dirty_worktree_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_path = tmp.path().join("repo");
        std::fs::create_dir(&repo_path).unwrap();
        init_git_repo(&repo_path);
        std::fs::write(repo_path.join("a.txt"), "first").unwrap();
        git_commit_all(&repo_path, "first commit");
        let first_sha = git_head_sha(&repo_path);
        std::fs::write(repo_path.join("b.txt"), "second").unwrap();
        git_commit_all(&repo_path, "second commit");
        let wt_path = tmp.path().join("wt");
        std::process::Command::new("git")
            .current_dir(&repo_path)
            .args(["worktree", "add", "--detach", wt_path.to_str().unwrap()])
            .output()
            .unwrap();
        std::fs::write(wt_path.join("a.txt"), "dirty mod").unwrap();
        std::fs::write(wt_path.join("untracked.txt"), "new").unwrap();
        let wt_str = wt_path.to_string_lossy().to_string();
        let outcome =
            checkout_persisted_head_in_worktree(&wt_str, Some(&first_sha), "sess-dirty-wt").await;
        assert!(outcome.checked_out);
        assert!(
            outcome.stash_ref.is_some(),
            "dirty worktree must produce stash ref"
        );
        assert!(outcome.stash_skipped_reason.is_none());
        let porcelain = std::process::Command::new("git")
            .current_dir(&wt_path)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&porcelain.stdout).trim().is_empty(),
            "working tree should be clean after stash"
        );
        assert!(!wt_path.join("untracked.txt").exists());
        let stash_list = std::process::Command::new("git")
            .current_dir(&wt_path)
            .args(["stash", "list"])
            .output()
            .unwrap();
        let list_out = String::from_utf8_lossy(&stash_list.stdout).into_owned();
        assert!(
            list_out.contains("fuigo: pre-restore-code sess-dirty-wt"),
            "stash list missing session label: {list_out}"
        );
    }
    #[test]
    fn test_background_copy_guard_registers_and_unregisters() {
        let context = BackgroundCopyContext::new();
        let worktree_path = "/test/worktree/guard-test".to_string();
        let cancellation_token = tokio_util::sync::CancellationToken::new();
        {
            let _guard = BackgroundCopyGuard::new(
                context.clone(),
                worktree_path.clone(),
                cancellation_token.clone(),
            );
        }
        let was_cancelled = context.cancel(&worktree_path);
        assert!(!was_cancelled);
    }
    #[test]
    fn test_background_copy_context_cancel_via_context() {
        let context = BackgroundCopyContext::new();
        let worktree_path = "/test/worktree/cancel-test".to_string();
        let cancellation_token = tokio_util::sync::CancellationToken::new();
        let _guard = BackgroundCopyGuard::new(
            context.clone(),
            worktree_path.clone(),
            cancellation_token.clone(),
        );
        assert!(!cancellation_token.is_cancelled());
        let was_cancelled = context.cancel(&worktree_path);
        assert!(was_cancelled);
        assert!(cancellation_token.is_cancelled());
    }
}
