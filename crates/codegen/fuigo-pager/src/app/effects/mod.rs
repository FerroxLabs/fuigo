#![cfg_attr(rustfmt, rustfmt::skip)]
//! This module takes [`Effect`] values produced by [`super::dispatch`] and spawns them as async tasks on a [`JoinSet`].
//! When tasks complete, the event loop converts their output into [`TaskResult`] and feeds it back through dispatch.
mod helpers;
pub(super) mod flux_signin;
pub(super) mod subscription_signin;
use fuigo_shell::sampling::error::acp_error_text;
use super::actions;
use super::session_title_resolve::worktree_resume_failure_message;
#[allow(unused_imports)]
use super::{agent, dispatch};
pub use helpers::{CompactError, ConversationsPartial};
pub(super) use helpers::{
    parse_session_load_running_prompt_id, parse_session_scheduler_background_loops,
};
pub(crate) use helpers::{
    EffectMeta, RestoreProgressMsg, SessionFlags, acp_error_user_text, acp_send_bounded,
    compact_error, is_disk_full_error, parse_worktree_restore_payload,
    persist_permission_mode_and_notify, persist_permission_mode_latest, persist_permission_mode_tracked, persist_setting, queue_config_write, sanitize_user_error, sanitize_user_error_whole,
};
use helpers::*;
#[cfg(test)]
pub(crate) use helpers::fetch_working_diff;
use std::path::{Path, PathBuf};
use agent_client_protocol as acp;
use tokio::task::JoinSet;
use fuigo_acp_lib::{AcpAgentTx, acp_enqueue, acp_send};
use fuigo_telemetry::startup::{self, StartupPhase};
use actions::{
    ClipboardPasteTarget, Effect, ProbedAttachment, SubagentKillOutcome,
    SwitchModelError, TaskResult, WorkspaceMemberUpsertFailure,
};
use actions::PermissionModeKind;
use crate::views::usage_modal::SessionInfoField;
#[cfg(test)]
use actions::PermissionModePersist;
#[cfg(test)]
use agent::AgentId;
use crate::unified_log as ulog;
use fuigo_shell::sampling::error::http_status_from_error;
use fuigo_shell::session::{ExtMethodResult, SessionInfoResponse};
fn apply_permission_mode_override(
    meta: &mut Option<acp::Meta>,
    permission_mode_override: Option<PermissionModeKind>,
) {
    let Some(mode) = permission_mode_override else {
        return;
    };
    let meta = meta.get_or_insert_with(acp::Meta::new);
    meta.insert("yoloMode".into(), serde_json::Value::Bool(mode.is_always_approve()));
    meta.insert("autoMode".into(), serde_json::Value::Bool(mode.is_auto()));
}
/// The shell restores a resumed session's stored approval mode when the load asks for it (`true`), and
/// names the mode the session then runs in, in the response under the same key. A permission flag on the command line
/// wins, and chat has no modes, so neither asks.
pub(crate) const RESTORE_PERMISSION_MODE_META: &str = "fuigo/restorePermissionMode";
fn request_permission_mode_restore(meta: &mut Option<acp::Meta>, restore: bool) {
    if restore {
        meta.get_or_insert_with(acp::Meta::new)
            .insert(RESTORE_PERMISSION_MODE_META.into(), serde_json::Value::Bool(true));
    }
}
/// The shell re-parks a plan review after this load (`_meta["fuigo/planReviewRestoring"]`).
pub(crate) fn plan_review_restoring(meta: Option<&acp::Meta>) -> bool {
    meta.and_then(|m| m.get("fuigo/planReviewRestoring")).and_then(serde_json::Value::as_bool) == Some(true)
}
/// The mode the shell reports the loaded session runs in (`None`: it reported none, as for a foreign attach).
pub(crate) fn reported_permission_mode(meta: Option<&acp::Meta>) -> Option<PermissionModeKind> {
    meta?.get(RESTORE_PERMISSION_MODE_META)?.as_str().and_then(PermissionModeKind::from_canonical)
}
/// MCP discovery reads and parses several config sources (global and project, from `cwd` up to the repository root),
/// so it runs on the blocking pool rather than the UI thread or a tokio worker.
/// Session-open paths have no resolved per-vendor compat in scope; the default (all-on) preserves existing behavior.
pub(crate) async fn discover_mcp_servers(cwd: PathBuf) -> Vec<acp::McpServer> {
    discover_mcp_servers_with(cwd, |cwd| {
        fuigo_shell::util::config::load_mcp_servers(
            cwd,
            &fuigo_tools::types::compat::CompatConfig::default(),
        )
    })
    .await
}

/// [`discover_mcp_servers`] with an injectable loader (tests observe where the loader runs).
pub(crate) async fn discover_mcp_servers_with<F>(cwd: PathBuf, load: F) -> Vec<acp::McpServer>
where
    F: FnOnce(&Path) -> Vec<acp::McpServer> + Send + 'static,
{
    let started = std::time::Instant::now();
    let servers = tokio::task::spawn_blocking(move || load(&cwd))
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "mcp server discovery task failed");
            Vec::new()
        });
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        server_count = servers.len(),
        "mcp server discovery"
    );
    servers
}

