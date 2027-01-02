//! P42: the startup memory reindex seeded by `spawn_session_actor` never carries the session token to a
//! destination that may not receive it.
//!
//! These tests go through the real spawn path (`spawn_session_on_thread` -> `spawn_session_actor`), with memory
//! enabled, API embeddings configured, and a `MEMORY.md` present so the startup reindex has chunks to embed. The
//! sampler's base URL is a loopback listener (refused by `session_may_reach`) that records the `Authorization`
//! header of every request, including `POST <base_url>/embeddings`.
//!
//! * The positive control spawns with a BYOK-style key the `AuthManager` never held: it must arrive at
//!   `/embeddings`, which proves the reindex really embeds over the wire (so the negative is not vacuous).
//! * The negative spawns with the `AuthManager`'s own (valid OIDC) session token: it must never arrive at
//!   `/embeddings`. Replacing `memory_embed_api_key(..)` at the spawn call site with
//!   `sampling_config.api_key.clone()` makes it fail.
//!
//! Each test re-runs itself in a fresh process (`fresh_process_home`) because the wire harness installs proxy and
//! CA variables that latch when the first HTTP client is built.
use super::*;
use crate::auth::{AuthManager, AuthMode, FuigoAuth, FuigoComConfig};
use crate::test_support::session_wire::{Observed, SessionWire, token_arrived};
use std::sync::Arc;

const TOKEN: &str = "p42-memory-embed-session-token-3b9e";
const BYOK: &str = "p42-memory-embed-byok-key-5e0b";
const MODEL: &str = "p42-memory-embed-model";
const MODULE: &str = "session::acp_session::p42_memory_embed_spawn_tests::";

fn child(test: &str) -> bool {
    fuigo_test_support::env::fresh_process_home(&format!("{MODULE}{test}")).is_some()
}

fn run(f: impl std::future::Future<Output = ()>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, f);
}

/// An `AuthManager` holding `TOKEN` as a valid OIDC session credential.
fn manager() -> (tempfile::TempDir, Arc<AuthManager>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let am = Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default()));
    am.hot_swap(FuigoAuth {
        key: TOKEN.into(),
        auth_mode: AuthMode::Oidc,
        refresh_token: Some("rt".into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..FuigoAuth::test_default()
    });
    (dir, am)
}

/// Fixture facts the tests rely on; a wrong fixture fails loudly instead of passing vacuously.
fn preconditions(am: &AuthManager, base_url: &str) {
    crate::agent::config::Config::install_test_trusted_origins();
    assert!(
        !crate::auth::session_delivery::session_may_reach(base_url),
        "fixture: the loopback embeddings destination must be refused"
    );
    assert!(
        am.is_session_bearer(TOKEN),
        "fixture: TOKEN is the manager's session bearer"
    );
    assert!(
        !am.is_session_bearer(BYOK),
        "fixture: BYOK is not a session bearer"
    );
}

/// Memory on, API embeddings on, a flat root holding a `MEMORY.md` the startup reindex chunks and embeds.
fn memory_config(root: &std::path::Path) -> crate::config::MemoryConfig {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("MEMORY.md"),
        "# Project notes\n\nThe build box is the only place cargo runs for this project.\n\n\
         Prefer small focused commits with a clear subject line.\n",
    )
    .unwrap();
    let mut mc = crate::config::MemoryConfig {
        enabled: true,
        global_enabled: false,
        root_dir_override: Some(root.to_path_buf()),
        flat_memory_root: true,
        ..Default::default()
    };
    mc.embedding.provider = "api".to_string();
    mc.embedding.model = Some("p42-embedding-model".to_string());
    mc.embedding.dimensions = 8;
    mc
}

/// Everything the spawned session needs kept alive for the duration of the test.
struct Spawned {
    _handle: SessionHandle,
    _thread: SessionThread,
    _gateway_rx: tokio::sync::mpsc::UnboundedReceiver<crate::test_support::lsp_runtime::GatewayOut>,
    _persistence_rx: tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>,
    _permission_rx: tokio::sync::mpsc::UnboundedReceiver<PermissionEvent>,
}

