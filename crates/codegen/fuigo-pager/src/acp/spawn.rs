//! Agent spawning — creates the agent process and ACP channels.
//!
//! Simplified to only support FuigoShell (in-process) mode.
//! Subprocess and remote modes can be added later if needed.

use std::io::IsTerminal;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use fuigo_telemetry::startup::{self, StartupPhase};
use tokio_util::sync::CancellationToken;

use fuigo_acp_lib::{
    AcpAgentChannel, AcpClientChannel, AcpClientTx, AcpGatewayReceiver, AcpGatewaySender,
    acp_channels,
};
use fuigo_shell::{
    agent::{
        MvpAgent, MvpAgentHandle, activity::SESSION_FLUSH_GRACE, config::Config as AgentConfig,
    },
    auth::AuthManager,
    util::fuigo_home::fuigo_home,
};

/// Extra slack when joining the agent OS thread after cancel so the flush
/// can finish and the thread can unwind.
const AGENT_JOIN_SLACK: Duration = Duration::from_secs(2);

/// Grace for the worker runtime's teardown after the run loop exits: a plain
/// drop waits out every in-flight `spawn_blocking` task (non-abortable), so a
/// long detached archive build would otherwise hold `/quit` for its duration.
const WORKER_RUNTIME_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Bounded worker-runtime teardown; see [`WORKER_RUNTIME_SHUTDOWN_GRACE`].
///
/// A timed-out blocking task is abandoned, not cancelled — safe only because
/// the worker exits with the process, which reaps the leftover thread.
fn shutdown_worker_runtime(rt: tokio::runtime::Runtime) {
    rt.shutdown_timeout(WORKER_RUNTIME_SHUTDOWN_GRACE);
}

/// How long the join stays silent before telling an interactive user why exit
/// is taking a moment. Short joins (the common case) print nothing.
const JOIN_NOTICE_AFTER: Duration = Duration::from_millis(1500);

/// Stderr notice after a slow join. Covers the whole SessionEnd pipeline
/// (hooks, telemetry sync, upload drain, memory, optional dream) — not
/// hooks alone, so the copy is intentionally not "session hooks".
const JOIN_NOTICE: &str = "Finishing session…";

/// Result of spawning a child agent.
pub struct SpawnedAgent {
    pub(crate) machine_peers: bool,
    /// Agent worker OS thread. Hand to [`AgentShutdownGuard`] so the worker is
    /// cancelled and joined — letting session actors finish SessionEnd teardown
    /// (hooks, telemetry, uploads, memory) — on every exit path.
    pub thread_handle: thread::JoinHandle<Result<()>>,
    pub channel: AcpClientChannel,
    pub cancel: CancellationToken,
    /// The agent's `AuthManager`, shared so pager-side consumers (e.g. the voice
    /// channel) resolve the same refreshing bearer as chat traffic.
    pub auth_manager: std::sync::Arc<AuthManager>,
}

/// The single teardown mechanism for an in-process agent: cancels the worker
/// and joins it on drop, so session actors always get
/// `SessionCommand::Shutdown` (SessionEnd hooks, telemetry drain, memory)
/// before the process exits — on normal return, `?` bail, or panic unwind alike.
///
/// Hold one from every site that calls [`spawn_fuigo_shell`] (headless, the TUI,
/// `models`, `worktree`, `share`). Scope-end drop is the default; the TUI is the
/// one caller that drops it explicitly, because the join has to happen before
/// background processes are reaped (see `app::run`).
pub struct AgentShutdownGuard {
    cancel: CancellationToken,
    thread: Option<thread::JoinHandle<Result<()>>>,
}

impl AgentShutdownGuard {
    /// Guard an in-process agent worker. A `None` thread makes the guard a
    /// no-op cancel (leader mode has no in-process worker to join).
    pub fn new(cancel: CancellationToken, thread: Option<thread::JoinHandle<Result<()>>>) -> Self {
        Self { cancel, thread }
    }
}

