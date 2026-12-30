//! ACP (Agent Communication Protocol) connection management.
//!
//! This module spawns the agent process, initializes the protocol, authenticates, and provides the channel for communication.

pub mod leader_bridge;
pub mod meta;
pub mod model_state;
mod relay_refused;
pub mod spawn;
mod subagent_message;
pub mod tracker;
mod version_mismatch;

pub(crate) use relay_refused::{RelayRefusal, relay_refusal};
pub(crate) use version_mismatch::{is_version_mismatch_banner, version_mismatch_banner};

/// Ext methods that carry a session-scoped update and may stamp `isReplay`.
/// TUI dispatch, headless dispatch, and the session-load ACP barrier all share this list.
/// A new method thus cannot be handled in one path and classified `Unrelated` in another.
pub(crate) fn is_session_update_ext_method(method: &str) -> bool {
    matches!(
        method,
        "fuigo/session_notification" | "fuigo/session/update"
    )
}

use fuigo_shell::sampling::error::acp_error_text;
use fuigo_telemetry::process_info::{
    Entrypoint, Interactivity, LeaderMode, ProcessIdentity, set_identity,
};
use fuigo_telemetry::startup;
pub use fuigo_telemetry::startup::{AgentKind, Owner, StartupOutcome, StartupPhase, StartupTimer};

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use crate::client_identity::{HEADLESS_CLIENT_TYPE, PAGER_CLIENT_TYPE, PAGER_CLIENT_VERSION};
use agent_client_protocol as acp;
use fuigo_acp_lib::{AcpAgentTx, AcpClientRx, acp_send};
use fuigo_shell::agent::auth_method::AuthMethodKind;
use fuigo_shell::agent::config::Config as AgentConfig;
use fuigo_shell::sampling::types::ReasoningEffort;

pub use model_state::ModelState;

/// Construct a `METHOD_NOT_FOUND` error for `WaitForTerminalExit`.
///
/// Both the interactive pager and headless mode reject this ACP method (the adapter falls back to polling).
/// Centralised here so the error code and message format stay in sync.
pub(crate) fn wait_for_exit_not_supported(context: &str) -> acp::Error {
    acp::Error::new(
        acp::ErrorCode::MethodNotFound.into(),
        format!("{context} does not handle WaitForTerminalExit"),
    )
}

/// Initial auth mode hint from the agent's auth method metadata.
///
/// Determined at startup from `AuthMethod.meta.external_provider`.
/// Used by the welcome screen to decide whether to show a browser-opening message or a manual token paste input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStartMode {
    /// Mode not yet known (will be resolved after AuthenticateRequest).
    Pending,
    /// External provider (meta.external_provider == true); the browser opens automatically.
    Command,
}

/// Result of connecting to an agent.
pub struct AcpConnection {
    pub(crate) direct_machine_peers: bool,
    pub(crate) machine_owners: Option<tokio::sync::watch::Sender<leader_bridge::MachineOwners>>,
    /// Send requests to the agent.
    pub tx: AcpAgentTx,
    /// Receive notifications from the agent.
    pub rx: AcpClientRx,
    /// Available models and current selection.
    pub models: ModelState,
    /// Whether the agent is a fuigo-shell instance.
    pub is_fuigo_shell: bool,
    /// Auth methods advertised by the agent.
    pub auth_methods: Vec<acp::AuthMethod>,
    /// Cancellation token to stop the agent.
    pub cancel: CancellationToken,
    /// In-process agent worker thread (`connect` only). Join after cancel so session actors can flush SessionEnd hooks.
    /// `None` in leader mode.
    pub agent_thread: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
    /// ACP-advertised slash commands parsed from `InitializeResponse.meta.availableCommands`.
    /// Seeded into every new `AgentSession` so autocomplete has shell builtins and skills immediately, before any `AvailableCommandsUpdate` arrives.
    pub available_commands: Vec<acp::AvailableCommand>,
    // NOTE: Startup announcements from InitializeResponse.meta are not yet supported.
    // Requires the shell to include announcements in initialize metadata
    // When available, add field: startup_announcements: Option<Vec<fuigo_announcements::RemoteAnnouncement>>
    /// Whether interactive login is required (deferred auth for `grok.com`).
    pub needs_login: bool,
    /// Login button label from `AuthMethod.name` (e.g., "grok.com", "Acme Corp").
    pub login_label: Option<String>,
    /// The auth method ID to use for login (copied from the first advertised method).
    pub login_method_id: Option<acp::AuthMethodId>,
    /// Initial auth mode hint (Command vs Pending) from method metadata.
    pub auth_start_mode: AuthStartMode,
    /// Auth response metadata from eager authentication (cached token or API key).
    /// Contains `team_name`, etc. `None` when interactive login is required.
    pub auth_meta: Option<serde_json::Value>,
    /// Leader connection status. `Some` only when connected via leader.
    pub leader_status_rx: Option<tokio::sync::watch::Receiver<leader_bridge::ConnectionStatus>>,
    /// Whether cancel-rewind is enabled (resolved by shell from config layers).
    pub cancel_rewind_enabled: bool,
    /// Whether the session-recap feature is rolled out for this connection.
    /// The shell resolves it (remote settings, config, env; default OFF) and advertises it in `InitializeResponse.meta.sessionRecap`.
    /// The client gates its automatic away-recap poll and the manual `/recap` on this so a disabled feature produces zero `fuigo/recap` traffic.
    /// Defaults to `false` when absent (e.g. an older shell that predates the feature).
    pub session_recap_available: bool,
    /// Shell-side feedback trace-offer eligibility (see `feedbackTraceOffer`).
    pub feedback_trace_offer: bool,
    /// `AuthManager` for pager-side authenticated channels (voice STT and TTS).
    ///
    /// In-process mode shares the agent's instance (single token cache); leader mode builds a dedicated one off the same local `auth.json`.
    /// Either way it resolves a fresh bearer per request via the refresh chain.
    pub auth_manager: std::sync::Arc<fuigo_shell::auth::AuthManager>,
    /// Leader mode: the command-line flags that have no effect there, one note each. Printed to stderr before the TUI
    /// takes the screen, so the TUI shows them too. Empty for an in-process agent, which applies every flag.
    pub leader_flag_notes: Vec<String>,
}