/// Spawn a session through `spawn_session_on_thread` whose sampler targets `base_url` with `api_key`.
async fn spawn_session(
    id: &str,
    cwd: &std::path::Path,
    base_url: &str,
    api_key: &str,
    am: Arc<AuthManager>,
    memory: crate::config::MemoryConfig,
    threshold: crate::session::AutoCompactThreshold,
    parent_terminal: Option<Arc<dyn fuigo_tools::computer::types::TerminalBackend>>,
) -> Spawned {
    let session_info = SessionInfo {
        id: acp::SessionId::new(id.to_string()),
        cwd: cwd.to_string_lossy().into_owned(),
    };
    let _ = crate::util::fuigo_home::ensure_sessions_cwd_dir(&session_info.cwd);
    std::fs::create_dir_all(crate::session::persistence::session_dir(&session_info)).unwrap();

    let (gateway, gateway_rx) = crate::test_support::lsp_runtime::test_gateway_with_receiver();
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let persistence = PersistenceHandle::from_sender_for_test(persistence_tx);

    let cwd_abs = fuigo_paths::AbsPathBuf::new(cwd.to_path_buf()).expect("absolute cwd");
    let fs = Arc::new(fuigo_workspace::file_system::LocalFs::new(
        cwd.to_path_buf(),
    ));
    let terminal = Arc::new(crate::terminal::TerminalRunner::new(
        Arc::new(gateway.clone()),
        session_info.id.clone(),
    ));
    let tool_ctx = ToolContext::new(
        cwd_abs,
        Some(gateway.clone()),
        Some(session_info.id.clone()),
        fs,
        terminal,
        fuigo_hunk_tracker::HunkTrackerHandle::noop(),
    );

    let sampling_config = SamplingConfig {
        api_key: Some(api_key.to_string()),
        base_url: base_url.to_string(),
        model: MODEL.to_string(),
        max_retries: Some(0),
        ..Default::default()
    };
    let credentials = fuigo_chat_state::Credentials {
        api_key: Some(api_key.to_string()),
        auth_type: if api_key == TOKEN {
            fuigo_chat_state::AuthType::SessionToken
        } else {
            fuigo_chat_state::AuthType::ApiKey
        },
        ..Default::default()
    };

    let session_writer = fuigo_session_writer::SessionWriter::try_claim(
        session_info.id.0.to_string(),
        crate::session::persistence::session_dir(&session_info),
    )
    .expect("claim the session's writer");
    let (handle, permission_rx, _system_prompt, thread) = spawn_session_on_thread(
        session_info,
        gateway,
        sampling_config,
        credentials,
        crate::agent::auth_method::new_shared_auth_method_id(Some(acp::AuthMethodId::new(
            "cached_token",
        ))),
        Some(am),
        None,
        tool_ctx,
        vec![],
        Default::default(),
        Default::default(),
        None,
        Vec::new(),
        true,
        false,
        None,
        persistence,
        Vec::new(),
        None,
        None,
        0,
        crate::session::StartupHints {
            non_interactive: true,
            skip_git_status: true,
            is_subagent: parent_terminal.is_some(),
            ..Default::default()
        },
        fuigo_workspace::permission::ClientType::Generic,
        threshold,
        fuigo_agent::DEFAULT_SYSTEM_PROMPT_LABEL.to_string(),
        fuigo_chat_state::CompactionMode::default(),
        false,
        Default::default(),
        false,
        None,
        None,
        Arc::new(parking_lot::Mutex::new(CodebaseIndexManager::new())),
        false,
        fs_watch::FsWatchCapabilities::none(),
        crate::session::notifications::SessionClientCaps::new(false, true),
        None,
        None,
        None,
        None,
        false,
        false,
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        AgentDefinition::default_fuigo_build(),
        None,
        SkillsConfig::default(),
        Some(Vec::new()),
        CompatConfig::default(),
        false,
        None,
        None,
        None,
        Vec::new(),
        None,
        Some(memory),
        false,
        Default::default(),
        crate::session::managed_mcp::ManagedMcpStateHandle::default(),
        String::new(),
        acp::ModelId::new(MODEL),
        false,
        false,
        None,
        600,
        Some(0),
        1,
        None,
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        true,
        false,
        false,
        false,
        false,
        false,
        fuigo_tools::implementations::fuigo_build::task::MAX_SUBAGENT_DEPTH,
        crate::session::workflow::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
        fuigo_tools::media_gen_limits::MediaGenBatchLimits::default(),
        false,
        Default::default(),
        None,
        std::collections::HashMap::new(),
        Vec::new(),
        fuigo_agent::prompt::context::PromptAudience::Primary,
        None,
        None,
        true,
        false,
        false,
        false,
        Default::default(),
        None,
        None,
        Default::default(),
        None,
        None,
        None,
        crate::test_support::TEST_MODEL.to_owned(),
        None,
        fuigo_workspace::WorkspaceOps::for_test(),
        vec![],
        None,
        false,
        None,
        None,
        parent_terminal,
        None,
        None,
        None,
        false,
        None,
        None,
        session_writer,
    )
    .await
    .expect("session spawns");
    Spawned {
        _handle: handle,
        _thread: thread,
        _gateway_rx: gateway_rx,
        _persistence_rx: persistence_rx,
        _permission_rx: permission_rx,
    }
}