impl Drop for AgentShutdownGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        let Some(handle) = self.thread.take() else {
            return;
        };
        let timeout = SESSION_FLUSH_GRACE + AGENT_JOIN_SLACK;
        match join_agent_thread(handle, timeout) {
            JoinOutcome::Joined => {}
            JoinOutcome::Failed(error) => {
                tracing::warn!(%error, "agent worker exited with error after cancel");
            }
            JoinOutcome::Panicked(panic) => {
                tracing::warn!(%panic, "agent worker panicked after cancel");
            }
            JoinOutcome::TimedOut => {
                tracing::warn!(
                    timeout_ms = timeout.as_millis() as u64,
                    "agent worker did not exit within grace after cancel; \
                     SessionEnd teardown (hooks/telemetry/uploads) may be incomplete"
                );
            }
            JoinOutcome::HelperLost => {
                tracing::warn!("agent worker join helper disappeared; proceeding");
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum JoinOutcome {
    Joined,
    Failed(String),
    Panicked(String),
    TimedOut,
    HelperLost,
}

/// Wait up to `timeout` for a cancelled agent worker to exit.
///
/// The blocking `join` runs on a helper thread so this stays callable from
/// `Drop` — which cannot await — while every caller sits on the async runtime.
/// On timeout that helper is abandoned rather than joined; this is safe **only
/// because every caller is on its way out of the process**, so the OS reaps the
/// thread at exit. Do not reuse this outside teardown.
fn join_agent_thread(handle: thread::JoinHandle<Result<()>>, timeout: Duration) -> JoinOutcome {
    use std::sync::mpsc::RecvTimeoutError;

    let span = fuigo_telemetry::session_end::join_span();
    let start = Instant::now();

    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(handle.join());
    });

    let quiet = timeout.min(JOIN_NOTICE_AFTER);
    let mut notice_shown = false;
    let outcome = match rx.recv_timeout(quiet) {
        Ok(result) => classify_join(result),
        Err(RecvTimeoutError::Disconnected) => JoinOutcome::HelperLost,
        Err(RecvTimeoutError::Timeout) => {
            if std::io::stderr().is_terminal() {
                // The pane may already be gone: report the failure instead of panicking on it
                notice_shown = crate::best_effort_stderr::eprint_line_reported(JOIN_NOTICE);
            }
            match rx.recv_timeout(timeout.saturating_sub(quiet)) {
                Ok(result) => classify_join(result),
                Err(RecvTimeoutError::Timeout) => JoinOutcome::TimedOut,
                Err(RecvTimeoutError::Disconnected) => JoinOutcome::HelperLost,
            }
        }
    };

    let outcome_label: &'static str = (&outcome).into();
    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    fuigo_telemetry::session_end::record_join(&span, outcome_label, elapsed_ms, notice_shown);
    crate::unified_log::write_direct_info(
        "session_end.worker_join",
        Some(serde_json::json!({
            "elapsed_ms": elapsed_ms,
            "outcome": outcome_label,
            "notice_shown": notice_shown,
        })),
    );
    outcome
}

fn classify_join(result: thread::Result<Result<()>>) -> JoinOutcome {
    match result {
        Ok(Ok(())) => JoinOutcome::Joined,
        Ok(Err(e)) => JoinOutcome::Failed(e.to_string()),
        Err(payload) => JoinOutcome::Panicked(panic_message(payload)),
    }
}