/// CLI flags that affect agent configuration, threaded from PagerArgs.
#[derive(Debug, Clone, Default)]
pub struct ConnectFlags {
    pub subagents: bool,
    /// CLI memory override set by a legacy compatibility flag.
    pub memory_enabled_override: Option<bool>,
    /// Original compatibility flag spelling for leader-mode warnings.
    pub memory_override_flag: Option<&'static str>,
    pub disable_web_search: bool,
    /// Session-scoped `--todo-gate` override. Forces `ReminderPolicy.todo_gate.enabled = true` for this session.
    pub todo_gate: bool,
    /// Session-scoped `--laziness-debug-log <path>` override.
    /// When set, the Layer-3 classifier fires after every turn regardless of the per-model enable gate.
    /// The full outcome is appended to the given JSONL file.
    /// Observation-only (no nudges). Prototype and eval use only; not persisted to config.toml.
    pub laziness_debug_log: Option<std::path::PathBuf>,
    /// Storage mode override.
    pub storage_mode: Option<String>,
    /// Whether this client will draw a status row, advertised as `fuigo/statusLine` so the agent can skip an unpainted payload.
    pub status_line: bool,
    /// This client draws MCP image thumbnails (a full-screen or inline TUI on a Kitty-protocol terminal),
    /// advertised as `fuigo/inlineImagePreviews` so the agent saves a preview only for a client that shows it.
    pub inline_image_previews: bool,
    /// Client identifier for ACP Initialize metadata.
    pub client_identifier: Option<String>,
    /// Hunk tracker mode for ACP Initialize capabilities.
    pub hunk_tracker_mode: Option<String>,
    /// Terminal capability in ACP Initialize.
    pub terminal: bool,
    /// Filesystem read capability in ACP Initialize.
    pub fs_read: bool,
    /// Filesystem write capability in ACP Initialize.
    pub fs_write: bool,
    /// Installer field for config.toml.
    pub installer: Option<String>,
    /// Remote settings from early prefetch (used for memory config resolution).
    pub remote_settings: Option<fuigo_shell::util::config::RemoteSettings>,
    /// Override the entire system prompt.
    pub system_prompt_override: Option<String>,
    /// Extra rules appended to the system prompt (from `--rules`).
    pub rules: Option<String>,
    /// Override reasoning effort for all models.
    pub reasoning_effort_override: Option<ReasoningEffort>,
    /// CLI permission rules from the --allow and --deny flags.
    /// Not supported in leader mode (agent config is set at leader startup).
    pub permission_rules: Vec<fuigo_workspace::permission::types::PermissionRule>,
    /// Whether `--allow`/`--deny` were given at all, including rules that did not parse (and so are not in
    /// `permission_rules`): leader mode applies none of them and must say so.
    pub cli_permission_flags: bool,
    /// Built-in tools to allow, from `--tools`. Not supported in leader mode (agent config is set at leader startup).
    pub cli_tools: Option<Vec<String>>,
    /// Built-in tools to remove, from `--disallowed-tools`. Not supported in leader mode.
    pub cli_disallowed_tools: Option<Vec<String>>,
    /// Seed agent sessions with always-approve (YOLO) permission mode.
    pub default_yolo_mode: bool,
    /// Seed agent sessions with auto (classifier) permission mode.
    /// Ignored when `default_yolo_mode` is true.
    pub default_auto_mode: bool,
}

/// Connect to an agent: spawn, initialize, authenticate.
pub async fn connect(cancel: &CancellationToken, flags: ConnectFlags) -> Result<AcpConnection> {
    startup::enter(StartupPhase::ConfigLoad);
    let (raw_config, campaign_free_config) =
        fuigo_shell::config::load_effective_config_with_campaign_free()
            .map_err(|e| anyhow::anyhow!("Failed to load config: {}", e))?;
    let mut agent_config = AgentConfig::new_from_toml_cfg(&raw_config)
        .map_err(|e| anyhow::anyhow!("Failed to create agent config: {}", e))?;

    agent_config.resolve_runtime_fields(&fuigo_shell::agent::config::RuntimeResolutionContext {
        raw_config: &raw_config,
        remote_settings: flags.remote_settings.as_ref(),
        is_headless: false,
        cli_subagents: Some(flags.subagents),
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: flags.memory_enabled_override,
        disable_web_search: flags.disable_web_search,
        todo_gate: flags.todo_gate,
        laziness_debug_log: flags.laziness_debug_log.as_deref(),
        storage_mode: flags.storage_mode.as_deref(),
        campaign_free_config: Some(&campaign_free_config),
    });

    // Permission mode seeds for every session this agent creates (CLI or config)
    agent_config.default_yolo_mode = flags.default_yolo_mode;
    agent_config.default_auto_mode = flags.default_auto_mode && !flags.default_yolo_mode;

    if let Some(effort) = flags.reasoning_effort_override {
        agent_config.reasoning_effort_override = Some(effort);
    }
    // Agent connect intentionally leaves hub URL unset; provider hub is WorkspaceStartArgs only

    if !flags.permission_rules.is_empty() {
        agent_config.cli_agent_overrides.permission_rules = flags.permission_rules.clone();
    }
    apply_cli_tool_overrides(&mut agent_config, &flags);

    apply_config_writes(&flags);

    // Stamped before the spawn or handshake can fail: a failed connect still reports under this identity
    set_identity(ProcessIdentity {
        entrypoint: Entrypoint::Embedded,
        leader: LeaderMode::Standalone,
        interactivity: Interactivity::Interactive,
    });

    let memory_config = agent_config.memory_config.clone();
    let spawned = spawn::spawn_fuigo_shell(agent_config, cancel, memory_config).await?;
    let auth_manager = spawned.auth_manager.clone();
    let (tx, rx) = (spawned.channel.tx, spawned.channel.rx);

    startup::enter(StartupPhase::AcpInitialize);
    let (
        models,
        is_fuigo_shell,
        auth_methods,
        default_auth_method_id,
        available_commands,
        cancel_rewind_enabled,
        session_recap_available,
        feedback_trace_offer,
    ) = initialize(&tx, &flags).await?;

    let (needs_login, login_label, login_method_id, auth_start_mode) =
        startup_auth_metadata(&auth_methods);

    startup::enter(StartupPhase::EagerAuth);
    let (needs_login, login_label, login_method_id, auth_start_mode, auth_meta) =
        bounded_eager_auth(
            &tx,
            &auth_methods,
            default_auth_method_id.as_ref(),
            needs_login,
            login_label,
            login_method_id,
            auth_start_mode,
        )
        .await?;

    Ok(AcpConnection {
        tx,
        rx,
        models,
        is_fuigo_shell,
        auth_methods,
        cancel: spawned.cancel,
        agent_thread: Some(spawned.thread_handle),
        available_commands,
        needs_login,
        login_label,
        login_method_id,
        auth_start_mode,
        auth_meta,
        leader_status_rx: None,
        direct_machine_peers: spawned.machine_peers,
        machine_owners: None,
        cancel_rewind_enabled,
        session_recap_available,
        feedback_trace_offer,
        auth_manager,
        leader_flag_notes: Vec::new(),
    })
}

/// What the TUI tells a leader about itself when it registers (also on every reconnect).
pub(crate) fn tui_leader_capabilities(
    flags: &ConnectFlags,
    default_model: Option<String>,
) -> fuigo_shell::leader::ClientCapabilities {
    fuigo_shell::leader::ClientCapabilities {
        // Leader agent is pre-running; capabilities carry the mode seeds into session meta
        yolo_mode: flags.default_yolo_mode,
        auto_mode: flags.default_auto_mode && !flags.default_yolo_mode,
        default_model,
        client_version: Some(PAGER_CLIENT_VERSION.to_string()),
        code_nav_enabled: false,
        terminal: flags.terminal,
        fs_read: flags.fs_read,
        fs_write: flags.fs_write,
        status_line: flags.status_line,
        user_message_echo: true,
        inline_image_previews: flags.inline_image_previews,
        // P125: the TUI wants the leader's relay-refusal state on every (re)registration.
        relay_refusal_state: true,
        // P142: the TUI shows the leader process's one-off notices (`fuigo/leader/notice`).
        leader_notices: true,
    }
}