pub(crate) fn execute(
    effect: Effect,
    tasks: &mut JoinSet<TaskResult>,
    acp_tx: &AcpAgentTx,
    cwd: &Path,
    session_flags: &SessionFlags,
    progress_tx: &tokio::sync::mpsc::UnboundedSender<RestoreProgressMsg>,
) -> (bool, EffectMeta) {
    let mut meta = EffectMeta::default();
    let effect_is_send_now = matches!(effect, Effect::SendPromptNow { .. });
    match effect {
        Effect::RegisterActiveSession { session_id, cwd } => {
            crate::app::signal_handler::set_current_session_id(Some(session_id.clone()));
            register_active_session_best_effort_in(
                &fuigo_config::fuigo_home(),
                fuigo_active_sessions::ActiveSession {
                    session_id,
                    pid: std::process::id(),
                    cwd,
                    opened_at: chrono::Utc::now(),
                    start_time: None,
                },
            );
        }
        Effect::UnregisterActiveSession { session_id } => {
            crate::app::signal_handler::set_current_session_id(None);
            unregister_active_session_best_effort(&session_id);
        }
        // Handled by `process_effects` on the event-loop thread (it owns the escape writer).
        Effect::ResetMouseReporting => {}
        Effect::Quit => {
            ulog::info("pager quit", None, None);
            return (true, meta);
        }
        Effect::SetWorkingDir { path } => {
            if let Err(e) = std::env::set_current_dir(&path) {
                tracing::warn!(error = %e, "change location: failed to set_current_dir");
            }
        }
        Effect::RunStatusLineCommand(run) => {
            tasks
                .spawn(async move {
                    let (id, outcome) = run.execute().await;
                    TaskResult::StatusLineCommandFinished {
                        id,
                        outcome,
                    }
                });
        }
        Effect::ScheduleClearAuthCopyFeedback { generation } => {
            tasks
                .spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    TaskResult::AuthCopyFeedbackTimeout {
                        generation,
                    }
                });
        }
        Effect::Logout => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    match send_logout(&tx, false).await {
                        Ok(None) => TaskResult::LogoutComplete,
                        Ok(Some(outcome)) => {
                            TaskResult::FluxRevoked { outcome, logged_out: true }
                        }
                        Err(error) => TaskResult::LogoutFailed { error },
                    }
                });
        }
        Effect::CancelAuth { request_seq } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move { send_auth_cancel(&tx, request_seq).await });
        }
        Effect::CheckSubscription { verify } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move { send_check_subscription(&tx, verify).await });
        }
        Effect::CreditLimitRecheck { agent_id } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move { send_credit_limit_recheck(&tx, agent_id).await });
        }
        Effect::SchedulePaywallCheck => {
            tasks
                .spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    TaskResult::PaywallCheckTick
                });
        }
        Effect::ScheduleGateVerifyTimeout { generation } => {
            tasks
                .spawn(async move {
                    tokio::time::sleep(crate::app::subscription::GATE_VERIFY_TIMEOUT)
                        .await;
                    TaskResult::GateVerifyTimeout {
                        generation,
                    }
                });
        }
        Effect::SwitchAccount { request_seq, method_id, use_oauth } => {
            let tx = acp_tx.clone();
            let abort_handle = tasks
                .spawn(async move {
                    if let Err(error) = send_logout(&tx, true).await {
                        return TaskResult::AuthFailed { request_seq, error };
                    }
                    send_authenticate(&tx, request_seq, method_id, use_oauth, false)
                        .await
                });
            meta.auth_abort_handle = Some((request_seq, abort_handle));
        }
        Effect::CreateSession {
            agent_id,
            cwd: session_cwd,
            model_id,
            permission_mode_override,
            preferred_session_id,
            chat_kind,
        } => {
            let tx = acp_tx.clone();
            #[allow(unused_mut)]
            let mut meta = session_flags.to_meta();
            apply_permission_mode_override(&mut meta, permission_mode_override);
            let is_chat_path = chat_kind || session_flags.chat_mode;
            finalize_chat_session_meta(&mut meta, is_chat_path);
            if let Some(ref mid) = model_id {
                meta.get_or_insert_with(acp::Meta::new)
                    .insert("modelId".into(), serde_json::json!(mid.0));
            }
            if let Some(ref sid) = preferred_session_id {
                meta.get_or_insert_with(acp::Meta::new)
                    .insert("sessionId".into(), serde_json::json!(sid));
            }
            if is_chat_path {
                scrub_chat_workspace_bind_meta(&mut meta);
            }
            let preferred_for_preflight = preferred_session_id.clone();
            tasks
                .spawn(async move {
                    if let Some(ref sid) = preferred_for_preflight {
                        let session_cwd_str = fuigo_paths::path_key(&session_cwd);
                        if let Err(e) = crate::app::session_startup::ensure_session_id_available(
                            sid,
                            &session_cwd_str,
                        ) {
                            return TaskResult::SessionFailed {
                                agent_id,
                                error: sanitize_user_error(&e.to_string()),
                            };
                        }
                    }
                    let mcp_servers = discover_mcp_servers(session_cwd.clone()).await;
                    let mcp_count = mcp_servers.len();
                    let _phase = startup::phase_scope(StartupPhase::SessionCreate);
                    ulog::info(
                        "session.create.start",
                        None,
                        Some(serde_json::json!({"mcp_server_count": mcp_count})),
                    );
                    let create_start = std::time::Instant::now();
                    let result = helpers::acp_send_bounded(
                            acp::NewSessionRequest::new(session_cwd.clone())
                                .mcp_servers(mcp_servers)
                                .meta(meta),
                            &tx,
                            "Session creation",
                        )
                        .await;
                    let create_elapsed_ms = create_start.elapsed().as_millis() as u64;
                    match result {
                        Ok(resp) => {
                            ulog::info(
                                "session.create.done",
                                Some(&resp.session_id.0),
                                Some(
                                    serde_json::json!({
                                "elapsed_ms": create_elapsed_ms,
                                "mcp_server_count": mcp_count,
                            }),
                                ),
                            );
                            TaskResult::SessionCreated {
                                agent_id,
                                session_id: resp.session_id,
                                models: resp.models,
                                scheduler_background_loops: parse_session_scheduler_background_loops(
                                    resp.meta.as_ref(),
                                ),
                            }
                        }
                        Err(e) => {
                            let error = acp_error_text(&e);
                            ulog::error(
                                "session.create.failed",
                                None,
                                Some(
                                    serde_json::json!({
                                "elapsed_ms": create_elapsed_ms,
                                "error": &error,
                            }),
                                ),
                            );
                            TaskResult::SessionFailed {
                                agent_id,
                                error: acp_error_user_text(&e),
                            }
                        }
                    }
                });
        }
        Effect::CreateWorktreeSession {
            agent_id,
            load_session_id,
            label,
            git_ref,
            model_id,
            permission_mode_override,
            at_turn,
            preferred_session_id,
            chat_kind,
        } => {
            let tx = acp_tx.clone();
            let cwd = cwd.to_path_buf();
            let mut meta = session_flags.to_meta();
            apply_permission_mode_override(&mut meta, permission_mode_override);
            finalize_chat_session_meta(&mut meta, chat_kind || session_flags.chat_mode);
            if let Some(ref mid) = model_id {
                meta.get_or_insert_with(acp::Meta::new)
                    .insert("modelId".into(), serde_json::json!(mid.0));
            }
            if load_session_id.is_none() && let Some(ref sid) = preferred_session_id {
                meta.get_or_insert_with(acp::Meta::new)
                    .insert("sessionId".into(), serde_json::json!(sid));
            }
            let restore_code = session_flags.restore_code;
            let resume_local_miss = session_flags.resume_local_miss.clone();
            let pinned_local_resume = session_flags.pinned_local_resume.clone();
            tracing::info!(
                ?restore_code,
                ?load_session_id,
                ?git_ref,
                "CreateWorktreeSession: restore_code, load_session_id, git_ref"
            );
            let spec = crate::app::worktree_session::WorktreeSpec { label, git_ref };
            tasks
                .spawn(async move {
                    use crate::app::worktree_session::{
                        create_worktree, new_worktree_id, resume_session_into_worktree,
                    };
                    if let Some(sid) = load_session_id {
                        let local_miss = resume_local_miss
                            .as_deref()
                            .filter(|t| *t == sid);
                        let pinned_cwd = pinned_local_resume.as_ref()
                            .filter(|(id, _)| id == &sid).map(|(_, project)| project.as_path());
                        let _phase = startup::phase_scope(StartupPhase::SessionCreate);
                        return match resume_session_into_worktree(
                            &tx,
                            pinned_cwd.unwrap_or(&cwd),
                            &spec,
                            &sid,
                            restore_code,
                            at_turn.map(|n| n.saturating_sub(1)),
                            local_miss,
                            pinned_cwd.is_some(),
                        )
                        .await
                        {
                            Ok(resumed) => TaskResult::WorktreeForked {
                                agent_id,
                                session_id: acp::SessionId::new(resumed.session_id),
                                worktree_path: resumed.worktree_root,
                                session_cwd: resumed.session_cwd,
                                code_restored: resumed.code_restored,
                                restore_summary: resumed.restore_summary,
                                restore_degree: resumed.restore_degree,
                                resume_session_id: Some(sid),
                                copy_notice: resumed.copy_notice,
                            },
                            Err(e) => TaskResult::WorktreeSessionFailed {
                                agent_id,
                                error: e.0,
                            },
                        };
                    }
                    let worktree_id = new_worktree_id(preferred_session_id.as_deref());
                    let created = match create_worktree(&tx, &cwd, &spec, &worktree_id).await {
                        Ok(created) => created,
                        Err(e) => {
                            return TaskResult::WorktreeSessionFailed {
                                agent_id,
                                error: e.0,
                            };
                        }
                    };
                    let worktree_root = created.worktree_root;
                    let session_cwd = created.session_cwd;
                    let copy_notice = created.copy_notice;
                    if let Some(ref sid) = preferred_session_id {
                        let session_cwd_str = fuigo_paths::path_key(&session_cwd);
                        if let Err(e) = crate::app::session_startup::ensure_session_id_available(
                            sid,
                            &session_cwd_str,
                        ) {
                            return TaskResult::WorktreeSessionFailed {
                                agent_id,
                                error: sanitize_user_error(&e.to_string()),
                            };
                        }
                    }
                    let mcp_servers = discover_mcp_servers(session_cwd.clone()).await;
                    let _phase = startup::phase_scope(StartupPhase::SessionCreate);
                    let result = helpers::acp_send_bounded(
                            acp::NewSessionRequest::new(session_cwd.clone())
                                .mcp_servers(mcp_servers)
                                .meta(meta),
                            &tx,
                            "Worktree session creation",
                        )
                        .await;
                    match result {
                        Ok(resp) => {
                            TaskResult::WorktreeSessionCreated {
                                agent_id,
                                session_id: resp.session_id,
                                worktree_path: worktree_root,
                                session_cwd,
                                models: resp.models,
                                scheduler_background_loops: parse_session_scheduler_background_loops(
                                    resp.meta.as_ref(),
                                ),
                                copy_notice,
                            }
                        }
                        Err(e) => {
                            TaskResult::WorktreeSessionFailed {
                                agent_id,
                                error: sanitize_user_error(
                                    &format!(
                            "couldn't create session in worktree: {}", acp_error_text(&e)
                        ),
                                ),
                            }
                        }
                    }
                });
        }
        Effect::LoadSession { agent_id, session_id, session_cwd, chat_kind, attempt } => {
            let tx = acp_tx.clone();
            let mut meta = session_flags.to_meta();
            meta.get_or_insert_with(acp::Meta::new)
                .insert(fuigo_shell::leader::protocol::PAGER_REPLAY_META.into(), true.into());
            let is_chat_path = chat_kind || session_flags.chat_mode;
            finalize_chat_session_meta(&mut meta, is_chat_path);
            if let Some(rc) = session_flags.restore_code {
                meta.get_or_insert_with(acp::Meta::new)
                    .insert("fuigo/restore_code".into(), serde_json::Value::Bool(rc));
            }
            let cwd = session_cwd.unwrap_or_else(|| cwd.to_path_buf());
            if session_flags.pinned_local_resume.as_ref().is_some_and(|(id, project)| id == &session_id && project == &cwd) {
                meta.get_or_insert_with(acp::Meta::new).insert(
                    fuigo_shell::session::persistence::PINNED_LOCAL_RESUME_META.into(),
                    serde_json::Value::Bool(true),
                );
            }
            let acp_session_id = acp::SessionId::new(session_id);
            request_permission_mode_restore(
                &mut meta,
                !session_flags.permission_mode_from_cli && !is_chat_path,
            );
            tasks
                .spawn(async move {
                    let mcp_servers = discover_mcp_servers(cwd.clone()).await;
                    let _phase = startup::phase_scope(StartupPhase::SessionCreate);
                    ulog::info("session.load.start", Some(&acp_session_id.0), None);
                    let load_started = std::time::Instant::now();
                    let result = helpers::acp_send_bounded(
                            acp::LoadSessionRequest::new(
                                    acp_session_id.clone(),
                                    cwd.clone(),
                                )
                                .mcp_servers(mcp_servers.clone())
                                .meta(meta.clone()),
                            &tx,
                            "Session loading",
                        )
                        .await;
                    let load_elapsed_ms = load_started.elapsed().as_millis() as u64;
                    tracing::info!(
                    session_id = %acp_session_id.0,
                    elapsed_ms = load_elapsed_ms,
                    ok = result.is_ok(),
                    "load_session: acp load_session completed"
                );
                    match result {
                        Ok(resp) => {
                            ulog::info(
                                "session.load.done",
                                Some(&acp_session_id.0),
                                Some(serde_json::json!({"elapsed_ms": load_elapsed_ms})),
                            );
                            let (code_restored, restore_summary, restore_degree) = parse_session_load_restore_meta(
                                resp.meta.as_ref(),
                            );
                            let running_prompt_id = parse_session_load_running_prompt_id(
                                resp.meta.as_ref(),
                            );
                            let reload_owed = super::folder_trust_reload::owed_in_meta(resp.meta.as_ref());
                            let loaded = TaskResult::SessionLoaded {
                                agent_id,
                                session_id: acp_session_id,
                                models: resp.models,
                                code_restored,
                                restore_summary,
                                restore_degree,
                                running_prompt_id,
                                scheduler_background_loops: parse_session_scheduler_background_loops(
                                    resp.meta.as_ref(),
                                ),
                                attempt,
                                restored_permission_mode: reported_permission_mode(resp.meta.as_ref()),
                                plan_review_restoring: plan_review_restoring(resp.meta.as_ref()),
                            };
                            if reload_owed {
                                TaskResult::FolderTrustReloadOwed { loaded: Box::new(loaded) }
                            } else {
                                loaded
                            }
                        }
                        Err(e) => {
                            let error = acp_error_text(&e);
                            ulog::error(
                                "session.load.failed",
                                Some(&acp_session_id.0),
                                Some(
                                    serde_json::json!({"elapsed_ms": load_elapsed_ms, "error": &error}),
                                ),
                            );
                            TaskResult::SessionLoadFailed {
                                agent_id,
                                session_id: acp_session_id,
                                error: sanitize_user_error_whole(&error),
                                attempt,
                            }
                        }
                    }
                });
        }
        Effect::FolderTrustClose { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                let close = acp_send(acp::CloseSessionRequest::new(session_id.clone()), &tx);
                let outcome = match tokio::time::timeout(super::folder_trust_reload::CLOSE_WAIT, close).await {
                    Ok(Ok(resp)) => Ok(super::folder_trust_reload::close_outcome(resp.meta.as_ref())),
                    Ok(Err(e)) => Err(acp_error_user_text(&e)),
                    Err(_elapsed) => Err(super::folder_trust_reload::CLOSE_NO_ANSWER.to_owned()),
                };
                TaskResult::FolderTrustClosed { agent_id, session_id, outcome }
            });
        }
        Effect::FolderTrustLoad { agent_id, session_id, cwd, meta, generation } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                let mcp_servers = discover_mcp_servers(cwd.clone()).await;
                let mut meta = meta.as_object().cloned().unwrap_or_default();
                meta.insert(fuigo_shell::leader::protocol::PAGER_REPLAY_META.into(), true.into());
                let result = helpers::acp_send_bounded(
                    acp::LoadSessionRequest::new(session_id.clone(), cwd)
                        .mcp_servers(mcp_servers)
                        .meta(Some(meta)),
                    &tx,
                    "Session reload",
                )
                .await
                .map(|resp| plan_review_restoring(resp.meta.as_ref()))
                .map_err(|e| acp_error_user_text(&e));
                TaskResult::FolderTrustLoaded { agent_id, session_id, generation, result }
            });
        }
        Effect::ScanForeignSessions { cwd, compat, fuigo_home, coordinator, seq } => {
            if coordinator.latest_seq() != seq {
                return (false, meta);
            }
            let semaphore = coordinator.semaphore();
            let latest_seq = coordinator.latest_seq_handle();
            let abort_handle = tasks
                .spawn(async move {
                    let Ok(permit) = semaphore.acquire_owned().await else {
                        return TaskResult::ForeignSessionsScanned {
                            entries: Vec::new(),
                            seq,
                        };
                    };
                    if latest_seq.load(std::sync::atomic::Ordering::Acquire) != seq {
                        return TaskResult::ForeignSessionsScanned {
                            entries: Vec::new(),
                            seq,
                        };
                    }
                    let enabled = crate::app::foreign_sessions::gated_sources_async(
                            compat,
                            &fuigo_home,
                        )
                        .await;
                    if latest_seq.load(std::sync::atomic::Ordering::Acquire) != seq
                        || !(enabled.claude || enabled.codex || enabled.cursor)
                    {
                        return TaskResult::ForeignSessionsScanned {
                            entries: Vec::new(),
                            seq,
                        };
                    }
                    let summaries = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            fuigo_foreign_sessions::scan_foreign_sessions(
                                &cwd,
                                enabled,
                            )
                        })
                        .await
                        .unwrap_or_else(|error| {
                            tracing::warn!(%error, "foreign session scan task failed");
                            Vec::new()
                        });
                    let entries = summaries
                        .into_iter()
                        .map(crate::app::foreign_sessions::map_summary)
                        .collect();
                    TaskResult::ForeignSessionsScanned {
                        entries,
                        seq,
                    }
                });
            coordinator.install_abort_handle(seq, abort_handle);
        }
        Effect::CanonicalizeForeignResumeCwd { requested_cwd, launch_token } => {
            tasks
                .spawn(async move {
                    let cwd_for_task = requested_cwd.clone();
                    let canonical_cwd = tokio::task::spawn_blocking(move || {
                            dunce::canonicalize(cwd_for_task).ok()
                        })
                        .await
                        .unwrap_or_else(|error| {
                            tracing::warn!(%error, "foreign resume cwd canonicalization task failed");
                            None
                        });
                    TaskResult::ForeignResumeCwdCanonicalized {
                        requested_cwd,
                        canonical_cwd,
                        launch_token,
                    }
                });
        }
        Effect::DetectForeignResumeHint {
            canonical_cwd,
            compat,
            fuigo_home,
            launch_token,
        } => {
            tasks
                .spawn(async move {
                    let cwd_for_scan = canonical_cwd.clone();
                    let recent = crate::app::foreign_sessions::with_gated_sources_async(
                            compat,
                            &fuigo_home,
                            |enabled| async move {
                                tokio::task::spawn_blocking(move || fuigo_foreign_sessions::most_recent_foreign_session(
                                        &cwd_for_scan,
                                        enabled,
                                        crate::app::foreign_sessions::RESUME_HINT_WINDOW,
                                    ))
                                    .await
                                    .unwrap_or_else(|error| {
                                        tracing::warn!(%error, "foreign resume detection task failed");
                                        None
                                    })
                            },
                        )
                        .await
                        .flatten();
                    TaskResult::ForeignResumeHintDetected {
                        canonical_cwd,
                        launch_token,
                        hint: recent,
                    }
                });
        }
        Effect::FetchSessionList {
            host,
            generation,
            query,
            seq,
            kind_filter,
            headless_policy,
        } => {
            let tx = acp_tx.clone();
            let cwd = cwd.to_path_buf();
            tasks
                .spawn(async move {
                    let mut params = serde_json::json!({
                    "cwd": fuigo_paths::path_key(&cwd),
                    "limit": 30,
                    "headless": headless_policy.as_wire_str(),
                });
                    if let Some(q) = &query {
                        params["query"] = serde_json::Value::String(q.clone());
                    } else {
                        params["allowRelax"] = serde_json::Value::Bool(true);
                    }
                    if let Some(kinds) = &kind_filter {
                        params["_meta"] = serde_json::json!({
                        "fuigo/facetFilters": { "kind": kinds },
                    });
                        tracing::info!(
                        target: "fuigo.pager.workspace_mode",
                        event = "session_list_fetch",
                        kind_filter = ?kinds,
                        query = ?query,
                        ?host,
                        generation,
                        seq,
                        "FetchSessionList with kind facet filter"
                    );
                    }
                    let request = acp::ExtRequest::new(
                        "fuigo/session/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize session list params")
                            .into(),
                    );
                    let result = acp_send(request, &tx).await;
                    match result {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            if let Some(err) = wrapper.get("error") {
                                return TaskResult::SessionListFailed {
                                    host,
                                    generation,
                                    error: err.as_str().unwrap_or("unknown error").to_string(),
                                    seq,
                                    query,
                                };
                            }
                            let payload = wrapper.get("result").unwrap_or(&wrapper);
                            let sessions = parse_session_picker_entries(payload);
                            let partial = parse_session_list_partial(payload);
                            let scope = parse_session_list_scope(payload);
                            TaskResult::SessionListLoaded {
                                host,
                                generation,
                                sessions,
                                partial,
                                scope,
                                seq,
                                query,
                            }
                        }
                        Err(e) => {
                            TaskResult::SessionListFailed {
                                host,
                                generation,
                                error: sanitize_user_error(&acp_error_text(&e)),
                                seq,
                                query,
                            }
                        }
                    }
                });
        }
        Effect::DebounceSessionSearch { host, generation, query, seq } => {
            tasks
                .spawn(async move {
                    tokio::time::sleep(
                            std::time::Duration::from_millis(SESSION_SEARCH_DEBOUNCE_MS),
                        )
                        .await;
                    TaskResult::SessionSearchDebounceExpired {
                        host,
                        generation,
                        query,
                        seq,
                    }
                });
        }
        Effect::FetchRoster => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/sessions/list",
                        serde_json::value::to_raw_value(&serde_json::json!({}))
                            .expect("serialize roster list params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let parsed = crate::app::roster::parse_roster_list_response(
                                resp.0.get(),
                            );
                            match parsed {
                                Some(r) => {
                                    TaskResult::RosterLoaded {
                                        sessions: r.sessions,
                                    }
                                }
                                None => {
                                    tracing::warn!("failed to parse fuigo/sessions/list response");
                                    TaskResult::RosterFailed {
                                        error: "parse error".to_string(),
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            TaskResult::RosterFailed {
                                error: sanitize_user_error(&acp_error_text(&e)),
                            }
                        }
                    }
                });
        }
        Effect::FetchDashboardSessions => {
            let tx = acp_tx.clone();
            let cwd = cwd.to_path_buf();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "cwd": fuigo_paths::path_key(&cwd),
                    "limit": 30,
                    "headless": fuigo_shell::session::unified_list::HeadlessPolicy::Exclude
                        .as_wire_str(),
                });
                    let request = acp::ExtRequest::new(
                        "fuigo/session/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize session list params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            if wrapper.get("error").is_some() {
                                return TaskResult::DashboardSessionsLoaded {
                                    sessions: vec![],
                                };
                            }
                            let payload = wrapper.get("result").unwrap_or(&wrapper);
                            let sessions = parse_session_picker_entries(payload)
                                .iter()
                                .map(session_picker_entry_to_roster)
                                .collect();
                            TaskResult::DashboardSessionsLoaded {
                                sessions,
                            }
                        }
                        Err(_) => {
                            TaskResult::DashboardSessionsLoaded {
                                sessions: vec![],
                            }
                        }
                    }
                });
        }
        Effect::FetchDashboardRegistry => {
            tasks.spawn(async {
                TaskResult::DashboardRegistry(fuigo_shell::agent::registry_rosters().await.unwrap_or_default())
            });
        }
        Effect::StopRemote { host, session_id } => {
            tasks.spawn(async move {
                TaskResult::RemoteStopped(fuigo_shell::agent::registry_stop(&host, &session_id).await.unwrap_or(false))
            });
        }
        Effect::RemoteTail { address, change, cwd } => {
            tasks.spawn_blocking(move || {
                let tail = super::roster::remote_tail(&fuigo_config::fuigo_home(), address.session_id(), &cwd);
                TaskResult::RemoteTail(address, change, tail)
            });
        }
        Effect::PhonePeek { device, ticket, session, cwd } => {
            tasks.spawn_blocking(move || {
                let tail = super::roster::remote_tail(&fuigo_config::fuigo_home(), &session, &cwd);
                TaskResult::PhonePeek { device, ticket, session, tail }
            });
        }
        Effect::PhoneRevoke { home, rows } => {
            tasks.spawn_blocking(move || {
                let store = fuigo_shell::phone::devices::DeviceStore::new(&home);
                let mut removed = 0;
                for (sub, id) in rows {
                    if let Err(error) = store.revoke(sub, &id) {
                        return TaskResult::PhoneRevoked(Err(error.to_string()));
                    }
                    removed += 1;
                }
                TaskResult::PhoneRevoked(Ok(removed))
            });
        }
        Effect::PhoneMachines { home, write } => {
            tasks.spawn_blocking(move || {
                TaskResult::PhoneMachines(crate::phone::remote::write_machines(&home, write))
            });
        }
        Effect::DashboardRepos(paths) => {
            tasks.spawn_blocking(move || {
                TaskResult::DashboardRepos(paths.into_iter().map(|cwd| {
                    let (key, name) = fuigo_shell::agent::repo_of(&cwd);
                    (cwd, key.map(|k| (k, name.unwrap_or_default())))
                }).collect())
            });
        }
        Effect::SyncDashboardSeen { mut store, marks, grouping } => {
            tasks.spawn_blocking(move || {
                let seen = super::roster::sync_seen(&mut store, marks, grouping).map_err(|e| e.to_string());
                TaskResult::DashboardSeen { store, seen }
            });
        }
        Effect::CheckSessionOwner { session_id } => {
            tasks
                .spawn(async move {
                    TaskResult::SessionOwnerChecked {
                        owner: crate::app::roster::session_owner(&session_id).await,
                        session_id,
                    }
                });
        }
        Effect::LoadWorkspaceSnapshot { db_path } => {
            tasks
                .spawn(async move {
                    match tokio::task::spawn_blocking(move || {
                            let store = fuigo_dashboard_store::WorkspaceStore::open(
                                &db_path,
                            )?;
                            let snapshot = store.snapshot()?;
                            Ok::<
                                _,
                                fuigo_dashboard_store::StoreError,
                            >((store, snapshot))
                        })
                        .await
                    {
                        Ok(Ok((store, snapshot))) => {
                            TaskResult::WorkspaceSnapshotLoaded {
                                store,
                                snapshot,
                            }
                        }
                        Ok(Err(error)) => {
                            TaskResult::WorkspaceSnapshotFailed {
                                error: error.to_string(),
                            }
                        }
                        Err(error) => {
                            TaskResult::WorkspaceSnapshotFailed {
                                error: format!("workspace loader task failed: {error}"),
                            }
                        }
                    }
                });
        }
        Effect::UpsertWorkspaceMembers { store, members } => {
            let db_path = store.path().to_path_buf();
            tasks
                .spawn(async move {
                    match tokio::task::spawn_blocking(move || {
                            let mut store = store;
                            let mut failures = Vec::new();
                            for member in members.iter().cloned() {
                                let session_id = member.key.session_id.to_string();
                                if let Err(error) = store.insert_member(member) {
                                    let retryable = matches!(
                                &error,
                                fuigo_dashboard_store::StoreError::Busy { .. }
                            );
                                    failures
                                        .push(WorkspaceMemberUpsertFailure {
                                            session_id,
                                            error: error.to_string(),
                                            retryable,
                                        });
                                }
                            }
                            let snapshot = store
                                .snapshot()
                                .map_err(|error| error.to_string());
                            (store, snapshot, failures, members)
                        })
                        .await
                    {
                        Ok((store, snapshot, failures, attempted)) => {
                            TaskResult::WorkspaceMembersUpserted {
                                store,
                                snapshot,
                                failures,
                                attempted,
                            }
                        }
                        Err(error) => {
                            TaskResult::WorkspaceMembersUpsertTaskFailed {
                                db_path,
                                error: format!("workspace writer task failed: {error}"),
                            }
                        }
                    }
                });
        }
        Effect::RestoreAndLoadSession { agent_id, session_id, session_cwd: _ } => {
            use fuigo_shell::agent::session_registry_client::SessionRegistryClient;
            use fuigo_shell::session::restore::restore_session_with_storage;
            let setup_started = std::time::Instant::now();
            let raw_config = fuigo_shell::config::load_effective_config();
            let setup = raw_config
                .ok()
                .and_then(|raw| {
                    let cfg = fuigo_shell::agent::config::Config::new_from_toml_cfg(
                            &raw,
                        )
                        .ok()?;
                    let proxy_base = cfg.endpoints.proxy_url();
                    let deployment_key = cfg.endpoints.deployment_key.clone();
                    let alpha_test_key = cfg.endpoints.alpha_test_key.clone();
                    let auth_manager = crate::app::session_startup::pre_acp_auth_manager(
                        &cfg,
                    );
                    let registry = SessionRegistryClient::new(&proxy_base, String::new())
                        .with_deployment_key(deployment_key.clone())
                        .with_alpha_test_key(alpha_test_key.clone())
                        .with_session_id(session_id.clone())
                        .with_auth(auth_manager.clone());
                    let storage = fuigo_shell::auth::credential_provider::build_storage_client_for_proxy(
                        &proxy_base,
                        deployment_key,
                        alpha_test_key,
                        Some(auth_manager.clone()),
                        None,
                        Some(session_id.clone()),
                        "fuigo-pager",
                    );
                    Some((auth_manager, registry, storage))
                });
            tracing::info!(
                elapsed_ms = setup_started.elapsed().as_millis() as u64,
                ok = setup.is_some(),
                "restore: auth/client setup"
            );
            let target_cwd = cwd.to_path_buf();
            let ptx = progress_tx.clone();
            tasks
                .spawn(async move {
                    let Some((auth_manager, registry_client, storage_client)) = setup
                    else {
                        return TaskResult::SessionRestoreFailed {
                            agent_id,
                            error: "Failed to load configuration.".into(),
                        };
                    };
                    let _ = auth_manager.auth().await;
                    let progress: Option<
                        fuigo_shell::session::restore::ProgressCallback,
                    > = {
                        use fuigo_shell::session::restore::{PhaseStep, RestorePhase};
                        Some(
                            Box::new(move |event| {
                                let msg = match (event.phase, event.step) {
                                    (RestorePhase::Download, PhaseStep::Start) => {
                                        Some("Downloading session archives...".to_string())
                                    }
                                    (RestorePhase::Download, PhaseStep::End) => {
                                        Some(
                                            format!(
                                "Downloads finished ({}).",
                                format_restore_elapsed(event.elapsed),
                            ),
                                        )
                                    }
                                    (RestorePhase::Codebase, PhaseStep::Start) => {
                                        Some("Restoring code...".to_string())
                                    }
                                    (RestorePhase::Codebase, PhaseStep::End) => {
                                        event
                                            .detail
                                            .as_ref()
                                            .map(|detail| format!("Code restored ({detail})."))
                                    }
                                    (RestorePhase::Memory, PhaseStep::Start) => {
                                        Some("Restoring memory...".to_string())
                                    }
                                    (RestorePhase::SessionState, PhaseStep::Start) => {
                                        Some("Restoring session state...".to_string())
                                    }
                                    (RestorePhase::SessionState, PhaseStep::End) => {
                                        event
                                            .detail
                                            .as_ref()
                                            .map(|detail| format!("Session state restored ({detail})."))
                                    }
                                    (RestorePhase::Finalize, _) => {
                                        let elapsed_secs = event.elapsed.as_secs();
                                        let status = if event.incomplete {
                                            "Restore incomplete"
                                        } else {
                                            "Restore complete"
                                        };
                                        Some(format!(
                                            "{status} ({}).",
                                            crate::views::dock::fmt_elapsed(elapsed_secs)
                                        ))
                                    }
                                    _ => None,
                                };
                                if let Some(text) = msg {
                                    let _ = ptx
                                        .send(RestoreProgressMsg {
                                            agent_id,
                                            message: text,
                                        });
                                }
                            }),
                        )
                    };
                    let cwd_str = fuigo_paths::path_key(&target_cwd);
                    match restore_session_with_storage(
                            &registry_client,
                            &storage_client,
                            &session_id,
                            &cwd_str,
                            fuigo_shell::session::restore::RestoreSessionOpts {
                                turn_override: None,
                                progress,
                                restore_code: true,
                            },
                        )
                        .await
                    {
                        Ok(result) => {
                            let effective_id = if result.local_session_id.is_empty() {
                                session_id
                            } else {
                                result.local_session_id
                            };
                            TaskResult::SessionRestored {
                                agent_id,
                                local_session_id: effective_id,
                            }
                        }
                        Err(e) => {
                            TaskResult::SessionRestoreFailed {
                                agent_id,
                                error: format!("{e:#}"),
                            }
                        }
                    }
                });
        }
        Effect::LoadCardDetail { host, generation, source, session_id, cwd, seq } => {
            tasks
                .spawn(async move {
                    use crate::app::app_view::CardDetail;
                    let result_session_id = session_id.clone();
                    let detail = tokio::task::spawn_blocking(move || {
                            let info = fuigo_shell::session::info::Info {
                                id: acp::SessionId::new(session_id),
                                cwd,
                            };
                            #[allow(clippy::disallowed_methods, reason = "read-only: reads chat_history.jsonl for the session card stats")]
                            let history_path = fuigo_shell::session::persistence::session_dir(
                                    &info,
                                )
                                .join("chat_history.jsonl");
                            let first_prompt_preview = extract_first_user_prompt(&info)
                                .unwrap_or_default();
                            let (turn_count, tool_call_count) = count_chat_history_stats(
                                &history_path,
                            );
                            CardDetail {
                                turn_count,
                                tool_call_count,
                                first_prompt_preview,
                            }
                        })
                        .await
                        .unwrap_or(CardDetail {
                            turn_count: 0,
                            tool_call_count: 0,
                            first_prompt_preview: String::new(),
                        });
                    TaskResult::CardDetailLoaded {
                        host,
                        generation,
                        source,
                        session_id: result_session_id,
                        seq,
                        detail,
                    }
                });
        }
        Effect::SendPrompt {
            agent_id,
            session_id,
            text,
            prompt_id,
            skill_token_ranges,
        } => {
            let tx = acp_tx.clone();
            let screen_mode = session_flags.screen_mode_label;
            let is_api_key_auth = session_flags.is_api_key_auth;
            tasks
                .spawn(async move {
                    ulog::info(
                        "prompt.acp_send.start",
                        Some(&session_id.0),
                        Some(
                            serde_json::json!({
                        "kind": "text",
                        "len": text.text.len(),
                        "prompt_id": prompt_id,
                    }),
                        ),
                    );
                    let send_start = std::time::Instant::now();
                    let prompt = vec![plain_prompt_content_block(text, &skill_token_ranges)];
                    let req = acp::PromptRequest::new(session_id.clone(), prompt)
                        .meta(
                            prompt_request_meta(&prompt_id, screen_mode)
                                .as_object()
                                .cloned(),
                        );
                    let result = acp_send(req, &tx).await;
                    let send_elapsed_ms = send_start.elapsed().as_millis() as u64;
                    ulog::info(
                        "prompt.acp_send.done",
                        Some(&session_id.0),
                        Some(
                            serde_json::json!({
                        "kind": "text",
                        "elapsed_ms": send_elapsed_ms,
                        "ok": result.is_ok(),
                        "prompt_id": prompt_id,
                    }),
                        ),
                    );
                    log_prompt_result(&session_id, &result);
                    let http_status = result
                        .as_ref()
                        .err()
                        .and_then(http_status_from_error);
                    let verdicts = result
                        .as_ref()
                        .err()
                        .and_then(fuigo_shell::sampling::error_verdicts::error_verdicts_from_error);
                    TaskResult::PromptResponse {
                        agent_id,
                        result: result
                            .map_err(|e| format_acp_error(&e, is_api_key_auth)),
                        http_status,
                        verdicts,
                        prompt_id: Some(prompt_id),
                    }
                });
        }
        Effect::SendPromptBlocks { agent_id, session_id, blocks, prompt_id }
        | Effect::SendPromptNow { agent_id, session_id, blocks, prompt_id } => {
            let send_now = effect_is_send_now;
            let screen_mode = session_flags.screen_mode_label;
            let is_api_key_auth = session_flags.is_api_key_auth;
            let block_count = blocks.len();
            let send_start = std::time::Instant::now();
            let mut meta = prompt_request_meta(&prompt_id, screen_mode);
            if send_now && let Some(map) = meta.as_object_mut() {
                map.insert("sendNow".into(), serde_json::Value::Bool(true));
            }
            let requeue_blocks = send_now.then(|| blocks.clone());
            let req = acp::PromptRequest::new(session_id.clone(), blocks)
                .meta(meta.as_object().cloned());
            // The local send and queued interjects enter the channel in click order.
            let reply = acp_enqueue(req, acp_tx);
            tasks
                .spawn(async move {
                    ulog::info(
                        "prompt.acp_send.start",
                        Some(&session_id.0),
                        Some(
                            serde_json::json!({
                        "kind": if send_now { "send_now" } else { "blocks" },
                        "block_count": block_count,
                        "prompt_id": crate::app::agent::loggable_prompt_id(&prompt_id),
                    }),
                        ),
                    );
                    let result = reply.await;
                    let send_elapsed_ms = send_start.elapsed().as_millis() as u64;
                    ulog::info(
                        "prompt.acp_send.done",
                        Some(&session_id.0),
                        Some(
                            serde_json::json!({
                        "kind": if send_now { "send_now" } else { "blocks" },
                        "elapsed_ms": send_elapsed_ms,
                        "ok": result.is_ok(),
                        "prompt_id": crate::app::agent::loggable_prompt_id(&prompt_id),
                    }),
                        ),
                    );
                    log_prompt_result(&session_id, &result);
                    let http_status = result.as_ref().err().and_then(http_status_from_error);
                    let verdicts = result
                        .as_ref()
                        .err()
                        .and_then(fuigo_shell::sampling::error_verdicts::error_verdicts_from_error);
                    if let (Some(blocks), Err(error)) = (requeue_blocks, &result) {
                        let committed = error.data.as_ref().and_then(|data| data.get("promptCommitted"))
                            == Some(&serde_json::Value::Bool(true));
                        let delivery_unknown = error.message.contains(
                            crate::acp::leader_bridge::LOST_REQUEST_ERROR_MESSAGE,
                        ) || fuigo_acp_lib::acp_channel_failure(error)
                            == Some(fuigo_acp_lib::AcpChannelFailure::RecvFailed);
                        return TaskResult::SendPromptNowFailed {
                            agent_id,
                            session_id,
                            prompt_id,
                            error: format_acp_error(error, is_api_key_auth),
                            http_status,
                            verdicts,
                            blocks: (!committed && !delivery_unknown).then_some(blocks),
                        };
                    }
                    TaskResult::PromptResponse {
                        agent_id,
                        result: result
                            .map_err(|e| format_acp_error(&e, is_api_key_auth)),
                        http_status,
                        verdicts,
                        prompt_id: Some(prompt_id),
                    }
                });
        }
        Effect::SendBashCommand { agent_id, session_id, command, prompt_id } => {
            let tx = acp_tx.clone();
            let screen_mode = session_flags.screen_mode_label;
            let is_api_key_auth = session_flags.is_api_key_auth;
            tasks
                .spawn(async move {
                    use fuigo_shell::extensions::prompt_meta::PromptBlockMeta;
                    ulog::info(
                        "prompt.acp_send.start",
                        Some(&session_id.0),
                        Some(
                            serde_json::json!({
                        "kind": "bash",
                        "len": command.len(),
                        "prompt_id": prompt_id,
                    }),
                        ),
                    );
                    let send_start = std::time::Instant::now();
                    let meta = PromptBlockMeta::bash(&command);
                    let prompt = vec![acp::ContentBlock::Text(
                    acp::TextContent::new(command).meta(
                        serde_json::to_value(&meta)
                            .expect("PromptBlockMeta serializes")
                            .as_object()
                            .cloned(),
                    ),
                )];
                    let req = acp::PromptRequest::new(session_id.clone(), prompt)
                        .meta(
                            prompt_request_meta(&prompt_id, screen_mode)
                                .as_object()
                                .cloned(),
                        );
                    let result = acp_send(req, &tx).await;
                    let send_elapsed_ms = send_start.elapsed().as_millis() as u64;
                    ulog::info(
                        "prompt.acp_send.done",
                        Some(&session_id.0),
                        Some(
                            serde_json::json!({
                        "kind": "bash",
                        "elapsed_ms": send_elapsed_ms,
                        "ok": result.is_ok(),
                        "prompt_id": prompt_id,
                    }),
                        ),
                    );
                    log_prompt_result(&session_id, &result);
                    let http_status = result
                        .as_ref()
                        .err()
                        .and_then(http_status_from_error);
                    let verdicts = result
                        .as_ref()
                        .err()
                        .and_then(fuigo_shell::sampling::error_verdicts::error_verdicts_from_error);
                    TaskResult::PromptResponse {
                        agent_id,
                        result: result
                            .map_err(|e| format_acp_error(&e, is_api_key_auth)),
                        http_status,
                        verdicts,
                        prompt_id: Some(prompt_id),
                    }
                });
        }
        Effect::CancelTurn {
            session_id,
            cancel_subagents,
            trigger,
            rewind_prompt_id,
        } => {
            let tx = acp_tx.clone();
            let trigger_str = trigger.map(|t| t.as_wire_str());
            tasks
                .spawn(async move {
                    ulog::info(
                        "cancel.acp_send.start",
                        Some(&session_id.0),
                        Some(
                            serde_json::json!({
                        "cancel_subagents": cancel_subagents,
                        "trigger": trigger_str,
                        "rewind_if_no_output": rewind_prompt_id.is_some(),
                        "rewind_prompt_id": rewind_prompt_id.as_deref(),
                    }),
                        ),
                    );
                    let send_start = std::time::Instant::now();
                    let mut meta = serde_json::json!({ "cancelSubagents": cancel_subagents });
                    if let Some(t) = trigger_str {
                        meta[crate::app::turn_completion::CANCEL_TRIGGER_KEY] = t.into();
                    }
                    if let Some(pid) = rewind_prompt_id {
                        meta["rewindIfNoOutput"] = true.into();
                        meta["rewindIfPristine"] = true.into();
                        meta["promptId"] = pid.into();
                    }
                    let req = acp::CancelNotification::new(session_id.clone())
                        .meta(meta.as_object().cloned());
                    let result = acp_send(req, &tx).await;
                    ulog::info(
                        "cancel.acp_send.done",
                        Some(&session_id.0),
                        Some(
                            serde_json::json!({
                        "ok": result.is_ok(),
                        "elapsed_ms": send_start.elapsed().as_millis() as u64,
                    }),
                        ),
                    );
                    if let Err(e) = result {
                        tracing::warn!("Failed to send cancel notification: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::TogglePlanMode { session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                });
                    let notification = acp::ExtNotification::new(
                        "fuigo/toggle_plan_mode",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize toggle_plan_mode params")
                            .into(),
                    );
                    if let Err(e) = acp_send(notification, &tx).await {
                        tracing::warn!("Failed to send toggle_plan_mode notification: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::QueueRemove { session_id, id, expected_version } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "id": id,
                    "expectedVersion": expected_version,
                });
                    let notification = acp::ExtNotification::new(
                        "fuigo/queue/remove",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize queue/remove params")
                            .into(),
                    );
                    if let Err(e) = acp_send(notification, &tx).await {
                        tracing::warn!("Failed to send queue/remove notification: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        effect @ (Effect::QueueReorder { .. } | Effect::ResumeStoppedQueue { .. }) => {
            let params = match effect {
                Effect::QueueReorder { session_id, ordered_ids } => serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "orderedIds": ordered_ids,
                }),
                Effect::ResumeStoppedQueue { session_id } => serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "resumeStopped": true,
                }),
                _ => unreachable!(),
            };
            let notification = acp::ExtNotification::new(
                "fuigo/queue/reorder",
                serde_json::value::to_raw_value(&params)
                    .expect("serialize queue/reorder params")
                    .into(),
            );
            let reply = acp_enqueue(notification, acp_tx);
            tasks.spawn(async move {
                if let Err(e) = reply.await {
                    tracing::warn!("Failed to send queue/reorder notification: {}", acp_error_text(&e));
                }
                TaskResult::CancelComplete
            });
        }
        Effect::QueueClear { session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                });
                    let notification = acp::ExtNotification::new(
                        "fuigo/queue/clear",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize queue/clear params")
                            .into(),
                    );
                    if let Err(e) = acp_send(notification, &tx).await {
                        tracing::warn!("Failed to send queue/clear notification: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::QueueEdit { session_id, id, new_text } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let mut params = serde_json::json!({
                        "sessionId": session_id.0.to_string(),
                        "id": id,
                    });
                    stamp_queue_edit(&mut params, new_text);
                    let notification = acp::ExtNotification::new(
                        "fuigo/queue/edit",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize queue/edit params")
                            .into(),
                    );
                    if let Err(e) = acp_send(notification, &tx).await {
                        tracing::warn!("Failed to send queue/edit notification: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::QueueHoldEdit { session_id, id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "id": id,
                });
                    let notification = acp::ExtNotification::new(
                        "fuigo/queue/hold_edit",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize queue/hold_edit params")
                            .into(),
                    );
                    if let Err(e) = acp_send(notification, &tx).await {
                        tracing::warn!("Failed to send queue/hold_edit notification: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::QueueReleaseEdit { session_id, id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "id": id,
                });
                    let notification = acp::ExtNotification::new(
                        "fuigo/queue/release_edit",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize queue/release_edit params")
                            .into(),
                    );
                    if let Err(e) = acp_send(notification, &tx).await {
                        tracing::warn!("Failed to send queue/release_edit notification: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::QueueInterject { session_id, id, expected_version, new_text } => {
            let mut params = serde_json::json!({
                "sessionId": session_id.0.to_string(),
                "id": id,
                "expectedVersion": expected_version,
            });
            if let Some(new_text) = new_text {
                stamp_queue_edit(&mut params, new_text);
            }
            let request = acp::ExtNotification::new(
                "fuigo/queue/interject",
                serde_json::value::to_raw_value(&params)
                    .expect("serialize queue/interject params")
                    .into(),
            );
            let (response_tx, response_rx) = tokio::sync::oneshot::channel();
            // Enqueue in click order before spawning the independent completion tasks.
            if acp_tx.send(fuigo_acp_lib::AcpArgs { request, response_tx }.into()).is_err() {
                tracing::warn!("Failed to send queue/interject notification: channel closed");
            } else {
                tasks.spawn(async move {
                    match response_rx.await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            tracing::warn!("Failed to send queue/interject notification: {}", acp_error_text(&e));
                        }
                        Err(_) => tracing::warn!("Failed to receive queue/interject response"),
                    }
                    TaskResult::CancelComplete
                });
            }
        }
        Effect::SetSessionMode { session_id, mode_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let req = acp::SetSessionModeRequest::new(session_id.clone(), mode_id);
                    match acp_send(req, &tx).await {
                        Ok(_) => TaskResult::CancelComplete,
                        Err(e) => {
                            let error = acp_error_text(&e);
                            tracing::warn!("Failed to set session mode: {error}");
                            TaskResult::SessionModeChangeFailed { session_id, error }
                        }
                    }
                });
        }
        Effect::SetModeThenPrompt {
            session_id,
            mode_id,
            agent_id,
            text,
            prompt_id,
            skill_token_ranges,
        } => {
            let tx = acp_tx.clone();
            let screen_mode = session_flags.screen_mode_label;
            let is_api_key_auth = session_flags.is_api_key_auth;
            tasks
                .spawn(async move {
                    let mode_req = acp::SetSessionModeRequest::new(
                        session_id.clone(),
                        mode_id,
                    );
                    if let Err(e) = acp_send(mode_req, &tx).await {
                        tracing::warn!("Failed to set session mode: {}", acp_error_text(&e));
                    }
                    ulog::info(
                        "prompt submitted",
                        Some(&session_id.0),
                        Some(serde_json::json!({"len": text.text.len()})),
                    );
                    let prompt = vec![plain_prompt_content_block(text, &skill_token_ranges)];
                    let req = acp::PromptRequest::new(session_id.clone(), prompt)
                        .meta(
                            prompt_request_meta(&prompt_id, screen_mode)
                                .as_object()
                                .cloned(),
                        );
                    let result = acp_send(req, &tx).await;
                    log_prompt_result(&session_id, &result);
                    let http_status = result
                        .as_ref()
                        .err()
                        .and_then(http_status_from_error);
                    let verdicts = result
                        .as_ref()
                        .err()
                        .and_then(fuigo_shell::sampling::error_verdicts::error_verdicts_from_error);
                    TaskResult::PromptResponse {
                        agent_id,
                        result: result
                            .map_err(|e| format_acp_error(&e, is_api_key_auth)),
                        http_status,
                        verdicts,
                        prompt_id: Some(prompt_id),
                    }
                });
        }
        Effect::Compact {
            agent_id,
            session_id,
            user_context,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let mut params = serde_json::Map::new();
                    params.insert(
                        "sessionId".into(),
                        serde_json::Value::String(session_id.0.to_string()),
                    );
                    if let Some(ctx) = user_context {
                        params.insert("userContext".into(), serde_json::Value::String(ctx));
                    }
                    let params = serde_json::Value::Object(params);
                    let req = acp::ExtRequest::new(
                        "fuigo/compact_conversation",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize compact params")
                            .into(),
                    );
                    let result = acp_send(req, &tx).await;
                    TaskResult::CompactComplete {
                        agent_id,
                        result: result.map(|_| ()).map_err(|e| compact_error(&e)),
                    }
                });
        }
        Effect::PeerRpc { agent_id, session_id, call } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                let outcome = crate::peer_ui_state::perform(&tx, &session_id, call).await;
                TaskResult::PeerRpcDone { agent_id, outcome }
            });
        }
        Effect::FetchPromptHistory { agent_id, cwd, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "cwd": fuigo_paths::path_key(&cwd),
                    "filter_session_id": session_id,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/prompt_history",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize prompt_history params")
                            .into(),
                    );
                    match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let resp_value: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let prompts = resp_value
                                .get("result")
                                .and_then(|r| r.get("prompts"))
                                .or_else(|| resp_value.get("prompts"))
                                .and_then(|v| v.as_array())
                                .map(|arr| {
                                    arr
                                        .iter()
                                        .filter_map(|v| v.as_str().map(String::from))
                                        .collect::<Vec<String>>()
                                })
                                .unwrap_or_default();
                            TaskResult::PromptHistoryLoaded {
                                agent_id,
                                prompts,
                            }
                        }
                        Err(e) => {
                            tracing::warn!("Failed to fetch prompt history: {}", acp_error_text(&e));
                            TaskResult::PromptHistoryLoaded {
                                agent_id,
                                prompts: Vec::new(),
                            }
                        }
                    }
                });
        }
        Effect::KillBgTask { session_id, task_id, source } => {
            let tx = acp_tx.clone();
            let sid = session_id.0.to_string();
            tasks
                .spawn(async move {
                    let params = fuigo_shell::extensions::task::KillTaskRequest {
                        session_id: sid.clone(),
                        task_id: task_id.clone(),
                        source,
                    };
                    let req = acp::ExtRequest::new(
                        "fuigo/task/kill",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize kill params")
                            .into(),
                    );
                    match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let outcome = parse_kill_outcome(resp.0.get());
                            TaskResult::BgTaskKilled {
                                session_id: sid,
                                task_id,
                                outcome,
                            }
                        }
                        Err(e) => {
                            TaskResult::BgTaskKillFailed {
                                session_id: sid,
                                task_id,
                                error: sanitize_user_error(&acp_error_text(&e)),
                            }
                        }
                    }
                });
        }
        Effect::KillSubagent { session_id, subagent_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "subagentId": &subagent_id,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/subagent/cancel",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize cancel params")
                            .into(),
                    );
                    let outcome = match acp_send(req, &tx).await {
                        Ok(resp) => parse_subagent_kill_outcome(resp.0.get()),
                        Err(e) => {
                            tracing::warn!("Failed to cancel subagent: {}", acp_error_text(&e));
                            SubagentKillOutcome::RpcFailed
                        }
                    };
                    TaskResult::KillSubagentComplete {
                        session_id,
                        subagent_id,
                        outcome,
                    }
                });
        }
        Effect::ControlScheduler { agent_id, request } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                let session_id = acp::SessionId::new(request.session_id.clone());
                let req = acp::ExtRequest::new(
                    "fuigo/scheduler/control",
                    raw_params(&request).into(),
                );
                let message = match acp_send(req, &tx).await {
                    Ok(response) => match serde_json::from_str::<ExtMethodResult<String>>(response.0.get()) {
                        Ok(reply) => reply.result.or_else(|| reply.error.as_ref().and_then(serde_json::Value::as_str).map(str::to_owned))
                            .unwrap_or_else(|| "Scheduler returned no response.".into()),
                        Err(_) => "Scheduler returned an invalid response.".into(),
                    },
                    Err(error) => acp_error_text(&error),
                };
                TaskResult::SchedulerControlComplete { agent_id, session_id, message }
            });
        }
        Effect::DeleteScheduledTask { session_id, task_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "taskId": task_id,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/scheduler/delete",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize scheduler delete params")
                            .into(),
                    );
                    if let Err(e) = acp_send(req, &tx).await {
                        tracing::warn!(task_id, "Failed to delete scheduled task: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::DemoteToBackground { session_id, tool_call_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "terminalId": tool_call_id,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/terminal/background",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize background params")
                            .into(),
                    );
                    if let Err(e) = acp_send(req, &tx).await {
                        tracing::warn!("Failed to send background request: {}", acp_error_text(&e));
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::SwitchModel {
            agent_id,
            session_id,
            model_id,
            effort,
            prev_model_id,
            source,
            confirm_token,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    use fuigo_shell::acp_error::{
                        MODEL_SWITCH_CONFIRM_META_KEY, MODEL_SWITCH_SOURCE_META_KEY,
                    };
                    use fuigo_shell::sampling::types::{
                        REASONING_EFFORT_META_KEY, reasoning_effort_meta_value,
                    };
                    let mut meta = acp::Meta::new();
                    if let Some(eff) = effort {
                        meta.insert(
                            REASONING_EFFORT_META_KEY.to_string(),
                            reasoning_effort_meta_value(eff),
                        );
                    }
                    meta.insert(MODEL_SWITCH_SOURCE_META_KEY.to_string(), source.into());
                    if let Some(token) = confirm_token {
                        meta.insert(MODEL_SWITCH_CONFIRM_META_KEY.to_string(), token.0.into());
                    }
                    let req = acp::SetSessionModelRequest::new(
                            session_id,
                            model_id.clone(),
                        )
                        .meta(meta);
                    let result = acp_send(req, &tx)
                        .await
                        .map(|_| ())
                        .map_err(|e| {
                            use fuigo_shell::agent::config::ModelSwitchIncompatibleAgentError;
                            // Before the text fallback: the token lives only in `data`, never in shown text.
                            if let Some((reason, token)) =
                                fuigo_shell::acp_error::model_switch_ask_fields(&e)
                            {
                                SwitchModelError::HookAsk {
                                    reason,
                                    confirm_token: token.into(),
                                    source,
                                }
                            } else if let Some(typed) = ModelSwitchIncompatibleAgentError::from_acp_error(
                                &e,
                            ) {
                                SwitchModelError::IncompatibleAgent {
                                    error: typed,
                                    prev_model_id: prev_model_id.clone(),
                                }
                            } else {
                                SwitchModelError::Other(sanitize_user_error(&acp_error_text(&e)))
                            }
                        });
                    TaskResult::SwitchModelComplete {
                        agent_id,
                        model_id,
                        effort,
                        result,
                        prev_model_id,
                    }
                });
        }
        Effect::SetContextWindow {
            agent_id,
            session_id,
            model_id,
            window,
        } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                use fuigo_shell::sampling::types::{CONTEXT_WINDOW_META_KEY, context_window_meta_value};
                let mut meta = acp::Meta::new();
                meta.insert(
                    CONTEXT_WINDOW_META_KEY.to_owned(),
                    context_window_meta_value(window),
                );
                let req = acp::SetSessionModelRequest::new(session_id, model_id).meta(meta);
                let result = acp_send(req, &tx)
                    .await
                    .map(|_| ())
                    .map_err(|e| sanitize_user_error(&acp_error_text(&e)));
                TaskResult::ContextWindowSet {
                    agent_id,
                    window,
                    result,
                }
            });
        }
        Effect::ProbeClipboardAttachment { ctx, change_count } => {
            tasks
                .spawn(async move {
                    let probe_target = ctx.target.clone();
                    let probe_text = ctx.source.text().map(str::to_owned);
                    let probe_bracketed = ctx.source.is_bracketed();
                    let probe = tokio::task::spawn_blocking(move || {
                        if change_count.is_some()
                            && crate::clipboard::clipboard_change_count() != change_count
                        {
                            return (ProbedAttachment::ProbeDropped, None);
                        }
                        if let Some(verdict) = helpers::bracketed_origin_verdict(
                            probe_bracketed,
                            probe_text.as_deref(),
                            crate::clipboard::bracketed_payload_came_from_clipboard_result,
                        ) {
                            return (verdict, None);
                        }
                        let (image_data, file_urls) = match crate::clipboard::system_clipboard_probe_attachments(
                            probe_text.as_deref(),
                        ) {
                            Ok(probe) => probe,
                            Err(_) => return (ProbedAttachment::ProbeFailed, None),
                        };
                        let image = match image_data {
                            Some(data) => {
                                let mut pasted = crate::prompt_images::from_clipboard_data(
                                    &data,
                                );
                                pasted.prepare_preview_blocking();
                                match &probe_target {
                                    ClipboardPasteTarget::AgentPrompt {
                                        images_dir: Some(dir),
                                        ..
                                    } => {
                                        match crate::prompt_images::persist_to_session(
                                            &mut pasted,
                                            dir,
                                        ) {
                                            Ok(()) => ProbedAttachment::Image(pasted),
                                            Err(e) => ProbedAttachment::PersistFailed(e.to_string()),
                                        }
                                    }
                                    ClipboardPasteTarget::AgentPrompt {
                                        images_dir: None,
                                        ..
                                    } => ProbedAttachment::Image(pasted),
                                    ClipboardPasteTarget::DashboardDispatch
                                    | ClipboardPasteTarget::DashboardPeek { .. } => {
                                        ProbedAttachment::Image(pasted)
                                    }
                                }
                            }
                            None => ProbedAttachment::NoRaster,
                        };
                        (image, file_urls)
                    });
                    let (image, file_urls) = match tokio::time::timeout(
                            std::time::Duration::from_secs(CLIPBOARD_PROBE_TIMEOUT_SECS),
                            probe,
                        )
                        .await
                    {
                        Ok(Ok(pair)) => pair,
                        Ok(Err(e)) => {
                            tracing::warn!(error = %e, "clipboard attachment probe task failed");
                            (ProbedAttachment::ProbeFailed, None)
                        }
                        Err(_elapsed) => {
                            tracing::warn!("clipboard attachment probe timed out");
                            (ProbedAttachment::ProbeFailed, None)
                        }
                    };
                    TaskResult::ClipboardAttachmentProbed {
                        ctx,
                        image,
                        file_urls,
                    }
                });
        }
        Effect::PreparePromptImagePreview { preparation } => {
            tasks
                .spawn(async move {
                    let preview = preparation.preview();
                    if tokio::task::spawn_blocking(move || preparation.run())
                        .await
                        .is_err()
                    {
                        preview.mark_failed();
                    }
                    TaskResult::PromptImagePreviewPrepared
                });
        }
        Effect::PersistPromptImage { agent_id, image, images_dir } => {
            tasks
                .spawn(async move {
                    let mut persisted = image.clone();
                    let write = tokio::task::spawn_blocking(move || {
                        crate::prompt_images::persist_to_session(&mut persisted, &images_dir)
                            .map(|()| persisted)
                    });
                    // On any failure the prompt keeps the bytes in memory, so the image is still sent
                    let image = match tokio::time::timeout(
                            std::time::Duration::from_secs(CLIPBOARD_PROBE_TIMEOUT_SECS),
                            write,
                        )
                        .await
                    {
                        Ok(Ok(Ok(persisted))) => persisted,
                        Ok(Ok(Err(e))) => {
                            tracing::warn!("failed to persist pasted image: {e}");
                            image
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(error = %e, "pasted image write task failed");
                            image
                        }
                        Err(_elapsed) => {
                            tracing::warn!("pasted image write timed out");
                            image
                        }
                    };
                    TaskResult::PromptImagePersisted {
                        agent_id,
                        image,
                    }
                });
        }
        Effect::PlanDoctorFix { target, report, terminal, request } => {
            tasks
                .spawn(async move {
                    let result = tokio::task::spawn_blocking(move || match request {
                            crate::slash::command::DoctorRequest::ListFixes => {
                                Ok(
                                    actions::DoctorPlanningOutcome::Listing(
                                        crate::diagnostics::format_applicable_automatic_fixes(
                                            &report,
                                            &terminal,
                                        ),
                                    ),
                                )
                            }
                            crate::slash::command::DoctorRequest::Fix(id) => {
                                match crate::diagnostics::select_fix_plan(
                                    id,
                                    &report,
                                    &terminal,
                                ) {
                                    Ok(Some(plan)) => {
                                        Ok(actions::DoctorPlanningOutcome::Plan(Box::new(plan)))
                                    }
                                    Ok(None) => {
                                        Ok(
                                            actions::DoctorPlanningOutcome::RunLocally(
                                                crate::diagnostics::human_fix_command(id)
                                                    .unwrap_or_else(|| id.to_string()),
                                            ),
                                        )
                                    }
                                    Err(error) => Err(error.to_string()),
                                }
                            }
                            crate::slash::command::DoctorRequest::Report => {
                                unreachable!("report does not enter the planning effect")
                            }
                        })
                        .await
                        .map_err(|error| format!("Could not prepare the fix: {error}"))
                        .and_then(|result| result);
                    TaskResult::DoctorFixPlanned {
                        target,
                        result,
                    }
                });
        }
        Effect::ApplyDoctorFix { target, plan } => {
            tasks
                .spawn(async move {
                    let result = tokio::task::spawn_blocking(move || crate::diagnostics::apply_fix(
                            *plan,
                        ))
                        .await
                        .map_err(|error| format!("Could not apply the fix: {error}"))
                        .and_then(|result| result.map_err(|error| error.to_string()));
                    TaskResult::DoctorFixApplied {
                        target,
                        result,
                    }
                });
        }
        Effect::FetchChangelog => {
            tasks
                .spawn(async move {
                    let changelog = tokio::task::spawn_blocking(|| {
                            fuigo_shell::util::changelog::ChangelogManager::new()
                                .fetch()
                        })
                        .await
                        .unwrap_or_else(|e| {
                            tracing::warn!(error = %e, "changelog fetch task failed");
                            fuigo_shell::util::changelog::Changelog {
                                markdown: None,
                                entries: None,
                            }
                        });
                    TaskResult::ChangelogFetched {
                        markdown: changelog.markdown,
                        entries: changelog.entries.unwrap_or_default(),
                    }
                });
        }
        Effect::PersistAnnouncementsHidden { hidden_ids, changed } => {
            tasks
                .spawn(async move {
                    if let Err(e) = fuigo_announcements::update_hidden_announcement_ids(
                            hidden_ids,
                            changed,
                        )
                        .await
                    {
                        tracing::warn!(error = %e, "failed to persist hidden announcements");
                    }
                    TaskResult::AnnouncementsHiddenPersisted {
                        result: Ok(()),
                    }
                });
        }
        Effect::PersistPrivacyBannerAcked { acked_at } => {
            tasks
                .spawn(async move {
                    if let Err(e) = fuigo_shell::util::config::set_privacy_banner_acked(
                            acked_at,
                        )
                        .await
                    {
                        tracing::warn!(error = %e, "failed to persist privacy_banner_acked");
                    }
                    TaskResult::CancelComplete
                });
        }
        Effect::PersistConsentAnswer { account, notice_id, version, acked } => {
            tasks
                .spawn(async move {
                    match fuigo_shell::util::config::set_consent_answer(
                            account,
                            notice_id,
                            version,
                            acked,
                        )
                        .await
                    {
                        Ok(()) => TaskResult::CancelComplete,
                        Err(e) if !acked => {
                            TaskResult::ConsentPersistFailed {
                                error: e.to_string(),
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "consent ack not persisted");
                            TaskResult::CancelComplete
                        }
                    }
                });
        }
        Effect::RecordConsentUpstream { notice_id, version } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/consent/record",
                        serde_json::value::to_raw_value(
                                &serde_json::json!({
                        "noticeId": notice_id,
                        "version": version,
                    }),
                            )
                            .expect("serialize params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(_) => {
                            TaskResult::ConsentRecorded {
                                notice_id,
                                version,
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %acp_error_text(&e), %notice_id, "consent record not filed");
                            TaskResult::CancelComplete
                        }
                    }
                });
        }
        Effect::PersistMemoryFullscreen { fullscreen } => {
            persist_hint(
                tasks,
                "memory_modal_fullscreen",
                fullscreen,
                "memory fullscreen",
            );
        }
        Effect::PersistDashboard(persisted) => {
            tasks
                .spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                            if let Err(e) = crate::views::dashboard::state::write_persisted(
                                &persisted,
                            ) {
                                tracing::warn!(error = %e, "failed to persist dashboard config");
                            }
                        })
                        .await;
                    if let Err(e) = result {
                        tracing::warn!(error = %e, "failed to persist dashboard: join error");
                    }
                    TaskResult::CancelComplete
                });
        }
        // The pager's config writes go to one worker, in order (see
        // `config_write_queue`); enqueued here, on the event-loop thread.
        Effect::PersistPluginCtaDismissal {
            plugin_id,
            config_path,
        } => {
            let done = crate::config_write_queue::run(move || {
                fuigo_shell::config::add_dismissed_plugin_cta_to_file(&plugin_id, &config_path)
                    .map_err(|e| e.to_string())
            });
            tasks.spawn(async move {
                match done.await {
                    Ok(Ok(())) => {}
                    // Presented here (the dismissal's only report is the log).
                    Ok(Err(e)) => {
                        let e = e.acknowledge();
                        tracing::warn!(error = %e, "couldn't persist plugin CTA dismissal");
                    }
                    Err(_) => tracing::warn!("couldn't persist plugin CTA dismissal: the write did not finish"),
                }
                TaskResult::CancelComplete
            });
        }
        Effect::AgentsModalConfigWrite { agent_id, write } => {
            let job = write.clone();
            let done = crate::config_write_queue::run(move || job.run());
            tasks.spawn(async move {
                let result = done.await.unwrap_or_else(|_| {
                    Err(crate::config_write_queue::WriteFailure::unqueued(
                        "Failed to write config.toml: the write did not finish",
                    ))
                });
                TaskResult::AgentsModalConfigWritten {
                    agent_id,
                    write,
                    result,
                }
            });
        }
        Effect::RefreshModels { force } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                let refresh = if force { "force" } else { "revalidate" };
                let params = serde_json::json!({ "refresh": refresh });
                let request = acp::ExtRequest::new("fuigo/models/list",
                    raw_params(&params).into());
                // The live catalog arrives through fuigo/models/update. A revalidate reply may still be cached.
                let success = acp_send(request, &tx).await.is_ok_and(|response| {
                    serde_json::from_str::<ExtMethodResult<acp::SessionModelState>>(response.0.get())
                        .is_ok_and(|reply| reply.result.is_some() && reply.error.is_none())
                });
                TaskResult::ModelsRefreshed { force, success }
            });
        }
        Effect::ComputerControl { enabled, report_to } => {
            let done = crate::config_write_queue::run(move || {
                crate::slash::commands::computer::configure(enabled)
            });
            tasks.spawn(async move {
                let result = done.await.unwrap_or_else(|_| {
                    Err(crate::config_write_queue::WriteFailure::unqueued(
                        "Could not finish /computer.",
                    ))
                });
                TaskResult::ComputerControl { report_to, result }
            });
        }
        Effect::SavePreset { path, slot, preset } => {
            let name = slot.clone();
            let done = crate::config_write_queue::run(move || {
                crate::slash::commands::presets::save(&path, &name, &preset).map_err(|e| e.to_string())
            });
            tasks.spawn(async move {
                let result = done.await.unwrap_or_else(|_| Err(
                    crate::config_write_queue::WriteFailure::unqueued("the write did not finish")
                ));
                TaskResult::PresetSaved { slot, result }
            });
        }
        Effect::WriteProviderConfig { request, report_to } => {
            let offer = request.offers_models();
            let done = crate::config_write_queue::run(move || request.run());
            tasks.spawn(async move {
                let result = done.await.unwrap_or_else(|_| {
                    Err(crate::config_write_queue::WriteFailure::unqueued(
                        "Could not write config.toml: the write did not finish",
                    ))
                });
                TaskResult::ProviderConfigWritten {
                    offer: offer.filter(|_| result.is_ok()),
                    report_to,
                    result,
                }
            });
        }
        Effect::OfferProviderModels { id, report_to } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                let offer = crate::slash::commands::provider::offer_models(&id, &tx).await;
                TaskResult::ProviderConfigWritten {
                    report_to,
                    result: Ok(offer),
                    offer: None,
                }
            });
        }
        Effect::PersistKeysVim { value } => {
            persist_keys_vim(tasks, value);
        }
        Effect::PersistWorktreeMode { mode, config_key } => {
            debug_assert!(
                config_key == "fork_worktree_mode" || config_key == "new_session_worktree_mode",
                "unexpected worktree config_key"
            );
            persist_hint(tasks, config_key, mode.as_config_str(), "worktree mode");
        }
        Effect::PersistPreferredModel { model_id, reasoning_effort } => {
            let model_id_str = model_id.0.to_string();
            tasks
                .spawn(async move {
                    let result = fuigo_shell::util::config::persist_models_default(
                            Some(model_id_str),
                            reasoning_effort,
                        )
                        .await
                        .map_err(|e| e.to_string());
                    if let Err(ref e) = result {
                        tracing::warn!("failed to save default model preference: {e}");
                    }
                    TaskResult::PreferredModelPersisted {
                        result,
                    }
                });
        }
        Effect::PersistPermissionMode { canonical, session_id, persist, before } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(
                    persist_permission_mode_tracked(
                        canonical,
                        session_id,
                        persist,
                        before,
                        tx,
                    ),
                );
        }
        // The event loop tracks pending edits as it queues them.
        Effect::PersistSetting { .. } | Effect::ClearSetting { .. } => unreachable!("handled in process_effects"),
        Effect::Authenticate {
            request_seq,
            method_id,
            use_oauth,
            force_interactive,
        } => {
            let tx = acp_tx.clone();
            let abort_handle = tasks
                .spawn(async move {
                    send_authenticate(
                            &tx,
                            request_seq,
                            method_id,
                            use_oauth,
                            force_interactive,
                        )
                        .await
                });
            meta.auth_abort_handle = Some((request_seq, abort_handle));
        }
        Effect::SubscriptionSignIn {
            request_seq,
            provider,
            account,
        } => {
            let tx = acp_tx.clone();
            let abort_handle = tasks.spawn(async move {
                subscription_signin::run(&tx, request_seq, provider, account).await
            });
            meta.auth_abort_handle = Some((request_seq, abort_handle));
        }
        Effect::FluxSignIn { request_seq } => {
            let tx = acp_tx.clone();
            let abort_handle =
                tasks.spawn(async move { flux_signin::run(&tx, request_seq).await });
            meta.auth_abort_handle = Some((request_seq, abort_handle));
        }
        Effect::FluxSignOut => {
            let tx = acp_tx.clone();
            tasks.spawn(async move { flux_signin::sign_out(&tx).await });
        }
        Effect::SubscriptionSignOut { provider } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move { subscription_signin::sign_out(&tx, provider).await });
        }
        Effect::PollSubscriptionUrl { request_seq } => {
            let abort_handle = tasks.spawn(async move {
                let mut auth_url = None;
                for _ in 0..200 {
                    auth_url = flux_signin::published_url(request_seq)
                        .or_else(|| subscription_signin::published_url(request_seq));
                    if auth_url.is_some() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                TaskResult::AuthUrlReady {
                    request_seq,
                    auth_url,
                    external: false,
                    mode: Some(subscription_signin::url_mode(request_seq).to_owned()),
                }
            });
            meta.auth_url_poll_handle = Some((request_seq, abort_handle));
        }
        Effect::SubscriptionCode { request_seq, code } => {
            subscription_signin::send_code(request_seq, code.0);
        }
        Effect::PollAuthUrl { request_seq } => {
            let tx = acp_tx.clone();
            let abort_handle = tasks
                .spawn(async move {
                    let mut auth_url: Option<String> = None;
                    let mut external = false;
                    let mut mode: Option<String> = None;
                    for i in 0..60 {
                        if i > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(50))
                                .await;
                        }
                        let params = serde_json::json!({});
                        let req = acp::ExtRequest::new(
                            "fuigo/auth/get_url",
                            serde_json::value::to_raw_value(&params)
                                .expect("serialize auth_url params")
                                .into(),
                        );
                        if let Ok(resp) = acp_send(req, &tx).await {
                            let v: serde_json::Value = serde_json::from_str(resp.0.get())
                                .unwrap_or_default();
                            external = v
                                .get("external_provider")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            mode = v
                                .get("mode")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            auth_url = v
                                .get("auth_url")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                        }
                        if auth_url.is_some() {
                            break;
                        }
                    }
                    TaskResult::AuthUrlReady {
                        request_seq,
                        auth_url,
                        external,
                        mode,
                    }
                });
            meta.auth_url_poll_handle = Some((request_seq, abort_handle));
        }
        Effect::SubmitAuthCode { request_seq, code } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({ "code": code });
                    let req = acp::ExtRequest::new(
                        "fuigo/auth/submit_code",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize auth code params")
                            .into(),
                    );
                    match acp_send(req, &tx).await {
                        Ok(_) => {
                            TaskResult::AuthCodeSubmitted {
                                request_seq,
                            }
                        }
                        Err(e) => {
                            let error = acp_error_text(&e);
                            ulog::error(
                                "auth failed",
                                None,
                                Some(serde_json::json!({"error": &error})),
                            );
                            TaskResult::AuthFailed {
                                request_seq,
                                error,
                            }
                        }
                    }
                });
        }
        Effect::SubmitApiKey { request_seq, key } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    // `.0` is explicit on purpose: `SecretKey` deliberately does not
                    // derive `Serialize`, so a key can only be serialised where
                    // someone wrote the unwrap. This is the one place that should.
                    let params = serde_json::json!({ "key": key.0 });
                    let req = acp::ExtRequest::new(
                        "fuigo/setApiKey",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize api key params")
                            .into(),
                    );
                    match acp_send(req, &tx).await {
                        // Storage alone does not establish the agent's ACP auth
                        // method. Typed and discovered keys both finish here.
                        Ok(_) => send_authenticate(
                            &tx,
                            request_seq,
                            acp::AuthMethodId::new(fuigo_shell::agent::auth_method::FUIGO_API_KEY_METHOD_ID),
                            false,
                            false,
                        ).await,
                        Err(e) => {
                            let error = acp_error_text(&e);
                            ulog::error(
                                "storing api key failed",
                                None,
                                Some(serde_json::json!({ "error": &error })),
                            );
                            TaskResult::AuthFailed { request_seq, error }
                        }
                    }
                });
        }
        Effect::FetchMcpsList { agent_id, session_id, cache } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "cache": cache,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/mcp/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize mcp/list params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                crate::views::mcps_modal::McpsListResponse,
                            >(inner.clone())
                                .map(crate::views::mcps_modal::convert_list_response)
                                .map_err(|_| "couldn't load server list".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't load server list: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::McpsListLoaded {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::McpAuthTrigger { agent_id, session_id, server_name, request_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "session_id": session_id.0.to_string(),
                    "server_name": server_name,
                    "request_id": request_id,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/mcp/auth_trigger",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize mcp/auth_trigger params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let result_obj = wrapper.get("result");
                            let status = result_obj
                                .and_then(|r| r.get("status"))
                                .and_then(|s| s.as_str())
                                .unwrap_or("unknown");
                            if status == "authenticated" {
                                Ok(
                                    crate::app::actions::McpAuthTriggerOutcome::Authenticated,
                                )
                            } else if status == "setup_required" {
                                let setup = result_obj
                                    .and_then(|r| r.get("setup"))
                                    .cloned()
                                    .and_then(|value| {
                                        serde_json::from_value::<
                                            crate::views::mcps_modal::McpSetupConfig,
                                        >(value)
                                            .ok()
                                    })
                                    .ok_or_else(|| "setup required".to_string());
                                setup
                                    .map(
                                        crate::app::actions::McpAuthTriggerOutcome::SetupRequired,
                                    )
                            } else {
                                let detail = result_obj
                                    .and_then(|r| r.get("error"))
                                    .and_then(|e| e.as_str())
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| format!("auth status: {status}"));
                                Err(detail)
                            }
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(&format!("authentication failed: {}", acp_error_text(&e))),
                            )
                        }
                    };
                    TaskResult::McpAuthTriggerDone {
                        request_id,
                        agent_id,
                        server_name,
                        result,
                    }
                });
        }
        Effect::McpSetupSubmit { agent_id, session_id, server_name, values, request_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "serverName": server_name,
                    "values": values,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/mcp/setup",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize mcp/setup params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let result_obj = wrapper.get("result");
                            if result_obj
                                .and_then(|r| r.get("ok"))
                                .and_then(|ok| ok.as_bool())
                                .unwrap_or(false)
                            {
                                Ok(())
                            } else {
                                let detail = result_obj
                                    .and_then(|r| r.get("error"))
                                    .and_then(|e| e.as_str())
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "setup failed".to_string());
                                Err(detail)
                            }
                        }
                        Err(e) => Err(sanitize_user_error(&format!("setup failed: {}", acp_error_text(&e)))),
                    };
                    TaskResult::McpSetupSubmitDone {
                        request_id,
                        agent_id,
                        server_name,
                        result,
                    }
                });
        }
        Effect::FetchHooksList { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/hooks/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize hooks/list params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::HooksListResponse,
                            >(inner.clone())
                                .map_err(|_| "couldn't load hooks".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(&format!("couldn't load hooks: {}", acp_error_text(&e))),
                            )
                        }
                    };
                    TaskResult::HooksListLoaded {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::FetchPluginsList { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/plugins/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize plugins/list params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::PluginsListResponse,
                            >(inner.clone())
                                .map_err(|_| "couldn't load plugins".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(&format!("couldn't load plugins: {}", acp_error_text(&e))),
                            )
                        }
                    };
                    TaskResult::PluginsListLoaded {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::HooksAction { agent_id, session_id, action } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let req_body = fuigo_hooks_plugins_types::HooksActionRequest {
                        session_id: session_id.0.to_string(),
                        action,
                    };
                    let req = acp::ExtRequest::new(
                        "fuigo/hooks/action",
                        serde_json::value::to_raw_value(&req_body)
                            .expect("serialize hooks/action params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::ActionOutcome,
                            >(inner.clone())
                                .map_err(|_| "couldn't complete hooks action".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't complete hooks action: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::HooksActionResult {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::PluginsAction { agent_id, session_id, action } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let req_body = fuigo_hooks_plugins_types::PluginsActionRequest {
                        session_id: session_id.0.to_string(),
                        action,
                    };
                    let req = acp::ExtRequest::new(
                        "fuigo/plugins/action",
                        serde_json::value::to_raw_value(&req_body)
                            .expect("serialize plugins/action params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::ActionOutcome,
                            >(inner.clone())
                                .map_err(|_| "couldn't complete plugins action".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't complete plugins action: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::PluginsActionResult {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::FetchMarketplaceList { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/marketplace/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize marketplace/list params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::MarketplaceListResponse,
                            >(inner.clone())
                                .map_err(|_| "couldn't load marketplace".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't load marketplace: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::MarketplaceListLoaded {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::FetchPluginCtaCatalog { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/marketplace/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize marketplace/list params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::MarketplaceListResponse,
                            >(inner.clone())
                                .map_err(|_| "couldn't load marketplace".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't load marketplace: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::PluginCtaCatalogLoaded {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::FetchSkillsList { agent_id, session_id: _ } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "cwd": "."
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/skills/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize skills/list params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                Vec<
                                    fuigo_tools::implementations::skills::types::SkillInfo,
                                >,
                            >(inner.get("skills").cloned().unwrap_or_default())
                                .map_err(|_| "couldn't load skills".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(&format!("couldn't load skills: {}", acp_error_text(&e))),
                            )
                        }
                    };
                    TaskResult::SkillsListLoaded {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::FetchRecentlyBlocked { agent_id, session_id, request_id } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                let request = acp::ExtRequest::new(
                    "fuigo/session/recently_blocked",
                    raw_params(&serde_json::json!({ "sessionId": session_id })).into(),
                );
                let rows = acp_send_bounded(request, &tx, "recently blocked").await.ok()
                    .and_then(|response| serde_json::from_str(response.0.get()).ok())
                    .unwrap_or_else(|| vec!["Could not load recently blocked requests".into()]);
                TaskResult::RecentlyBlockedLoaded { agent_id, session_id, request_id, rows }
            });
        }
        Effect::FetchWorkflowsList { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/workflows/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize workflows/list params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                Vec<crate::views::extensions_modal::WorkflowInfo>,
                            >(inner.get("workflows").cloned().unwrap_or_default())
                                .map_err(|_| "couldn't load workflows".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't load workflows: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::WorkflowsListLoaded {
                        agent_id,
                        session_id,
                        result,
                    }
                });
        }
        Effect::ToggleSkill { agent_id, session_id: _, skill_name, enabled } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "name": skill_name,
                    "enabled": enabled,
                    "cwd": ".",
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/skills/toggle",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize skills/toggle params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            let parsed = serde_json::from_value::<
                                Vec<
                                    fuigo_tools::implementations::skills::types::SkillInfo,
                                >,
                            >(inner.get("skills").cloned().unwrap_or_default())
                                .map_err(|_| "couldn't toggle skill".to_string());
                            if parsed.is_ok() {
                                let refresh = acp::ExtRequest::new(
                                    "fuigo/skills/refresh-baseline",
                                    serde_json::value::to_raw_value(&serde_json::json!({}))
                                        .expect("serialize empty params")
                                        .into(),
                                );
                                let _ = acp_send(refresh, &tx).await;
                            }
                            parsed
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(&format!("couldn't toggle skill: {}", acp_error_text(&e))),
                            )
                        }
                    };
                    TaskResult::SkillsToggleDone {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::CheckHeldMcpServers { agent_id, cwd } => {
            tasks.spawn(async move {
                let held = tokio::task::spawn_blocking(move || {
                    let disabled = fuigo_shell::util::config::disabled_mcp_server_names(&cwd);
                    let mut held = fuigo_shell::util::config::held_mcp_definitions(&cwd);
                    // A switched-off server is not offered; approving cannot help an unreadable approvals file (its
                    // notice names the fix).
                    held.retain(|h| !h.store_unavailable && !disabled.contains(&h.name));
                    held
                })
                .await
                .unwrap_or_default();
                TaskResult::HeldMcpServers { agent_id, held }
            });
        }
        Effect::CheckMarketplaceUpdates { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                });
                    let list_req = acp::ExtRequest::new(
                        "fuigo/marketplace/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize marketplace/list params")
                            .into(),
                    );
                    let outdated = match acp_send(list_req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::MarketplaceListResponse,
                            >(inner.clone())
                                .ok()
                                .map(|r| {
                                    r
                                        .sources
                                        .iter()
                                        .flat_map(|s| {
                                            let source_url = s.source_url_or_path.clone();
                                            s.plugins
                                                .iter()
                                                .filter_map(move |p| {
                                                    if p.install_status == "update_available" {
                                                        Some((
                                                            p.name.clone(),
                                                            p.installed_version.clone().unwrap_or_else(|| "?".into()),
                                                            p.version.clone().unwrap_or_else(|| "?".into()),
                                                            source_url.clone(),
                                                            p.relative_path.clone(),
                                                        ))
                                                    } else {
                                                        None
                                                    }
                                                })
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default()
                        }
                        Err(_) => Vec::new(),
                    };
                    if outdated.is_empty() {
                        return TaskResult::MarketplaceUpdatesAvailable {
                            agent_id,
                            updates: Vec::new(),
                        };
                    }
                    let mut succeeded = Vec::new();
                    for (name, old, new, source_url, rel_path) in outdated {
                        let action = fuigo_hooks_plugins_types::MarketplaceAction::Update {
                            source_url_or_path: source_url.clone(),
                            plugin_relative_path: rel_path.clone(),
                        };
                        let req_body = fuigo_hooks_plugins_types::MarketplaceActionRequest {
                            session_id: session_id.0.to_string(),
                            action,
                        };
                        let update_req = acp::ExtRequest::new(
                            "fuigo/marketplace/action",
                            serde_json::value::to_raw_value(&req_body)
                                .expect("serialize marketplace/action params")
                                .into(),
                        );
                        let update_succeeded = match acp_send(update_req, &tx).await {
                            Ok(resp) => {
                                let wrapper: serde_json::Value = serde_json::from_str(
                                        resp.0.get(),
                                    )
                                    .unwrap_or_default();
                                let inner = wrapper.get("result").unwrap_or(&wrapper);
                                serde_json::from_value::<
                                    fuigo_hooks_plugins_types::ActionOutcome,
                                >(inner.clone())
                                    .is_ok_and(|outcome| marketplace_outcome_succeeded(
                                        &outcome,
                                    ))
                            }
                            Err(_) => false,
                        };
                        if update_succeeded {
                            succeeded.push((name, old, new));
                        }
                    }
                    if !succeeded.is_empty() {
                        let notify_params = serde_json::json!({
                        "sessionId": session_id.0.to_string(),
                        "updates": succeeded,
                    });
                        let notify_req = acp::ExtRequest::new(
                            "fuigo/plugins/notify-updates",
                            serde_json::value::to_raw_value(&notify_params)
                                .expect("serialize notify-updates params")
                                .into(),
                        );
                        let _ = acp_send(notify_req, &tx).await;
                    }
                    TaskResult::MarketplaceUpdatesAvailable {
                        agent_id,
                        updates: succeeded,
                    }
                });
        }
        Effect::MarketplaceAction { agent_id, session_id, action } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let req_body = fuigo_hooks_plugins_types::MarketplaceActionRequest {
                        session_id: session_id.0.to_string(),
                        action,
                    };
                    let req = acp::ExtRequest::new(
                        "fuigo/marketplace/action",
                        serde_json::value::to_raw_value(&req_body)
                            .expect("serialize marketplace/action params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::ActionOutcome,
                            >(inner.clone())
                                .map_err(|e| {
                                    tracing::debug!("failed to parse marketplace action response: {e}");
                                    "couldn't complete marketplace action".to_string()
                                })
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't complete marketplace action: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::MarketplaceActionResult {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::InstallPluginFromCta {
            agent_id,
            session_id,
            source_url_or_path,
            plugin_relative_path,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let plugin_name = plugin_relative_path
                        .rsplit('/')
                        .next()
                        .unwrap_or(plugin_relative_path.as_str())
                        .to_string();
                    let action = fuigo_hooks_plugins_types::MarketplaceAction::Install {
                        source_url_or_path,
                        plugin_relative_path,
                    };
                    let req_body = fuigo_hooks_plugins_types::MarketplaceActionRequest {
                        session_id: session_id.0.to_string(),
                        action,
                    };
                    let req = acp::ExtRequest::new(
                        "fuigo/marketplace/action",
                        serde_json::value::to_raw_value(&req_body)
                            .expect("serialize marketplace/action params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::ActionOutcome,
                            >(inner.clone())
                                .map_err(|e| {
                                    tracing::debug!("failed to parse marketplace action response: {e}");
                                    "couldn't complete marketplace action".to_string()
                                })
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't complete marketplace action: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::CtaPluginInstallDone {
                        agent_id,
                        plugin_name,
                        result,
                    }
                });
        }
        Effect::ReloadPluginsForCta { agent_id, session_id, plugin_name } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let req_body = fuigo_hooks_plugins_types::PluginsActionRequest {
                        session_id: session_id.0.to_string(),
                        action: fuigo_hooks_plugins_types::PluginsAction::Reload,
                    };
                    let req = acp::ExtRequest::new(
                        "fuigo/plugins/action",
                        serde_json::value::to_raw_value(&req_body)
                            .expect("serialize plugins/action params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                fuigo_hooks_plugins_types::ActionOutcome,
                            >(inner.clone())
                                .map_err(|_| "couldn't complete plugins action".to_string())
                        }
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't complete plugins action: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::CtaPluginReloadDone {
                        agent_id,
                        plugin_name,
                        result,
                    }
                });
        }
        Effect::FetchWorkingDiff { agent_view_id, session_id } => {
            tasks.spawn(fetch_working_diff(agent_view_id, session_id, acp_tx.clone()));
        }
        Effect::FetchPluginCtaMcps { agent_id, session_id, plugin_name } => {
            let tx = acp_tx.clone();
            tasks.spawn(fetch_plugin_cta_mcps(agent_id, session_id, plugin_name, tx));
        }
        Effect::RetryPluginCtaMcps { agent_id, session_id, plugin_name } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    tokio::time::sleep(
                            std::time::Duration::from_millis(CTA_MCP_RETRY_DELAY_MS),
                        )
                        .await;
                    fetch_plugin_cta_mcps(agent_id, session_id, plugin_name, tx).await
                });
        }
        Effect::ResumeLimit { ticket, session_id, model, delay, confirm_token } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move {
                let switched = model.is_some();
                let result = if let Some(target) = model {
                    let mut meta = acp::Meta::new();
                    meta.insert("fuigo/limitFailover".into(), true.into());
                    meta.insert(fuigo_shell::acp_error::MODEL_SWITCH_SOURCE_META_KEY.into(), "picker".into());
                    if let Some(token) = confirm_token {
                        meta.insert(fuigo_shell::acp_error::MODEL_SWITCH_CONFIRM_META_KEY.into(), token.0.into());
                    }
                    let request = acp::SetSessionModelRequest::new(
                        session_id.clone(), acp::ModelId::new(target),
                    ).meta(meta);
                    acp_send(request, &tx).await
                        .map(|_| ())
                        .map_err(|error| {
                            if let Some((reason, token)) = fuigo_shell::acp_error::model_switch_ask_fields(&error) {
                                SwitchModelError::HookAsk { reason, confirm_token: token.into(), source: "limit" }
                            } else {
                                SwitchModelError::Other(sanitize_user_error(&acp_error_text(&error)))
                            }
                        })
                } else {
                    tokio::time::sleep(delay).await;
                    Ok(())
                };
                TaskResult::LimitReady { ticket, session_id, switched, result }
            });
        }
        Effect::DismissCtaInstalled { agent_id, plugin_name } => {
            tasks
                .spawn(async move {
                    tokio::time::sleep(
                            std::time::Duration::from_millis(CTA_INSTALLED_DISMISS_MS),
                        )
                        .await;
                    TaskResult::CtaInstalledDismissTimeout {
                        agent_id,
                        plugin_name,
                    }
                });
        }
        Effect::UpsertMcpServer { agent_id, session_id, name, config } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    #[derive(serde::Serialize)]
                    struct McpUpsertRequest {
                        session_id: String,
                        server_name: String,
                        #[serde(flatten)]
                        config: fuigo_shell::util::config::McpServerConfig,
                    }
                    let req_body = McpUpsertRequest {
                        session_id: session_id.0.to_string(),
                        server_name: name,
                        config: *config,
                    };
                    let req = acp::ExtRequest::new(
                        "fuigo/mcp/upsert",
                        serde_json::value::to_raw_value(&req_body)
                            .expect("serialize mcp/upsert params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(_) => Ok(()),
                        Err(e) => {
                            Err(
                                sanitize_user_error(
                                    &format!(
                        "couldn't save server config: {}", acp_error_text(&e)
                    ),
                                ),
                            )
                        }
                    };
                    TaskResult::McpToggleDone {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::DeleteMcpServer { agent_id, session_id, server_name } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    #[derive(serde::Serialize)]
                    struct McpDeleteRequest {
                        session_id: String,
                        server_name: String,
                    }
                    let req_body = McpDeleteRequest {
                        session_id: session_id.0.to_string(),
                        server_name,
                    };
                    let req = acp::ExtRequest::new(
                        "fuigo/mcp/delete",
                        serde_json::value::to_raw_value(&req_body)
                            .expect("serialize mcp/delete params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(_) => Ok(()),
                        Err(e) => {
                            Err(
                                sanitize_user_error(&format!("couldn't delete server: {}", acp_error_text(&e))),
                            )
                        }
                    };
                    TaskResult::McpToggleDone {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::ToggleMcpServer { agent_id, session_id, server_name, enabled, digest } => {
            let tx = acp_tx.clone();
            let is_api_key_auth = session_flags.is_api_key_auth;
            tasks
                .spawn(async move {
                    let mut params = serde_json::json!({
                    "session_id": session_id.0.to_string(),
                    "server_name": server_name,
                    "enabled": enabled,
                });
                    if let Some(digest) = digest {
                        params["digest"] = serde_json::Value::String(digest);
                    }
                    let req = acp::ExtRequest::new(
                        "fuigo/mcp/toggle",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize mcp/toggle params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(_) => Ok(()),
                        Err(e) => Err(format_acp_error(&e, is_api_key_auth)),
                    };
                    TaskResult::McpToggleDone {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::ToggleMcpTool {
            agent_id,
            session_id,
            server_name,
            tool_name,
            enabled,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "session_id": session_id.0.to_string(),
                    "server_name": server_name,
                    "tool_name": tool_name,
                    "enabled": enabled,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/mcp/toggle_tool",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize mcp/toggle_tool params")
                            .into(),
                    );
                    let result = match acp_send(req, &tx).await {
                        Ok(_) => Ok(()),
                        Err(e) => {
                            Err(
                                sanitize_user_error(&format!("couldn't toggle tool: {}", acp_error_text(&e))),
                            )
                        }
                    };
                    TaskResult::McpToggleDone {
                        agent_id,
                        result,
                    }
                });
        }
        Effect::ShareSession { agent_id, session_id } => {
            use fuigo_shell::session::{ShareSessionRequest, ShareSessionResponse};
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/share_session",
                        serde_json::value::to_raw_value(
                                &ShareSessionRequest {
                                    session_id: session_id.0.to_string(),
                                },
                            )
                            .expect("serialize share session params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            if let Some(err) = wrapper.get("error") {
                                let msg = err
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| "unknown error".to_string());
                                return TaskResult::ShareSessionFailed {
                                    agent_id,
                                    error: msg,
                                };
                            }
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            match serde_json::from_value::<
                                ShareSessionResponse,
                            >(inner.clone()) {
                                Ok(share_resp) => {
                                    TaskResult::ShareSessionComplete {
                                        agent_id,
                                        share_url: share_resp.share_url,
                                    }
                                }
                                Err(_) => {
                                    TaskResult::ShareSessionFailed {
                                        agent_id,
                                        error: "couldn't share session".to_string(),
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            TaskResult::ShareSessionFailed {
                                agent_id,
                                error: sanitize_user_error(
                                    &format!("couldn't share session: {}", acp_error_text(&e)),
                                ),
                            }
                        }
                    }
                });
        }
        Effect::FetchSessionAgentName { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    match fetch_session_info(&session_id, &tx).await {
                        Ok(info) => {
                            TaskResult::SessionAgentNameResolved {
                                agent_id,
                                agent_name: info.data.agent_name,
                            }
                        }
                        Err(e) => {
                            tracing::debug!("session agent name fetch failed: {e}");
                            TaskResult::SessionAgentNameResolved {
                                agent_id,
                                agent_name: None,
                            }
                        }
                    }
                });
        }
        Effect::ShowSessionInfo { agent_id, session_id, show_resolved_model, nonce } => {
            let is_api_key_auth = session_flags.is_api_key_auth;
            let api_key_env_set = fuigo_shell::agent::auth_method::has_fuigo_api_key_env();
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    match fetch_session_info(&session_id, &tx).await {
                        Ok(info) => {
                            let title = lookup_session_title(&session_id, &info.cwd)
                                .await;
                            let text = format_session_info(
                                &info,
                                title.as_deref(),
                                show_resolved_model,
                                is_api_key_auth,
                                api_key_env_set,
                            );
                            let fields = session_info_fields(
                                &info,
                                title.as_deref(),
                                show_resolved_model,
                                format_auth_method(is_api_key_auth, api_key_env_set),
                            );
                            TaskResult::SessionInfoComplete {
                                agent_id,
                                session_id,
                                info: Box::new(info),
                                text,
                                fields,
                                nonce,
                            }
                        }
                        Err(error) => {
                            TaskResult::SessionInfoFailed {
                                agent_id,
                                session_id,
                                error,
                                nonce,
                            }
                        }
                    }
                });
        }
        Effect::RenameSession { agent_id, session_id, title, cwd, kind } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    match session_rename_rpc(
                            &tx,
                            actions::RenameSessionRequest::for_rename(
                                session_id.0.to_string(),
                                title.clone(),
                                fuigo_paths::path_key(&cwd),
                                kind,
                            ),
                        )
                        .await
                    {
                        Ok(()) => {
                            TaskResult::RenameSessionComplete {
                                agent_id,
                                title,
                            }
                        }
                        Err(error) => {
                            TaskResult::RenameSessionFailed {
                                agent_id,
                                error,
                            }
                        }
                    }
                });
        }
        Effect::ResetSessionTitle {
            agent_id,
            session_id,
            cwd,
            kind,
            previous_display_name,
            previous_generated_title,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    match session_rename_rpc(
                            &tx,
                            actions::RenameSessionRequest::for_reset(
                                session_id.0.to_string(),
                                fuigo_paths::path_key(&cwd),
                                kind,
                            ),
                        )
                        .await
                    {
                        Ok(()) => {
                            TaskResult::ResetSessionTitleComplete {
                                agent_id,
                            }
                        }
                        Err(error) => {
                            TaskResult::ResetSessionTitleFailed {
                                agent_id,
                                error,
                                previous_display_name,
                                previous_generated_title,
                            }
                        }
                    }
                });
        }
        Effect::DeleteSession { source, session_id, cwd, after } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    #[derive(serde::Serialize)]
                    #[serde(rename_all = "camelCase")]
                    struct DeleteRequest {
                        session_id: String,
                        cwd: String,
                        confirmed: bool,
                    }
                    let request = acp::ExtRequest::new(
                        "fuigo/session/delete",
                        serde_json::value::to_raw_value(
                                &DeleteRequest {
                                    session_id: session_id.clone(),
                                    cwd,
                                    confirmed: true,
                                },
                            )
                            .expect("serialize delete params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            if let Some(err) = wrapper
                                .get("error")
                                .filter(|v| !v.is_null())
                            {
                                let msg = err
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| err.to_string());
                                return TaskResult::DeleteSessionFailed {
                                    source,
                                    session_id,
                                    error: msg,
                                };
                            }
                            TaskResult::DeleteSessionComplete {
                                source,
                                session_id,
                                after,
                            }
                        }
                        Err(e) => {
                            TaskResult::DeleteSessionFailed {
                                source,
                                session_id,
                                // The reason alone: the handler adds the one "Couldn't delete session:" prefix
                                error: sanitize_user_error_whole(&acp_error_text(&e)),
                            }
                        }
                    }
                });
        }
        Effect::SetCodingDataSharing {
            agent_id,
            opted_in,
            rollback_to_opted_in,
            seq,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/privacy/setCodingDataRetention",
                        serde_json::value::to_raw_value(
                                &serde_json::json!({ "codingDataRetentionOptOut": !opted_in }),
                            )
                            .expect("serialize params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = match serde_json::from_str(
                                resp.0.get(),
                            ) {
                                Ok(v) => v,
                                Err(e) => {
                                    return TaskResult::CodingDataSharingFailed {
                                        agent_id,
                                        error: format!("malformed response: {e}"),
                                        rollback_to_opted_in,
                                        seq,
                                    };
                                }
                            };
                            if let Some(err) = wrapper
                                .get("error")
                                .filter(|v| !v.is_null())
                            {
                                let msg = err
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| err.to_string());
                                return TaskResult::CodingDataSharingFailed {
                                    agent_id,
                                    error: msg,
                                    rollback_to_opted_in,
                                    seq,
                                };
                            }
                            let confirmed_opted_in = wrapper
                                .get("codingDataRetentionOptOut")
                                .and_then(|v| v.as_bool())
                                .map(|opt_out| !opt_out)
                                .unwrap_or(opted_in);
                            TaskResult::CodingDataSharingUpdated {
                                agent_id,
                                opted_in: confirmed_opted_in,
                                seq,
                            }
                        }
                        Err(e) => {
                            TaskResult::CodingDataSharingFailed {
                                agent_id,
                                error: acp_error_text(&e),
                                rollback_to_opted_in,
                                seq,
                            }
                        }
                    }
                });
        }
        Effect::ShowContextInfo { agent_id, session_id, nonce } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    match fetch_session_info(&session_id, &tx).await {
                        Ok(info) => {
                            TaskResult::ContextInfoComplete {
                                agent_id,
                                session_id,
                                info: Box::new(info),
                                nonce,
                            }
                        }
                        Err(error) => {
                            TaskResult::ContextInfoFailed {
                                agent_id,
                                session_id,
                                error,
                                nonce,
                            }
                        }
                    }
                });
        }
        Effect::FetchSessionUsage { agent_id, session_id, nonce } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    match fetch_session_usage(&session_id, &tx).await {
                        Ok(usage) => {
                            TaskResult::SessionUsageComplete {
                                agent_id,
                                session_id,
                                usage: Box::new(usage),
                                nonce,
                            }
                        }
                        Err(error) => {
                            TaskResult::SessionUsageFailed {
                                agent_id,
                                session_id,
                                error,
                                nonce,
                            }
                        }
                    }
                });
        }
        Effect::SendFeedback { agent_id, session_id, feedback_text, images } => {
            use fuigo_shell::session::ClientType;
            use fuigo_shell::session::acp_types::ClientFeedbackInput;
            let terminal_info = Some(
                crate::terminal::terminal_context().feedback_info(),
            );
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let input = ClientFeedbackInput {
                        session_id: session_id.0.to_string(),
                        client_type: ClientType::Tui,
                        rating_type: None,
                        rating_value: None,
                        feedback_text: Some(feedback_text.clone()),
                        images,
                        feedback_categories: vec![],
                        context_type: None,
                        turn_number: None,
                        request_id: None,
                        client_version: Some(fuigo_version::VERSION.to_string()),
                        metadata: None,
                        terminal_info,
                    };
                    let raw_params = match serde_json::value::to_raw_value(&input) {
                        Ok(v) => v,
                        Err(e) => {
                            return TaskResult::FeedbackFailed {
                                agent_id,
                                error: sanitize_user_error(
                                    &format!(
                                "couldn't serialize feedback: {e}"
                            ),
                                ),
                            };
                        }
                    };
                    let request = acp::ExtRequest::new(
                        "fuigo/feedback",
                        raw_params.into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(_) => {
                            TaskResult::FeedbackComplete {
                                agent_id,
                            }
                        }
                        Err(e) => {
                            TaskResult::FeedbackFailed {
                                agent_id,
                                error: sanitize_user_error(&feedback_send_error_text(&e)),
                            }
                        }
                    }
                });
        }
        Effect::UploadFeedbackTrace { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let raw_params = match serde_json::value::to_raw_value(
                        &serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                }),
                    ) {
                        Ok(v) => v,
                        Err(e) => {
                            return TaskResult::FeedbackTraceUploaded {
                                agent_id,
                                error: Some(
                                    sanitize_user_error(
                                        &format!(
                                "couldn't serialize trace upload: {e}"
                            ),
                                    ),
                                ),
                            };
                        }
                    };
                    let request = acp::ExtRequest::new(
                        "fuigo/feedback/upload-trace",
                        raw_params.into(),
                    );
                    match tokio::time::timeout(
                            std::time::Duration::from_millis(
                                crate::app::dispatch::FEEDBACK_TRACE_UPLOAD_TIMEOUT_MS,
                            ),
                            acp_send(request, &tx),
                        )
                        .await
                    {
                        Ok(Ok(_)) => {
                            TaskResult::FeedbackTraceUploaded {
                                agent_id,
                                error: None,
                            }
                        }
                        Ok(Err(e)) => {
                            TaskResult::FeedbackTraceUploaded {
                                agent_id,
                                error: Some(sanitize_user_error(&acp_error_text(&e))),
                            }
                        }
                        Err(_) => {
                            TaskResult::FeedbackTraceUploaded {
                                agent_id,
                                error: Some("trace upload timed out".to_string()),
                            }
                        }
                    }
                });
        }
        Effect::RewriteMemoryNote {
            agent_id,
            session_id,
            raw_text,
            context_summary,
            nonce,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/memory/rewrite",
                        serde_json::value::to_raw_value(
                                &serde_json::json!({
                        "sessionId": session_id.0.to_string(),
                        "rawText": raw_text,
                        "contextSummary": context_summary,
                    }),
                            )
                            .expect("serialize memory/rewrite params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let parsed: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let text = parsed
                                .get("result")
                                .and_then(|r| r.get("rewritten"))
                                .or_else(|| parsed.get("rewritten"))
                                .and_then(|v| v.as_str())
                                .map(String::from)
                                .unwrap_or(raw_text);
                            TaskResult::MemoryNoteRewritten {
                                agent_id,
                                result: Ok(text),
                                nonce,
                            }
                        }
                        Err(_) => {
                            TaskResult::MemoryNoteRewritten {
                                agent_id,
                                result: Ok(raw_text),
                                nonce,
                            }
                        }
                    }
                });
        }
        Effect::SaveMemoryNote { agent_id, session_id, text, cwd: _ } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/memory/save_note",
                        serde_json::value::to_raw_value(&serde_json::json!({
                            "sessionId": session_id.0.to_string(),
                            "text": text,
                        }))
                        .expect("serialize memory/save_note params")
                        .into(),
                    );
                    // The shell decides, at write time, whether this session has memory on, and does the write.
                    let result = decode_memory_save_response(acp_send(request, &tx).await);
                    TaskResult::MemoryNoteSaved { agent_id, result }
                });
        }
        Effect::SendBtw { agent_id, session_id, question, blocks, request_id } => {
            let tx = acp_tx.clone();
            let is_api_key_auth = session_flags.is_api_key_auth;
            tasks
                .spawn(async move {
                    let params = build_btw_params(&session_id, &question, blocks.as_deref(), request_id);
                    let request = acp::ExtRequest::new(
                        "fuigo/btw",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize btw params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let parsed: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let answer = parsed
                                .get("result")
                                .and_then(|r| r.get("answer"))
                                .and_then(|a| a.as_str())
                                .unwrap_or("No response")
                                .to_string();
                            TaskResult::BtwResponse {
                                agent_id,
                                result: Ok(answer),
                                request_id,
                            }
                        }
                        Err(e) => {
                            TaskResult::BtwResponse {
                                agent_id,
                                result: Err(format_acp_error(&e, is_api_key_auth)),
                                request_id,
                            }
                        }
                    }
                });
        }
        Effect::FetchBtwHistory { agent_id, session_id, binding_epoch } => {
            tasks.spawn(fetch_btw_history(agent_id, session_id, binding_epoch, acp_tx.clone()));
        }
        Effect::CancelBtw { session_id, request_id } => {
            let tx = acp_tx.clone();
            tasks.spawn(async move { send_btw_cancel(&tx, &session_id, request_id).await });
        }
        Effect::SendRecap { session_id, auto } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/recap",
                        serde_json::value::to_raw_value(
                                &serde_json::json!({
                        "sessionId": session_id.0.to_string(),
                        "auto": auto,
                    }),
                            )
                            .expect("serialize recap params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(_) => {
                            TaskResult::RecapRequested {
                                session_id,
                                auto,
                                error: None,
                            }
                        }
                        Err(e) => {
                            TaskResult::RecapRequested {
                                session_id,
                                auto,
                                error: Some(format!("recap request failed: {}", acp_error_text(&e))),
                            }
                        }
                    }
                });
        }
        Effect::SendInterject {
            agent_id,
            session_id,
            text,
            interjection_id,
            blocks,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let mut blocks = blocks;
                    if let Some(blocks) = &mut blocks {
                        text.stamp(blocks);
                    } else if text.is_literal() {
                        blocks = Some(vec![text.clone().into_block(None)]);
                    }
                    let params = build_interject_params(
                        &session_id,
                        &text.text,
                        &interjection_id,
                        blocks.as_deref(),
                    );
                    let request = acp::ExtRequest::new(
                        "fuigo/interject",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize interject params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(_) => {
                            TaskResult::InterjectQueued {
                                agent_id,
                            }
                        }
                        Err(e) => {
                            TaskResult::InterjectFailed {
                                agent_id,
                                error: sanitize_user_error(
                                    &format!("couldn't send interjection: {}", acp_error_text(&e)),
                                ),
                                text,
                                blocks,
                            }
                        }
                    }
                });
        }
        Effect::FetchCatalogEntry { kind, name } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({ "kind": kind, "name": name });
                    let request = acp::ExtRequest::new(
                        "fuigo/bundle/entry/get",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize bundle/entry/get params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            if let Some(err) = wrapper.get("error") {
                                let msg = err
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| "unknown error".to_string());
                                return TaskResult::CatalogEntryFailed {
                                    error: msg,
                                };
                            }
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            match serde_json::from_value::<
                                super::bundle::EntryGetResult,
                            >(inner.clone()) {
                                Ok(r) => {
                                    TaskResult::CatalogEntryReady {
                                        kind: r.kind,
                                        name: r.name,
                                        content: r.content,
                                    }
                                }
                                Err(e) => {
                                    tracing::debug!("failed to parse catalog entry response: {e}");
                                    TaskResult::CatalogEntryFailed {
                                        error: "couldn't load entry".to_string(),
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            TaskResult::CatalogEntryFailed {
                                error: sanitize_user_error(
                                    &format!("couldn't load entry: {}", acp_error_text(&e)),
                                ),
                            }
                        }
                    }
                });
        }
        Effect::FetchBundleStatus => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/bundle/status",
                        serde_json::value::to_raw_value(&serde_json::json!({}))
                            .expect("serialize bundle/status params")
                            .into(),
                    );
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            if let Some(err) = wrapper.get("error") {
                                let msg = err
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| "unknown error".to_string());
                                return TaskResult::BundleStatusFailed {
                                    error: msg,
                                };
                            }
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            match serde_json::from_value::<
                                super::bundle::BundleStatusResult,
                            >(inner.clone()) {
                                Ok(r) => {
                                    TaskResult::BundleStatusReady {
                                        has_cache: r.has_cache,
                                        version: r.version,
                                        personas: r.personas,
                                        roles: r.roles,
                                        agents: r.agents,
                                        skills: r.skills,
                                        persona_details: r.persona_details,
                                        role_details: r.role_details,
                                    }
                                }
                                Err(_) => {
                                    TaskResult::BundleStatusFailed {
                                        error: "couldn't fetch bundle status".to_string(),
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            TaskResult::BundleStatusFailed {
                                error: sanitize_user_error(
                                    &format!("couldn't fetch bundle status: {}", acp_error_text(&e)),
                                ),
                            }
                        }
                    }
                });
        }
        Effect::RefreshAvailableCommands { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({ "sessionId": session_id });
                    let req = acp::ExtRequest::new(
                        "fuigo/commands/list",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize commands/list params")
                            .into(),
                    );
                    match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let inner = wrapper.get("result").unwrap_or(&wrapper);
                            let commands: Vec<acp::AvailableCommand> = inner
                                .get("commands")
                                .and_then(|v| serde_json::from_value(v.clone()).ok())
                                .unwrap_or_default();
                            TaskResult::AvailableCommandsRefreshed {
                                agent_id,
                                commands,
                            }
                        }
                        Err(e) => {
                            tracing::warn!("commands/list refresh failed: {}", acp_error_text(&e));
                            TaskResult::AvailableCommandsRefreshed {
                                agent_id,
                                commands: vec![],
                            }
                        }
                    }
                });
        }
        Effect::FetchRewindPoints { agent_id, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/rewind/points",
                        serde_json::value::to_raw_value(
                                &serde_json::json!({
                        "sessionId": session_id.0.to_string()
                    }),
                            )
                            .expect("serialize rewind/points params")
                            .into(),
                    );
                    match acp_send_bounded(request, &tx, "Loading rewind points").await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            if let Some(err) = wrapper
                                .get("error")
                                .filter(|v| !v.is_null())
                            {
                                return TaskResult::RewindPointsFailed {
                                    agent_id,
                                    error: err.as_str().unwrap_or("unknown error").to_string(),
                                };
                            }
                            let result_val = wrapper
                                .get("result")
                                .cloned()
                                .unwrap_or(wrapper.clone());
                            match serde_json::from_value::<
                                crate::views::rewind::RewindPointsResponse,
                            >(result_val) {
                                Ok(r) => {
                                    TaskResult::RewindPointsLoaded {
                                        agent_id,
                                        points: r.rewind_points,
                                        undo_available: r.undo_available,
                                    }
                                }
                                Err(e) => {
                                    TaskResult::RewindPointsFailed {
                                        agent_id,
                                        error: format!("invalid response: {e}"),
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            TaskResult::RewindPointsFailed {
                                agent_id,
                                error: sanitize_user_error(&acp_error_text(&e)),
                            }
                        }
                    }
                });
        }
        Effect::RewindExecute {
            agent_id,
            session_id,
            target_prompt_index,
            mode,
            force,
            approved,
            keep,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let request = acp::ExtRequest::new(
                        "fuigo/rewind/execute",
                        serde_json::value::to_raw_value(
                                &rewind_execute_params(
                                    session_id.0.as_ref(),
                                    target_prompt_index,
                                    mode,
                                    force,
                                    &approved,
                                    &keep,
                                ),
                            )
                            .expect("serialize rewind/execute params")
                            .into(),
                    );
                    // The dry run has a deadline; a real rewind is never abandoned while it changes files.
                    let sent = if force {
                        acp_send(request, &tx).await
                    } else {
                        acp_send_bounded(request, &tx, "Checking files for rewind").await
                    };
                    match sent {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let result_val = wrapper
                                .get("result")
                                .cloned()
                                .unwrap_or(wrapper.clone());
                            match serde_json::from_value::<
                                crate::views::rewind::RewindResponse,
                            >(result_val) {
                                Ok(r) => {
                                    TaskResult::RewindExecuteComplete {
                                        agent_id,
                                        response: r,
                                    }
                                }
                                Err(e) => {
                                    TaskResult::RewindExecuteFailed {
                                        agent_id,
                                        error: format!("invalid response: {e}"),
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            TaskResult::RewindExecuteFailed {
                                agent_id,
                                error: sanitize_user_error(&acp_error_text(&e)),
                            }
                        }
                    }
                });
        }
        Effect::RewindUndo {
            agent_id,
            session_id,
            run,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                        "sessionId": session_id.0.as_ref(),
                        "run": run,
                    });
                    let raw = match serde_json::value::to_raw_value(&params) {
                        Ok(raw) => raw,
                        Err(e) => {
                            return TaskResult::RewindUndoFailed {
                                agent_id,
                                error: e.to_string(),
                            };
                        }
                    };
                    let request = acp::ExtRequest::new("fuigo/rewind/undo", raw.into());
                    match acp_send(request, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let result_val = wrapper
                                .get("result")
                                .cloned()
                                .unwrap_or(wrapper.clone());
                            match serde_json::from_value::<
                                crate::views::rewind::RewindUndoResponse,
                            >(result_val) {
                                Ok(response) => TaskResult::RewindUndoComplete {
                                    agent_id,
                                    run,
                                    response,
                                },
                                Err(e) => TaskResult::RewindUndoFailed {
                                    agent_id,
                                    error: format!("invalid response: {e}"),
                                },
                            }
                        }
                        Err(e) => TaskResult::RewindUndoFailed {
                            agent_id,
                            error: sanitize_user_error(&acp_error_text(&e)),
                        },
                    }
                });
        }
        Effect::DeepSearchSessions { host, generation, query, seq, headless_policy } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let deadline = tokio::time::Instant::now()
                        + std::time::Duration::from_secs(30);
                    let retry_interval = std::time::Duration::from_secs(3);
                    let mut results = Vec::new();
                    loop {
                        let params = serde_json::json!({
                        "query": query,
                        "limit": 20,
                        "includeContent": true,
                        "headless": headless_policy.as_wire_str(),
                    });
                        let request = acp::ExtRequest::new(
                            "fuigo/session/search",
                            serde_json::value::to_raw_value(&params)
                                .expect("serialize deep search params")
                                .into(),
                        );
                        let remaining = deadline
                            .saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let result = tokio::time::timeout(
                                remaining,
                                acp_send(request, &tx),
                            )
                            .await;
                        match result {
                            Ok(Ok(resp)) => {
                                let wrapper: serde_json::Value = serde_json::from_str(
                                        resp.0.get(),
                                    )
                                    .unwrap_or_default();
                                let payload = wrapper.get("result").unwrap_or(&wrapper);
                                if let Some(hits) = payload.get("results") {
                                    results = serde_json::from_value::<
                                        Vec<
                                            fuigo_shell::extensions::session_search::SearchSessionHit,
                                        >,
                                    >(hits.clone())
                                        .unwrap_or_default();
                                }
                                let bootstrapping = payload
                                    .get("bootstrapping")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                if !bootstrapping {
                                    break;
                                }
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("deep search failed: {}", acp_error_text(&e));
                                break;
                            }
                            Err(_) => {
                                tracing::warn!("deep search timed out");
                                break;
                            }
                        }
                        tokio::time::sleep(retry_interval).await;
                    }
                    TaskResult::DeepSearchResults {
                        host,
                        generation,
                        results,
                        seq,
                    }
                });
        }
        Effect::ForkSession {
            agent_id,
            parent_session_id,
            parent_cwd,
            parent_is_worktree,
            new_session_id,
            at_turn,
        } => {
            let tx = acp_tx.clone();
            let pinned_local = session_flags.pinned_local_resume.as_ref()
                .is_some_and(|(id, project)| id == parent_session_id.0.as_ref() && project == &parent_cwd);
            tasks
                .spawn(async move {
                    let sid_str = parent_session_id.0.to_string();
                    let parent_cwd_str = fuigo_paths::path_key(&parent_cwd);
                    if let Some(ref nid) = new_session_id
                        && let Err(e) = crate::app::session_startup::ensure_session_id_available(
                            nid,
                            &parent_cwd_str,
                        )
                    {
                        return TaskResult::ForkSessionFailed {
                            agent_id,
                            error: sanitize_user_error(&e.to_string()),
                        };
                    }
                    let payload = crate::app::session_startup::fork_session_params(
                        &sid_str,
                        &parent_cwd,
                        new_session_id.as_deref(),
                        parent_is_worktree,
                        at_turn.map(|n| n.saturating_sub(1)),
                        pinned_local,
                    );
                    let req = acp::ExtRequest::new(
                        "fuigo/session/fork",
                        serde_json::value::to_raw_value(&payload)
                            .expect("serialize fork params")
                            .into(),
                    );
                    match acp_send(req, &tx).await {
                        Ok(resp) => {
                            if let Some(err) = crate::app::session_startup::fork_response_error(
                                resp.0.get(),
                            ) {
                                let msg = err.trim_matches('"').to_string();
                                return TaskResult::ForkSessionFailed {
                                    agent_id,
                                    error: sanitize_user_error_whole(&format!("fork failed: {msg}")),
                                };
                            }
                            match crate::app::session_startup::fork_response_new_session_id(
                                resp.0.get(),
                            ) {
                                Some(sid) => {
                                    TaskResult::ForkSessionReady {
                                        agent_id,
                                        new_session_id: acp::SessionId::new(sid),
                                        cwd: parent_cwd,
                                        parent_session_id,
                                    }
                                }
                                None => {
                                    TaskResult::ForkSessionFailed {
                                        agent_id,
                                        error: "fork response missing newSessionId".into(),
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            TaskResult::ForkSessionFailed {
                                agent_id,
                                error: sanitize_user_error_whole(&format!("fork failed: {}", acp_error_text(&e))),
                            }
                        }
                    }
                });
        }
        Effect::HydrateSessionMetaFromDisk {
            agent_id,
            session_id,
            cwd,
            last_turn_summary_gen,
        } => {
            tasks
                .spawn(async move {
                    let info = fuigo_shell::session::info::Info {
                        id: session_id,
                        cwd: fuigo_paths::path_key(&cwd),
                    };
                    #[allow(clippy::disallowed_methods, reason = "read-only: reads summary.json for the session title")]
                    let path = fuigo_shell::session::persistence::session_dir(&info)
                        .join("summary.json");
                    type DiskTitle = (Option<(String, bool)>, Option<String>);
                    let (title, last_turn_summary) = tokio::task::spawn_blocking(move || -> Option<
                            DiskTitle,
                        > {
                            let raw = std::fs::read_to_string(path).ok()?;
                            let summary: fuigo_shell::session::persistence::Summary = serde_json::from_str(
                                    &raw,
                                )
                                .ok()?;
                            let manual = summary.manual_title_opt();
                            let is_manual = manual.is_some();
                            let title = manual
                                .or_else(|| summary.display_title_opt())
                                .map(|t| (t, is_manual));
                            Some((title, summary.last_turn_summary))
                        })
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or((None, None));
                    TaskResult::SessionMetaFromDisk {
                        agent_id,
                        title,
                        last_turn_summary,
                        last_turn_summary_gen,
                    }
                });
        }
        Effect::FetchBilling { agent_id, silent, nonce } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    use fuigo_shell::extensions::billing::BillingConfigResponse;
                    let req = acp::ExtRequest::new(
                        "fuigo/billing",
                        serde_json::value::to_raw_value(&serde_json::json!({}))
                            .expect("serialize billing params")
                            .into(),
                    );
                    let parsed = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let result = wrapper.get("result").unwrap_or(&wrapper);
                            serde_json::from_value::<
                                BillingConfigResponse,
                            >(result.clone())
                        }
                        Err(e) => {
                            return TaskResult::BillingError {
                                agent_id,
                                error: sanitize_user_error(&acp_error_text(&e)),
                                silent,
                                nonce,
                            };
                        }
                    };
                    let billing = match parsed {
                        Ok(billing) => billing,
                        Err(e) => {
                            return TaskResult::BillingError {
                                agent_id,
                                error: format!("Parse error: {e}"),
                                silent,
                                nonce,
                            };
                        }
                    };
                    let subscription_tier = billing.subscription_tier;
                    let balance = billing.config.map(credit_balance_from_config);
                    let autotopup = if has_prepaid_credits(balance.as_ref()) {
                        fetch_auto_topup_info(&tx).await
                    } else {
                        crate::views::credit_bar::AutoTopupFetch::Cleared
                    };
                    TaskResult::BillingFetched {
                        agent_id,
                        balance,
                        silent,
                        subscription_tier,
                        autotopup,
                        nonce,
                    }
                });
        }
        Effect::RefreshGate => {
            tasks
                .spawn(async move {
                    let settings = tokio::task::spawn_blocking(|| {
                            if !fuigo_shell::util::config::resolve_remote_fetch_enabled() {
                                return None;
                            }
                            let fuigo_home = fuigo_shell::util::fuigo_home::fuigo_home();
                            let store = fuigo_shell::auth::read_auth_json(
                                    &fuigo_home.join("auth.json"),
                                )
                                .ok()?;
                            let scope = fuigo_shell::auth::FuigoComConfig::default()
                                .auth_scope();
                            let auth = fuigo_shell::auth::lookup_auth(
                                &store,
                                &scope,
                            )?;
                            let proxy_base = std::env::var(
                                    "FUIGO_CLI_CHAT_PROXY_BASE_URL",
                                )
                                .unwrap_or_else(|_| {
                                    fuigo_shell::agent::config::CLI_CHAT_PROXY_BASE_URL_DEFAULT
                                        .to_owned()
                                });
                            fuigo_shell::remote::fetch_settings_blocking(
                                    &proxy_base,
                                    &auth,
                                    None,
                                )
                                .into_option()
                        })
                        .await
                        .ok()
                        .flatten();
                    TaskResult::GateRefreshed {
                        settings,
                    }
                });
        }
        Effect::FetchAppBilling { nonce } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    use fuigo_shell::extensions::billing::BillingConfigResponse;
                    let req = acp::ExtRequest::new(
                        "fuigo/billing",
                        serde_json::value::to_raw_value(&serde_json::json!({}))
                            .expect("serialize billing params")
                            .into(),
                    );
                    let resp = match acp_send(req, &tx).await {
                        Ok(resp) => resp,
                        Err(e) => {
                            return TaskResult::AppBillingError {
                                error: sanitize_user_error(&format!("{e}")),
                                nonce,
                            };
                        }
                    };
                    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get())
                        .unwrap_or_default();
                    let result = wrapper.get("result").unwrap_or(&wrapper);
                    let billing = match serde_json::from_value::<
                        BillingConfigResponse,
                    >(result.clone()) {
                        Ok(billing) => billing,
                        Err(e) => {
                            return TaskResult::AppBillingError {
                                error: format!("Parse error: {e}"),
                                nonce,
                            };
                        }
                    };
                    let balance = billing
                        .config
                        .map(|c| crate::views::credit_bar::CreditBalance {
                            period_end_display: None,
                            ..credit_balance_from_config(c)
                        });
                    let autotopup = if has_prepaid_credits(balance.as_ref()) {
                        fetch_auto_topup_info(&tx).await
                    } else {
                        crate::views::credit_bar::AutoTopupFetch::Cleared
                    };
                    TaskResult::AppBillingFetched {
                        balance,
                        autotopup,
                        nonce,
                    }
                });
        }
        Effect::DebounceSuggestions { agent_id, generation } => {
            tasks
                .spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    TaskResult::SuggestionDebounceExpired {
                        agent_id,
                        generation,
                    }
                });
        }
        Effect::DebouncePluginCta { agent_id, generation } => {
            tasks
                .spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    TaskResult::PluginCtaDebounceExpired {
                        agent_id,
                        generation,
                    }
                });
        }
        Effect::FetchShellSuggestions {
            agent_id,
            text,
            cursor,
            cwd,
            generation,
            limit,
            include_ai,
            ai_model,
            session_id,
            token_only,
        } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    // By reference: echoed back below as `request_text`.
                    "text": &text,
                    "cursor": cursor,
                    "cwd": cwd,
                    "includeAi": include_ai,
                    "aiModel": ai_model,
                    "sessionId": session_id,
                    "limit": limit,
                    "generation": generation,
                    "tokenOnly": token_only,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/suggest",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize suggest params")
                            .into(),
                    );
                    match acp_send(req, &tx).await {
                        Ok(resp) => {
                            let wrapper: serde_json::Value = serde_json::from_str(
                                    resp.0.get(),
                                )
                                .unwrap_or_default();
                            let parsed = crate::views::suggestion_controller::SuggestResponseParsed::from_json(
                                &wrapper,
                            );
                            match parsed {
                                Some(response) => {
                                    TaskResult::ShellSuggestionsLoaded {
                                        agent_id,
                                        response,
                                        request_text: text,
                                        request_cursor: cursor,
                                    }
                                }
                                None => TaskResult::CancelComplete,
                            }
                        }
                        Err(_) => TaskResult::CancelComplete,
                    }
                });
        }
        Effect::FetchPromptSuggestion { agent_id, generation, model, session_id } => {
            let tx = acp_tx.clone();
            tasks
                .spawn(async move {
                    let params = serde_json::json!({
                    "generation": generation,
                    "model": model,
                    "sessionId": session_id,
                });
                    let req = acp::ExtRequest::new(
                        "fuigo/suggestPrompt",
                        serde_json::value::to_raw_value(&params)
                            .expect("serialize suggestPrompt params")
                            .into(),
                    );
                    let suggestion = match acp_send(req, &tx).await {
                        Ok(resp) => {
                            serde_json::from_str::<serde_json::Value>(resp.0.get())
                                .ok()
                                .as_ref()
                                .map(|v| v.get("result").unwrap_or(v))
                                .and_then(|r| r.get("suggestion"))
                                .and_then(|s| s.as_str())
                                .map(str::to_owned)
                        }
                        Err(_) => None,
                    };
                    TaskResult::PromptSuggestionLoaded {
                        agent_id,
                        suggestion,
                        generation,
                    }
                });
        }
    }
    (false, meta)
}
/// Fetch session info from ACP via `fuigo/session/info`.
async fn fetch_session_info(
    session_id: &acp::SessionId,
    tx: &AcpAgentTx,
) -> Result<SessionInfoResponse, String> {
    let request = acp::ExtRequest::new(
        "fuigo/session/info",
        serde_json::value::to_raw_value(
                &serde_json::json!({
            "sessionId": session_id.0.to_string()
        }),
            )
            .expect("serialize session/info params")
            .into(),
    );
    let resp = acp_send(request, tx)
        .await
        .map_err(|e| sanitize_user_error(&format!("couldn't fetch session info: {}", acp_error_text(&e))))?;
    let envelope: ExtMethodResult<SessionInfoResponse> = serde_json::from_str(
            resp.0.get(),
        )
        .map_err(|e| {
            tracing::debug!("typed session info deser failed: {e}");
            "invalid session info response".to_string()
        })?;
    if let Some(err) = envelope.error {
        let msg = err.as_str().map(String::from).unwrap_or_else(|| err.to_string());
        return Err(msg);
    }
    envelope.result.ok_or_else(|| "session info response missing result".to_string())
}
/// Fetch [`PromptUsage`] via `fuigo/session/usage` (bare response, no envelope).
async fn fetch_session_usage(
    session_id: &acp::SessionId,
    tx: &AcpAgentTx,
) -> Result<fuigo_shell::extensions::notification::PromptUsage, String> {
    let request = acp::ExtRequest::new(
        "fuigo/session/usage",
        serde_json::value::to_raw_value(
                &serde_json::json!({
            "sessionId": session_id.0.to_string()
        }),
            )
            .expect("serialize session/usage params")
            .into(),
    );
    let resp = acp_send(request, tx)
        .await
        .map_err(|e| {
            if i32::from(e.code) == i32::from(acp::Error::method_not_found().code) {
                "not supported by this agent version".to_string()
            } else {
                sanitize_user_error(&acp_error_text(&e))
            }
        })?;
    let parsed: fuigo_shell::extensions::usage::SessionUsageResponse = serde_json::from_str(
            resp.0.get(),
        )
        .map_err(|e| {
            tracing::debug!("session usage deser failed: {e}");
            "invalid session usage response".to_string()
        })?;
    Ok(parsed.usage)
}
/// Shared `fuigo/session/rename` RPC for rename and `/rename --auto`.
async fn session_rename_rpc(
    tx: &AcpAgentTx,
    request: actions::RenameSessionRequest,
) -> Result<(), String> {
    let ext = acp::ExtRequest::new(
        "fuigo/session/rename",
        serde_json::value::to_raw_value(&request)
            .expect("serialize rename params")
            .into(),
    );
    match acp_send(ext, tx).await {
        Ok(resp) => {
            let wrapper: serde_json::Value = serde_json::from_str(resp.0.get())
                .unwrap_or_default();
            if let Some(err) = wrapper.get("error").filter(|v| !v.is_null()) {
                let msg = err
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| err.to_string());
                return Err(msg);
            }
            Ok(())
        }
        Err(e) => Err(session_rename_error_text(&e)),
    }
}
/// The reason a failed `fuigo/session/rename` reports. The line that shows it already says what failed ("Couldn't
/// rename session: ..." / "Couldn't reset session title: ..."), so this is the reason alone.
pub(crate) fn session_rename_error_text(error: &acp::Error) -> String {
    sanitize_user_error_whole(&acp_error_text(error))
}
/// Session title from local persistence: loads only this session's summary, never the all-sessions list.
/// `cwd` comes from the `fuigo/session/info` response.
async fn lookup_session_title(session_id: &acp::SessionId, cwd: &str) -> Option<String> {
    lookup_session_title_in(
            fuigo_shell::util::fuigo_home::fuigo_home(),
            session_id,
            cwd,
        )
        .await
}
/// The title `--resume <id>` shows before the session loads: that one session's summary, in its original workspace when the
/// launch resolved one, else in the launch folder. Never lists the other sessions.
pub(crate) async fn session_title_for_resume(
    root: std::path::PathBuf,
    session_id: &str,
    original_cwd: Option<&std::path::Path>,
    launch_cwd: &std::path::Path,
) -> Option<String> {
    let cwd = original_cwd.unwrap_or(launch_cwd).to_string_lossy().into_owned();
    lookup_session_title_in(root, &acp::SessionId::new(session_id), &cwd).await
}
/// [`lookup_session_title`] against an explicit root, for tests.
async fn lookup_session_title_in(
    root: std::path::PathBuf,
    session_id: &acp::SessionId,
    cwd: &str,
) -> Option<String> {
    use fuigo_shell::session::storage::{JsonlStorageAdapter, StorageAdapter};
    let info = fuigo_shell::session::info::Info {
        id: session_id.clone(),
        cwd: cwd.to_string(),
    };
    JsonlStorageAdapter::with_root(root)
        .load_summary(&info)
        .await
        .ok()
        .and_then(|s| s.display_title_opt())
}
/// Format session info into a human-readable string.
///
/// Mirrors the TUI's `render_session_info` for pager display.
/// Structured `/session-info` rows: the single source of truth for both the formatted string ([`format_session_info`]) and the modal.
/// Neither has to re-parse the other.
/// Auth is not a field here; it is prose the string appends on its own.
/// `compact` marks the dense model/runtime group the modal renders as `Label: value` on one line.
/// The reason a `fuigo/feedback` request failed, as the user reads it after "Couldn't send feedback: " (P152).
/// The shell's own sentence (its error `data` message, e.g. "Feedback is disabled. To enable, ...") when it gave one,
/// so the line carries no second "couldn't send feedback" and no JSON-RPC headline such as "Internal error"; else the
/// generic rendering.
pub(crate) fn feedback_send_error_text(err: &acp::Error) -> String {
    err.data
        .as_ref()
        .and_then(fuigo_shell::sampling::error::error_detail_from_data)
        .filter(|detail| !detail.trim().is_empty())
        .unwrap_or_else(|| acp_error_text(err))
}