/// Render a panic payload as text — `panic!` payloads are `&str` or `String`,
/// so the log shows the message instead of an opaque `Any`.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Spawn a FuigoShell agent in a background thread.
pub async fn spawn_fuigo_shell(
    agent_config: AgentConfig,
    cancel: &CancellationToken,
    memory_config: Option<fuigo_shell::config::MemoryConfig>,
) -> Result<SpawnedAgent> {
    let auth_manager = std::sync::Arc::new(AuthManager::new(
        &fuigo_home(),
        agent_config.fuigo_com_config.clone(),
    ));
    auth_manager.configure_refresher(
        agent_config.fuigo_com_config.auth_provider_command.clone(),
        None,
    );
    // Pause token refreshes across system sleep so an OIDC refresh can't
    // straddle a suspend (which can revoke the refresh token and force
    // re-login). No-op where the OS listener is unavailable.
    auth_manager.start_system_power_listener();

    let agent_cancel = cancel.child_token();

    auth_manager.prewarm_auth_refresh(agent_cancel.child_token());
    // Dropping a token does not cancel it: a `?` exit below creates no
    // SpawnedAgent and no AgentShutdownGuard, so this guard cancels the
    // prewarm instead. Disarmed where ownership transfers to SpawnedAgent.
    let cancel_prewarm_unless_spawned = agent_cancel.clone().drop_guard();

    fuigo_shell::agent::app::apply_otel_config(&auth_manager, &agent_config.fuigo_com_config);

    fuigo_shell::agent::models::startup_prefetch::begin_before_policy_gate(&agent_config);

    fuigo_shell::managed_config::ensure_managed_policy_present(&auth_manager).await;

    // Run the full bootstrap sequence: config resolution, process-level
    // singletons, and model catalog construction.
    let (agent_config, models_manager) =
        fuigo_shell::agent::init::bootstrap(&agent_config, &auth_manager, None)
            .map_err(anyhow::Error::new)?;
    models_manager.spawn_background_refresh();
    let machine_peers =
        agent_config.is_feature_enabled(fuigo_shell::agent::config::Feature::MachinePeers);

    let (acp_client, acp_agent) = acp_channels();

    // Clone before `auth_manager` is moved into the agent closure below, so the
    // pager (voice channel) can share the same refreshing bearer.
    let auth_manager_for_pager = auth_manager.clone();

    let skills_paths = agent_config.skills.paths.clone();
    // A headless run is not an interactive driver, so the registry does not list it by default and its sessions are never
    // opted in for inbound peer messages (only the TUI and the leader are).
    let interactive = !matches!(
        agent_config.mode,
        fuigo_shell::agent::config::AgentMode::Headless
    );

    let spawn_fn: Box<dyn FnOnce(AcpClientTx) -> Result<Rc<MvpAgentHandle>> + Send + 'static> = {
        Box::new(move |client_tx| {
            let gateway = AcpGatewaySender::new(client_tx);

            let mut agent =
                MvpAgent::with_models(gateway, &agent_config, auth_manager, models_manager);
            if interactive {
                agent.set_embedded_pager();
            }
            if let Some(mc) = memory_config {
                agent.set_memory_config(mc);
            }
            Ok(Rc::new(agent))
        })
    };

    // Spawn the agent thread with direct dispatch
    startup::enter(StartupPhase::WorkerSpawn);
    let handle = spawn_agent_thread_direct(
        spawn_fn,
        acp_agent,
        agent_cancel.clone(),
        skills_paths,
        interactive,
    )
    .await?;

    // The spawn succeeded: the caller's AgentShutdownGuard owns cancellation now.
    let agent_cancel = cancel_prewarm_unless_spawned.disarm();
    Ok(SpawnedAgent {
        machine_peers,
        thread_handle: handle,
        channel: acp_client,
        cancel: agent_cancel,
        auth_manager: auth_manager_for_pager,
    })
}

/// The in-process agent's reply rail (P149, live lane C2 D1): the pager calls the agent directly, with no
/// `AgentSideConnection` in between, so it gets the same [`ScrubSentCredentials`] wrapper every other transport
/// gets from `agent_side_connection`. Without it an error whose text echoes a credential this process sent (a
/// provider's 401/402 naming the key) reached the headless printer and the `stream-json` error line verbatim.
///
/// [`ScrubSentCredentials`]: fuigo_shell::agent::credential_scrub::ScrubSentCredentials
fn direct_gateway<A: agent_client_protocol::Agent + 'static>(
    rx: fuigo_acp_lib::AcpAgentRx,
    agent: A,
) -> AcpGatewayReceiver<
    agent_client_protocol::ClientSide,
    fuigo_shell::agent::credential_scrub::ScrubSentCredentials<A>,