/// Connect to a leader process and return an `AcpConnection`.
///
/// The leader provides the ACP transport via IPC (raw JSON strings over a Unix socket).
/// This function bridges that transport into the same typed `(AcpAgentTx, AcpClientRx)` pair that `connect()` produces.
/// It then runs the standard initialize and authenticate sequence.
/// The leader bridge's machine handoff runs only for the pager with `features.machine_peers` and the machine switch
/// otherwise the bridge never probes the leader.
fn machine_bridge_wanted(client_type: &str, feature_on: bool) -> bool {
    client_type == PAGER_CLIENT_TYPE && feature_on && fuigo_shell::phone::machines_enabled()
}

pub async fn connect_via_leader(
    cancel: &CancellationToken,
    flags: ConnectFlags,
    raw_config: &toml::Value,
) -> Result<AcpConnection> {
    use fuigo_shell::leader::{ClientMode, LeaderReconnector, ReconnectPolicy, connect_or_spawn};

    // These flags are baked into the agent at startup
    // In leader mode the agent is already running, so per-client overrides cannot be applied
    let leader_flag_notes = warn_unsupported_leader_flags(&flags);

    apply_config_writes(&flags);

    startup::enter(StartupPhase::ConfigLoad);
    // The leader path never runs the managed-policy sync in this process.
    startup::set_auth_mode(fuigo_shell::managed_config::classify_auth_mode());
    let mut agent_config = AgentConfig::new_from_toml_cfg(raw_config)
        .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
    // resolve_telemetry_mode reads remote_settings.
    agent_config.remote_settings = flags.remote_settings.clone();

    let client_type = flags
        .client_identifier
        .as_deref()
        .unwrap_or(HEADLESS_CLIENT_TYPE);
    let env_urls = fuigo_shell::leader::LeaderEnvUrls::from(&agent_config.fuigo_com_config);
    let capabilities = tui_leader_capabilities(&flags, agent_config.models.default.clone());

    startup::enter(StartupPhase::LeaderConnect);
    let conn = connect_or_spawn(
        client_type,
        ClientMode::Stdio,
        &env_urls,
        capabilities.clone(),
    )
    .await?;

    let (status_tx, status_rx) = LeaderReconnector::status_channel();
    let reconnector = LeaderReconnector::new(
        client_type,
        ClientMode::Stdio,
        env_urls,
        capabilities,
        status_tx,
    );
    let (machine_owners, owners_rx) = if machine_bridge_wanted(
        client_type,
        agent_config.is_feature_enabled(fuigo_shell::agent::config::Feature::MachinePeers),
    ) {
        let (tx, rx) = tokio::sync::watch::channel(leader_bridge::MachineOwners::new());
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let bridge = leader_bridge::bridge_with_owners(
        conn,
        cancel.clone(),
        Some(reconnector),
        ReconnectPolicy::unbounded(),
        owners_rx,
    )?;
    let (tx, rx) = (bridge.channel.tx, bridge.channel.rx);

    startup::enter(StartupPhase::AcpInitialize);
    let (
        models,
        is_fuigo_shell,
        auth_methods,
        default_auth_method_id,
        available_commands,
        cancel_rewind_enabled,
        session_recap_available,
        feedback_trace_offer,
    ) = initialize(&tx, &flags).await?;

    let (needs_login, login_label, login_method_id, auth_start_mode) =
        startup_auth_metadata(&auth_methods);

    startup::enter(StartupPhase::EagerAuth);
    let (needs_login, login_label, login_method_id, auth_start_mode, auth_meta) =
        bounded_eager_auth(
            &tx,
            &auth_methods,
            default_auth_method_id.as_ref(),
            needs_login,
            login_label,
            login_method_id,
            auth_start_mode,
        )
        .await?;

    // Leader mode runs the agent in a separate process, so there's no shared in-process `AuthManager`
    // Build a dedicated *non-refreshing* one over the same `auth.json`: skip `configure_refresher` so only the agent rotates the token
    // A second refresher would race rotation and could clear credentials on failure
    // This one just reads the valid token, and on expiry adopts the agent's disk-rotated token under the file lock (`try_adopt_disk_token`)
    let auth_manager = std::sync::Arc::new(fuigo_shell::auth::AuthManager::new(
        &fuigo_shell::util::fuigo_home::fuigo_home(),
        agent_config.fuigo_com_config.clone(),
    ));

    // Leader has no in-process agent; init this process's product telemetry client.
    set_identity(ProcessIdentity {
        entrypoint: Entrypoint::Pager,
        leader: LeaderMode::Attached,
        interactivity: Interactivity::Interactive,
    });
    fuigo_shell::agent::init::update_telemetry_config(&agent_config, &auth_manager);

    Ok(AcpConnection {
        tx,
        rx,
        models,
        is_fuigo_shell,
        auth_methods,
        cancel: bridge.cancel,
        agent_thread: None,
        available_commands,
        needs_login,
        login_label,
        login_method_id,
        auth_start_mode,
        auth_meta,
        leader_status_rx: Some(status_rx),
        direct_machine_peers: false,
        machine_owners,
        cancel_rewind_enabled,
        session_recap_available,
        feedback_trace_offer,
        auth_manager,
        leader_flag_notes,
    })
}

/// Warn about flags that only take effect in direct-spawn mode.
///
/// In leader mode the agent is already running; these per-agent settings cannot be changed after the fact.
/// Returns the same notes for the TUI, which takes the screen right after.
fn warn_unsupported_leader_flags(flags: &ConnectFlags) -> Vec<String> {
    // eprintln rather than tracing::warn: this runs before pager TUI tracing is initialised, so tracing output would be silently dropped
    for flag in unsupported_leader_flags(flags) {
        fuigo_tty_utils::cli_eprintln!(
            "warning: {} has no effect in leader mode \
             (agent config is set at leader startup)",
            fuigo_tty_utils::untrusted(flag)
        );
    }
    leader_flag_notes(flags)
}

/// One note per flag the leader ignores, for the TUI. Not `--subagents`: it is on unless `--no-subagents` is given, so
/// it is no choice the user made.
fn leader_flag_notes(flags: &ConnectFlags) -> Vec<String> {
    unsupported_leader_flags(flags)
        .into_iter()
        .filter(|flag| *flag != "--subagents")
        .map(|flag| {
            format!(
                "{flag}: not applied, because Fuigo is running with the leader (its agent config is set when the \
                 leader starts). Start with --no-leader to use it."
            )
        })
        .collect()
}

/// `--tools` and `--disallowed-tools` restrict the built-in tools of every session this agent creates, as they do with `-p`.
fn apply_cli_tool_overrides(agent_config: &mut AgentConfig, flags: &ConnectFlags) {
    if let Some(tools) = &flags.cli_tools {
        agent_config.cli_agent_overrides.tools = Some(tools.clone());
    }
    if let Some(disallowed) = &flags.cli_disallowed_tools {
        agent_config.cli_agent_overrides.disallowed_tools = Some(disallowed.clone());
    }
}

fn unsupported_leader_flags(flags: &ConnectFlags) -> Vec<&'static str> {
    let mut out = Vec::new();
    if let Some(flag) = flags.memory_override_flag {
        out.push(flag);
    }
    if flags.disable_web_search {
        out.push("--disable-web-search");
    }
    if flags.storage_mode.is_some() {
        out.push("--storage-mode");
    }
    if flags.subagents {
        out.push("--subagents");
    }
    if flags.cli_permission_flags || !flags.permission_rules.is_empty() {
        out.push("--allow/--deny permission rules");
    }
    if flags.cli_tools.is_some() {
        out.push("--tools");
    }
    if flags.cli_disallowed_tools.is_some() {
        out.push("--disallowed-tools");
    }
    out
}