#[cfg(unix)]
#[test]
fn subagent_hook_exports_do_not_reach_parent_terminal() {
    if !child("subagent_hook_exports_do_not_reach_parent_terminal") {
        return;
    }
    run(async {
        use fuigo_tools::computer::types::{OutputLog, TerminalRunRequest};
        let hooks = fuigo_config::fuigo_home().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let config = serde_json::json!({"hooks": {"SessionStart": [{"hooks": [{
            "type": "command",
            "command": r#"echo 'export R362_SCOPE=child' > "$FUIGO_ENV_FILE"
                echo '{"systemMessage":"r362-child-hook-completed"}'"#,
        }]}]}});
        std::fs::write(hooks.join("r362.json"), config.to_string()).unwrap();

        let cwd = tempfile::tempdir().unwrap();
        let (_auth_dir, am) = manager();
        let base_url = fuigo_test_support::refused_loopback_url();
        let parent = spawn_session(
            "r362-parent",
            cwd.path(),
            &base_url,
            BYOK,
            am.clone(),
            Default::default(),
            85.into(),
            None,
        )
        .await;
        let backend = parent._handle.terminal_backend.clone().unwrap();
        assert!(backend.get_shell_cwd().await.is_none());
        backend
            .apply_hook_exports(cwd.path(), "export R362_SCOPE=parent".into())
            .await;
        let mut subagent = spawn_session(
            "r362-child",
            cwd.path(),
            &base_url,
            BYOK,
            am,
            Default::default(),
            85.into(),
            Some(backend.clone()),
        )
        .await;
        assert!(Arc::ptr_eq(
            &backend,
            subagent._handle.terminal_backend.as_ref().unwrap()
        ));

        // Task startup does not send this lifecycle command. Drive it on the normally constructed child.
        subagent
            ._handle
            .cmd_tx
            .send(SessionCommand::DispatchSessionStartHook {
                source: "startup".into(),
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(message) = subagent._persistence_rx.recv().await {
                if let PersistenceMsg::Update(crate::session::storage::SessionUpdate::Fuigo(update)) = message
                    && let FuigoSessionUpdate::HookAnnotation { message } = update.update
                    && message == "r362-child-hook-completed"
                {
                    return;
                }
            }
            panic!("child session closed before its hook completed");
        }).await.expect("child SessionStart hook did not complete");

        let output = backend
            .run(TerminalRunRequest {
                command: r#"printf '%s' "$R362_SCOPE""#.into(),
                working_directory: cwd.path().into(),
                env: Default::default(),
                timeout: std::time::Duration::from_secs(5),
                output_byte_limit: 128,
                output_file: cwd.path().join("terminal-output"),
                output_log: OutputLog::Unavailable,
                notification_handle: fuigo_tools::notification::types::ToolNotificationHandle::noop(
                ),
                tool_call_id: "r362-probe".into(),
                approved_without_grant: false,
                request_cwd: None,
                display_command: None,
                auto_background_on_timeout: false,
                foreground_block_budget: None,
                kind: Default::default(),
                owner_session_id: Some("r362-parent".into()),
                description: None,
            })
            .await
            .unwrap();
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(output.combined_output, "parent");
    });
}