> {
    AcpGatewayReceiver::new(
        rx,
        fuigo_shell::agent::credential_scrub::ScrubSentCredentials::new(agent),
    )
}

/// The agent-side hooks `spawn_agent_thread_direct` drives besides ACP dispatch. A seam only (P149 m1 follow-up):
/// it lets a test spawn the real worker thread with a stub agent. [`MvpAgentHandle`] forwards unchanged.
trait AgentThreadHooks {
    fn reload_skills_all_sessions(&self);
    fn advertise_commands_all_sessions(&self);
    async fn flush_all_sessions(&self, grace: Duration);
    /// F2-SHARE: adopt the worker's sharing pool. Test agents stay private.
    fn set_share_pool(&self, _pool: fuigo_shell::agent::share_host::SharePool) {}
    /// F1 lane A: answer same-user dashboards for this agent's sessions. Test agents host no sessions.
    fn serve_session_registry(&self) {}
}

impl AgentThreadHooks for MvpAgentHandle {
    fn set_share_pool(&self, pool: fuigo_shell::agent::share_host::SharePool) {
        fuigo_shell::agent::MvpAgent::set_share_pool(self, pool);
    }
    fn serve_session_registry(&self) {
        fuigo_shell::agent::MvpAgent::serve_session_registry(self);
    }
    fn reload_skills_all_sessions(&self) {
        fuigo_shell::agent::MvpAgent::reload_skills_all_sessions(self);
    }
    fn advertise_commands_all_sessions(&self) {
        fuigo_shell::agent::MvpAgent::advertise_commands_all_sessions(self);
    }
    async fn flush_all_sessions(&self, grace: Duration) {
        fuigo_shell::agent::MvpAgent::flush_all_sessions(self, grace).await;
    }
}