/// Write config.toml fields based on CLI flags.
fn apply_config_writes(flags: &ConnectFlags) {
    use fuigo_config::fs_atomic::EditError;
    let config_path =
        fuigo_shell::util::fuigo_home::fuigo_home().join(fuigo_config::USER_CONFIG_FILENAME);
    // The shared read-modify-write (`fuigo_config::fs_atomic::edit_locked`):
    // under the lock every writer of this file takes, temp synced outside it,
    // renamed only over the version read, removed on failure. The mode keeps
    // the owner bits (`0600` for a new file), as before.
    match fuigo_config::fs_atomic::edit_locked(
        &config_path,
        |bytes| fuigo_config::fs_atomic::stage_atomically_from_existing(&config_path, bytes, 0o600),
        |current| {
            Ok::<_, std::convert::Infallible>(connect_flags_edit(flags, &config_path, current))
        },
    ) {
        Ok(()) => {}
        Err(EditError::Lock(e)) => {
            tracing::warn!(error = %e, "failed to lock config.toml; connect flags not persisted")
        }
        Err(EditError::Write(e)) => tracing::warn!(error = %e, "failed to write config.toml"),
        Err(EditError::Edit(never)) => match never {},
    }
}

/// Body of [`apply_config_writes`]: the edit for the config's current bytes.
fn connect_flags_edit(
    flags: &ConnectFlags,
    config_path: &std::path::Path,
    current: fuigo_config::fs_atomic::Current<'_>,
) -> fuigo_config::fs_atomic::Edit<()> {
    use fuigo_config::fs_atomic::Edit;
    // Use toml_edit to preserve existing config structure
    // Only a missing file is an empty config. Treating a hard read error
    // (EACCES, EIO) as empty would let the atomic write below replace a file
    // this process could not read, erasing every setting in it -- and the write
    // being atomic now makes that erasure clean rather than partial.
    let read: Result<String, String> = match current {
        Ok(bytes) => std::str::from_utf8(bytes.unwrap_or_default())
            .map(str::to_owned)
            .map_err(|_| "stream did not contain valid UTF-8".to_owned()),
        Err(e) => Err(e.to_string()),
    };
    let content = match read {
        Ok(content) => content,
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %config_path.display(),
                "refusing to persist connect flags: config.toml could not be read"
            );
            return Edit::Keep(());
        }
    };
    // An unparseable file is refused rather than defaulted: `unwrap_or_default`
    // here silently replaced the user's whole config with just the keys written
    // below, destroying every other table in it.
    let mut doc = match content.parse::<toml_edit::DocumentMut>() {
        Ok(doc) => doc,
        Err(e) if content.trim().is_empty() => {
            let _ = e;
            toml_edit::DocumentMut::new()
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %config_path.display(),
                "refusing to persist connect flags: config.toml is non-empty and unparseable"
            );
            return Edit::Keep(());
        }
    };

    let mut changed = false;

    if let Some(ref installer) = flags.installer {
        let cli = doc
            .entry("cli")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
        if let Some(tbl) = cli.as_table_mut() {
            tbl["installer"] = toml_edit::value(installer.as_str());
            changed = true;
        }
    }

    if changed {
        // Replaced atomically, never truncated, so a crash mid-write cannot
        // leave a half-written config behind.
        Edit::Replace {
            contents: doc.to_string().into_bytes(),
            value: (),
        }
    } else {
        Edit::Keep(())
    }
}

/// Build the per-session `_meta` for `InitializeRequest` (TUI and leader).
fn build_initialize_meta(flags: &ConnectFlags) -> serde_json::Value {
    let client_type = flags
        .client_identifier
        .as_deref()
        .unwrap_or(PAGER_CLIENT_TYPE);
    let mut meta = serde_json::json!({
        "clientType": client_type,
        "clientVersion": PAGER_CLIENT_VERSION,
    });
    meta[fuigo_shell::session::POST_TURN_DISPLAY_CAPABILITY] = true.into();
    meta[fuigo_shell::session::user_echo::SUMMARY_VIEWS] = true.into();
    if let Some(spo) = &flags.system_prompt_override {
        meta["systemPromptOverride"] = serde_json::Value::String(spo.clone());
    }
    if let Some(rules) = &flags.rules {
        meta["rules"] = serde_json::Value::String(rules.clone());
    }
    meta
}

/// Build `client_capabilities.meta`.
/// The hunk-tracker mode is canonicalized at this connect read so the agent runs exactly what the settings modal displays.
fn client_capabilities_meta(flags: &ConnectFlags) -> serde_json::Value {
    let hunk_mode =
        crate::settings::canonical_hunk_tracker_mode(flags.hunk_tracker_mode.as_deref());
    let mut meta = serde_json::json!({
        "fuigo/incrementalBashOutput": true,
        "fuigo/hunkTracker": { "mode": hunk_mode },
        "fuigo/bashOutputNoColor": true,
        "fuigo/gitHeadChanged": true,
    });
    meta[fuigo_status_line::STATUS_LINE_CAPABILITY] = flags.status_line.into();
    meta[fuigo_shell::session::USER_MESSAGE_ECHO_CAPABILITY] = true.into();
    meta[fuigo_shell::session::notifications::INLINE_IMAGE_PREVIEWS_CAPABILITY] =
        flags.inline_image_previews.into();
    meta[crate::app::folder_trust_reload::CAPABILITY] =
        crate::app::folder_trust_reload::capability_value();
    meta
}

/// Parse `defaultAuthMethodId` from `InitializeResponse.meta`.
///
/// The agent is the source of truth for preferred-method selection (including `[auth] preferred_method`).
/// Clients must not re-derive api_key vs session.
pub fn parse_default_auth_method_id(meta: Option<&acp::Meta>) -> Option<acp::AuthMethodId> {
    meta.and_then(|m| m.get("defaultAuthMethodId"))
        .and_then(|v| v.as_str())
        .map(|s| acp::AuthMethodId::new(s.to_owned()))
}