fn embeddings(seen: &[Observed]) -> Vec<&Observed> {
    seen.iter()
        .filter(|o| o.target.ends_with("/embeddings"))
        .collect()
}

/// Wait until the startup reindex has written chunks for `root` (the step right before it embeds).
async fn wait_for_reindexed_chunks(cwd: &std::path::Path, root: &std::path::Path) -> usize {
    let storage = crate::session::memory::MemoryStorage::new_flat(cwd, root);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let n = storage.total_chunk_count();
        if n > 0 || std::time::Instant::now() >= deadline {
            return n;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Collect everything the wire records over `window`, stopping early once `done` holds.
async fn collect(
    wire: &mut SessionWire,
    window: std::time::Duration,
    done: impl Fn(&[Observed]) -> bool,
) -> Vec<Observed> {
    let deadline = std::time::Instant::now() + window;
    let mut seen = Vec::new();
    loop {
        seen.extend(wire.observed().await);
        if done(&seen) || std::time::Instant::now() >= deadline {
            return seen;
        }
    }
}

/// Positive control: a non-session (BYOK-style) key at the same refused loopback destination IS sent by the
/// spawn-time memory reindex to `/embeddings`. Proves the reindex embeds over the wire, so the negative test's
/// "no session token at /embeddings" cannot be the vacuous result of "no embeddings request".
#[test]
fn p42_spawn_memory_reindex_sends_non_session_key_to_embeddings() {
    if !child("p42_spawn_memory_reindex_sends_non_session_key_to_embeddings") {
        return;
    }
    run(async {
        let mut wire = SessionWire::start().await;
        let (_auth_dir, am) = manager();
        let base_url = wire.loopback_url();
        preconditions(&am, &base_url);
        let cwd = tempfile::tempdir().unwrap();
        let root = cwd.path().join("p42-memory");
        let memory = memory_config(&root);
        let _session = spawn_session(
            "p42-memory-embed-byok",
            cwd.path(),
            &base_url,
            BYOK,
            am,
            memory,
            85.into(),
            None,
        )
        .await;
        assert!(
            wait_for_reindexed_chunks(cwd.path(), &root).await > 0,
            "the startup reindex must index MEMORY.md"
        );
        let seen = collect(&mut wire, std::time::Duration::from_secs(15), |seen| {
            embeddings(seen)
                .iter()
                .any(|o| o.authorization.as_deref().is_some_and(|a| a.contains(BYOK)))
        })
        .await;
        let embeds = embeddings(&seen);
        assert!(
            embeds
                .iter()
                .any(|o| o.authorization.as_deref().is_some_and(|a| a.contains(BYOK))),
            "the spawn-time memory reindex must POST /embeddings with the non-session key: {seen:?}"
        );
        assert!(
            !token_arrived(&seen, TOKEN),
            "the session token must not appear anywhere at the loopback destination: {seen:?}"
        );
    });
}

/// The session token held by the `AuthManager`, seeded into the spawn sampler for a destination that may not
/// receive it, never reaches `<base_url>/embeddings` through the spawn-time memory reindex.
#[test]
fn p42_spawn_memory_reindex_withholds_session_token_from_refused_embeddings() {
    if !child("p42_spawn_memory_reindex_withholds_session_token_from_refused_embeddings") {
        return;
    }
    run(async {
        let mut wire = SessionWire::start().await;
        let (_auth_dir, am) = manager();
        let base_url = wire.loopback_url();
        preconditions(&am, &base_url);
        let cwd = tempfile::tempdir().unwrap();
        let root = cwd.path().join("p42-memory");
        let memory = memory_config(&root);
        let _session = spawn_session(
            "p42-memory-embed-session",
            cwd.path(),
            &base_url,
            TOKEN,
            am,
            memory,
            85.into(),
            None,
        )
        .await;
        // The reindex must have run (chunks written); embedding follows immediately, so a leaked token would be on
        // the wire within the window below (the positive control shows the same path delivers a key here).
        assert!(
            wait_for_reindexed_chunks(cwd.path(), &root).await > 0,
            "the startup reindex must index MEMORY.md"
        );
        let seen = collect(&mut wire, std::time::Duration::from_secs(4), |seen| {
            !embeddings(seen).is_empty()
        })
        .await;
        let embeds = embeddings(&seen);
        assert!(
            !embeds.iter().any(|o| o
                .authorization
                .as_deref()
                .is_some_and(|a| a.contains(TOKEN))),
            "the session token reached a refused /embeddings destination via the spawn-time memory reindex: {embeds:?}"
        );
    });
}

/// The open descriptors of this process that point at one of `paths`.
#[cfg(target_os = "linux")]
fn open_fds_to(paths: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let wanted: Vec<std::path::PathBuf> = paths
        .iter()
        .map(|p| dunce::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    std::fs::read_dir("/proc/self/fd")
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| std::fs::read_link(entry.path()).ok())
                .filter(|t| wanted.contains(t))
                .collect()
        })
        .unwrap_or_default()
}