fn session_info_fields(
    info: &SessionInfoResponse,
    title: Option<&str>,
    show_resolved_model: bool,
    auth_method: &str,
) -> Vec<SessionInfoField> {
    session_info_fields_with_sandbox_warning(
        info,
        title,
        show_resolved_model,
        auth_method,
        fuigo_sandbox::command_network_restricted(),
        fuigo_sandbox::unavailable_warning().as_deref(),
    )
}

/// `sandbox_warning` is the "profile set but sandboxing unavailable here" text, shown as a `Sandbox warning` line.
fn session_info_fields_with_sandbox_warning(
    info: &SessionInfoResponse,
    title: Option<&str>,
    show_resolved_model: bool,
    auth_method: &str,
    network_restricted: bool,
    sandbox_warning: Option<&str>,
) -> Vec<SessionInfoField> {
    let mut fields = Vec::new();
    let mut push = |label: &'static str, value: String, compact: bool| {
        fields
            .push(SessionInfoField {
                label,
                value,
                compact,
            });
    };
    if let Some(t) = title {
        push("Title", t.to_string(), false);
    }
    push(
        "Shell version",
        fuigo_version::display_version(fuigo_update::channel_label()),
        false,
    );
    push("Auth method", auth_method.to_string(), false);
    push("Session ID", info.session_id.to_string(), false);
    if let Some(id) = info.data.conversation_id.as_deref().filter(|id| !id.is_empty()) {
        push("Conversation ID", id.to_string(), false);
    }
    push(
        "Working directory",
        fuigo_paths::path_from_key(&info.cwd).display().to_string(),
        false,
    );
    let model = info.data.model.as_deref().unwrap_or("unknown");
    let model_display = fuigo_shell::session::model_display_name(
        info.data.model_display_name.as_deref(),
        model,
        info.data.resolved_model_id.as_deref(),
        show_resolved_model,
    );
    push("Model", model_display.to_string(), true);
    if info.data.show_model_fingerprint
        && let Some(fp) = info.data.model_fingerprint.as_deref()
    {
        push("Model Hash", fp.to_string(), true);
    }
    if let Some(b) = info.data.api_backend.as_deref() {
        push("API Backend", b.to_string(), true);
    }
    if let Some(profile) = fuigo_sandbox::profile_name() {
        push("Sandbox", profile.to_string(), true);
    }
    if let Some(warning) = sandbox_warning {
        push("Sandbox warning", warning.to_string(), false);
    }
    push(
        "Command network",
        if network_restricted { "restricted by sandbox" } else { "not restricted" }.to_string(),
        true,
    );
    push("Turn", info.data.turn_index.to_string(), true);
    let ctx = &info.data.context;
    push(
        "Context",
        format!("{} / {} tokens ({}%)", ctx.used, ctx.total, ctx.usage_pct),
        true,
    );
    fields
}
/// The `/session-info` block as a plain string for minimal-mode scrollback.
/// Built from [`session_info_fields`] (one `  Label: value` line each) with the auth prose spliced in after the shell version.
/// That keeps it a single source of truth with the modal.
fn format_session_info(
    info: &SessionInfoResponse,
    title: Option<&str>,
    show_resolved_model: bool,
    is_api_key_auth: bool,
    api_key_env_set: bool,
) -> String {
    let auth_method = format_auth_method(is_api_key_auth, api_key_env_set);
    let mut out = String::new();
    for field in session_info_fields(info, title, show_resolved_model, auth_method) {
        out.push_str("  ");
        out.push_str(field.label);
        out.push_str(": ");
        out.push_str(&field.value);
        out.push('\n');
    }
    out.truncate(out.trim_end_matches('\n').len());
    out
}
/// Auth section for `/session-info`: active login method.
///
/// This reflects the process login / ACP auth method, not per-model sampling credentials (a model `api_key`/`env_key` can still own the turn).
fn format_auth_method(is_api_key_auth: bool, api_key_env_set: bool) -> &'static str {
    match (is_api_key_auth, api_key_env_set) {
        (true, true) => "API key (FUIGO_API_KEY)",
        (true, false) => "API key",
        (false, _) => "OAuth",
    }
}
/// Build the single text content block for a plain `Effect::SendPrompt`.
///
/// Non-empty `skill_token_ranges` are stamped into the block `_meta` as `skillTokenRanges: [[start, end], …]`.
/// Session replay then restyles the echo exactly like the composer highlighted it at submit time.
/// Contract: the offsets index this block's `text`, which is displayed verbatim.
/// This producer never combines them with a `displayText` override, and the tracker ignores them when one is present.
/// Ordinary prompts with empty ranges keep `meta: None`.
/// Extracted from the spawn for testability.
fn plain_prompt_content_block(
    text: fuigo_shell::extensions::prompt_meta::PromptText,
    skill_token_ranges: &[std::ops::Range<usize>],
) -> acp::ContentBlock {
    let meta = if skill_token_ranges.is_empty() {
        None
    } else {
        let ranges: Vec<serde_json::Value> = skill_token_ranges
            .iter()
            .map(|r| serde_json::json!([r.start, r.end]))
            .collect();
        let mut map = acp::Meta::new();
        map.insert(
            crate::acp::meta::user_prompt_meta::SKILL_TOKEN_RANGES.into(),
            serde_json::Value::Array(ranges),
        );
        Some(map)
    };
    text.into_block(meta)
}
/// Build the `PromptRequest._meta` payload: `promptId` for notification / response correlation, plus `screenMode`.
/// `screenMode` is `fullscreen` | `inline` | `minimal` (headless stamps `"headless"` in its own path).
/// The shell uses it to attribute `prompt_submitted` telemetry to minimal vs. regular usage.
/// `screen_mode` is `None` only under `SessionFlags::default()` (tests); the key is omitted then, keeping the legacy wire shape byte-identical.
/// Extracted from the spawns for testability.
fn prompt_request_meta(
    prompt_id: &str,
    screen_mode: Option<&'static str>,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("promptId".into(), serde_json::Value::String(prompt_id.into()));
    if let Some(mode) = screen_mode {
        map.insert("screenMode".into(), serde_json::Value::String(mode.into()));
    }
    serde_json::Value::Object(map)
}
pub(crate) fn rewind_execute_params(
    session_id: &str,
    target_prompt_index: usize,
    mode: crate::views::rewind::RewindScope,
    force: bool,
    approved: &[String],
    keep: &[String],
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "sessionId": session_id,
        "targetPromptIndex": target_prompt_index,
        "force": force,
        "mode": mode.wire(),
    });
    if force {
        params["approvedConflicts"] = serde_json::json!(approved);
        params["keepConflicts"] = serde_json::json!(keep);
    }
    params
}
/// Build the `fuigo/btw` params.
/// `content` is omitted when `None` so a text-only side question stays byte-identical on the wire.
fn build_btw_params(
    session_id: &acp::SessionId,
    question: &str,
    blocks: Option<&[acp::ContentBlock]>,
    request_id: Option<uuid::Uuid>,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "sessionId": session_id.0.to_string(),
        "question": question,
    });
    if let Some(request_id) = request_id {
        params["requestId"] = serde_json::Value::String(request_id.to_string());
    }
    if let Some(blocks) = blocks {
        params["content"] = serde_json::to_value(blocks)
            .expect("serialize btw content");
    }
    params
}
fn stamp_queue_edit(
    params: &mut serde_json::Value,
    prompt: fuigo_shell::extensions::prompt_meta::PromptText,
) {
    if prompt.is_literal() {
        params["sendAsText"] = serde_json::Value::Bool(true);
    }
    if prompt.is_dictated() {
        params["dictated"] = serde_json::Value::Bool(true);
    }
    params["newText"] = serde_json::Value::String(prompt.text);
}

/// Build the `fuigo/interject` params.
/// The optional structured `content` (text and images) is omitted ENTIRELY when `None` so the legacy wire shape stays byte-identical.
/// Extracted from the spawn for testability.
fn build_interject_params(
    session_id: &acp::SessionId,
    text: &str,
    interjection_id: &str,
    blocks: Option<&[acp::ContentBlock]>,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "sessionId": session_id.0.to_string(),
        "text": text,
        "interjectionId": interjection_id,
    });
    if let Some(blocks) = blocks {
        params["content"] = serde_json::to_value(blocks)
            .expect("serialize interject content");
    }
    params
}
#[cfg(test)]
mod tests;