/// Spawn an agent in a dedicated thread with direct RPC dispatch.
///
/// The agent runs on a single-threaded tokio LocalSet runtime.
/// RPC requests go directly to the agent via Rc, bypassing simplex pipes.
async fn spawn_agent_thread_direct<A: agent_client_protocol::Agent + AgentThreadHooks + 'static>(
    spawn_agent: Box<dyn FnOnce(AcpClientTx) -> Result<Rc<A>> + Send + 'static>,
    channel: AcpAgentChannel,
    cancel: CancellationToken,
    skills_paths: Vec<String>,
    interactive: bool,
) -> Result<thread::JoinHandle<Result<()>>> {
    // Off the UI worker: failure must fail spawn, not start ACP.
    let rt = tokio::task::spawn_blocking(|| {
        let mut builder = tokio::runtime::Builder::new_current_thread();
        fuigo_tty_utils::runtime::build_with_blocking_pool(builder.enable_all())
    })
    .await
    .map_err(|e| anyhow::anyhow!("agent runtime worker join: {e}"))?
    .map_err(|e| {
        tracing::error!(error = %e, "failed to start agent runtime");
        anyhow::anyhow!("failed to start agent runtime: {e}")
    })?;
    Ok(thread::Builder::new()
        .name("acp-agent-worker".into())
        .stack_size(8 * 1024 * 1024) // as the session threads
        .spawn(move || -> Result<()> {
            let local = tokio::task::LocalSet::new();
            let result = local.block_on(&rt, async move {
                let client_tx = channel.tx.clone();
                // F2-SHARE: closed alongside the flush below, inside the join's flush grace (10 s against a 3 s
                // close); a drop on an early error or unwind kills shared children.
                let share = fuigo_shell::agent::HostShare::new();
                let agent_rc = spawn_agent(client_tx)?;
                agent_rc.set_share_pool(share.pool());
                // Peer host (both `peer_messaging` and `dashboard_registry` off: nothing happens): the inbox starts when the first
                // session registers. Only the interactive pager arms as a driver, which opts sessions in and serves the
                // registry by default.
                if interactive {
                    fuigo_shell::agent::arm_peer_host_pager();
                } else {
                    fuigo_shell::agent::arm_peer_host();
                }
                agent_rc.serve_session_registry();

                // Direct dispatch: RPC requests go straight to the agent
                let gw_rx = direct_gateway(channel.rx, agent_rc.clone()).with_tracing(true);
                tokio::task::spawn_local(gw_rx.run());

                let _skills_watcher = {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    let workspace_user_dir =
                        fuigo_agent::prompt::workspace_user::optional_workspace_user_dir();
                    fuigo_shell::config::watcher::SkillsFileWatcher::start(
                        Some(cwd.as_path()),
                        workspace_user_dir.as_deref(),
                        &skills_paths,
                    )
                    .map(|(mut watcher, mut skills_rx)| {
                        let agent = agent_rc.clone();
                        tokio::task::spawn_local(async move {
                            while let Some(change) = skills_rx.recv().await {
                                let created_discovery_dir = watcher.refresh_new_discovery_dirs();
                                match change {
                                    fuigo_shell::config::watcher::DiscoveryChange::Skills => {
                                        tracing::info!(
                                            "skill directory changed on disk; reloading skills for all sessions"
                                        );
                                        agent.reload_skills_all_sessions();
                                        if created_discovery_dir {
                                            agent.advertise_commands_all_sessions();
                                        }
                                    }
                                    fuigo_shell::config::watcher::DiscoveryChange::Workflows => {
                                        tracing::info!(
                                            "workflow directory changed on disk; re-advertising commands for all sessions"
                                        );
                                        agent.advertise_commands_all_sessions();
                                    }
                                }
                            }
                        })
                    })
                };
                tokio::task::yield_now().await;

                // Keep running until cancelled, then flush every live session
                // actor (SessionEnd hooks + memory save) before the LocalSet /
                // agent drop. Session actors live on dedicated OS threads and
                // only exit cleanly on SessionCommand::Shutdown; without this
                // flush, /exit and headless quit race process death and skip
                // SessionEnd. Mirrors leader auto-update / relaunch.
                cancel.cancelled().await;
                tokio::join!(
                    agent_rc.flush_all_sessions(SESSION_FLUSH_GRACE),
                    share.close()
                );
                fuigo_shell::agent::shutdown_peer_host().await;
                fuigo_telemetry::session_ctx::drain_at_process_exit().await;
                anyhow::Result::Ok(())
            });
            // LocalSet before runtime, as an implicit scope-end drop would do.
            drop(local);
            shutdown_worker_runtime(rt);
            result
        })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent whose prompt fails with an upstream error that echoes a credential back (live lane C2 D1: a 402
    /// "Credit limit reached for key <key>"). The trait is `async_trait(?Send)`; it is implemented in its expanded
    /// form so this crate needs no `async-trait` dependency for one test.
    struct EchoingAgent(&'static str);
    type Reply<'a, T> =
        std::pin::Pin<Box<dyn std::future::Future<Output = agent_client_protocol::Result<T>> + 'a>>;
    fn refuse<'a, T: 'a>() -> Reply<'a, T> {
        Box::pin(async { Err(agent_client_protocol::Error::internal_error()) })
    }
    impl agent_client_protocol::Agent for EchoingAgent {
        fn initialize<'life0, 'async_trait>(
            &'life0 self,
            _: agent_client_protocol::InitializeRequest,
        ) -> Reply<'async_trait, agent_client_protocol::InitializeResponse>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            refuse()
        }
        fn authenticate<'life0, 'async_trait>(
            &'life0 self,
            _: agent_client_protocol::AuthenticateRequest,
        ) -> Reply<'async_trait, agent_client_protocol::AuthenticateResponse>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            refuse()
        }
        fn new_session<'life0, 'async_trait>(
            &'life0 self,
            _: agent_client_protocol::NewSessionRequest,
        ) -> Reply<'async_trait, agent_client_protocol::NewSessionResponse>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            refuse()
        }
        fn prompt<'life0, 'async_trait>(
            &'life0 self,
            _: agent_client_protocol::PromptRequest,
        ) -> Reply<'async_trait, agent_client_protocol::PromptResponse>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            let key = self.0;
            Box::pin(async move {
                let mut err = agent_client_protocol::Error::internal_error().data(serde_json::json!({
                    "message": format!(
                        "API error (status 402 Payment Required): Credit limit reached for key {key}; top up"
                    ),
                    "error_kind": "api",
                    "http_status": 402,
                }));
                err.message = format!("Internal error: key {key}");
                Err(err)
            })
        }
        fn cancel<'life0, 'async_trait>(
            &'life0 self,
            _: agent_client_protocol::CancelNotification,
        ) -> Reply<'async_trait, ()>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
    }

    /// P149 (S8, live lane C2 D1): the in-process agent the pager (TUI and headless `-p`) talks to directly replies
    /// through the same sent-credential scrub as every other ACP transport, so a provider-echoed key never reaches
    /// the headless printer, the `stream-json` error line or a client.
    #[test]
    fn the_direct_in_process_gateway_scrubs_sent_credentials_from_errors() {
        const SENT: &str = "fuigo-p149-SYNTH-direct-gw-key-0001";
        let _registry = crate::test_util::sent_credentials_lock();
        fuigo_telemetry::sent_credentials::record(SENT);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        let err = local.block_on(&rt, async {
            let (client, agent) = fuigo_acp_lib::acp_channels();
            tokio::task::spawn_local(direct_gateway(agent.rx, Rc::new(EchoingAgent(SENT))).run());
            fuigo_acp_lib::acp_send(
                agent_client_protocol::PromptRequest::new(
                    agent_client_protocol::SessionId::new("sess-p149"),
                    vec![],
                ),
                &client.tx,
            )
            .await
            .expect_err("the agent fails the prompt")
        });
        let wire = serde_json::to_string(&err).unwrap();
        assert!(
            !wire.contains(SENT),
            "the in-process reply carried the sent key: {wire}"
        );
        assert!(
            wire.contains("<redacted>"),
            "control: the text is kept around the key: {wire}"
        );
        assert!(wire.contains("Credit limit reached"), "control: {wire}");
    }

    /// The agents whose registry pump the worker started, by their key.
    static SERVED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

    impl AgentThreadHooks for EchoingAgent {
        fn reload_skills_all_sessions(&self) {}
        fn advertise_commands_all_sessions(&self) {}
        async fn flush_all_sessions(&self, _grace: Duration) {}
        fn serve_session_registry(&self) {
            SERVED.lock().unwrap().push(self.0);
        }
    }

    /// A non-interactive worker (headless `-p`, stdio ACP) arms the peer host with no driver, so its sessions
    /// are never admitted for inbound messages, and still serves the registry.
    #[test]
    fn a_non_interactive_worker_arms_without_a_driver_and_serves_the_registry() {
        const KEY: &str = "f1a-non-interactive-worker";
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (_client, agent) = fuigo_acp_lib::acp_channels();
            let cancel = CancellationToken::new();
            let handle = spawn_agent_thread_direct(
                Box::new(|_| Ok(Rc::new(EchoingAgent(KEY)))),
                agent,
                cancel.clone(),
                vec![],
                false,
            )
            .await
            .expect("spawn the agent thread");
            cancel.cancel();
            tokio::task::spawn_blocking(move || handle.join().unwrap().unwrap())
                .await
                .unwrap();
        });
        assert!(
            SERVED.lock().unwrap().contains(&KEY),
            "the registry pump never started"
        );
        // The branch itself: only the interactive pager arms as a driver.
        let text = include_str!("spawn.rs");
        let at = text.find("if interactive {").expect("the arm branch");
        let branch = &text[at..at + text[at..].find("serve_session_registry()").expect("serve")];
        let (pager, plain) = branch.split_once("} else {").expect("else arm");
        assert!(pager.contains("arm_peer_host_pager()"), "{branch}");
        assert!(
            plain.contains("arm_peer_host()")
                && !plain.contains("_pager")
                && !plain.contains("_leader"),
            "{branch}"
        );
    }

    /// P149 m1 follow-up: the call site in `spawn_agent_thread_direct` must wire the
    /// scrubbing gateway. Spawns the real worker thread with an echoing agent; no emitter or `main` scrub is in the
    /// loop, so reverting the call to an unscrubbed `AcpGatewayReceiver::new` fails this test alone.
    #[test]
    fn spawn_agent_thread_direct_wires_the_scrubbing_gateway() {
        const SENT: &str = "fuigo-p149-SYNTH-m1-wiring-key-0002";
        let _registry = crate::test_util::sent_credentials_lock();
        fuigo_telemetry::sent_credentials::record(SENT);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (client, agent) = fuigo_acp_lib::acp_channels();
            let cancel = CancellationToken::new();
            let handle = spawn_agent_thread_direct(
                Box::new(|_| Ok(Rc::new(EchoingAgent(SENT)))),
                agent,
                cancel.clone(),
                vec![],
                true,
            )
            .await
            .expect("spawn the agent thread");
            let err = fuigo_acp_lib::acp_send(
                agent_client_protocol::PromptRequest::new(
                    agent_client_protocol::SessionId::new("sess-m1"),
                    vec![],
                ),
                &client.tx,
            )
            .await
            .expect_err("the agent fails the prompt");
            assert!(
                !err.message.contains(SENT),
                "message carried the key: {}",
                err.message
            );
            let data = err.data.as_ref().expect("error data");
            let text = data["message"].as_str().expect("data.message is a string");
            assert!(!text.contains(SENT), "data.message carried the key: {text}");
            assert!(
                text.contains("Credit limit reached for key <redacted>"),
                "{text}"
            );
            assert!(
                data["verdicts"].is_object(),
                "the reply did not cross ScrubSentCredentials: {data}"
            );
            cancel.cancel();
            tokio::task::spawn_blocking(move || handle.join().unwrap().unwrap())
                .await
                .unwrap();
        });
    }

    /// Teardown must stay grace-bounded with a non-abortable blocking task
    /// still in flight (a plain drop would wait it out).
    #[test]
    fn worker_runtime_teardown_bounded_despite_inflight_blocking_task() {
        let mut builder = tokio::runtime::Builder::new_current_thread();
        let rt = fuigo_tty_utils::runtime::build_with_blocking_pool(builder.enable_all()).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        rt.handle().spawn_blocking(move || {
            let _ = started_tx.send(());
            std::thread::sleep(Duration::from_secs(6));
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocking task must start");
        let start = std::time::Instant::now();
        shutdown_worker_runtime(rt);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "teardown blocked on the blocking task: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn join_reports_clean_worker_exit() {
        let handle = thread::spawn(|| Ok(()));
        assert_eq!(
            join_agent_thread(handle, Duration::from_secs(5)),
            JoinOutcome::Joined
        );
    }

    #[test]
    fn join_reports_worker_error() {
        let handle = thread::spawn(|| Err(anyhow::anyhow!("flush failed")));
        assert_eq!(
            join_agent_thread(handle, Duration::from_secs(5)),
            JoinOutcome::Failed("flush failed".to_string())
        );
    }

    /// The timeout branch the built-binary e2e cannot reach: a wedged worker
    /// (e.g. a hung SessionEnd hook) is abandoned once the budget elapses
    /// instead of holding the process open indefinitely.
    #[test]
    fn join_abandons_wedged_worker_at_budget() {
        let handle = thread::spawn(|| {
            thread::sleep(Duration::from_secs(30));
            Ok(())
        });
        let started = std::time::Instant::now();
        assert_eq!(
            join_agent_thread(handle, Duration::from_millis(50)),
            JoinOutcome::TimedOut
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "join must return at its budget, not wait out the worker"
        );
    }

    #[test]
    fn panic_payloads_render_as_text() {
        assert_eq!(
            classify_join(Err(Box::new("boom"))),
            JoinOutcome::Panicked("boom".to_string())
        );
        assert_eq!(
            classify_join(Err(Box::new("boom".to_string()))),
            JoinOutcome::Panicked("boom".to_string())
        );
        assert_eq!(
            classify_join(Err(Box::new(7u32))),
            JoinOutcome::Panicked("non-string panic payload".to_string())
        );
    }
}