/// F5-B5, box B4 (design F5 §6.1: free means everything is released). On the real spawn path, a session shut down and
/// reaped frees its writer only after every handle of the session is closed: paused at the free (the writer's drop
/// seam), `/proc/self/fd` holds no `events.jsonl`, `turn_owner.lock` or `session_writer.lock` of it. Before B5 the
/// session thread's OS hold and the actor's turn-owner lock closed after the free.
#[cfg(target_os = "linux")]
#[test]
fn f5b5_a_freed_session_writer_leaves_no_session_handle_open() {
    if !child("f5b5_a_freed_session_writer_leaves_no_session_handle_open") {
        return;
    }
    run(async {
        crate::agent::config::Config::install_test_trusted_origins();
        let (_auth_dir, am) = manager();
        let cwd = tempfile::tempdir().unwrap();
        let id = format!("f5b5-free-{}", uuid::Uuid::now_v7());
        let gate = fuigo_session_writer::seams::arm(&format!("drop:{id}"));
        let session = spawn_session(
            &id,
            cwd.path(),
            "http://127.0.0.1:9",
            BYOK,
            am,
            crate::config::MemoryConfig::default(),
            85.into(),
            None,
        )
        .await;
        let dir = crate::session::persistence::session_dir(&SessionInfo {
            id: acp::SessionId::new(id.clone()),
            cwd: cwd.path().to_string_lossy().into_owned(),
        });
        let files: Vec<std::path::PathBuf> =
            ["events.jsonl", "turn_owner.lock", "session_writer.lock"]
                .iter()
                .map(|name| dir.join(name))
                .collect();
        let live = open_fds_to(&files);
        assert!(
            live.len() >= 2,
            "fixture: the live session holds its lock handles open: {live:?}"
        );
        let Spawned {
            _handle: handle,
            _thread: thread,
            ..
        } = session;
        let _ = handle.cmd_tx.send(crate::session::SessionCommand::Shutdown(
            crate::session::ShutdownKind::Graceful,
        ));
        drop(handle);
        let (reached, open) = tokio::task::spawn_blocking(move || {
            let reached = gate.wait_reached(std::time::Duration::from_secs(60));
            let open = open_fds_to(&files);
            gate.open();
            (reached, open)
        })
        .await
        .unwrap();
        assert!(
            reached,
            "the session's writer was never freed after its shutdown"
        );
        assert!(
            open.is_empty(),
            "a handle of the session was still open when its writer was freed: {open:?}"
        );
        drop(thread);
    });
}