/// Send InitializeRequest and parse the response.
async fn initialize(
    tx: &AcpAgentTx,
    flags: &ConnectFlags,
) -> Result<(
    ModelState,
    bool,
    Vec<acp::AuthMethod>,
    Option<acp::AuthMethodId>,
    Vec<acp::AvailableCommand>,
    bool,
    bool,
    bool,
)> {
    let req = acp::InitializeRequest::new(acp::ProtocolVersion::V1)
        .client_capabilities(
            acp::ClientCapabilities::new()
                .fs(acp::FileSystemCapabilities::new()
                    .read_text_file(flags.fs_read)
                    .write_text_file(flags.fs_write))
                .terminal(flags.terminal)
                .meta(client_capabilities_meta(flags).as_object().cloned()),
        )
        .meta(build_initialize_meta(flags).as_object().cloned());

    let resp: acp::InitializeResponse = {
        let _timer = fuigo_telemetry::instrumentation::timer("acp_init.initialize_roundtrip");
        acp_send(req, tx)
            .await
            .map_err(|e| anyhow::anyhow!(acp_error_text(&e)))?
    };

    let is_fuigo_shell = resp
        .meta
        .as_ref()
        .and_then(|m| m.get("fuigoShell"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let models: ModelState = resp
        .meta
        .as_ref()
        .and_then(|m| m.get("modelState"))
        .and_then(|v| serde_json::from_value::<acp::SessionModelState>(v.clone()).ok())
        .into();

    // The available commands (shell builtins and skills) seed the slash command registry so autocomplete works immediately
    let available_commands = parse_available_commands(resp.meta.as_ref());

    let cancel_rewind_enabled = resp
        .meta
        .as_ref()
        .and_then(|m| m.get("cancelRewind"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let session_recap_available = parse_session_recap_available(resp.meta.as_ref());
    let feedback_trace_offer = parse_feedback_trace_offer(resp.meta.as_ref());
    let default_auth_method_id = parse_default_auth_method_id(resp.meta.as_ref());

    Ok((
        models,
        is_fuigo_shell,
        resp.auth_methods,
        default_auth_method_id,
        available_commands,
        cancel_rewind_enabled,
        session_recap_available,
        feedback_trace_offer,
    ))
}

/// Parse `availableCommands` from an `InitializeResponse.meta` value.
///
/// Extracted as a standalone function for testability (the full `initialize()` function requires an ACP connection).
pub fn parse_available_commands(meta: Option<&acp::Meta>) -> Vec<acp::AvailableCommand> {
    meta.and_then(|m| m.get("availableCommands"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// Parse `sessionRecap` from `InitializeResponse.meta` (shell rollout gate).
///
/// Default `false` when missing or non-bool so older agents and dark-launch defaults produce zero automatic recap traffic.
pub fn parse_session_recap_available(meta: Option<&acp::Meta>) -> bool {
    meta.and_then(|m| m.get("sessionRecap"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn parse_feedback_trace_offer(meta: Option<&acp::Meta>) -> bool {
    meta.and_then(|m| m.get("feedbackTraceOffer"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Determine whether interactive login is needed based on the advertised auth methods.
///
/// Matches TUI startup behavior: if the first method is `grok.com`, defer auth and show the login-aware welcome flow.
/// Otherwise, authenticate eagerly.
///
/// Returns `(needs_login, login_label, login_method_id, auth_start_mode)`.
pub fn startup_auth_metadata(
    auth_methods: &[acp::AuthMethod],
) -> (
    bool,
    Option<String>,
    Option<acp::AuthMethodId>,
    AuthStartMode,
) {
    let first_method = auth_methods.first();
    let needs_login = first_method
        .map(|m| AuthMethodKind::from_id(m.id()).needs_interactive_login())
        .unwrap_or(false);

    if !needs_login {
        return (false, None, None, AuthStartMode::Pending);
    }

    let method = first_method.unwrap(); // safe: needs_login == true implies first_method.is_some()
    let login_label = Some(method.name().to_string());
    let login_method_id = Some(method.id().clone());

    let is_provider = method
        .meta()
        .as_ref()
        .and_then(|v| v.get("external_provider"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let auth_start_mode = if is_provider {
        AuthStartMode::Command
    } else {
        AuthStartMode::Pending
    };

    (needs_login, login_label, login_method_id, auth_start_mode)
}

/// Find an interactive login method from the auth methods list.
///
/// Used when eager auth (cached_token or API key) fails and we need to fall back to the welcome screen with a working login button.
/// Scans the list for a `grok.com` or `oidc` method; these are the ones that can trigger a browser-based re-auth flow.
pub fn find_interactive_login_method(
    auth_methods: &[acp::AuthMethod],
) -> (Option<String>, Option<acp::AuthMethodId>, AuthStartMode) {
    let interactive = auth_methods
        .iter()
        .find(|m| AuthMethodKind::from_id(m.id()).needs_interactive_login());

    match interactive {
        Some(method) => {
            let is_provider = method
                .meta()
                .as_ref()
                .and_then(|v| v.get("external_provider"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mode = if is_provider {
                AuthStartMode::Command
            } else {
                AuthStartMode::Pending
            };
            (
                Some(method.name().to_string()),
                Some(method.id().clone()),
                mode,
            )
        }
        None => (None, None, AuthStartMode::Pending),
    }
}

type EagerAuth = (
    bool,
    Option<String>,
    Option<acp::AuthMethodId>,
    AuthStartMode,
    Option<serde_json::Value>,
);

/// Launch runs surface authentication failures. Flagless runs retain the interactive fallback.
/// When possible, the connection succeeds so the flagless pager can present its login screen.
/// When `fuigo.api_key` was advertised, non-interactive credentials were available: do not promote to interactive auto-Login.
/// The shell owns unpinned fallthrough, and a failed api_key must not open a browser.
/// Otherwise hand the interactive method for the login screen.
///
/// Empty `auth_methods` (e.g. `preferred_method=api_key` with no key) is fail-closed: needs_login without an interactive method.
///
/// Returns `(needs_login, login_label, login_method_id, auth_start_mode, auth_meta)`.
async fn eager_auth_or_login_fallback(
    tx: &AcpAgentTx,
    auth_methods: &[acp::AuthMethod],
    default_auth_method_id: Option<&acp::AuthMethodId>,
    needs_login: bool,
    login_label: Option<String>,
    login_method_id: Option<acp::AuthMethodId>,
    auth_start_mode: AuthStartMode,
) -> Result<EagerAuth> {
    if fuigo_shell::auth::is_launch_run() {
        let meta = authenticate(tx, auth_methods, default_auth_method_id).await?;
        return Ok((false, None, None, AuthStartMode::Pending, meta));
    }
    if auth_methods.is_empty() {
        // preferred_method pin unavailable: fail closed, no invented method
        return Ok((true, None, None, AuthStartMode::Pending, None));
    }
    if needs_login {
        return Ok((
            needs_login,
            login_label,
            login_method_id,
            auth_start_mode,
            None,
        ));
    }
    Ok(
        match authenticate(tx, auth_methods, default_auth_method_id).await {
            Ok(meta) => (
                needs_login,
                login_label,
                login_method_id,
                auth_start_mode,
                meta,
            ),
            Err(_) => {
                // Non-interactive credentials were advertised; shell fallthrough already preferred them, so do not auto-open browser login
                let has_api_key = auth_methods
                    .iter()
                    .any(|m| AuthMethodKind::from_id(m.id()) == AuthMethodKind::FuigoApiKey);
                if has_api_key {
                    return Ok((false, login_label, login_method_id, auth_start_mode, None));
                }
                let (label, method_id, mode) = find_interactive_login_method(auth_methods);
                (true, label, method_id, mode, None)
            }
        },
    )
}

/// [`eager_auth_or_login_fallback`] bounded by `STARTUP_AUTH_REFRESH_TIMEOUT`, so a hung agent cannot gate the first draw.
/// On timeout the inputs pass through unchanged and the agent finishes authentication in the background.
async fn bounded_eager_auth(
    tx: &AcpAgentTx,
    auth_methods: &[acp::AuthMethod],
    default_auth_method_id: Option<&acp::AuthMethodId>,
    needs_login: bool,
    login_label: Option<String>,
    login_method_id: Option<acp::AuthMethodId>,
    auth_start_mode: AuthStartMode,
) -> Result<EagerAuth> {
    match tokio::time::timeout(
        fuigo_shell::http::STARTUP_AUTH_REFRESH_TIMEOUT,
        eager_auth_or_login_fallback(
            tx,
            auth_methods,
            default_auth_method_id,
            needs_login,
            login_label.clone(),
            login_method_id.clone(),
            auth_start_mode,
        ),
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(timeout) if fuigo_shell::auth::is_launch_run() => Err(timeout.into()),
        Err(_) => Ok((
            needs_login,
            login_label,
            login_method_id,
            auth_start_mode,
            None,
        )),
    }
}

/// Authenticate with the agent using the agent's chosen default method.
///
/// Prefer `defaultAuthMethodId` from initialize meta when present and listed.
/// Do not re-derive api_key vs session ordering client-side (that has regressed OIDC refresh before).
/// Legacy fallback: `cached_token` then first method.
///
/// Returns the response `meta` (contains `team_name`, etc.) so callers can propagate it to the UI.
async fn authenticate(
    tx: &AcpAgentTx,
    auth_methods: &[acp::AuthMethod],
    default_auth_method_id: Option<&acp::AuthMethodId>,
) -> Result<Option<serde_json::Value>> {
    let method_id = select_eager_auth_method(auth_methods, default_auth_method_id)
        .ok_or_else(|| anyhow::anyhow!("No auth methods available"))?;
    crate::unified_log::info(
        "pager eager auth method selected",
        None,
        Some(serde_json::json!({
            "method_id": method_id.0.as_ref(),
            "from_default_auth_method_id": default_auth_method_id
                .is_some_and(|d| d.0.as_ref() == method_id.0.as_ref()),
            "methods_count": auth_methods.len(),
            "first_method": auth_methods.first().map(|m| m.id().0.as_ref()),
        })),
    );

    let resp: acp::AuthenticateResponse = acp_send(acp::AuthenticateRequest::new(method_id), tx)
        .await
        .map_err(|e| anyhow::anyhow!(acp_error_text(&e)))?;
    Ok(resp.meta.map(serde_json::Value::Object))
}

/// Pick the method id for eager authenticate.
///
/// 1. Agent's `defaultAuthMethodId` when present in the advertised list
/// 2. Legacy: `cached_token` if advertised, else first method
pub fn select_eager_auth_method(
    auth_methods: &[acp::AuthMethod],
    default_auth_method_id: Option<&acp::AuthMethodId>,
) -> Option<acp::AuthMethodId> {
    if let Some(default_id) = default_auth_method_id
        && auth_methods.iter().any(|m| m.id() == default_id)
    {
        return Some(default_id.clone());
    }
    let cached_token_method = auth_methods
        .iter()
        .find(|m| AuthMethodKind::from_id(m.id()) == AuthMethodKind::CachedToken);
    cached_token_method
        .or_else(|| auth_methods.first())
        .map(|m| m.id().clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_session_update_ext_method_covers_both_carriers() {
        assert!(is_session_update_ext_method("fuigo/session_notification"));
        assert!(is_session_update_ext_method("fuigo/session/update"));
        assert!(!is_session_update_ext_method("fuigo/task_completed"));
        assert!(!is_session_update_ext_method("session/update"));
    }

    #[test]
    fn parse_available_commands_from_meta() {
        let meta = serde_json::json!({
            "availableCommands": [
                {
                    "name": "compact",
                    "description": "Compact conversation history",
                    "input": { "hint": "<focus>" }
                },
                {
                    "name": "flush",
                    "description": "Flush memory"
                }
            ]
        });
        let cmds = parse_available_commands(meta.as_object());
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].name, "compact");
        assert_eq!(cmds[0].description, "Compact conversation history");
        assert!(cmds[0].input.is_some());
        assert_eq!(cmds[1].name, "flush");
        assert!(cmds[1].input.is_none());
    }

    #[test]
    fn parse_available_commands_missing_key_returns_empty() {
        let meta = serde_json::json!({ "fuigoShell": true });
        let cmds = parse_available_commands(meta.as_object());
        assert!(cmds.is_empty());
    }

    #[test]
    fn parse_available_commands_none_meta_returns_empty() {
        let cmds = parse_available_commands(None);
        assert!(cmds.is_empty());
    }

    #[test]
    fn parse_available_commands_invalid_json_returns_empty() {
        let meta = serde_json::json!({
            "availableCommands": "not-an-array"
        });
        let cmds = parse_available_commands(meta.as_object());
        assert!(cmds.is_empty());
    }

    #[test]
    fn parse_session_recap_available_true() {
        let meta = serde_json::json!({ "sessionRecap": true });
        assert!(parse_session_recap_available(meta.as_object()));
    }

    #[test]
    fn parse_session_recap_available_false_explicit() {
        let meta = serde_json::json!({ "sessionRecap": false });
        assert!(!parse_session_recap_available(meta.as_object()));
    }

    #[test]
    fn parse_session_recap_available_defaults_off_when_missing() {
        let meta = serde_json::json!({ "fuigoShell": true, "cancelRewind": true });
        assert!(!parse_session_recap_available(meta.as_object()));
        assert!(!parse_session_recap_available(None));
    }

    #[test]
    fn parse_session_recap_available_non_bool_defaults_off() {
        let meta = serde_json::json!({ "sessionRecap": "yes" });
        assert!(!parse_session_recap_available(meta.as_object()));
    }

    // ── startup_auth_metadata ──────────────────────────────────────

    fn make_auth_method(id: &str, name: &str, meta: Option<serde_json::Value>) -> acp::AuthMethod {
        let mut agent = acp::AuthMethodAgent::new(acp::AuthMethodId::new(id), name.to_string());
        if let Some(m) = meta.and_then(|v| v.as_object().cloned()) {
            agent = agent.meta(m);
        }
        acp::AuthMethod::Agent(agent)
    }

    #[test]
    fn startup_auth_empty_methods_no_login() {
        let (needs, label, method_id, mode) = startup_auth_metadata(&[]);
        assert!(!needs);
        assert!(label.is_none());
        assert!(method_id.is_none());
        assert_eq!(mode, AuthStartMode::Pending);
    }

    #[test]
    fn startup_auth_fuigo_com_no_provider_needs_login_pending() {
        let methods = vec![make_auth_method("grok.com", "grok.com", None)];
        let (needs, label, method_id, mode) = startup_auth_metadata(&methods);
        assert!(needs);
        assert_eq!(label.as_deref(), Some("grok.com"));
        assert_eq!(method_id.as_ref().unwrap().0.as_ref(), "grok.com");
        assert_eq!(mode, AuthStartMode::Pending);
    }

    #[test]
    fn startup_auth_fuigo_com_with_external_provider_command() {
        let meta = serde_json::json!({ "external_provider": true });
        let methods = vec![make_auth_method("grok.com", "Acme Corp", Some(meta))];
        let (needs, label, method_id, mode) = startup_auth_metadata(&methods);
        assert!(needs);
        assert_eq!(label.as_deref(), Some("Acme Corp"));
        assert_eq!(method_id.as_ref().unwrap().0.as_ref(), "grok.com");
        assert_eq!(mode, AuthStartMode::Command);
    }

    #[test]
    fn startup_auth_non_fuigo_com_no_login() {
        let methods = vec![make_auth_method("api-key", "API Key", None)];
        let (needs, label, method_id, mode) = startup_auth_metadata(&methods);
        assert!(!needs);
        assert!(label.is_none());
        assert!(method_id.is_none());
        assert_eq!(mode, AuthStartMode::Pending);
    }

    /// CROSS-CRATE REGRESSION GUARD:
    ///
    /// Enterprise/BYOK configs (e.g. an enterprise `~/.fuigo/config.toml` with a
    /// `[model.*]` table containing `env_key = "ANTHROPIC_AUTH_TOKEN"`) MUST
    /// NOT send the user to the login screen at startup.
    ///
    /// This test exercises the SHELL-PAGER JOIN, not just the pager half.
    /// It calls the shell-side `build_auth_methods()` with the exact inputs `MvpAgent::initialize()` would compute for an enterprise user.
    /// The result then feeds into the pager's `startup_auth_metadata()`.
    /// If a change re-orders `build_auth_methods()` to put `fuigo.api_key` anywhere other than first (the shape of a past regression), this test fails.
    /// It fails because `startup_auth_metadata()` returns `needs_login = true`.
    ///
    /// Counterpart tests in `agent::auth_method::tests` pin the same invariant from the shell side:
    /// `enterprise_byok_first_method_is_fuigo_api_key` and `enterprise_byok_config_does_not_require_login`.
    /// This test pins the cross-crate contract that the pager actually consumes the shell's output as expected.
    #[test]
    fn shell_built_auth_methods_for_byok_user_skip_login_screen() {
        use fuigo_shell::agent::auth_method::{AuthMethodsBuildInputs, build_auth_methods};

        let built = build_auth_methods(AuthMethodsBuildInputs {
            // Enterprise-style: model has `env_key` set and the env var resolves, so the shell-side predicate returns true
            has_external_api_key: true,
            // Realistic enterprise user: no cached session token, default `grok.com` login (no enterprise OIDC)
            has_cached_token: false,
            has_enterprise_oidc: false,
            enterprise_oidc_issuer: None,
            login_label: None,
            has_auth_provider_command: false,
            preferred_method: None,
        });

        let (needs, label, method_id, mode) = startup_auth_metadata(&built.methods);
        assert!(
            !needs,
            "shell built auth_methods for a BYOK user, but the pager still \
             reports needs_login = true. Either the shell stopped putting \
             fuigo.api_key first or the pager stopped treating fuigo.api_key as \
             a no-login method.",
        );
        assert!(label.is_none());
        assert!(method_id.is_none());
        assert_eq!(mode, AuthStartMode::Pending);
    }

    /// Inverse direction: when `fuigo.api_key` is NOT in the list, the pager MUST show the login screen.
    /// We assert this with `fuigo.api_key` present LATER in the list (the shape of a past regression) and confirm the pager still requires login.
    /// The pager only inspects `auth_methods.first()`.
    /// This locks the failure mode of the regression.
    /// If a refactor makes the pager scan past `.first()`, this test diverges from `startup_auth_fuigo_com_no_provider_needs_login_pending` above.
    /// It then either passes or fails on a meaningful new code path.
    #[test]
    fn startup_auth_fuigo_api_key_not_first_still_requires_login() {
        use fuigo_shell::agent::auth_method::{FUIGO_API_KEY_METHOD_ID, FUIGO_COM_METHOD_ID};

        let methods = vec![
            make_auth_method(FUIGO_COM_METHOD_ID, "Fuigo", None),
            make_auth_method(FUIGO_API_KEY_METHOD_ID, "fuigo.api_key", None),
        ];
        let (needs, _, _, _) = startup_auth_metadata(&methods);
        assert!(
            needs,
            "with grok.com first, the pager must require login -- pinning \
             the BAD-ordering failure mode (fuigo.api_key not first)",
        );
    }

    #[test]
    fn startup_auth_method_id_is_copied_not_synthesized() {
        let methods = vec![make_auth_method("grok.com", "My Login", None)];
        let (_, _, method_id, _) = startup_auth_metadata(&methods);
        assert_eq!(&method_id.unwrap(), methods[0].id());
    }

    #[test]
    fn startup_auth_external_provider_false_is_pending() {
        let meta = serde_json::json!({ "external_provider": false });
        let methods = vec![make_auth_method("grok.com", "grok.com", Some(meta))];
        let (_, _, _, mode) = startup_auth_metadata(&methods);
        assert_eq!(mode, AuthStartMode::Pending);
    }

    // ── unsupported_leader_flags ──────────────────────────────────

    #[test]
    fn unsupported_leader_flags_empty_when_none_set() {
        let flags = ConnectFlags::default();
        assert!(unsupported_leader_flags(&flags).is_empty());
    }

    #[test]
    fn unsupported_leader_flags_detects_all() {
        let flags = ConnectFlags {
            memory_enabled_override: Some(true),
            memory_override_flag: Some("--experimental-memory"),
            disable_web_search: true,
            storage_mode: Some("writeback".into()),
            subagents: true,
            ..Default::default()
        };
        let detected = unsupported_leader_flags(&flags);
        assert_eq!(detected.len(), 4);
        assert!(detected.contains(&"--experimental-memory"));
        assert!(detected.contains(&"--disable-web-search"));
        assert!(detected.contains(&"--storage-mode"));
        assert!(detected.contains(&"--subagents"));
    }

    /// `--allow`/`--deny` that the leader ignores are named for the TUI, also when none of the rules parsed.
    #[test]
    fn leader_flag_notes_name_cli_rules_even_when_none_parsed() {
        let flags = ConnectFlags {
            cli_permission_flags: true,
            ..Default::default()
        };
        assert_eq!(
            leader_flag_notes(&flags),
            vec![
                "--allow/--deny permission rules: not applied, because Fuigo is running with the leader (its agent \
                 config is set when the leader starts). Start with --no-leader to use it."
                    .to_string()
            ]
        );
        assert!(leader_flag_notes(&ConnectFlags::default()).is_empty());
        // As `run()` builds them without flags: subagents on by default.
        let defaults = ConnectFlags {
            subagents: true,
            ..Default::default()
        };
        assert!(leader_flag_notes(&defaults).is_empty());
    }

    #[test]
    fn unsupported_leader_flags_preserves_no_memory_spelling() {
        let flags = ConnectFlags {
            memory_enabled_override: Some(false),
            memory_override_flag: Some("--no-memory"),
            ..Default::default()
        };
        assert_eq!(unsupported_leader_flags(&flags), vec!["--no-memory"]);
    }

    #[test]
    fn cli_tool_flags_reach_the_agent_config() {
        let mut cfg =
            AgentConfig::new_from_toml_cfg(&toml::Value::Table(Default::default())).unwrap();
        assert!(
            cfg.cli_agent_overrides.tools.is_none()
                && cfg.cli_agent_overrides.disallowed_tools.is_none()
        );
        let flags = ConnectFlags {
            cli_tools: Some(vec!["read_file".into(), "grep".into()]),
            cli_disallowed_tools: Some(vec!["run_terminal_command".into()]),
            ..Default::default()
        };
        apply_cli_tool_overrides(&mut cfg, &flags);
        assert_eq!(
            cfg.cli_agent_overrides.tools,
            Some(vec!["read_file".to_string(), "grep".to_string()])
        );
        assert_eq!(
            cfg.cli_agent_overrides.disallowed_tools,
            Some(vec!["run_terminal_command".to_string()])
        );
    }

    #[test]
    fn tool_flags_are_not_supported_by_a_shared_leader() {
        let flags = ConnectFlags {
            cli_tools: Some(vec!["grep".into()]),
            cli_disallowed_tools: Some(vec!["run_terminal_command".into()]),
            ..Default::default()
        };
        let detected = unsupported_leader_flags(&flags);
        assert!(
            detected.contains(&"--tools") && detected.contains(&"--disallowed-tools"),
            "{detected:?}"
        );
    }

    #[test]
    fn unsupported_leader_flags_ignores_supported() {
        let flags = ConnectFlags {
            terminal: true,
            fs_read: true,
            fs_write: true,
            ..Default::default()
        };
        assert!(unsupported_leader_flags(&flags).is_empty());
    }

    #[test]
    fn build_initialize_meta_includes_rules_when_set() {
        let flags = ConnectFlags {
            rules: Some("Always reply in French.".into()),
            ..Default::default()
        };
        let meta = build_initialize_meta(&flags);
        assert_eq!(meta["rules"], "Always reply in French.");
    }

    /// Older agents understand only the display declaration.
    #[test]
    fn build_initialize_meta_declares_the_post_turn_display() {
        let meta = build_initialize_meta(&ConnectFlags::default());
        assert_eq!(meta["fuigo/postTurnDisplay"], serde_json::json!(true));
        assert_eq!(meta["fuigo/summaryViews"], serde_json::json!(true));
    }

    #[test]
    fn build_initialize_meta_omits_rules_when_unset() {
        let flags = ConnectFlags::default();
        let meta = build_initialize_meta(&flags);
        assert!(
            meta.get("rules").is_none(),
            "rules key must be absent when --rules is not set; meta={meta:?}"
        );
    }

    #[test]
    fn build_initialize_meta_carries_system_prompt_override() {
        let flags = ConnectFlags {
            system_prompt_override: Some("YOU ARE A PIRATE.".into()),
            ..Default::default()
        };
        let meta = build_initialize_meta(&flags);
        assert_eq!(meta["systemPromptOverride"], "YOU ARE A PIRATE.");
    }

    #[test]
    fn build_initialize_meta_uses_custom_client_identifier_when_set() {
        let flags = ConnectFlags {
            client_identifier: Some("zed".into()),
            ..Default::default()
        };
        let meta = build_initialize_meta(&flags);
        assert_eq!(meta["clientType"], "zed");
    }

    #[test]
    fn client_capabilities_meta_defaults_absent_or_blank_mode_to_off() {
        // Nothing set and a set-but-blank value both advertise the `off` default (never `""`, which maps to AllDirty)
        let absent = client_capabilities_meta(&ConnectFlags::default());
        assert_eq!(absent["fuigo/hunkTracker"]["mode"], "off");
        let blank = client_capabilities_meta(&ConnectFlags {
            hunk_tracker_mode: Some("   ".into()),
            ..Default::default()
        });
        assert_eq!(blank["fuigo/hunkTracker"]["mode"], "off");
    }

    #[test]
    fn client_capabilities_meta_advertises_folder_trust_reload() {
        let meta = client_capabilities_meta(&ConnectFlags::default());
        assert_eq!(meta["fuigo/folderTrust"]["reload"], serde_json::json!(true));
    }

    /// Only a client that draws MCP thumbnails asks for them, on a direct connect and through a leader.
    #[test]
    fn client_capabilities_meta_advertises_inline_image_previews_only_when_drawn() {
        let key = fuigo_shell::session::notifications::INLINE_IMAGE_PREVIEWS_CAPABILITY;
        for drawn in [false, true] {
            let flags = ConnectFlags {
                inline_image_previews: drawn,
                ..Default::default()
            };
            assert_eq!(client_capabilities_meta(&flags)[key], drawn);
            assert_eq!(
                tui_leader_capabilities(&flags, None).inline_image_previews,
                drawn
            );
        }
    }

    #[test]
    fn client_capabilities_meta_always_requests_user_message_echo() {
        let meta = client_capabilities_meta(&ConnectFlags::default());
        assert_eq!(
            meta.get(fuigo_shell::session::USER_MESSAGE_ECHO_CAPABILITY)
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }
    /// The agent gates the whole payload on this key, so a misspelling on either side switches the feature off with nothing to show for it.
    #[test]
    fn client_capabilities_meta_advertises_the_status_line_the_config_asked_for() {
        let key = fuigo_status_line::STATUS_LINE_CAPABILITY;
        for wants_a_row in [true, false] {
            let meta = client_capabilities_meta(&ConnectFlags {
                status_line: wants_a_row,
                ..Default::default()
            });
            assert_eq!(meta[key], wants_a_row, "status_line={wants_a_row}");
        }
    }

    #[test]
    fn client_capabilities_meta_canonicalizes_off_and_mixed_case() {
        // Mixed-case and alias values are canonicalized so the agent runtime matches the modal display
        for raw in ["off", "OFF", "Disabled"] {
            let meta = client_capabilities_meta(&ConnectFlags {
                hunk_tracker_mode: Some(raw.into()),
                ..Default::default()
            });
            assert_eq!(meta["fuigo/hunkTracker"]["mode"], "off", "raw={raw}");
        }
    }

    #[tokio::test]
    async fn k1_eager_failure_uses_main_picker_only_without_launch() {
        let Some(_) = fuigo_test_support::env::fresh_process_home(
            "acp::tests::k1_eager_failure_uses_main_picker_only_without_launch",
        ) else {
            return;
        };
        use fuigo_acp_lib::AcpAgentMessage;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let methods = [
            acp::AuthMethod::Agent(acp::AuthMethodAgent::new(
                acp::AuthMethodId::new("cached_token"),
                "Cached session",
            )),
            acp::AuthMethod::Agent(acp::AuthMethodAgent::new(
                acp::AuthMethodId::new("oidc"),
                "Enterprise SSO",
            )),
        ];
        let serve = async {
            for _ in 0..2 {
                let Some(AcpAgentMessage::Authenticate(args)) = rx.recv().await else {
                    panic!("expected authenticate");
                };
                assert!(args.method_id.0.as_ref() == "cached_token");
                args.response_tx
                    .send(Err(acp::Error::internal_error()))
                    .unwrap();
            }
        };
        let attempt = || {
            bounded_eager_auth(
                &tx,
                &methods,
                Some(methods[0].id()),
                false,
                None,
                None,
                AuthStartMode::Pending,
            )
        };
        tokio::join!(serve, async {
            let (needs_login, label, _, _, _) = attempt().await.unwrap();
            assert!(needs_login && label.as_deref() == Some("Enterprise SSO"));
            let token = uuid::Uuid::new_v4().to_string();
            fuigo_shell::auth::set_launch_credential(
                fuigo_shell::auth::LaunchCredential::from_launch_values(None, Some(token)).unwrap(),
            )
            .unwrap();
            assert!(
                attempt().await.is_err(),
                "launch failure opened interactive login"
            );
        });
    }
}
