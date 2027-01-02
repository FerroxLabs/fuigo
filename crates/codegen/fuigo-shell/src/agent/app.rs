use crate::agent::config::{Config as AgentConfig, ModelEntry};
use crate::agent::init::{bootstrap, exit_on_config_error};
use crate::agent::models::{ModelFetchAuth, prefetch_models_blocking};
use crate::agent::mvp_agent::MvpAgent;
#[cfg(test)]
use crate::auth::AuthMode;
use crate::auth::{AuthManager, FuigoAuth, FuigoComConfig, run_auth_flow};
use crate::leader::protocol::InternalMethod;
use crate::util::fuigo_home;
use agent_client_protocol as acp;
use fuigo_acp_lib::AcpAgentGatewaySender as GatewaySender;
use parking_lot::Mutex;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, simplex};
use tokio::sync::{Mutex as TokioMutex, mpsc};
use tokio::time::Duration;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
const MAX_BUFFER_SIZE: usize = 8 * 1024 * 1024;
use indexmap::IndexMap;
/// Configuration for periodic auto-update checking in leader mode.
///
/// A long-running leader periodically calls `check_fn` to check for updates.
/// `check_fn` both detects whether a newer version is available **and** downloads/installs it.
/// It returns `true` only when the new binary is on disk and the leader should shut down so the next `connect_or_spawn` picks it up.
///
/// If the download fails, `check_fn` should return `false` so the leader stays alive and retries on the next interval.
pub struct LeaderAutoUpdateConfig {
    /// Interval between update checks (default: 1 hour).
    pub check_interval: Duration,
    /// Async function that checks for, downloads, and installs an update.
    /// Returns `true` if the update was installed successfully and the leader should shut down.
    /// Returns `false` to stay alive (no update, or download failed).
    pub check_fn:
        Box<dyn Fn() -> Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync>,
}
/// Timeout for a single check_fn call.
/// The check_fn may include both a version check and a binary download, so this must cover large downloads on slow connections.
/// Kept in sync with the artifact download timeout (20 minutes) so the leader does not abandon a transfer still within the HTTP client's budget.
/// If the call takes longer than this, we abandon the attempt and retry on the next interval.
/// The select! with the cancellation token keeps the loop responsive to shutdown signals even while waiting.
const AUTO_UPDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long the auto-update shutdown waits for session actors to flush before the leader exits.
/// Aliases the shared [`crate::agent::activity::SESSION_FLUSH_GRACE`].
/// This path and the in-process agent's `/exit` / headless-quit flush therefore cannot drift apart.
const AUTO_UPDATE_FLUSH_GRACE: Duration = crate::agent::activity::SESSION_FLUSH_GRACE;
/// Consecutive busy deferrals after which an installed update proceeds anyway (with the graceful flush).
/// Bounds how long a permanently-"busy" signal (an orphaned parked interaction, a wedged turn) can pin the leader to an old binary.
/// The cap is ~24h at the default 1h check interval.
/// Mirrors the bounded grace of the `RelaunchForUpdate` drain.
const MAX_AUTO_UPDATE_BUSY_DEFERRALS: u32 = 24;
/// Bounded wait for the leader flock when it is held but no socket is bound yet.
/// Causes: a spawner mid-handoff, an old-flow client holding the flock across its ~10s spawn window, or a same-version sibling briefly holding it.
/// Exceeds that old-flow window so a legitimately-spawning peer wins the race.
const LEADER_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(15);
/// Run the auto-update checker loop.
///
/// Periodically calls `check_fn` to check for, download, and install updates.
/// If `check_fn` returns `true` (update installed) and the agent is idle, flushes every session actor ([`AgentActivity::flush_all_sessions`]).
/// Then cancels the provided token to trigger a graceful leader shutdown.
/// Connected clients receive a `ShuttingDown` then `Shutdown` sequence.
/// They can reconnect to a new leader with the updated binary (via `connect_or_spawn` and `resolve_exe_for_spawn`).
///
/// Idle means `agent_busy` is false (no IPC client request in flight) AND `activity.is_busy()` is false (no turn, parked interaction, or subagent).
/// The second signal covers relay-driven (grok.com WebSocket) leaders, whose traffic bypasses the IPC server and never sets `agent_busy`.
///
/// If `check_fn` returns `true` but the agent is busy, the shutdown is deferred until the next interval when the agent may be idle.
/// [`MAX_AUTO_UPDATE_BUSY_DEFERRALS`] bounds the deferrals; past it the update proceeds anyway (still flushing first).
/// So a permanently-busy signal (orphaned parked interaction, wedged turn) cannot pin the leader to an old binary forever.
///
/// The `check_fn` call is wrapped in a `select!` with the cancellation token and a timeout.
/// A stalled download therefore cannot block the loop from responding to shutdown signals.
///
/// Extracted as a standalone function so it can be unit-tested independently from the full leader infrastructure.
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn run_auto_update_checker(
    config: LeaderAutoUpdateConfig,
    agent_busy: Arc<AtomicBool>,
    activity: crate::agent::activity::AgentActivity,
    cancel: tokio_util::sync::CancellationToken,
    shutdown_tx: tokio::sync::watch::Sender<crate::leader::ShutdownReason>,
) {
    let mut interval = tokio::time::interval(config.check_interval);
    interval.tick().await;
    let mut busy_deferrals: u32 = 0;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = cancel.cancelled() => break,
        }
        info!("Leader auto-update: running update check");
        let update_installed = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            result = tokio::time::timeout(AUTO_UPDATE_CHECK_TIMEOUT, (config.check_fn)()) => {
                match result {
                    Ok(installed) => installed,
                    Err(_elapsed) => {
                        warn!("Leader auto-update: check/download timed out, will retry next interval");
                        continue;
                    }
                }
            }
        };
        if update_installed {
            let busy = agent_busy.load(Ordering::Relaxed) || activity.is_busy();
            if busy && busy_deferrals < MAX_AUTO_UPDATE_BUSY_DEFERRALS {
                busy_deferrals += 1;
                info!(
                    busy_deferrals,
                    "Leader auto-update: update installed but agent is busy, deferring shutdown"
                );
                continue;
            }
            if busy {
                warn!(
                    busy_deferrals,
                    "Leader auto-update: deferral limit reached while busy; shutting down anyway"
                );
            } else {
                info!("Leader auto-update: update installed and agent is idle, shutting down");
            }
            activity.flush_all_sessions(AUTO_UPDATE_FLUSH_GRACE).await;
            let _ = shutdown_tx.send(crate::leader::ShutdownReason::AutoUpdate);
            cancel.cancel();
            break;
        } else {
            info!("Leader auto-update: no update installed");
        }
    }
}
/// Spawn the agent inside a LocalSet and return a handle to the I/O future.
fn spawn_agent_local(
    agent_config: AgentConfig,
    auth_manager: Arc<AuthManager>,
    prefetched_models: Option<IndexMap<String, ModelEntry>>,
    memory_config: Option<crate::config::MemoryConfig>,
    config_watcher_path_tx: Option<mpsc::UnboundedSender<std::path::PathBuf>>,
    share: &crate::agent::HostShare,
    transport: CancellationToken,
    outgoing: impl futures::AsyncWrite + Unpin + 'static,
    incoming: impl futures::AsyncRead + Unpin + 'static,
) -> impl std::future::Future<Output = Result<(), acp::Error>> {
    let (gw_tx, gw_rx) = tokio::sync::mpsc::unbounded_channel();
    let gateway = GatewaySender::new(gw_tx);
    let mut agent = MvpAgent::new(gateway, &agent_config, auth_manager, prefetched_models)
        .unwrap_or_else(exit_on_config_error);
    agent.set_share_pool(share.pool());
    agent.models_manager.spawn_background_refresh();
    if let Some(mc) = memory_config {
        agent.set_memory_config(mc);
    }
    if let Some(tx) = config_watcher_path_tx {
        agent.set_config_watcher_path_tx(tx);
    }
    // Answers same-user dashboards when this host serves the registry (after the setters, which refuse once work is bound).
    agent.serve_session_registry();
    let park_hold = agent.park_hold.clone();
    use crate::agent::credential_scrub::{ScrubSentCredentials, connect};
    let (conn, handle_io) = connect(
        ScrubSentCredentials::new(agent).with_transport(transport, None),
        outgoing,
        incoming,
    );
    tokio::task::spawn_local(
        fuigo_acp_lib::AcpGatewayReceiver::<agent_client_protocol::AgentSide, _>::new(
            gw_rx,
            crate::agent::park_hold::ParkHoldClient::new(conn, park_hold),
        )
        .with_on_meta(fuigo_file_utils::trace_context::span_from_meta_traceparent)
        .run(),
    );
    handle_io
}
/// Wire method of the leader's UI-config-changed broadcast to clients.
/// Carries the ACP extension `_` prefix: the client decoder rejects a bare `fuigo/...` custom notification as method-not-found.
pub(crate) const CONFIG_CHANGED_WIRE_METHOD: &str = "_fuigo/config_changed";
fn ui_config_changed_notification(
    theme: Option<String>,
    yolo: bool,
    fork_secondary_model: Option<String>,
) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": CONFIG_CHANGED_WIRE_METHOD,
        "params": {
            "section": "ui",
            "changes": {
                "theme": theme,
                "yolo": yolo,
                "fork_secondary_model": fork_secondary_model,
            }
        }
    })
    .to_string()
}
fn internal_reload_request_line(
    id: &str,
    method: InternalMethod,
    params: serde_json::Value,
) -> String {
    crate::leader::protocol::internal_request_line(id, method, params)
}
/// Start a skills file watcher and wire it to inject `fuigo/internal/reload_skills` messages into the shared ACP incoming stream.
/// The messages fire when SKILL.md files change on disk.
///
/// Returns the watcher task, or `None` if no directories could be watched.
fn spawn_skills_file_watcher<W>(
    acp_incoming_tx: &Arc<TokioMutex<W>>,
    skills_paths: &[String],
) -> Option<tokio::task::JoinHandle<()>>
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let cwd = std::env::current_dir().unwrap_or_default();
    let workspace_user_dir = fuigo_agent::prompt::workspace_user::optional_workspace_user_dir();
    let (mut watcher, mut skills_rx) = crate::config::watcher::SkillsFileWatcher::start(
        Some(cwd.as_path()),
        workspace_user_dir.as_deref(),
        skills_paths,
    )?;
    let skills_tx = acp_incoming_tx.clone();
    let task = tokio::spawn(async move {
        while let Some(change) = skills_rx.recv().await {
            let created_discovery_dir = watcher.refresh_new_discovery_dirs();
            let (id, method) = match change {
                crate::config::watcher::DiscoveryChange::Skills if !created_discovery_dir => {
                    info!("Skill directory changed on disk, reloading skills for all sessions");
                    ("skills-reload", InternalMethod::ReloadSkills)
                }
                crate::config::watcher::DiscoveryChange::Skills => {
                    info!("Discovery directory created on disk, reloading skills and workflows");
                    ("skills-reload", InternalMethod::ReloadSkills)
                }
                crate::config::watcher::DiscoveryChange::Workflows => {
                    info!(
                        "Workflow directory changed on disk, re-advertising commands for all sessions"
                    );
                    ("workflows-reload", InternalMethod::ReloadWorkflows)
                }
            };
            let line = internal_reload_request_line(id, method, serde_json::json!({}));
            let mut tx = skills_tx.lock().await;
            if let Err(e) = tx.write_all(line.as_bytes()).await {
                warn!(
                    error = %e,
                    "failed to inject skills reload into ACP stream"
                );
            }
        }
    });
    Some(task)
}
/// P148: the config watcher of a dedicated `fuigo agent --no-leader stdio` process. It watches the files the leader's
/// watcher watches (the user config and `.claude.json`, the project configs of the process cwd, and, with
/// `mcp_recursive_config_watch`, each session cwd sent on the returned sender) and injects the same internal reloads into
/// the agent's ACP stream: an MCP server edit is followed by the open sessions, a `[model.*]` edit or a models-cache
/// rewrite by the model list. Before 1.0.21 only the leader ran it, so a stdio process kept running the old
/// definitions until `/plugins reload` or a restart. Auth and UI changes stay leader-only (a stdio process reads
/// `auth.json` itself; it has no other clients to tell). The watcher stops when the returned guard is dropped.
fn spawn_stdio_config_watcher<W>(
    acp_incoming_tx: &Arc<TokioMutex<W>>,
    agent_config: &AgentConfig,
    auth_manager: &Arc<AuthManager>,
    cancel: tokio_util::sync::CancellationToken,
) -> (
    Option<Rc<std::cell::RefCell<crate::config::watcher::ConfigFileWatcher>>>,
    Option<mpsc::UnboundedSender<std::path::PathBuf>>,
)
where
    W: tokio::io::AsyncWrite + Unpin + 'static,
{
    let recursive_config_watch_enabled = {
        let user_cfg = crate::config::load_from_disk().ok();
        let requirements = crate::agent::config::read_requirements_toml();
        crate::util::config::resolve_mcp_recursive_config_watch(
            requirements.as_ref(),
            user_cfg.as_ref(),
            None,
        )
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut watch_paths = crate::config::find_project_configs(&cwd);
    watch_paths.extend(crate::util::config::mcp_json_candidate_paths(&cwd));
    if let Some(home) = fuigo_dirs::home_dir() {
        watch_paths.push(home.join(".claude.json"));
    }
    let auth_scope = agent_config.fuigo_com_config.auth_scope();
    let initial_auth_key_hash = auth_manager
        .read_store()
        .ok()
        .and_then(|store| {
            crate::auth::lookup_auth(&store, &auth_scope)
                .map(|a| crate::config::reloader::hash_auth_key(&a.key))
        })
        .unwrap_or(0);
    let Some((watcher, events_rx)) = crate::config::watcher::ConfigFileWatcher::start(
        &fuigo_home::fuigo_home(),
        &watch_paths,
        recursive_config_watch_enabled.then_some(cwd.as_path()),
        None,
    ) else {
        warn!("Config file watcher failed to start; hot-reload disabled");
        return (None, None);
    };
    let watcher = Rc::new(std::cell::RefCell::new(watcher));
    let path_tx = recursive_config_watch_enabled.then(|| {
        let (tx, mut rx) = mpsc::unbounded_channel::<std::path::PathBuf>();
        let watcher = watcher.clone();
        let cancel = cancel.clone();
        tokio::task::spawn_local(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    cwd = rx.recv() => match cwd {
                        Some(cwd) => watcher.borrow_mut().watch_path(&cwd),
                        None => break,
                    },
                }
            }
        });
        tx
    });
    let (config_update_tx, mut config_update_rx) =
        mpsc::unbounded_channel::<crate::config::reloader::ConfigUpdate>();
    let initial_config = crate::config::load_from_disk()
        .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new()));
    let reloader = crate::config::reloader::ConfigReloader::new(
        fuigo_home::fuigo_home(),
        initial_auth_key_hash,
        initial_config,
        auth_scope,
        None,
        config_update_tx,
        agent_config.memory_enabled_override,
    )
    .with_auth_manager(auth_manager.clone());
    tokio::spawn(reloader.run(events_rx, cancel));
    let acp_tx = acp_incoming_tx.clone();
    tokio::task::spawn_local(async move {
        use crate::config::reloader::ConfigUpdate;
        while let Some(update) = config_update_rx.recv().await {
            let (method, params) = match update {
                ConfigUpdate::McpServersChanged => {
                    info!("MCP server config change detected — reloading active sessions");
                    (InternalMethod::ReloadAllMcpServers, serde_json::json!({}))
                }
                ConfigUpdate::ProjectMcpServersChanged { cwd } => {
                    info!(cwd = %cwd.display(), "project MCP config change detected — reloading matching sessions");
                    (
                        InternalMethod::ReloadProjectMcpServers,
                        serde_json::json!({ "cwd": fuigo_paths::path_key(&cwd) }),
                    )
                }
                ConfigUpdate::ModelsChanged => {
                    info!("Model config change detected — reloading agent model list");
                    (InternalMethod::ReloadModels, serde_json::json!({}))
                }
                ConfigUpdate::ModelsCacheChanged => {
                    info!("Models cache change detected — reloading agent model catalog");
                    (InternalMethod::ReloadModelsCache, serde_json::json!({}))
                }
                ConfigUpdate::Auth(_)
                | ConfigUpdate::AuthCleared
                | ConfigUpdate::Memory(_)
                | ConfigUpdate::Skills(_)
                | ConfigUpdate::Compat(_)
                | ConfigUpdate::Ui { .. } => continue,
            };
            // A notification, not a request: its handling sends nothing back, so the client's stdout carries no reply
            // it never asked for.
            let line = format!(
                "{}\n",
                crate::leader::protocol::internal_notification(method, params)
            );
            let mut tx = acp_tx.lock().await;
            if let Err(e) = tx.write_all(line.as_bytes()).await {
                warn!(error = %e, "failed to inject config reload into ACP stream");
            }
        }
    });
    (Some(watcher), path_tx)
}
/// Register the process-lifetime runtime for shared filesystem watchers ([`fuigo_fsnotify::shared`]).
/// Their event loops then run on a runtime that outlives individual sessions (each session builds its own short-lived runtime).
/// Idempotent; safe to call from every agent entrypoint.
fn register_fs_watch_runtime() {
    fuigo_fsnotify::set_runtime_handle(tokio::runtime::Handle::current());
}
#[tracing::instrument(level = "debug", skip_all)]
pub async fn run_stdio_agent(
    agent_config: &AgentConfig,
    prefetched_models: Option<IndexMap<String, ModelEntry>>,
    memory_config: Option<crate::config::MemoryConfig>,
) -> anyhow::Result<()> {
    register_fs_watch_runtime();
    // Peer host: nothing opens unless `dashboard_registry` was turned on by name, or the client opts a session in. No driver:
    // ACP sessions are not opted in for inbound messages.
    crate::peer_inbox::host::arm_peer_host();
    // Linux: PR_SET_PDEATHSIG. Windows: a parent-handle watcher that runs the
    // binary's parent-death hook (log line + telemetry flush, bounded), reaps
    // the global process scope and terminates us, which also closes every owned
    // kill-on-close Job Object (MCP/LSP servers, hooks, terminals). No
    // process-wide Job Object: it would kill children meant to outlive the
    // agent (the background `fuigo update` download). macOS: stdin EOF only.
    if let Err(error) = fuigo_tty_utils::kill_current_process_on_parent_death() {
        tracing::warn!(
            %error,
            "failed to bind to parent death; agent will not die with its \
             parent — stdin EOF remains the only cleanup"
        );
    }
    fuigo_telemetry::unified_log::set_version(fuigo_version::VERSION);
    fuigo_file_utils::queue::cleanup_orphaned_uploads(
        &fuigo_home::fuigo_home(),
        fuigo_file_utils::queue::DEFAULT_MAX_AGE,
    );
    if let Ok(version) = std::env::var("FUIGO_CLIENT_VERSION") {
        crate::unified_log::info(
            "FUIGO_CLIENT_VERSION",
            None,
            Some(serde_json::json!({ "version": version })),
        );
    }
    let _total_timer = crate::instrumentation_timer!("startup.stdio_agent_total");
    let outgoing = tokio::io::stdout().compat_write();
    let agent_config = agent_config.clone();
    let (acp_incoming_rx, acp_incoming_tx) = simplex(MAX_BUFFER_SIZE);
    let incoming = acp_incoming_rx.compat();
    let acp_incoming_tx = Arc::new(TokioMutex::new(acp_incoming_tx));
    let stdin_tx = acp_incoming_tx.clone();
    let transport = CancellationToken::new();
    let stdin_transport = transport.clone();
    let (stdin_closed_tx, stdin_closed_rx) = tokio::sync::oneshot::channel();
    let mut stdin_lines = fuigo_acp_lib::spawn_stdin_line_reader();
    tokio::spawn(async move {
        while let Some(line) = stdin_lines.recv().await {
            let mut tx = stdin_tx.lock().await;
            if tx.write_all(&line).await.is_err() {
                break;
            }
        }
        stdin_transport.cancel();
        let _ = stdin_closed_tx.send(());
    });
    let _skills_watcher = spawn_skills_file_watcher(&acp_incoming_tx, &agent_config.skills.paths);
    let config_watcher_tx = acp_incoming_tx.clone();
    let local_set = tokio::task::LocalSet::new();
    let agent_cancel = tokio_util::sync::CancellationToken::new();
    let _cancel_on_exit = agent_cancel.clone().drop_guard();
    let cancel_for_agent = agent_cancel.clone();
    let result = local_set
        .run_until(async move {
            let simplex_tx = acp_incoming_tx;
            tokio::task::spawn_local(async move {
                let _ = stdin_closed_rx.await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut tx = simplex_tx.lock().await;
                let _ = tx.shutdown().await;
            });
            let auth_manager = Arc::new(agent_config.create_auth_manager());
            auth_manager.start_proactive_refresh(cancel_for_agent.clone());
            auth_manager.start_system_power_listener();
            crate::managed_config::ensure_managed_policy_present(&auth_manager).await;
            apply_otel_config(&auth_manager, &agent_config.fuigo_com_config);
            let (_config_watcher, config_watcher_path_tx) = spawn_stdio_config_watcher(
                &config_watcher_tx,
                &agent_config,
                &auth_manager,
                cancel_for_agent.clone(),
            );
            // F2-SHARE: closed on the normal and the error exit; a drop on unwind kills shared children.
            let share = crate::agent::HostShare::new();
            let handle_io = spawn_agent_local(
                agent_config,
                auth_manager,
                prefetched_models,
                memory_config,
                config_watcher_path_tx,
                &share,
                transport,
                outgoing,
                incoming,
            );
            let io = handle_io.await;
            share.close().await;
            io.map_err(|e| anyhow::anyhow!(crate::sampling::error::acp_error_text(&e)))?;
            Ok::<(), anyhow::Error>(())
        })
        .await;
    agent_cancel.cancel();
    crate::peer_inbox::host::shutdown_peer_host().await;
    crate::terminal::pty_session::close_all().await;
    fuigo_telemetry::session_ctx::drain_at_process_exit().await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    result
}
#[tracing::instrument(level = "debug", skip_all)]
pub async fn run_headless(
    agent_config: &AgentConfig,
    reauthenticate: bool,
    memory_config: Option<crate::config::MemoryConfig>,
) -> anyhow::Result<()> {
    register_fs_watch_runtime();
    fuigo_telemetry::unified_log::set_version(fuigo_version::VERSION);
    crate::http::set_process_client_mode_headless();
    use tokio_util::sync::CancellationToken;
    const HEADLESS_NO_SESSION: &str = "Headless mode requires a Fuigo session. \
        Run `fuigo login` to sign in, or use `fuigo agent stdio` for API-key access.";
    fuigo_file_utils::queue::cleanup_orphaned_uploads(
        &fuigo_home::fuigo_home(),
        fuigo_file_utils::queue::DEFAULT_MAX_AGE,
    );
    let mut agent_config = agent_config.clone();
    agent_config.mode = crate::agent::config::AgentMode::Headless;
    // P93: refuse a relay that is not FluxRouter-operated and not opted in to before anything else (no login, no
    // prefetch); `spawn_headless_relay` decides again on the relay config it opens.
    if let Err(refused) =
        crate::agent::relay_opt_in::relay_bridge_gate(&agent_config.fuigo_com_config.fuigo_ws_url)
    {
        refused.record("headless");
        anyhow::bail!("{refused}");
    }
    anyhow::ensure!(!crate::auth::is_launch_run(), "{HEADLESS_NO_SESSION}");
    let ctx = &agent_config.fuigo_com_config;
    let (mut auth, did_browser_flow) = if reauthenticate {
        let auth_manager = Arc::new(AuthManager::new(&fuigo_home::fuigo_home(), ctx.clone()));
        run_auth_flow(
            &auth_manager,
            ctx,
            true,
            None,
            None,
            None,
            crate::auth::LoginTransportOverride::None,
        )
        .await?
    } else {
        let auth_manager = Arc::new(AuthManager::new(&fuigo_home::fuigo_home(), ctx.clone()));
        // A saved key is loaded by now too; only one in the environment refuses the sign-in.
        if crate::agent::auth_method::flux_key_env_var_in_use().is_some()
            && ctx.auth_provider_command.is_none()
            && crate::auth::try_ensure_fresh_auth(ctx).await.is_none()
        {
            anyhow::bail!("{HEADLESS_NO_SESSION}");
        }
        run_auth_flow(
            &auth_manager,
            ctx,
            false,
            None,
            None,
            None,
            crate::auth::LoginTransportOverride::None,
        )
        .await?
    };
    if auth.user_id.is_empty() || auth.email.is_none() {
        auth = Arc::new(agent_config.create_auth_manager())
            .update_unless_superseded(auth.clone())
            .await?;
    }
    let auth_for_prefetch = auth.clone();
    let endpoints_for_prefetch = agent_config.endpoints.clone();
    let fetch_auth_for_prefetch = ModelFetchAuth::resolve(&endpoints_for_prefetch, true);
    let prefetched_models = tokio::task::spawn_blocking(move || {
        prefetch_models_blocking(
            &endpoints_for_prefetch,
            Some(&auth_for_prefetch),
            fetch_auth_for_prefetch,
        )
    })
    .await
    .ok()
    .flatten();
    tracing::info!("Prefetched models: {:?}", prefetched_models);
    let (ws_to_agent_tx, mut ws_to_agent_rx) = mpsc::unbounded_channel::<String>();
    let (acp_incoming_rx, acp_incoming_tx) = simplex(MAX_BUFFER_SIZE);
    let (acp_outgoing_rx, acp_outgoing_tx) = simplex(MAX_BUFFER_SIZE);
    let incoming = acp_incoming_rx.compat();
    let outgoing = acp_outgoing_tx.compat_write();
    let acp_incoming_tx = Arc::new(TokioMutex::new(acp_incoming_tx));
    let shared_auth_manager = Arc::new(agent_config.create_auth_manager());
    let Some(relay_config) =
        relay_config_for_session(Some(&auth), &agent_config, &shared_auth_manager)
    else {
        anyhow::bail!("{HEADLESS_NO_SESSION}");
    };
    let fuigo_code_url = format!("{}/build", ctx.fuigo_ws_origin);
    let on_first_connect: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
        if !did_browser_flow {
            fuigo_tty_utils::cli_eprintln!();
            fuigo_tty_utils::cli_eprintln!(
                "Open Fuigo: {} (press Enter to open in browser)",
                fuigo_tty_utils::untrusted(&fuigo_code_url)
            );
            fuigo_tty_utils::cli_eprintln!();
            let url_for_open = fuigo_code_url.clone();
            std::thread::spawn(move || {
                let mut input = String::new();
                let _ = std::io::stdin().read_line(&mut input);
                let _ = webbrowser::open(&url_for_open);
            });
        }
    });
    let cancel = CancellationToken::new();
    let relay_lifetime = crate::agent::credential_scrub::RelaySwitchLifetime::default();
    let (agent_to_ws_tx, relay_handle) = spawn_headless_relay(
        relay_config,
        ws_to_agent_tx.clone(),
        cancel.clone(),
        Some(on_first_connect),
    )?;
    watch_relay_link(&relay_handle, None, relay_lifetime.clone());
    let _relay_handle = relay_handle;
    let local_set = tokio::task::LocalSet::new();
    let agent_config_clone = agent_config.clone();
    let memory_config_for_first = memory_config;
    let agent_cancel = cancel.clone();
    local_set
        .run_until(async move {
            // F2-SHARE: closed after cancel below; a drop on unwind kills shared children.
            let share = crate::agent::HostShare::new();
            let share_pool = share.pool();
            let _agent_handle = tokio::task::spawn_local(async move {
                let (gw_tx, gw_rx) = tokio::sync::mpsc::unbounded_channel();
                let gateway = GatewaySender::new(gw_tx);
                let auth_manager = shared_auth_manager;
                auth_manager.start_proactive_refresh(agent_cancel.clone());
                crate::managed_config::ensure_managed_policy_present(&auth_manager)
                    .await;
                let mut agent = MvpAgent::new(
                        gateway,
                        &agent_config_clone,
                        auth_manager,
                        prefetched_models,
                    )
                    .unwrap_or_else(exit_on_config_error);
                agent.set_share_pool(share_pool);
                agent.models_manager.spawn_background_refresh();
                if let Some(mc) = memory_config_for_first {
                    agent.set_memory_config(mc);
                }
                // Same-user dashboards list `fuigo agent headless` only when `dashboard_registry` was turned on by name; no
                // driver, so its sessions are never admitted for inbound messages.
                crate::peer_inbox::host::arm_peer_host();
                agent.serve_session_registry();
                let park_hold = agent.park_hold.clone();
                use crate::agent::credential_scrub::{ScrubSentCredentials, connect};
                let (conn, handle_io) = connect(
                    ScrubSentCredentials::new(agent).with_transport(agent_cancel.child_token(), Some(relay_lifetime)),
                    outgoing, incoming,
                );
                tokio::task::spawn_local(
                    fuigo_acp_lib::AcpGatewayReceiver::<agent_client_protocol::AgentSide, _>::new(
            gw_rx,
            crate::agent::park_hold::ParkHoldClient::new(conn, park_hold))
                        .with_on_meta(
                            fuigo_file_utils::trace_context::span_from_meta_traceparent,
                        )
                        .run(),
                );
                if let Err(e) = handle_io.await {
                    warn!(error = ?e, "Agent I/O handler error");
                }
                info!("Agent task completed");
            });
            let ws_tx = acp_incoming_tx.clone();
            tokio::task::spawn_local(async move {
                while let Some(msg) = ws_to_agent_rx.recv().await {
                    let mut tx = ws_tx.lock().await;
                    if crate::agent::credential_scrub::write_client_line(&mut *tx, &msg)
                        .await
                        .is_err()
                    {
                        warn!("Failed to write to agent incoming stream");
                        break;
                    }
                }
                info!("WS to agent bridge task completed");
            });
            let _skills_watcher = spawn_skills_file_watcher(
                &acp_incoming_tx,
                &agent_config.skills.paths,
            );
            tokio::task::spawn_local(async move {
                let mut reader = BufReader::new(acp_outgoing_rx);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) => {
                            info!("Agent outgoing stream EOF");
                            break;
                        }
                        Ok(_) => {
                            let msg = line.trim_end_matches(['\r', '\n']).to_string();
                            if !msg.is_empty()
                                && agent_to_ws_tx.send(msg.clone()).is_err()
                            {
                                debug!("No active websocket, dropping outbound message (persisted to disk)");
                            }
                        }
                        Err(e) => {
                            warn!(error = ?e, "Error reading from agent outgoing stream");
                            break;
                        }
                    }
                }
                info!("Agent to WS bridge task completed");
            });
            cancel.cancelled().await;
            share.close().await;
            anyhow::Ok(())
        })
        .await?;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    Ok(())
}
/// P93: the headless-relay bridge's relay connection, opened only when the relay is FluxRouter-operated or the user
/// opted in to its origin ([`crate::agent::relay::RelayConfig::bridge_trust`]). Refused: an error that says what to
/// set and where, and no relay task, so nothing is ever written to that relay.
fn spawn_headless_relay(
    relay_config: crate::agent::relay::RelayConfig,
    ws_to_agent_tx: mpsc::UnboundedSender<String>,
    cancel: tokio_util::sync::CancellationToken,
    on_first_connect: Option<crate::agent::relay::FirstConnectCallback>,
) -> anyhow::Result<(
    mpsc::UnboundedSender<String>,
    crate::agent::relay::RelayHandle,
)> {
    if let Err(refused) = relay_config.bridge_trust() {
        refused.record("headless");
        anyhow::bail!("{refused}");
    }
    Ok(crate::agent::relay::spawn_relay_connection_with_callback(
        relay_config,
        ws_to_agent_tx,
        Some(cancel),
        on_first_connect,
    ))
}
/// P93: whether the leader may bridge the agent to the relay of `relay_config`. A refusal is logged and shown on
/// stderr with what to set and where; the leader then serves its local clients only.
///
/// P125: the refusal is also published on `board`, so the leader's IPC server shows it in every interactive client
/// (the TUI), and cleared when a later decision permits the relay.
fn bridge_permitted(
    relay_config: &crate::agent::relay::RelayConfig,
    site: &'static str,
    board: &crate::leader::RelayRefusalBoard,
) -> bool {
    match relay_config.bridge_trust() {
        Ok(trust) => {
            info!(?trust, "relay bridge permitted");
            board.publish(None);
            true
        }
        Err(refused) => {
            refused.record(site);
            fuigo_tty_utils::cli_eprintln!("{}", fuigo_tty_utils::untrusted(&refused));
            board.publish(Some(refused.notice_payload()));
            false
        }
    }
}
/// Whether the relay's shared [`AuthManager`] should be (re)seeded with the startup-resolved `session`.
///
/// Seeds when the manager holds nothing, or holds a *different, staler* token.
/// Staleness is compared by `create_time`, which is always present and bumped on every mint/refresh/login.
/// The narrow "seed only when empty" predicate was insufficient.
/// On a read-only disk, login's `update()` falls back to in-memory-only.
/// The freshly constructed manager can then load an *older* scope entry from disk that login could not overwrite.
/// Seeding only when empty would pin the manager (and relay 401 recovery) to that stale snapshot.
/// `RelayConfig` meanwhile carries the fresher resolved session.
///
/// Never clobbers an equal-or-fresher token: the same key (already in sync) or a token whose `create_time` is newer.
/// A newer token happens when e.g. a sibling process refreshed disk between manager construction and here.
fn should_seed_shared_session(existing: Option<&FuigoAuth>, session: &FuigoAuth) -> bool {
    match existing {
        None => true,
        Some(existing) => {
            existing.key != session.key && session.create_time >= existing.create_time
        }
    }
}
/// `RelayConfig` for the relay, or `None` for BYOK / no-session.
/// The session gate is `RelayConfig::for_session` (single source of truth).
///
/// The relay must SHARE the agent's `AuthManager`, never own a private one.
/// A manager without a refresher can only adopt sibling tokens from disk.
/// Relay 401 recovery then dead-ends whenever no other refresher is alive (sleep/wake, auth.json loss), even with a valid refresh token in memory.
/// Sharing also puts relay recovery behind the same in-process `refresh_lock` and `permanent_failure` cache as every other consumer.
/// Concurrent recovery paths therefore cannot double-spend a refresh token.
fn relay_config_for_session(
    auth: Option<&FuigoAuth>,
    agent_config: &AgentConfig,
    shared_auth_manager: &Arc<AuthManager>,
) -> Option<crate::agent::relay::RelayConfig> {
    let session = auth?;
    if should_seed_shared_session(shared_auth_manager.current_or_expired().as_ref(), session) {
        shared_auth_manager.hot_swap(session.clone());
    }
    crate::agent::relay::RelayConfig::for_session(
        session,
        &agent_config.fuigo_com_config,
        agent_config.endpoints.alpha_test_key.clone(),
        Some(shared_auth_manager.clone()),
    )
}
/// When the relay's socket drops, every ownership claim the relay held lapses (a session it owned goes to the first queued
/// local claimant, or to the next local load).
fn watch_relay_link(
    handle: &crate::agent::relay::RelayHandle,
    board: Option<&crate::leader::RelayRefusalBoard>,
    lifetime: crate::agent::credential_scrub::RelaySwitchLifetime,
) {
    let owners = board.and_then(crate::leader::RelayRefusalBoard::owner_board);
    handle.on_link_down(Arc::new(move || {
        std::mem::take(&mut *lifetime.lock()).cancel();
        if let Some(owners) = &owners {
            owners.relay_dropped();
        }
    }));
}
/// Start the leader's grok.com relay connection according to the start policy.
/// Parks the [`RelayHandle`](crate::agent::relay::RelayHandle) in `slot` once the connection task is running.
///
/// * `relay_on_demand == false` (default, an explicit `fuigo agent leader` invocation: devbox / systemd / nohup): connect **eagerly**, right now.
///   A bare leader has no local IPC clients; remote prompts arrive *through* the relay, so it must be up before any demand signal could exist.
///   Gating it on headless registration is a chicken-and-egg deadlock: the agent never registers and tooling reports "No online agents".
/// * `relay_on_demand == true` covers leaders auto-spawned by interactive clients via `spawn_leader_subprocess` (`--relay-on-demand`).
///   These defer the WebSocket until the IPC server flips `relay_demand_rx`.
///   That flip happens on the first [`ClientMode::Headless`](crate::leader::ClientMode::Headless) registration.
///   A leader serving only TUI-dashboard / IDE clients never opens the relay.
///   It then never pays the per-message clone/parse/log/TLS duplication of mirroring every agent message to grok.com.
///
/// Until the relay starts, `agent_to_ws_tx` stays `None`, so the outbound bridge skips the relay clone entirely.
/// Messages produced before the relay starts are not buffered for it.
/// That is the same contract as the pre-first-connection window of the eager relay (agent persists to disk; remote clients replay via `session/load`).
///
/// Must be called within a `LocalSet` (uses `spawn_local`).
/// The handle is parked in the caller-owned `slot` rather than returned from the deferred task because `RelayHandle` cancels its loop on Drop.
/// The leader shutdown path takes it out of the slot to stop the relay explicitly (the `cancel` token would stop it anyway).
/// The slot is passed in (not created here) so a deferred arm ([`DeferredRelayArm`]) parks the handle in the same slot the shutdown path drains.
fn spawn_leader_relay(
    slot: Rc<std::cell::RefCell<Option<crate::agent::relay::RelayHandle>>>,
    relay_config: crate::agent::relay::RelayConfig,
    relay_on_demand: bool,
    mut relay_demand_rx: tokio::sync::watch::Receiver<bool>,
    ws_to_agent_tx: mpsc::UnboundedSender<String>,
    agent_to_ws_tx: Rc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    cancel: tokio_util::sync::CancellationToken,
    refusal_board: crate::leader::RelayRefusalBoard,
    lifetime: crate::agent::credential_scrub::RelaySwitchLifetime,
) {
    use crate::agent::relay::spawn_relay_connection;
    // P93: a relay that is not FluxRouter-operated drives the agent like a local client, so the bridge is opened only
    // to one whose origin the user opted in to. Refused: no relay task, no socket, no frame (not even `initialize`);
    // the leader keeps serving its local IPC clients, and decides again (re-reading the user config file) each time
    // a headless client registers, so a user who adds the opt-in need not restart the leader.
    // Mark the demand seen BEFORE deciding, so a headless registration that arrives after this decision (the user
    // opted in meanwhile) stays pending for the task below instead of being swallowed.
    drop(relay_demand_rx.borrow_and_update());
    let permitted = bridge_permitted(&relay_config, "leader", &refusal_board);
    if permitted && !relay_on_demand {
        info!("Starting relay connection (eager)");
        // S4.1: a relay is installed: no session of this leader can message peers while it is. The guard is taken BEFORE the
        // spawn (the relay task may run on another worker at once), so the fact holds before any relay frame can reach the agent.
        let attach = crate::peer_inbox::driver::attach_remote();
        let (tx, mut handle) = spawn_relay_connection(relay_config, ws_to_agent_tx, cancel);
        handle.hold_peer_attach(attach);
        watch_relay_link(&handle, Some(&refusal_board), lifetime);
        *agent_to_ws_tx.lock() = Some(tx);
        *slot.borrow_mut() = Some(handle);
        return;
    }
    let slot_for_task = slot.clone();
    tokio::task::spawn_local(async move {
        let mut permitted = permitted;
        loop {
            if permitted && *relay_demand_rx.borrow_and_update() {
                break;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                changed = relay_demand_rx.changed() => {
                    if changed.is_err() {
                        // IPC server gone (sender dropped): leader is shutting down; never start the relay
                        return;
                    }
                }
            }
            if !permitted && *relay_demand_rx.borrow() {
                permitted = bridge_permitted(&relay_config, "leader", &refusal_board);
            }
        }
        info!("Headless client registered; starting relay connection");
        // S4.1: a relay is installed: no session of this leader can message peers while it is. The guard is taken BEFORE the
        // spawn (the relay task may run on another worker at once), so the fact holds before any relay frame can reach the agent.
        let attach = crate::peer_inbox::driver::attach_remote();
        let (tx, mut handle) = spawn_relay_connection(relay_config, ws_to_agent_tx, cancel);
        handle.hold_peer_attach(attach);
        watch_relay_link(&handle, Some(&refusal_board), lifetime);
        *agent_to_ws_tx.lock() = Some(tx);
        *slot_for_task.borrow_mut() = Some(handle);
    });
}
/// Everything needed to arm the leader's grok.com relay *after* startup.
///
/// A leader that boots without auth used to disable the relay forever: the decision was made once in [`run_leader`] and never revisited.
/// On devboxes that turned a transient mint-provider outage at provision time into a permanently invisible box.
/// The external auth provider succeeded minutes later and the config watcher hot-reloaded the token into the leader.
/// But the relay never connected, the agent never registered, and tooling reported the (healthy) box as "not found online" for its whole lifetime.
///
/// These parts are captured in the no-auth startup path and consumed by the config-update loop.
/// That happens on the first relay-eligible [`ConfigUpdate::Auth`](crate::config::reloader::ConfigUpdate::Auth).
struct DeferredRelayArm {
    lifetime: crate::agent::credential_scrub::RelaySwitchLifetime,
    relay_on_demand: bool,
    relay_demand_rx: tokio::sync::watch::Receiver<bool>,
    ws_to_agent_tx: mpsc::UnboundedSender<String>,
    agent_to_ws_tx: Rc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    cancel: tokio_util::sync::CancellationToken,
    /// P125: where a refusal of the relay is published for the leader's clients.
    refusal_board: crate::leader::RelayRefusalBoard,
    /// Shared with [`run_leader`]'s shutdown path, which drains it to stop the relay explicitly.
    slot: Rc<std::cell::RefCell<Option<crate::agent::relay::RelayHandle>>>,
    fuigo_com_config: crate::auth::FuigoComConfig,
    alpha_test_key: Option<String>,
}
impl DeferredRelayArm {
    /// Arm the relay for a hot-reloaded session if it is relay-eligible.
    ///
    /// Consumes the parts and returns `None` when the relay was armed.
    /// Returns `Some(self)` when the session is not relay-eligible, so a later eligible token can still arm.
    /// Ineligible means BYOK / non-x.ai issuer; see [`RelayConfig::for_session`](crate::agent::relay::RelayConfig::for_session).
    ///
    /// Must be called within a `LocalSet` (delegates to [`spawn_leader_relay`]).
    fn arm_if_eligible(self, session: &FuigoAuth, auth_manager: &Arc<AuthManager>) -> Option<Self> {
        let Some(relay_config) = crate::agent::relay::RelayConfig::for_session(
            session,
            &self.fuigo_com_config,
            self.alpha_test_key.clone(),
            Some(auth_manager.clone()),
        ) else {
            return Some(self);
        };
        info!("Relay-eligible auth token appeared after startup — arming Fuigo relay");
        spawn_leader_relay(
            self.slot,
            relay_config,
            self.relay_on_demand,
            self.relay_demand_rx,
            self.ws_to_agent_tx,
            self.agent_to_ws_tx,
            self.cancel,
            self.refusal_board,
            self.lifetime,
        );
        None
    }
}
/// Close the external-OTEL gate before telemetry init; see [`crate::agent::otel_gate`].
pub fn suppress_otel() {
    crate::agent::otel_gate::suppress();
}
/// Startup external-OTEL gate for an in-process (embedded) agent.
/// Mirrors the leader startup gate so the pager process is fail-closed by construction at the agent boundary.
pub fn apply_otel_config(auth_manager: &AuthManager, fuigo_com_config: &FuigoComConfig) {
    suppress_otel();
    let has_session = auth_manager.current().is_some() || auth_manager.read_disk_auth().is_some();
    if crate::agent::otel_gate::should_open_at_startup(crate::agent::otel_gate::StartupGate {
        channel: crate::agent::otel_gate::resolved_policy_channel(),
        has_session,
        session_pending: crate::agent::otel_gate::is_session_pending(has_session, fuigo_com_config),
    }) {
        crate::agent::otel_gate::open_at_startup();
    }
}
/// Run the agent in leader mode, accepting IPC connections from multiple clients.
/// When a grok.com session is present, the leader connects to the websocket relay after startup (post-auth, post-prefetch).
/// BYOK / no-session leaders start serving clients over IPC only.
/// A relay-eligible token hot-reloaded later arms the relay via [`DeferredRelayArm`].
/// See [`spawn_leader_relay`] for when the relay connection is opened (eager by default, demand-gated with `relay_on_demand`).
///
/// Startup sequence (lock-then-socket):
/// 1. Acquire the leader flock FIRST; bail if another process holds it.
/// 2. Socket cleanup, channel and readiness-watch creation.
/// 3. IPC server started (`tokio::spawn`); socket bound HERE, before auth.
/// 4. Wait for socket to appear (fast: < 100 ms).
/// 5. Lock handoff with spawner (if launched via connect_or_spawn).
/// 6. Bounded non-interactive auth (no blocking model/settings prefetch; those stream in after readiness).
///    `None` (BYOK / no session) is not an error: the relay stays off and a background cold-mint / re-login can start it later.
/// 7. `ready_tx.send(true)`; unblocks ACP forwarding in the IPC server.
/// 8. LocalSet: agent, IPC/agent bridges, WS/agent bridges, relay, config watcher.
///
/// # Arguments
///
/// * `agent_config`: The agent configuration
/// * `no_exit_on_disconnect`: If true, the leader will not exit when all clients disconnect
/// * `relay_on_demand`: If true, defer the grok.com relay WebSocket until the first headless IPC client registers.
///   If false (default), connect eagerly at startup; a session acquired later arms it via [`DeferredRelayArm`].
#[tracing::instrument(level = "debug", skip_all)]
pub async fn run_leader(
    agent_config: &AgentConfig,
    no_exit_on_disconnect: bool,
    relay_on_demand: bool,
    auto_update_check: Option<LeaderAutoUpdateConfig>,
    memory_config: Option<crate::config::MemoryConfig>,
) -> anyhow::Result<()> {
    use crate::leader::{
        LeaderLock, LeaderServerControlState, LeaderServerMetadata, LockError, ShutdownReason,
        compute_ws_url_suffix, run_leader_server,
    };
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;
    register_fs_watch_runtime();
    fuigo_telemetry::unified_log::set_version(fuigo_version::VERSION);
    tokio::task::spawn_blocking(|| {
        fuigo_file_utils::queue::cleanup_orphaned_uploads(
            &fuigo_home::fuigo_home(),
            fuigo_file_utils::queue::DEFAULT_MAX_AGE,
        );
    });
    let mut agent_config = agent_config.clone();
    agent_config.mode = crate::agent::config::AgentMode::Leader;
    let ws_url = &agent_config.fuigo_com_config.fuigo_ws_url;
    let mut lock = LeaderLock::new(ws_url);
    let socket_path = lock.socket_path().clone();
    match lock.try_acquire() {
        Ok(true) => {
            lock.write_pid()?;
            debug!("Acquired leader lock, proceeding as leader");
        }
        Ok(false) => {
            if crate::leader::listener_is_ready(&socket_path) {
                info!(
                    "Another process holds the leader lock with a bound socket ({}). \
                     Exiting so the client adopts it.",
                    socket_path.display()
                );
                return Err(anyhow::anyhow!(
                    "Another leader already holds the lock at {}",
                    socket_path.display()
                ));
            }
            match lock.acquire_reopen_timeout(LEADER_ACQUIRE_TIMEOUT).await {
                Ok(()) => {
                    lock.write_pid()?;
                    debug!("Acquired leader lock after bounded wait, proceeding as leader");
                }
                Err(LockError::Timeout(_)) => {
                    info!(
                        "Timed out waiting for the leader lock ({}). Exiting so the \
                         client adopts whoever won it.",
                        socket_path.display()
                    );
                    return Err(anyhow::anyhow!(
                        "Timed out acquiring leader lock at {}",
                        socket_path.display()
                    ));
                }
                Err(e) => {
                    return Err(anyhow::anyhow!("Failed to acquire leader lock: {}", e));
                }
            }
        }
        Err(e) => return Err(anyhow::anyhow!("Failed to acquire leader lock: {}", e)),
    }
    lock.cleanup_socket()?;
    crate::peer_inbox::driver::arm_peer_host_leader();
    info!("Leader server starting");
    let (ipc_to_agent_tx, mut ipc_to_agent_rx) = crate::leader::server::acp_channel();
    let (agent_to_ipc_tx, agent_to_ipc_rx) = mpsc::unbounded_channel::<String>();
    let (ws_to_agent_tx, mut ws_to_agent_rx) = mpsc::unbounded_channel::<String>();
    let (acp_incoming_rx, acp_incoming_tx) = simplex(MAX_BUFFER_SIZE);
    let (acp_outgoing_rx, acp_outgoing_tx) = simplex(MAX_BUFFER_SIZE);
    let incoming = acp_incoming_rx.compat();
    let outgoing = acp_outgoing_tx.compat_write();
    let acp_incoming_tx = Arc::new(TokioMutex::new(acp_incoming_tx));
    let cancel = CancellationToken::new();
    let _cancel_on_exit = cancel.clone().drop_guard();
    let (ready_tx, ready_rx) = watch::channel(false);
    let (shutdown_tx, _shutdown_reason_rx) = watch::channel(ShutdownReason::Manual);
    let (relay_demand_tx, relay_demand_rx) = watch::channel(false);
    let client_count = Arc::new(AtomicUsize::new(0));
    let agent_busy = Arc::new(AtomicBool::new(false));
    let agent_activity = crate::agent::activity::AgentActivity::default();
    let control_state = LeaderServerControlState::new(LeaderServerMetadata {
        pid: std::process::id(),
        socket_path: socket_path.clone(),
        lock_path: lock.lock_path().clone(),
        ws_url_suffix: compute_ws_url_suffix(ws_url),
        leader_binary_version: fuigo_version::VERSION.to_string(),
    })
    .with_default_hub_url(agent_config.hub.url.clone());
    let workspace_control = control_state.workspace.clone();
    let relay_refusal_board = control_state.relay_refusal_board();
    let relay_driver_board = control_state.driver_board();
    let ipc_server_cancel = cancel.clone();
    let socket_path_for_server = socket_path.clone();
    let client_count_for_server = client_count.clone();
    let agent_busy_for_server = agent_busy.clone();
    let agent_activity_for_server = agent_activity.clone();
    let shutdown_tx_for_server = shutdown_tx.clone();
    let ipc_handle = tokio::spawn(async move {
        if let Err(e) = run_leader_server(
            socket_path_for_server,
            ipc_to_agent_tx,
            agent_to_ipc_rx,
            ipc_server_cancel,
            no_exit_on_disconnect,
            client_count_for_server,
            agent_busy_for_server,
            agent_activity_for_server,
            ready_rx,
            relay_demand_tx,
            shutdown_tx_for_server,
            None,
            control_state,
        )
        .await
        {
            warn!(error = ?e, "Leader server error");
        }
    });
    let socket_ready_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !crate::leader::listener_is_ready(&socket_path) {
        if tokio::time::Instant::now() >= socket_ready_deadline {
            return Err(anyhow::anyhow!(
                "Timeout waiting for IPC socket to be created"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    debug!("IPC socket created");
    let _lock = lock;
    let ctx = &agent_config.fuigo_com_config;
    suppress_otel();
    let auth: Option<FuigoAuth> = crate::auth::try_noninteractive_auth_no_mint(ctx).await;
    let has_session = auth.is_some()
        || agent_config
            .create_auth_manager()
            .read_disk_auth()
            .is_some();
    let session_pending =
        crate::agent::otel_gate::is_session_pending(has_session, &agent_config.fuigo_com_config);
    let policy_channel =
        crate::agent::otel_gate::policy_channel_for(&agent_config.endpoints.proxy_url());
    if crate::agent::otel_gate::should_open_at_startup(crate::agent::otel_gate::StartupGate {
        channel: policy_channel,
        has_session,
        session_pending,
    }) {
        info!(
            channel = ?policy_channel,
            has_session,
            session_pending,
            "Opening external-OTEL gate at startup: no fleet policy is pending for this leader"
        );
        crate::agent::otel_gate::open_at_startup();
    }
    let _ = ready_tx.send(true);
    info!(
        "Leader ready: local-only boot (model/settings refresh runs in background), ACP forwarding enabled"
    );
    let local_set = tokio::task::LocalSet::new();
    let mut agent_config_for_spawn = agent_config.clone();
    agent_config_for_spawn.remote_settings = None;
    crate::util::config::sync_campaign_fields(&mut agent_config_for_spawn);
    let agent_to_ipc_tx_clone = agent_to_ipc_tx.clone();
    let cancel_clone = cancel.clone();
    let shared_auth_manager = Arc::new(agent_config_for_spawn.create_auth_manager());
    shared_auth_manager.start_proactive_refresh(cancel_clone.clone());
    shared_auth_manager.start_system_power_listener();
    if let Some(session) = auth.as_ref()
        && should_seed_shared_session(shared_auth_manager.current_or_expired().as_ref(), session)
    {
        shared_auth_manager.hot_swap(session.clone());
    }
    let relay_config = relay_config_for_session(auth.as_ref(), &agent_config, &shared_auth_manager);
    workspace_control.set_auth_manager(shared_auth_manager.clone());
    let auth_manager_for_agent = shared_auth_manager.clone();
    let auth_manager_for_config = shared_auth_manager.clone();
    let auth_manager_for_mint = shared_auth_manager.clone();
    crate::agent::models::startup_prefetch::begin_before_policy_gate(&agent_config_for_spawn);
    crate::managed_config::ensure_managed_policy_present(&auth_manager_for_agent).await;
    let (agent_config_for_spawn, shared_models_manager) =
        bootstrap(&agent_config_for_spawn, &auth_manager_for_agent, None)
            .unwrap_or_else(exit_on_config_error);
    shared_models_manager.spawn_background_refresh();
    let models_manager_for_agent = shared_models_manager.clone();
    let models_manager_for_config = shared_models_manager;
    let recursive_config_watch_enabled = {
        let user_cfg = crate::config::load_from_disk().ok();
        let requirements = crate::agent::config::read_requirements_toml();
        crate::util::config::resolve_mcp_recursive_config_watch(
            requirements.as_ref(),
            user_cfg.as_ref(),
            None,
        )
    };
    local_set
        .run_until(async move {
            let (config_watcher_path_tx, config_watcher_path_rx_opt) = if recursive_config_watch_enabled {
                let (tx, rx) = mpsc::unbounded_channel::<std::path::PathBuf>();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let mut config_watcher_path_rx = config_watcher_path_rx_opt;
            let agent_config_watcher_path_tx = config_watcher_path_tx.clone();
            let agent_activity_for_agent = agent_activity.clone();
            let relay_lifetime = crate::agent::credential_scrub::RelaySwitchLifetime::default();
            let agent_relay_lifetime = relay_lifetime.clone();
            // F2-SHARE: closed when the leader loop ends below; a drop on unwind kills shared children.
            let share = crate::agent::HostShare::new();
            let share_pool = share.pool();
            tokio::task::spawn_local(async move {
                let (gw_tx, gw_rx) = tokio::sync::mpsc::unbounded_channel();
                let gateway = GatewaySender::new(gw_tx);
                let mut agent = MvpAgent::with_models(
                    gateway,
                    &agent_config_for_spawn,
                    auth_manager_for_agent,
                    models_manager_for_agent,
                );
                agent.set_activity(agent_activity_for_agent);
                agent.set_leader_mode();
                agent.set_share_pool(share_pool);
                if let Some(mc) = memory_config {
                    agent.set_memory_config(mc);
                }
                if let Some(tx) = agent_config_watcher_path_tx {
                    agent.set_config_watcher_path_tx(tx);
                }
                // F1 lane A: same-user dashboards list the leader's sessions (one host, many rows).
                agent.serve_session_registry();
                let park_hold = agent.park_hold.clone();
                use crate::agent::credential_scrub::{ScrubSentCredentials, connect};
                let (conn, handle_io) = connect(
                    ScrubSentCredentials::behind_leader(agent).with_transport(CancellationToken::new(), Some(agent_relay_lifetime)),
                    outgoing, incoming,
                );
                tokio::task::spawn_local(
                    fuigo_acp_lib::AcpGatewayReceiver::<agent_client_protocol::AgentSide, _>::new(
            gw_rx,
            crate::agent::park_hold::ParkHoldClient::new(conn, park_hold))
                        .with_on_meta(
                            fuigo_file_utils::trace_context::span_from_meta_traceparent,
                        )
                        .run(),
                );
                if let Err(e) = handle_io.await {
                    warn!(error = ?e, "Agent I/O handler error");
                }
                info!("Agent task completed");
            });
            let acp_incoming_tx_ipc = acp_incoming_tx.clone();
            tokio::task::spawn_local(async move {
                while let Some(msg) = ipc_to_agent_rx.recv().await {
                    let mut tx = acp_incoming_tx_ipc.lock().await;
                    if crate::agent::credential_scrub::write_client_line(&mut *tx, &msg)
                        .await
                        .is_err()
                    {
                        warn!("Failed to write IPC message to agent");
                        break;
                    }
                }
            });
            let acp_incoming_tx_ws = acp_incoming_tx.clone();
            let agent_out_board = relay_driver_board.clone();
            tokio::task::spawn_local(async move {
                while let Some(msg) = ws_to_agent_rx.recv().await {
                    // The relay's answer to one of the agent's session requests counts only when the leader gave it that
                    // request (the relay owns the session); otherwise it is dropped, like a non-owner window's.
                    let Some(msg) = crate::leader::server::filter_relay_answers(&msg, &relay_driver_board) else {
                        continue;
                    };
                    // Relay messages skip the leader's client slots: stamp them with the reserved relay connection id,
                    // and track the relay as a driver beside the local clients (foreign flag for a contested session).
                    let msg = crate::leader::server::stamp_relay_connection_identity_with(&msg, &relay_driver_board);
                    let mut tx = acp_incoming_tx_ws.lock().await;
                    if crate::agent::credential_scrub::write_client_line(&mut *tx, &msg)
                        .await
                        .is_err()
                    {
                        warn!("Failed to write WS message to agent");
                        break;
                    }
                }
            });
            let agent_to_ws_tx: Rc<Mutex<Option<mpsc::UnboundedSender<String>>>> = Rc::new(
                Mutex::new(None),
            );
            let agent_to_ws_tx_clone = agent_to_ws_tx.clone();
            tokio::task::spawn_local(async move {
                let mut reader = BufReader::new(acp_outgoing_rx);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) => break,
                        Ok(_) => {
                            let msg = line.trim_end_matches(['\r', '\n']).to_string();
                            if !msg.is_empty() {
                                // Before the fan-out: no answer to a session request counts until the leader delivers it.
                                crate::leader::server::note_agent_request(&msg, &agent_out_board);
                                let maybe_tx = agent_to_ws_tx_clone.lock();
                                // P1 (1.0.40): the reopen notice is for one opted-in local connection, never the relay.
                                // F5-N: nor is `folder_trust_reload`, and the relay opts in to no F5-N field.
                                // The relay sees every client's responses, so it is never sent the over-cap facts.
                                if let Some(ref tx) = *maybe_tx
                                    && !crate::leader::server::is_folder_trust_reopen_notice_line(&msg)
                                    && !crate::leader::server::is_folder_trust_reload_line(&msg)
                                {
                                    let _ = tx.send(crate::leader::server::strip_over_cap_line_for_relay(
                                        crate::leader::server::fit_folder_trust_line_for_relay(msg.clone()),
                                    ));
                                }
                                drop(maybe_tx);
                                let _ = agent_to_ipc_tx_clone.send(msg);
                            }
                        }
                        Err(e) => {
                            warn!(error = ?e, "Error reading from agent outgoing stream");
                            break;
                        }
                    }
                }
            });
            if session_pending {
                let mint_auth_manager = auth_manager_for_mint;
                let mint_cancel = cancel_clone.clone();
                tokio::task::spawn_local(async move {
                    tokio::select! {
                        biased;
                        _ = mint_cancel.cancelled() => {}
                        minted = crate::auth::mint_session_noninteractive(&mint_auth_manager)
                            => match minted {
                            Some(session) => info!(
                                is_fuigo = session.is_fuigo_auth(),
                                "background cold-mint acquired a session post-readiness"
                            ),
                            None => warn!(
                                "background cold-mint found no session; leader remains session-less"
                            ),
                        },
                    }
                });
            }
            let relay_handle_slot: Rc<
                std::cell::RefCell<Option<crate::agent::relay::RelayHandle>>,
            > = Rc::new(std::cell::RefCell::new(None));
            let mut deferred_relay_arm: Option<DeferredRelayArm> = None;
            if let Some(relay_config) = relay_config {
                spawn_leader_relay(
                    relay_handle_slot.clone(),
                    relay_config,
                    relay_on_demand,
                    relay_demand_rx,
                    ws_to_agent_tx.clone(),
                    agent_to_ws_tx.clone(),
                    cancel_clone.clone(),
                    relay_refusal_board.clone(),
                    relay_lifetime,
                );
            } else {
                info!(
                    "Relay not started: no Fuigo session token \
                     (BYOK / local-only leader); will arm if an eligible \
                     token is hot-reloaded"
                );
                deferred_relay_arm = Some(DeferredRelayArm {
                    lifetime: relay_lifetime,
                    relay_on_demand,
                    relay_demand_rx,
                    ws_to_agent_tx: ws_to_agent_tx.clone(),
                    agent_to_ws_tx: agent_to_ws_tx.clone(),
                    cancel: cancel_clone.clone(),
                    refusal_board: relay_refusal_board.clone(),
                    slot: relay_handle_slot.clone(),
                    fuigo_com_config: agent_config.fuigo_com_config.clone(),
                    alpha_test_key: agent_config.endpoints.alpha_test_key.clone(),
                });
            }
            let update_cancel = cancel_clone.clone();
            if let Some(update_config) = auto_update_check {
                let agent_busy_for_update = agent_busy.clone();
                let agent_activity_for_update = agent_activity.clone();
                let cancel_for_update = cancel_clone.clone();
                tokio::spawn(
                    run_auto_update_checker(
                        update_config,
                        agent_busy_for_update,
                        agent_activity_for_update,
                        cancel_for_update,
                        shutdown_tx,
                    ),
                );
            }
            let cwd_for_watcher = std::env::current_dir().unwrap_or_default();
            let mut watch_paths = crate::config::find_project_configs(&cwd_for_watcher);
            watch_paths
                .extend(crate::util::config::mcp_json_candidate_paths(&cwd_for_watcher));
            if let Some(home) = fuigo_dirs::home_dir() {
                watch_paths.push(home.join(".claude.json"));
            }
            let auth_scope = agent_config.fuigo_com_config.auth_scope();
            let initial_auth_key_hash = auth_manager_for_config.read_store().ok()
                .and_then(|store| {
                    crate::auth::lookup_auth(&store, &auth_scope)
                        .map(|a| crate::config::reloader::hash_auth_key(&a.key))
                })
                .unwrap_or(0);
            let (config_update_tx, mut config_update_rx) = mpsc::unbounded_channel::<
                crate::config::reloader::ConfigUpdate,
            >();
            let watcher_cwd = recursive_config_watch_enabled
                .then_some(cwd_for_watcher.as_path());
            let _config_watcher = if let Some((watcher, events_rx)) = crate::config::watcher::ConfigFileWatcher::start(
                &fuigo_home::fuigo_home(),
                &watch_paths,
                watcher_cwd,
                None,
            ) {
                let watcher = std::rc::Rc::new(std::cell::RefCell::new(watcher));
                if let Some(mut rx) = config_watcher_path_rx.take() {
                    let cancel_for_drain = cancel_clone.clone();
                    let watcher_for_drain = watcher.clone();
                    tokio::task::spawn_local(async move {
                        loop {
                            tokio::select! {
                                biased;
                                _ = cancel_for_drain.cancelled() => break,
                                cwd = rx.recv() => match cwd {
                                    Some(cwd) => watcher_for_drain.borrow_mut().watch_path(&cwd),
                                    None => break,
                                },
                            }
                        }
                    });
                }
                let initial_config = crate::config::load_from_disk()
                    .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new()));
                let reloader = crate::config::reloader::ConfigReloader::new(
                    fuigo_home::fuigo_home(),
                    initial_auth_key_hash,
                    initial_config,
                    auth_scope,
                    None,
                    config_update_tx,
                    agent_config.memory_enabled_override,
                ).with_auth_manager(auth_manager_for_config.clone());
                tokio::spawn(reloader.run(events_rx, cancel_clone.clone()));
                Some(watcher)
            } else {
                warn!("Config file watcher failed to start; hot-reload disabled");
                None
            };
            let _skills_watcher = spawn_skills_file_watcher(
                &acp_incoming_tx,
                &agent_config.skills.paths,
            );
            let ipc_tx_for_config = agent_to_ipc_tx.clone();
            let acp_tx_for_config = acp_incoming_tx.clone();
            tokio::task::spawn_local(async move {
                use crate::config::reloader::ConfigUpdate;
                while let Some(update) = config_update_rx.recv().await {
                    // Recheck queued auth notifications through the manager's store boundary.
                    let update = match update {
                        ConfigUpdate::Auth(_) | ConfigUpdate::AuthCleared => {
                            match auth_manager_for_config.apply_store_reload() {
                                Ok(Some(auth)) => ConfigUpdate::Auth(Box::new(auth)),
                                Ok(None) => ConfigUpdate::AuthCleared,
                                Err(_) => continue,
                            }
                        }
                        update => update,
                    };
                    match update {
                        ConfigUpdate::Auth(auth) => {
                            info!(
                                key_len = auth.key.len(),
                                expires_at = ?auth.expires_at,
                                "Auth token hot-reloaded from config watcher"
                            );
                            fuigo_telemetry::unified_log::info(
                                "auth hot-swapped from disk",
                                None,
                                Some(
                                    serde_json::json!({
                                    "key_len": auth.key.len(),
                                    "expires_at": auth.expires_at.map(|e| e.to_rfc3339()),
                                }),
                                ),
                            );
                            let session_for_relay = deferred_relay_arm.is_some().then_some(*auth);
                            if let (Some(arm), Some(session)) = (
                                deferred_relay_arm.take(),
                                session_for_relay,
                            ) {
                                deferred_relay_arm = arm
                                    .arm_if_eligible(&session, &auth_manager_for_config);
                            }
                            models_manager_for_config.on_auth_changed().await;
                            let line = internal_reload_request_line(
                                "config-auth-reloaded",
                                InternalMethod::ReloadAllMcpServers,
                                serde_json::json!({}),
                            );
                            let mut tx = acp_tx_for_config.lock().await;
                            if let Err(e) = tx.write_all(line.as_bytes()).await {
                                warn!(error = %e, "failed to inject MCP reload after auth hot-swap");
                            }
                        }
                        ConfigUpdate::AuthCleared => {
                            let line = internal_reload_request_line(
                                "config-auth-cleared",
                                InternalMethod::AuthCleared,
                                serde_json::json!({}),
                            );
                            let mut tx = acp_tx_for_config.lock().await;
                            if let Err(e) = tx.write_all(line.as_bytes()).await {
                                warn!(error = %e, "failed to inject auth-cleared cleanup into ACP stream");
                            }
                            models_manager_for_config.on_auth_changed().await;
                            fuigo_telemetry::unified_log::warn(
                                "auth cleared from disk",
                                None,
                                None,
                            );
                            info!("Auth cleared by config watcher");
                        }
                        ConfigUpdate::McpServersChanged => {
                            info!("MCP server config change detected — reloading active sessions");
                            let line = internal_reload_request_line(
                                "config-reload-mcp",
                                InternalMethod::ReloadAllMcpServers,
                                serde_json::json!({}),
                            );
                            let mut tx = acp_tx_for_config.lock().await;
                            if let Err(e) = tx.write_all(line.as_bytes()).await {
                                warn!(error = %e, "failed to inject MCP reload into ACP stream");
                            }
                        }
                        ConfigUpdate::ProjectMcpServersChanged { cwd } => {
                            info!(
                                cwd = %cwd.display(),
                                "project MCP config change detected — reloading matching sessions"
                            );
                            let line = internal_reload_request_line(
                                "config-reload-project-mcp",
                                InternalMethod::ReloadProjectMcpServers,
                                serde_json::json!({ "cwd": fuigo_paths::path_key(&cwd) }),
                            );
                            let mut tx = acp_tx_for_config.lock().await;
                            if let Err(e) = tx.write_all(line.as_bytes()).await {
                                warn!(
                                    error = %e,
                                    "failed to inject project MCP reload into ACP stream"
                                );
                            }
                        }
                        ConfigUpdate::ModelsChanged => {
                            info!("Model config change detected — reloading agent model list");
                            let line = internal_reload_request_line(
                                "config-reload-models",
                                InternalMethod::ReloadModels,
                                serde_json::json!({}),
                            );
                            let mut tx = acp_tx_for_config.lock().await;
                            if let Err(e) = tx.write_all(line.as_bytes()).await {
                                warn!(error = %e, "failed to inject model reload into ACP stream");
                            }
                        }
                        ConfigUpdate::ModelsCacheChanged => {
                            info!("Models cache change detected — reloading agent model catalog");
                            let line = internal_reload_request_line(
                                "config-reload-models-cache",
                                InternalMethod::ReloadModelsCache,
                                serde_json::json!({}),
                            );
                            let mut tx = acp_tx_for_config.lock().await;
                            if let Err(e) = tx.write_all(line.as_bytes()).await {
                                warn!(
                                    error = %e,
                                    "failed to inject models-cache reload into ACP stream"
                                );
                            }
                        }
                        ConfigUpdate::Memory(mem) => {
                            info!(
                                enabled = mem.enabled,
                                "Memory config change detected by watcher"
                            );
                        }
                        ConfigUpdate::Skills(skills) => {
                            info!(
                                paths = skills.paths.len(),
                                "Skills config change detected by watcher"
                            );
                        }
                        ConfigUpdate::Compat(_compat) => {
                            info!(
                                "Compat config change detected by watcher \
                                 (applies on next agent rebuild)"
                            );
                        }
                        ConfigUpdate::Ui { theme, yolo, fork_secondary_model } => {
                            info!("UI config change detected by watcher");
                            let notification =
                                ui_config_changed_notification(theme, yolo, fork_secondary_model);
                            let _ = ipc_tx_for_config.send(notification);
                        }
                    }
                }
            });
            tokio::select! {
                biased;
                _ = ipc_handle => {
                    info!("IPC server stopped, shutting down leader");
                }
                _ = update_cancel.cancelled() => {
                    info!("Leader cancelled");
                }
            }
            if let Some(relay_handle) = relay_handle_slot.borrow_mut().take() {
                relay_handle.stop();
            }
            share.close().await;
            crate::peer_inbox::host::shutdown_peer_host().await;
            anyhow::Ok(())
        })
        .await?;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    Ok(())
}
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "p125_relay_tests.rs"]
mod p125_relay_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "p93_relay_opt_in_tests.rs"]
mod p93_relay_opt_in_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;
    /// Create a throwaway shutdown_tx for tests that don't care about the reason.
    fn dummy_shutdown_tx() -> watch::Sender<crate::leader::ShutdownReason> {
        watch::channel(crate::leader::ShutdownReason::Manual).0
    }
    /// Helper: build a LeaderAutoUpdateConfig whose check_fn always returns the given value.
    fn always_config(update_available: bool) -> LeaderAutoUpdateConfig {
        LeaderAutoUpdateConfig {
            check_interval: Duration::from_millis(10),
            check_fn: Box::new(move || Box::pin(async move { update_available })),
        }
    }
    /// Helper: build a LeaderAutoUpdateConfig that returns `false` for the first `skip` calls, then `true` for all subsequent calls.
    fn delayed_update_config(skip: u32) -> LeaderAutoUpdateConfig {
        let counter = Arc::new(AtomicU32::new(0));
        LeaderAutoUpdateConfig {
            check_interval: Duration::from_millis(10),
            check_fn: Box::new(move || {
                let counter = counter.clone();
                Box::pin(async move {
                    let n = counter.fetch_add(1, Ordering::Relaxed);
                    n >= skip
                })
            }),
        }
    }
    fn oidc_session(key: &str, create_time: chrono::DateTime<chrono::Utc>) -> FuigoAuth {
        FuigoAuth {
            key: key.into(),
            auth_mode: AuthMode::Oidc,
            oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_string()),
            refresh_token: Some(format!("rt-{key}")),
            create_time,
            expires_at: Some(create_time + chrono::Duration::minutes(15)),
            ..FuigoAuth::test_default()
        }
    }
    #[test]
    fn seed_when_manager_empty() {
        let session = oidc_session("resolved", chrono::Utc::now());
        assert!(should_seed_shared_session(None, &session));
    }
    #[test]
    fn skip_when_same_token_already_held() {
        let now = chrono::Utc::now();
        let session = oidc_session("same", now);
        let existing = oidc_session("same", now);
        assert!(!should_seed_shared_session(Some(&existing), &session));
    }
    #[test]
    fn seed_over_staler_disk_entry() {
        let now = chrono::Utc::now();
        let stale = oidc_session("stale-from-disk", now - chrono::Duration::hours(13));
        let session = oidc_session("resolved-at-startup", now);
        assert!(should_seed_shared_session(Some(&stale), &session));
    }
    #[test]
    fn keep_fresher_sibling_refreshed_token() {
        let now = chrono::Utc::now();
        let session = oidc_session("startup", now - chrono::Duration::minutes(5));
        let sibling_fresher = oidc_session("sibling-refreshed", now);
        assert!(!should_seed_shared_session(
            Some(&sibling_fresher),
            &session
        ));
    }
    /// Mock relay WS server: counts accepted WebSocket connections and holds each open so the relay loop doesn't immediately reconnect.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn spawn_mock_relay_server() -> (std::net::SocketAddr, Arc<AtomicU32>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicU32::new(0));
        let count_clone = count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let count = count_clone.clone();
                tokio::spawn(async move {
                    let Ok(_ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    count.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });
        (addr, count)
    }
    /// P47: the relay's session token goes only to a `wss` origin the service-endpoint trust class admits, never to
    /// a `ws://` loopback relay. These relay tests therefore reach their mock relay as the configured origin
    /// `wss://api.fluxrouter.ai` through the P42 TLS front (`SessionFront`): `HTTPS_PROXY` points at it, the relay
    /// tunnels and TLS-wraps exactly as it does through a corporate proxy, and the front forwards the decrypted
    /// WebSocket handshake to the mock. The front's variables latch process-wide, so each such test runs alone in a
    /// fresh process and starts the front before anything builds a TLS config.
    fn relay_child(test: &str) -> Option<crate::test_support::session_wire::SessionFront> {
        fuigo_test_support::env::fresh_process_home(&format!("agent::app::tests::{test}"))?;
        Some(crate::test_support::session_wire::SessionFront::start())
    }
    /// `(ws_url, ws_origin)` of the mock relay at `addr`, as the configured origin behind `front`.
    fn fronted_relay(
        front: &crate::test_support::session_wire::SessionFront,
        addr: std::net::SocketAddr,
    ) -> (String, String) {
        let https = front.front(&format!("http://{addr}/"));
        let wss = https.replacen("https://", "wss://", 1);
        (format!("{wss}/"), "https://api.fluxrouter.ai".to_string())
    }
    /// A `RelayConfig` built via the production constructor (`for_session`) with a relay-eligible x.ai OIDC session.
    fn test_relay_config(
        (ws_url, ws_origin): (String, String),
    ) -> crate::agent::relay::RelayConfig {
        let auth = FuigoAuth {
            auth_mode: AuthMode::Oidc,
            oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_string()),
            ..FuigoAuth::test_default()
        };
        let cfg = crate::auth::FuigoComConfig {
            fuigo_ws_url: ws_url,
            fuigo_ws_origin: ws_origin,
            ..Default::default()
        };
        crate::agent::relay::RelayConfig::for_session(&auth, &cfg, None, None)
            .expect("x.ai OIDC session must be relay-eligible")
    }
    /// The embedded startup gate (every pager `--no-leader` / fallback path) must be fail-closed by construction.
    /// A session user stays closed until the agent resolves settings, even when an env API key is also present.
    /// The key must not bypass the session's remote policy.
    #[test]
    #[serial_test::serial]
    fn embedded_otel_gate_keeps_a_session_user_fail_closed() {
        // The gate is ONE process-global flag, and `#[serial]` cannot keep other
        // tests off it: any test that authenticates an `MvpAgent` opens it from
        // `spawn_post_auth_settings` -> `OtelGate::resolve`, and `run_leader` /
        // `run_stdio_agent` open it at startup. One of those landing between
        // `apply_otel_config` and the assertion below failed this test in full runs
        // (4 sightings on the build host, then a probe run). So the body runs
        // in a child process of this test binary, filtered to this test alone, with
        // a fresh `FUIGO_HOME` -- which also makes the policy channel's config read
        // independent of whatever the host's home holds.
        if fuigo_test_support::env::fresh_process_home(
            "agent::app::tests::embedded_otel_gate_keeps_a_session_user_fail_closed",
        )
        .is_none()
        {
            return;
        }
        use crate::agent::auth_method::{FUIGO_API_KEY_ENV_VAR, LEGACY_FUIGO_API_KEY_ENV_VAR};
        use fuigo_telemetry::external::{
            is_settings_gate_open, mark_external_otel_settings_resolved,
        };
        use fuigo_test_support::EnvGuard;
        /// Reopens the gate on drop; the environment is restored by the guards below.
        struct ReopenGate;
        impl Drop for ReopenGate {
            fn drop(&mut self) {
                mark_external_otel_settings_resolved();
            }
        }
        const PROXY_ENV_VAR: &str = "FUIGO_CLI_CHAT_PROXY_BASE_URL";
        let _reopen = ReopenGate;
        // Through `EnvGuard`, not a hand-rolled restore. `FUIGO_CLI_CHAT_PROXY_BASE_URL`
        // is a process anchor (`fuigo_test_support::env::PROCESS_ANCHORS`) and a raw
        // `set_var` took no lock, so this loopback URL leaked into
        // `EndpointsConfig::default()` -- which reads it at deserialize time -- inside a
        // concurrently-running `agent::config::tests::configured_endpoints_become_the_trusted_origins`,
        // whose trust set was then measured containing `http://localhost:18081/v1`.
        let _key = EnvGuard::set(FUIGO_API_KEY_ENV_VAR, "test-key");
        let _legacy = EnvGuard::unset(LEGACY_FUIGO_API_KEY_ENV_VAR);
        // A fleet policy channel must EXIST for "fail closed" to mean anything:
        // `should_open_at_startup` opens the gate outright when no policy can reach the
        // process, because there is then no admin decision to wait for. Upstream got a
        // channel for free from the compiled-in proxy default; Fuigo ships none, so the
        // test has to configure one. Loopback satisfies `is_cli_chat_proxy_url`.
        let _proxy = EnvGuard::set(PROXY_ENV_VAR, "http://localhost:18081/v1");
        let cfg = FuigoComConfig::default();
        let session = FuigoAuth {
            expires_at: chrono::DateTime::from_timestamp(9_999_999_999, 0),
            auth_mode: AuthMode::Oidc,
            oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_string()),
            ..FuigoAuth::test_default()
        };
        let with_session = {
            let dir = tempfile::tempdir().unwrap();
            let am = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
            am.hot_swap(session);
            am
        };
        apply_otel_config(&with_session, &cfg);
        assert!(
            !is_settings_gate_open(),
            "a session user must boot fail-closed even with an env key set"
        );
    }
    /// Wait until at least one relay connection is accepted, or panic.
    #[tracing::instrument(level = "debug", skip_all)]
    async fn wait_for_connection(count: &Arc<AtomicU32>, context: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while count.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "relay never connected: {context}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    /// P47: the relay never connects (so never sends its session token) to a `ws://` relay or a loopback one, even
    /// when that is the configured relay URL; the loop stops at once instead of retrying. The mock counts every
    /// accepted WebSocket. Positive control: `eager_relay_connects_without_any_ipc_client` reaches the same mock
    /// through the configured `wss` origin.
    #[tokio::test]
    async fn p47_relay_never_connects_to_a_cleartext_or_loopback_relay() {
        crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
        crate::agent::config::Config::install_test_trusted_origins();
        let (addr, count) = spawn_mock_relay_server().await;
        let cancel = CancellationToken::new();
        let mut handles = Vec::new();
        let mut loops_done = Vec::new();
        for (ws_url, origin) in [
            (format!("ws://{addr}"), format!("http://{addr}")),
            (format!("wss://{addr}"), format!("https://{addr}")),
            (
                format!("wss://localhost:{}", addr.port()),
                format!("https://localhost:{}", addr.port()),
            ),
        ] {
            let (tx, rx) = mpsc::unbounded_channel();
            let (_to_ws, handle) = crate::agent::relay::spawn_relay_connection(
                test_relay_config((ws_url, origin)),
                tx,
                cancel.clone(),
            );
            handles.push(handle);
            loops_done.push(rx);
        }
        // The relay loop owns the only sender: the channel closing proves the loop RETURNED on its own (no
        // reconnect loop), well before anyone cancels it.
        for mut rx in loops_done {
            let closed = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await;
            assert!(
                matches!(closed, Ok(None)),
                "the refused relay loop must stop by itself"
            );
        }
        assert!(!cancel.is_cancelled());
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "a refused relay URL was connected"
        );
        cancel.cancel();
    }
    #[tokio::test]
    async fn r7_1_headless_inline_auth_on_fresh_home_starts() {
        let Some(front) = relay_child("r7_1_headless_inline_auth_on_fresh_home_starts") else {
            return;
        };
        crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
        crate::agent::config::Config::install_test_trusted_origins();
        let (addr, count) = spawn_mock_relay_server().await;
        let (ws_url, ws_origin) = fronted_relay(&front, addr);
        let mut config = AgentConfig::default();
        config.fuigo_com_config.fuigo_ws_url = ws_url;
        config.fuigo_com_config.fuigo_ws_origin = ws_origin;
        let auth = FuigoAuth {
            email: None,
            user_id: String::new(),
            ..oidc_session("inline-test-access", chrono::Utc::now())
        };
        let _inline =
            fuigo_test_support::EnvGuard::set("FUIGO_AUTH", serde_json::to_string(&auth).unwrap());
        let path = crate::auth::auth_json_path(&fuigo_home::fuigo_home());
        assert!(!path.exists());
        tokio::select! {
            result = run_headless(&config, false, None) => {
                panic!("headless exited before connecting its relay: {result:?}");
            }
            () = wait_for_connection(&count, "headless with inline auth") => {}
        }
        assert!(!path.exists(), "inline auth must remain memory only");
    }

    /// Regression test for the bare-leader relay gating bug.
    /// A bare `fuigo agent leader` (devbox/systemd: no local IPC clients, `relay_on_demand == false`) must connect the grok.com relay eagerly.
    /// Remote prompts arrive *through* the relay, so on such a leader no headless-registration demand signal can ever fire.
    /// Gating the relay on it means the agent never registers with the backend ("No online agents") even though the box is healthy.
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn eager_relay_connects_without_any_ipc_client() {
        let Some(front) = relay_child("eager_relay_connects_without_any_ipc_client") else {
            return;
        };
        crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
        crate::agent::config::Config::install_test_trusted_origins();
        let (addr, count) = spawn_mock_relay_server().await;
        let config = test_relay_config(fronted_relay(&front, addr));
        let cancel = CancellationToken::new();
        let (ws_to_agent_tx, _ws_to_agent_rx) = mpsc::unbounded_channel();
        let agent_to_ws_tx: Rc<Mutex<Option<mpsc::UnboundedSender<String>>>> =
            Rc::new(Mutex::new(None));
        let (_demand_tx, demand_rx) = watch::channel(false);
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let slot = Rc::new(std::cell::RefCell::new(None));
                spawn_leader_relay(
                    slot.clone(),
                    config,
                    false,
                    demand_rx,
                    ws_to_agent_tx,
                    agent_to_ws_tx.clone(),
                    cancel.clone(),
                    crate::leader::RelayRefusalBoard::detached(),
                    Default::default(),
                );
                assert!(
                    slot.borrow().is_some(),
                    "eager mode must park the RelayHandle immediately"
                );
                assert!(
                    agent_to_ws_tx.lock().is_some(),
                    "eager mode must install agent_to_ws_tx immediately"
                );
                wait_for_connection(&count, "bare leader with no IPC clients").await;
            })
            .await;
        cancel.cancel();
    }
    /// With `relay_on_demand == true` (leader auto-spawned by an interactive client), the relay must stay off.
    /// It connects only when the first headless registration flips the demand watch.
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn on_demand_relay_waits_for_headless_demand_signal() {
        let Some(front) = relay_child("on_demand_relay_waits_for_headless_demand_signal") else {
            return;
        };
        crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
        crate::agent::config::Config::install_test_trusted_origins();
        let (addr, count) = spawn_mock_relay_server().await;
        let config = test_relay_config(fronted_relay(&front, addr));
        let cancel = CancellationToken::new();
        let (ws_to_agent_tx, _ws_to_agent_rx) = mpsc::unbounded_channel();
        let agent_to_ws_tx: Rc<Mutex<Option<mpsc::UnboundedSender<String>>>> =
            Rc::new(Mutex::new(None));
        let (demand_tx, demand_rx) = watch::channel(false);
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let slot = Rc::new(std::cell::RefCell::new(None));
                spawn_leader_relay(
                    slot.clone(),
                    config,
                    true,
                    demand_rx,
                    ws_to_agent_tx,
                    agent_to_ws_tx.clone(),
                    cancel.clone(),
                    crate::leader::RelayRefusalBoard::detached(),
                    Default::default(),
                );
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(
                    count.load(Ordering::SeqCst),
                    0,
                    "on-demand relay must not connect before a headless client registers"
                );
                assert!(agent_to_ws_tx.lock().is_none());
                demand_tx.send(true).unwrap();
                wait_for_connection(&count, "after headless demand signal").await;
            })
            .await;
        cancel.cancel();
    }
    /// Regression test for the "leader booted without auth is invisible forever" bug.
    /// A leader that starts with no session (e.g. a devbox whose initial mint hit a provider outage) must still arm the relay.
    /// The arm fires when a relay-eligible token is later hot-reloaded.
    /// For a non-eligible token it must hand the parts back (not consume them), so a later eligible one can still arm.
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn deferred_arm_connects_relay_when_auth_appears() {
        let Some(front) = relay_child("deferred_arm_connects_relay_when_auth_appears") else {
            return;
        };
        crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
        crate::agent::config::Config::install_test_trusted_origins();
        let (addr, count) = spawn_mock_relay_server().await;
        let (ws_url, ws_origin) = fronted_relay(&front, addr);
        let cancel = CancellationToken::new();
        let (ws_to_agent_tx, _ws_to_agent_rx) = mpsc::unbounded_channel();
        let agent_to_ws_tx: Rc<Mutex<Option<mpsc::UnboundedSender<String>>>> =
            Rc::new(Mutex::new(None));
        let (_demand_tx, demand_rx) = watch::channel(false);
        let slot = Rc::new(std::cell::RefCell::new(None));
        let fuigo_com_config = crate::auth::FuigoComConfig {
            fuigo_ws_url: ws_url,
            fuigo_ws_origin: ws_origin,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let auth_manager = Arc::new(AuthManager::new(tmp.path(), fuigo_com_config.clone()));
        let arm = DeferredRelayArm {
            lifetime: Default::default(),
            relay_on_demand: false,
            relay_demand_rx: demand_rx,
            ws_to_agent_tx,
            agent_to_ws_tx: agent_to_ws_tx.clone(),
            cancel: cancel.clone(),
            slot: slot.clone(),
            refusal_board: crate::leader::RelayRefusalBoard::detached(),
            fuigo_com_config,
            alpha_test_key: None,
        };
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let ineligible = FuigoAuth::test_default();
                let arm = arm
                    .arm_if_eligible(&ineligible, &auth_manager)
                    .expect("non-eligible token must hand the parts back");
                assert!(slot.borrow().is_none(), "no handle parked yet");
                assert_eq!(
                    count.load(Ordering::SeqCst),
                    0,
                    "non-eligible token must not connect the relay"
                );
                let eligible = FuigoAuth {
                    auth_mode: AuthMode::Oidc,
                    oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_string()),
                    ..FuigoAuth::test_default()
                };
                assert!(
                    arm.arm_if_eligible(&eligible, &auth_manager).is_none(),
                    "eligible token must consume the arm parts"
                );
                assert!(
                    slot.borrow().is_some(),
                    "handle must be parked in the shared shutdown slot"
                );
                assert!(
                    agent_to_ws_tx.lock().is_some(),
                    "outbound relay sender must be installed"
                );
                wait_for_connection(&count, "deferred arm after auth hot-reload").await;
            })
            .await;
        cancel.cancel();
    }
    /// End-to-end for the merge reconciliation: a background cold-mint persists a relay-eligible session to auth.json.
    /// The config watcher emits `ConfigUpdate::Auth`, and that arms the deferred relay.
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn cold_mint_auth_write_arms_deferred_relay() {
        // P93: this relay (`ws://` loopback) is not FluxRouter-operated, so arming it needs the user's opt-in for its
        // origin; the variable is process-wide, so the test runs in a process of its own. (P47 still refuses to
        // connect to it: this test is about the arm, not the connection.)
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        crate::auth::set_test_oauth2_issuer(crate::auth::GROK_OAUTH2_ISSUER);
        crate::agent::config::Config::install_test_trusted_origins();
        use crate::config::reloader::{ConfigReloader, ConfigUpdate, hash_auth_key};
        let (addr, _count) = spawn_mock_relay_server().await;
        let _opt_in = fuigo_test_support::EnvGuard::set(
            crate::agent::relay_opt_in::TRUSTED_RELAY_ORIGINS_ENV,
            format!("http://{addr}"),
        );
        let fuigo_com_config = crate::auth::FuigoComConfig {
            fuigo_ws_url: format!("ws://{addr}"),
            fuigo_ws_origin: format!("http://{addr}"),
            ..Default::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let scope = "https://test.example.com".to_string();
        let session = FuigoAuth {
            auth_mode: AuthMode::Oidc,
            oidc_issuer: Some(crate::auth::GROK_OAUTH2_ISSUER.to_string()),
            ..FuigoAuth::test_default()
        };
        let mut store = std::collections::BTreeMap::new();
        store.insert(scope.clone(), session);
        std::fs::write(
            tmp.path().join("auth.json"),
            serde_json::to_string_pretty(&store).unwrap(),
        )
        .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut reloader = ConfigReloader::new(
            tmp.path().to_path_buf(),
            hash_auth_key("sessionless-boot"),
            toml::Value::Table(Default::default()),
            scope,
            None,
            tx,
            None,
        );
        reloader.reload_auth().unwrap();
        let ConfigUpdate::Auth(minted) = rx
            .try_recv()
            .expect("cold-mint auth.json write must emit ConfigUpdate::Auth")
        else {
            panic!("expected ConfigUpdate::Auth");
        };
        let auth_manager = Arc::new(AuthManager::new(tmp.path(), fuigo_com_config.clone()));
        let (ws_to_agent_tx, _ws_to_agent_rx) = mpsc::unbounded_channel();
        let agent_to_ws_tx: Rc<Mutex<Option<mpsc::UnboundedSender<String>>>> =
            Rc::new(Mutex::new(None));
        let agent_to_ws_tx_probe = agent_to_ws_tx.clone();
        let (_demand_tx, demand_rx) = watch::channel(false);
        let slot = Rc::new(std::cell::RefCell::new(None));
        let cancel = CancellationToken::new();
        let arm = DeferredRelayArm {
            lifetime: Default::default(),
            relay_on_demand: false,
            relay_demand_rx: demand_rx,
            ws_to_agent_tx,
            agent_to_ws_tx,
            cancel: cancel.clone(),
            slot: slot.clone(),
            refusal_board: crate::leader::RelayRefusalBoard::detached(),
            fuigo_com_config,
            alpha_test_key: None,
        };
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                assert!(
                    arm.arm_if_eligible(&minted, &auth_manager).is_none(),
                    "a cold-minted relay-eligible session must arm the relay"
                );
                assert!(slot.borrow().is_some(), "relay handle must be parked");
                assert!(
                    agent_to_ws_tx_probe.lock().is_some(),
                    "outbound relay sender must be installed"
                );
            })
            .await;
        cancel.cancel();
    }
    #[test]
    fn ui_config_changed_wire_method_carries_ext_prefix() {
        let line = ui_config_changed_notification(Some("dark".into()), true, None);
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            msg["method"], "_fuigo/config_changed",
            "a bare `fuigo/config_changed` is rejected by the ACP client decoder (method_not_found)"
        );
        assert_eq!(msg["params"]["section"], "ui");
        assert_eq!(msg["params"]["changes"]["theme"], "dark");
        assert_eq!(msg["params"]["changes"]["yolo"], true);
        assert!(msg["params"]["changes"]["fork_secondary_model"].is_null());
        assert!(msg.get("id").is_none(), "must stay a notification");
    }
    #[test]
    fn internal_reload_request_line_carries_id_params_and_newline() {
        let line = internal_reload_request_line(
            "config-reload-models",
            InternalMethod::ReloadModels,
            serde_json::json!({}),
        );
        assert!(line.ends_with('\n'), "must be a newline-terminated line");
        let msg: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(
            msg["method"], "_fuigo/internal/reload_models",
            "wire method must carry the `_` ext prefix or the ACP decoder \
             rejects it with method_not_found"
        );
        assert_eq!(msg["id"], "config-reload-models");
        assert_eq!(msg["jsonrpc"], "2.0");
        let line = internal_reload_request_line(
            "config-reload-project-mcp",
            InternalMethod::ReloadProjectMcpServers,
            serde_json::json!({ "cwd": "/repo/x" }),
        );
        let msg: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(msg["params"]["cwd"], "/repo/x");
        let line = internal_reload_request_line(
            "config-auth-cleared",
            InternalMethod::AuthCleared,
            serde_json::json!({}),
        );
        let msg: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(msg["method"], "_fuigo/internal/auth_cleared");
    }
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_cancels_when_update_available_and_agent_idle() {
        let agent_busy = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let config = always_config(true);
        tokio::time::timeout(
            Duration::from_secs(2),
            run_auto_update_checker(
                config,
                agent_busy,
                crate::agent::activity::AgentActivity::default(),
                cancel.clone(),
                dummy_shutdown_tx(),
            ),
        )
        .await
        .expect("checker should complete within timeout");
        assert!(cancel.is_cancelled(), "cancel token should be triggered");
    }
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_defers_when_agent_busy() {
        let agent_busy = Arc::new(AtomicBool::new(true));
        let cancel = CancellationToken::new();
        let config = delayed_update_config(0);
        let cancel_clone = cancel.clone();
        let checker = tokio::spawn(run_auto_update_checker(
            config,
            agent_busy,
            crate::agent::activity::AgentActivity::default(),
            cancel.clone(),
            dummy_shutdown_tx(),
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !cancel_clone.is_cancelled(),
            "cancel token should NOT be triggered when agent is busy"
        );
        cancel_clone.cancel();
        let _ = checker.await;
    }
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_no_cancel_when_no_update_available() {
        let agent_busy = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let config = always_config(false);
        let cancel_clone = cancel.clone();
        let checker = tokio::spawn(run_auto_update_checker(
            config,
            agent_busy,
            crate::agent::activity::AgentActivity::default(),
            cancel.clone(),
            dummy_shutdown_tx(),
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !cancel_clone.is_cancelled(),
            "cancel token should NOT be triggered when no update is available"
        );
        cancel_clone.cancel();
        let _ = checker.await;
    }
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_cancels_after_agent_becomes_idle() {
        let agent_busy = Arc::new(AtomicBool::new(true));
        let cancel = CancellationToken::new();
        let config = always_config(true);
        let agent_busy_clone = agent_busy.clone();
        let cancel_clone = cancel.clone();
        let checker = tokio::spawn(run_auto_update_checker(
            config,
            agent_busy,
            crate::agent::activity::AgentActivity::default(),
            cancel.clone(),
            dummy_shutdown_tx(),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !cancel_clone.is_cancelled(),
            "should not cancel while agent is busy"
        );
        agent_busy_clone.store(false, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(2), checker)
            .await
            .expect("checker should complete within timeout")
            .expect("checker task should not panic");
        assert!(
            cancel_clone.is_cancelled(),
            "cancel token should be triggered after agent becomes idle"
        );
    }
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_stops_when_externally_cancelled() {
        let agent_busy = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let config = always_config(false);
        let cancel_clone = cancel.clone();
        let checker = tokio::spawn(run_auto_update_checker(
            config,
            agent_busy,
            crate::agent::activity::AgentActivity::default(),
            cancel.clone(),
            dummy_shutdown_tx(),
        ));
        cancel_clone.cancel();
        tokio::time::timeout(Duration::from_secs(2), checker)
            .await
            .expect("checker should exit within timeout after external cancel")
            .expect("checker task should not panic");
    }
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_calls_check_fn_multiple_times() {
        let call_count = Arc::new(AtomicU32::new(0));
        let call_count_clone = call_count.clone();
        let agent_busy = Arc::new(AtomicBool::new(true));
        let cancel = CancellationToken::new();
        let config = LeaderAutoUpdateConfig {
            check_interval: Duration::from_millis(10),
            check_fn: Box::new(move || {
                let cc = call_count_clone.clone();
                Box::pin(async move {
                    cc.fetch_add(1, Ordering::Relaxed);
                    true
                })
            }),
        };
        let cancel_clone = cancel.clone();
        let checker = tokio::spawn(run_auto_update_checker(
            config,
            agent_busy,
            crate::agent::activity::AgentActivity::default(),
            cancel.clone(),
            dummy_shutdown_tx(),
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let calls = call_count.load(Ordering::Relaxed);
        assert!(
            calls >= 2,
            "check_fn should have been called multiple times, got {}",
            calls
        );
        cancel_clone.cancel();
        let _ = checker.await;
    }
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_cancels_during_hanging_check_fn() {
        let agent_busy = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let config = LeaderAutoUpdateConfig {
            check_interval: Duration::from_millis(10),
            check_fn: Box::new(|| Box::pin(async { futures::future::pending::<bool>().await })),
        };
        let cancel_clone = cancel.clone();
        let checker = tokio::spawn(run_auto_update_checker(
            config,
            agent_busy,
            crate::agent::activity::AgentActivity::default(),
            cancel.clone(),
            dummy_shutdown_tx(),
        ));
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_clone.cancel();
        tokio::time::timeout(Duration::from_secs(2), checker)
            .await
            .expect("checker should exit within timeout even with hanging check_fn")
            .expect("checker task should not panic");
    }
    /// The IPC `agent_busy` flag never sees relay-driven traffic.
    /// The checker must also defer on the agent-derived activity signal (running turn, pending interaction, or live subagent).
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_defers_when_agent_activity_busy() {
        let agent_busy = Arc::new(AtomicBool::new(false));
        let activity = crate::agent::activity::AgentActivity::default();
        activity.subagent_gauge().store(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let config = always_config(true);
        let cancel_clone = cancel.clone();
        let checker = tokio::spawn(run_auto_update_checker(
            config,
            agent_busy,
            activity.clone(),
            cancel.clone(),
            dummy_shutdown_tx(),
        ));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !cancel_clone.is_cancelled(),
            "must not shut down while the agent (not IPC) is busy"
        );
        activity.subagent_gauge().store(0, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(2), checker)
            .await
            .expect("checker should complete within timeout")
            .expect("checker task should not panic");
        assert!(cancel_clone.is_cancelled());
    }
    /// A permanently-busy signal must not pin the leader to an old binary forever: after MAX_AUTO_UPDATE_BUSY_DEFERRALS the update proceeds.
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_forces_shutdown_after_deferral_limit() {
        let agent_busy = Arc::new(AtomicBool::new(false));
        let activity = crate::agent::activity::AgentActivity::default();
        activity.subagent_gauge().store(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let config = always_config(true);
        tokio::time::timeout(
            Duration::from_secs(10),
            run_auto_update_checker(
                config,
                agent_busy,
                activity,
                cancel.clone(),
                dummy_shutdown_tx(),
            ),
        )
        .await
        .expect("checker should force shutdown after the deferral limit");
        assert!(cancel.is_cancelled());
    }
    /// Cancelling drops the LocalSet and aborts session actors.
    /// Before that, the checker must ask every registered session actor to shut down and wait for it to exit, so buffered state reaches disk.
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_flushes_sessions_before_cancel() {
        let agent_busy = Arc::new(AtomicBool::new(false));
        let activity = crate::agent::activity::AgentActivity::default();
        let (mut cmd_rx, _prompt_id, _pending) = activity.register_for_test("s1");
        let cancel = CancellationToken::new();
        let got_shutdown = Arc::new(AtomicBool::new(false));
        let got_shutdown_clone = got_shutdown.clone();
        let cancel_for_actor = cancel.clone();
        let actor = tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                if matches!(cmd, crate::session::SessionCommand::Shutdown(_)) {
                    assert!(
                        !cancel_for_actor.is_cancelled(),
                        "session flush must happen BEFORE the leader is cancelled"
                    );
                    got_shutdown_clone.store(true, Ordering::Relaxed);
                    return;
                }
            }
        });
        let config = always_config(true);
        tokio::time::timeout(
            Duration::from_secs(2),
            run_auto_update_checker(
                config,
                agent_busy,
                activity,
                cancel.clone(),
                dummy_shutdown_tx(),
            ),
        )
        .await
        .expect("checker should complete within timeout");
        assert!(cancel.is_cancelled());
        actor.await.expect("actor should exit cleanly");
        assert!(
            got_shutdown.load(Ordering::Relaxed),
            "session actor must receive SessionCommand::Shutdown before leader cancel"
        );
    }
    /// When an update is installed and the agent is idle, the checker sends `ShutdownReason::AutoUpdate` via `shutdown_tx` BEFORE cancelling.
    /// The IPC server then broadcasts the correct reason.
    #[tokio::test]
    #[tracing::instrument(level = "debug", skip_all)]
    async fn auto_update_sets_shutdown_reason_auto_update() {
        let agent_busy = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(crate::leader::ShutdownReason::Manual);
        let config = always_config(true);
        tokio::time::timeout(
            Duration::from_secs(2),
            run_auto_update_checker(
                config,
                agent_busy,
                crate::agent::activity::AgentActivity::default(),
                cancel.clone(),
                shutdown_tx,
            ),
        )
        .await
        .expect("checker should complete within timeout");
        assert!(cancel.is_cancelled(), "cancel token should be triggered");
        shutdown_rx.mark_changed();
        assert_eq!(
            *shutdown_rx.borrow(),
            crate::leader::ShutdownReason::AutoUpdate,
            "shutdown reason must be AutoUpdate for an auto-update-triggered shutdown"
        );
    }

    /// Report path handed to the re-exec'd child of
    /// [`the_stdio_agent_entrypoint_arms_the_parent_death_binding`].
    const STDIO_ARM_CHILD_ENV: &str = "FUIGO_TEST_STDIO_AGENT_ARM_REPORT";

    /// The child half: runs the real [`run_stdio_agent`] and reports whether it
    /// called [`fuigo_tty_utils::kill_current_process_on_parent_death`].
    ///
    /// The entrypoint never returns on its own here (it serves stdio until its
    /// client closes it), so the observation runs on this thread while the
    /// entrypoint runs on another, and the process exits as soon as the answer
    /// is known. A no-op when run as an ordinary test of this suite.
    #[test]
    fn stdio_agent_parent_death_arm_child_entry() {
        let Some(report) = std::env::var_os(STDIO_ARM_CHILD_ENV) else {
            return; // skip when not invoked as the re-exec'd child
        };
        let before = fuigo_tty_utils::parent_death_arm_calls();
        std::thread::Builder::new()
            .name("stdio-agent-entry".into())
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("multi-thread runtime");
                let _ = runtime.block_on(run_stdio_agent(&AgentConfig::default(), None, None));
            })
            .expect("spawn the entrypoint thread");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let armed = loop {
            let calls = fuigo_tty_utils::parent_death_arm_calls().saturating_sub(before);
            if calls > 0 || std::time::Instant::now() >= deadline {
                break calls;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        std::fs::write(report, format!("arm_calls={armed}")).expect("write the arm report");
        // The entrypoint thread is still serving stdio; nothing here is worth
        // draining, and the answer is already on disk.
        std::process::exit(0);
    }

    /// `run_stdio_agent` must bind the agent to its parent's lifetime: it is the
    /// one production line that arms the Windows parent-death watcher for
    /// `fuigo agent stdio`, and the whole Windows process-ownership gate rests
    /// on it. Off Windows, deleting it changes no other test's outcome — hence
    /// this pin, taken through the real entrypoint (so moving the call under a
    /// dead branch, or renaming it, fails here too) rather than by grepping the
    /// source.
    #[test]
    fn the_stdio_agent_entrypoint_arms_the_parent_death_binding() {
        let unique = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        );
        let report = std::env::temp_dir().join(format!("fuigo-stdio-arm-{unique}.txt"));
        let home = std::env::temp_dir().join(format!("fuigo-stdio-arm-home-{unique}"));
        std::fs::create_dir_all(&home).expect("create the child's FUIGO_HOME");
        let mut cmd = fuigo_test_support::env::child_command();
        cmd.arg("--exact")
            .arg("agent::app::tests::stdio_agent_parent_death_arm_child_entry")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(STDIO_ARM_CHILD_ENV, &report)
            .env("FUIGO_HOME", &home)
            // Keep the child's startup to the entrypoint itself.
            .env("FUIGO_DISABLE_AUTOUPDATER", "1")
            // The arm under test must really run: it is what binds the child to
            // this test process, so the child cannot outlive the suite either.
            .env_remove(fuigo_tty_utils::PARENT_DEATH_DISABLE_ENV)
            .env_remove("TEST_SHARD_INDEX")
            .env_remove("TEST_TOTAL_SHARDS")
            .env_remove("TEST_SHARD_STATUS_FILE")
            .env_remove("TESTBRIDGE_TEST_ONLY")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = cmd.output().expect("run the stdio-agent child");
        let reported = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        let _ = std::fs::remove_dir_all(&home);
        assert!(
            child.status.success(),
            "the stdio-agent child failed ({}); stdout: {}; stderr: {}",
            child.status,
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
        assert_eq!(
            reported,
            "arm_calls=1",
            "run_stdio_agent must call \
             fuigo_tty_utils::kill_current_process_on_parent_death exactly once; \
             child stdout: {}; stderr: {}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
    }
}