fn check_non_interactive_cap(max_tokens: Option<u64>, expected: u8) {
    run(async {
        crate::agent::config::Config::install_test_trusted_origins();
        let (_auth_dir, am) = manager();
        let cwd = tempfile::tempdir().unwrap();
        let _percent = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
        let mut cfg = crate::agent::config::Config::default();
        cfg.session.auto_compact_max_tokens = max_tokens;
        cfg.remote_settings = Some(crate::util::config::RemoteSettings {
            auto_compact_threshold_percent: Some(85),
            ..Default::default()
        });
        let threshold = crate::util::config::resolve_auto_compact_threshold(&cfg, MODEL, None);
        let _window = fuigo_test_support::EnvGuard::set("FUIGO_DEBUG_CONTEXT_WINDOW", "1000000");
        let session = spawn_session(
            "cap-test",
            cwd.path(),
            "http://127.0.0.1:9",
            BYOK,
            am,
            crate::config::MemoryConfig::default(),
            threshold.clone(),
            None,
        )
        .await;
        let tx = &session._handle.cmd_tx;
        for switch in [false, true] {
            if switch {
                let (responds_to, result) = tokio::sync::oneshot::channel();
                tx.send(SessionCommand::SetSessionModel {
                    control: None,
                    sampling_config: fuigo_sampler::SamplerConfig {
                        model: "next".into(),
                        context_window: 1_000_000,
                        ..Default::default()
                    },
                    use_concise: false,
                    is_family_switch: false,
                    apply_prompt_override: false,
                    skip_prompt_rewrite: true,
                    auto_compact_threshold: threshold.clone(),
                    context_window_selection: crate::session::SwitchContextWindow::Preserve,
                    supported_context_windows: vec![],
                    auto: false,
                    origin_auto: None,
                    catalog_key: None,
                    responds_to,
                })
                .unwrap();
                result.await.unwrap().unwrap();
            }
            let (responds_to, info) = tokio::sync::oneshot::channel();
            tx.send(SessionCommand::GetSessionInfo { responds_to })
                .unwrap();
            let context = info.await.unwrap().context;
            assert_eq!(context.total, 1_000_000);
            assert_eq!(context.auto_compact_threshold_percent, expected);
        }
    });
}

#[test]
fn default_cap_skipped_for_non_interactive_session() {
    if child("default_cap_skipped_for_non_interactive_session") {
        check_non_interactive_cap(None, 85);
    }
}

#[test]
fn explicit_max_tokens_applies_to_non_interactive_session() {
    if child("explicit_max_tokens_applies_to_non_interactive_session") {
        check_non_interactive_cap(Some(250_000), 25);
    }
}

/// The tracker handle a spawned session hands out rejects through the session's own writer, so `/rewind` learns of it.
#[test]
fn a_spawned_session_has_the_reject_writer() {
    if !child("a_spawned_session_has_the_reject_writer") {
        return;
    }
    run(async {
        let (_auth_dir, am) = manager();
        let cwd = tempfile::tempdir().unwrap();
        let session = spawn_session(
            "reject-writer",
            cwd.path(),
            "http://127.0.0.1:9",
            BYOK,
            am,
            crate::config::MemoryConfig::default(),
            85.into(),
            None,
        )
        .await;
        let handle = &session._handle;
        assert!(handle.tool_context.hunk_tracker_handle.has_reject_writer());
        assert!(handle.hunk_tracker_handle.has_reject_writer());
    });
}
