//! Standalone workspace ToolServer for remote sandboxes.
//!
//! Reads OIDC credentials from `~/.fuigo/auth.json`, connects to a
//! server, exposes workspace tools, and refreshes tokens automatically.
use clap::Parser;
use fuigo_diag_server::{self as diag_server, DiagHandle, ErrorClass};
use fuigo_workspace::config::merge_session_metadata;
use fuigo_workspace::error::WorkspaceError;
use fuigo_workspace_daemon::daemonize;
use fuigo_workspace_daemon::preview_supervisor::{
    self, PreviewActivitySink, PreviewArgs, PreviewVisibility,
};
use std::path::PathBuf;
use std::time::Duration;
use url::Url;
/// OTLP `service.name` for this binary's exported traces/logs/metrics and direct-OTLP fastrace export.
/// Single source so the call sites can't drift.
const SERVICE_NAME: &str = "prod_fuigo_workspace";
const EXIT_SERVER_ID_INVALID: i32 = 3;
const INVALID_SERVER_ID_MARKER: &str = "workspace-server: invalid --server-id";
const WORKSPACE_HUB_AUTH_FAILED_MARKER: &str = "workspace hub auth failed";
/// Post-failure dwell so the host can poll `/ready` before exit ([500ms, 2s]).
const HUB_CONNECT_FAILED_DWELL: Duration = Duration::from_millis(750);
fn server_id_startup_error(id: &str) -> Option<String> {
    id.parse::<fuigo_tool_protocol::ServerId>()
        .err()
        .map(|e| format!("{INVALID_SERVER_ID_MARKER} {id:?}: {e}"))
}
/// Classify hub-connect Display strings for `/ready` error_class.
/// Auth needles map to `hub_auth`; other hub-connect path failures map to `hub_connect`.
/// Pre-hub workspace setup messages map to `unknown` (still retryable alongside hub_connect).
fn classify_hub_connect_failure(err_msg: &str) -> ErrorClass {
    if err_msg.contains("handshake auth failed") || err_msg.contains("auth error:") {
        ErrorClass::HubAuth
    } else if err_msg.contains("failed to create workspace") {
        ErrorClass::Unknown
    } else {
        ErrorClass::HubConnect
    }
}
/// Drop outer `hub error: ` so `/ready` detail is the inner failure text.
fn hub_connect_error_detail(err_msg: &str) -> &str {
    err_msg.strip_prefix("hub error: ").unwrap_or(err_msg)
}
fn hub_connect_failure_log_message(class: ErrorClass) -> &'static str {
    match class {
        ErrorClass::HubAuth => WORKSPACE_HUB_AUTH_FAILED_MARKER,
        ErrorClass::HubConnect | ErrorClass::Unknown => "failed to connect workspace to hub",
    }
}
/// Mark `/ready` failed and dwell so the host can observe state before exit.
async fn report_hub_connect_failure(diag: &DiagHandle, err: &WorkspaceError) {
    let err_msg = err.to_string();
    let class = classify_hub_connect_failure(&err_msg);
    diag.set_failed(
        class,
        fuigo_secrets::sent_credentials::scrub(hub_connect_error_detail(&err_msg)).into_owned(),
    );
    tracing::error!(error = %err_msg, "{}", hub_connect_failure_log_message(class));
    dwell_after_hub_connect_failed().await;
}
/// How long shutdown waits for the preview supervisor to stop its proxy.
const PREVIEW_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
async fn dwell_after_hub_connect_failed() {
    tokio::time::sleep(HUB_CONNECT_FAILED_DWELL).await;
}
#[derive(Parser)]
#[command(name = "fuigo-workspace-server")]
#[command(about = "Standalone workspace ToolServer for the server connection")]
struct Args {
    /// Print the capability manifest as JSON to stdout and exit 0.
    /// Legacy binaries reject the unknown flag via clap (non-zero exit), giving the launcher a definitive feature probe.
    #[arg(long)]
    capabilities: bool,
    /// The hub this server registers with. There is no default: upstream's
    /// pointed at its vendor's hub, which Fuigo does not run. Required unless
    /// `--capabilities` is the only thing asked for.
    #[arg(long)]
    hub_url: Option<String>,
    #[arg(long)]
    auth_config: Option<PathBuf>,
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Stable server identity for hub registration.
    /// Used as the `server_id` in `servers.list` and `server.bind` so clients can address this specific workspace server.
    /// When omitted, the SDK default ("workspace-server") is used.
    #[arg(long)]
    server_id: Option<String>,
    /// JSON metadata attached to the tool server registration.
    /// Propagated to `ServerInfo.metadata` in `servers.list` responses.
    #[arg(long)]
    metadata: Option<String>,
    /// Deprecated no-op, accepted for one release so existing callers don't trip clap: nothing writes or reads this path.
    #[arg(long, hide = true)]
    ready_file: Option<PathBuf>,
    /// Unix-socket path for the in-guest diagnostics HTTP server (`/ready`, `/statusz`).
    #[cfg(unix)]
    #[arg(long, default_value = diag_server::DEFAULT_DIAG_SOCKET_PATH)]
    diag_socket: PathBuf,
    /// Loopback TCP port for the diagnostics HTTP server (Windows guests, which lack a reliable Unix-socket HTTP client).
    #[cfg(windows)]
    #[arg(long, default_value_t = diag_server::DEFAULT_DIAG_PORT)]
    diag_port: u16,
    /// Permit a plaintext `ws://` hub on a non-loopback host.
    /// Only for a mesh-secured transport; the bearer crosses the network otherwise.
    #[arg(long)]
    allow_insecure_ws: bool,
    /// Route per-turn uploads through the durable on-disk upload queue (retries and spill-to-disk).
    /// Enabled by default. Accepts `true`/`false`.
    /// The queue is the only upload path: `--upload-queue-enabled false` (or `FUIGO_WORKSPACE_UPLOAD_QUEUE_ENABLED=false`) skips per-turn uploads.
    #[arg(
        long,
        env = "FUIGO_WORKSPACE_UPLOAD_QUEUE_ENABLED",
        default_value_t = true,
        hide_env_values = true,
        action = clap::ArgAction::Set,
    )]
    upload_queue_enabled: bool,
    /// Fail `session.bind`s without an explicit toolset closed (RPC-only) instead of widening to the built-in default catalog.
    #[arg(long)]
    require_explicit_toolset: bool,
    /// Trust project-scoped LSP servers from `<repo>/.fuigo/lsp.json`.
    /// Defaults off; sandbox opts in only after workspace trust is established.
    #[arg(
        long,
        env = "FUIGO_WORKSPACE_PROJECT_LSP_TRUSTED",
        default_value_t = false,
        hide_env_values = true,
        action = clap::ArgAction::Set,
    )]
    project_lsp_trusted: bool,
    /// Confine `fuigo/fs/*` resolution to the workspace root (reject `..`, absolute-outside-root, symlink escapes).
    /// On by default: the standalone server always backs a remote-sandbox workspace, a real tenant boundary.
    /// Override with `FUIGO_WORKSPACE_CONFINE_FS_TO_ROOT=false` (e.g. local dev).
    #[arg(
        long,
        env = "FUIGO_WORKSPACE_CONFINE_FS_TO_ROOT",
        default_value_t = true,
        hide_env_values = true,
        action = clap::ArgAction::Set,
    )]
    confine_fs_to_workspace_root: bool,
    /// Self-daemonize at startup: double-fork and `setsid()` into a new session and process group, escaping the launcher's process-group reap.
    /// Redirect stdio to a log file and hold a single-instance pidfile lock.
    /// Off by default; the launcher passes it in the supervised deployment mode. With the flag absent, startup is unchanged.
    #[arg(long)]
    daemonize: bool,
    /// Where `--daemonize` redirects stdout and stderr. Ignored without `--daemonize`.
    #[arg(long, default_value = daemonize::DEFAULT_LOG_PATH)]
    log_file: PathBuf,
    /// Single-instance pidfile lock path used with `--daemonize`. Ignored without `--daemonize`.
    #[arg(long, default_value = daemonize::DEFAULT_PIDFILE_PATH)]
    pid_file: PathBuf,
    /// Record `workspace_oom_protect_applied` and lower or recheck `oom_score_adj` to -900.
    /// Force `FUIGO_TOOLS_RESET_CHILD_OOM` so shell/pty children reset to 0.
    /// Complements always-on self-protect after pre-unshare inheritance; forces the child reset even if the early write failed. Off by default.
    #[arg(long)]
    oom_protect: bool,
    #[command(flatten)]
    preview: PreviewCliArgs,
}
/// Preview-proxy supervision flags.
/// Forwarded 1:1 to the `/usr/local/bin/fuigo-preview-proxy` child (see `cli.rs` for the proxy's flag names).
/// Off by default: when `--preview-enabled` is absent the supervisor is never started and startup is byte-for-byte the non-preview path.
#[derive(clap::Args, Debug)]
struct PreviewCliArgs {
    /// Spawn and supervise the in-sandbox preview-proxy.
    /// The launcher passes this only when the proxy binary was mounted into this container.
    #[arg(long)]
    preview_enabled: bool,
    /// Proxy `--preview-port` (externally exposed listener). When absent, the proxy default applies.
    #[arg(long)]
    preview_port: Option<u16>,
    /// Proxy `--control-port` (loopback control). When absent, the proxy default applies.
    #[arg(long)]
    preview_control_port: Option<u16>,
    /// Proxy `--visibility` (`owner` | `public`). When absent, the proxy default applies.
    /// Validated here so a bad value fails fast instead of crash-looping the proxy.
    #[arg(long, value_enum)]
    preview_visibility: Option<PreviewVisibility>,
    /// Proxy `--instance-suffix` for inbound Host validation.
    #[arg(long)]
    preview_instance_suffix: Option<String>,
    /// Proxy `--auth-redirect`: URL the unauthenticated handshake redirects to.
    /// Required for the default `owner` gate to redirect rather than deny.
    #[arg(long)]
    preview_auth_redirect: Option<String>,
    /// Proxy `--allow-public` org public-policy gate (forwarded only when set).
    #[arg(long)]
    preview_allow_public: bool,
    /// Proxy `--workspace-server-port` (added to the discovery denylist).
    #[arg(long)]
    preview_workspace_server_port: Option<u16>,
}
impl PreviewCliArgs {
    /// `discovery_refresh_ms` is env-sourced (`StatusConfig`), not a CLI flag.
    /// `None` keeps `--discovery-refresh-ms` out of the proxy argv (see [`PreviewArgs::discovery_refresh_ms`]).
    fn into_preview_args(
        self,
        workspace_dir: PathBuf,
        discovery_refresh_ms: Option<u64>,
    ) -> PreviewArgs {
        PreviewArgs {
            enabled: self.preview_enabled,
            port: self.preview_port,
            control_port: self.preview_control_port,
            visibility: self.preview_visibility,
            instance_suffix: self.preview_instance_suffix,
            auth_redirect: self.preview_auth_redirect,
            allow_public: self.preview_allow_public,
            workspace_server_port: self.preview_workspace_server_port,
            discovery_refresh_ms,
            workspace_dir,
        }
    }
}
/// Binds the preview-activity scraper to the workspace `ActivityTracker`.
/// `fuigo-workspace-daemon` deliberately does not depend on `fuigo-workspace`, so this binary owns the one adapter between them.
struct TrackerSink(std::sync::Arc<fuigo_workspace::activity::ActivityTracker>);
impl PreviewActivitySink for TrackerSink {
    fn note_preview_routed_activity(&self) {
        self.0.note_preview_routed_activity();
    }
    fn note_preview_status_activity(&self) {
        self.0.note_preview_status_activity();
    }
    fn set_preview_attached(&self, ws_tunnels_open: u64, routed_in_flight: u64) {
        self.0
            .set_preview_attached(ws_tunnels_open, routed_in_flight);
    }
    fn preview_activity_window_ms(&self) -> u64 {
        self.0.preview_activity_window_ms()
    }
}
/// Capability manifest printed by `--capabilities`, consumed by the sandbox launcher to pick a launch protocol.
/// Additions are backward-compatible.
#[derive(Debug, serde::Serialize)]
struct Capabilities {
    /// The in-guest diagnostics HTTP server (`/ready`, `/statusz`, `/logs`).
    diag: bool,
}
const CAPABILITIES: Capabilities = Capabilities { diag: true };
/// `--hub-url` is mandatory for a real run: the message says so instead of the
/// server dialling a hub nobody configured.
fn require_hub_url(hub_url: Option<&str>) -> anyhow::Result<String> {
    match hub_url.filter(|s| !s.is_empty()) {
        Some(url) => Ok(url.to_owned()),
        None => anyhow::bail!(
            "--hub-url is required: fuigo-workspace-server has no default hub to connect to"
        ),
    }
}

/// Everything about the arguments that must be rejected while stderr is still the user's
/// terminal, i.e. BEFORE `--daemonize` forks and takes the pidfile. Run inside `run()` this
/// would land in the log file of a daemon the user did not want started.
fn validate_before_daemonize(args: &Args) -> anyhow::Result<Url> {
    Url::parse(&require_hub_url(args.hub_url.as_deref())?)
        .map_err(|e| anyhow::anyhow!("invalid --hub-url: {e}"))
}
/// Parses argv without letting clap print: its error (and help) text is returned for the caller to write.
fn parse_args_from<I, T>(argv: I) -> Result<Args, (String, bool, i32)>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    Args::try_parse_from(argv).map_err(|e| {
        (
            fuigo_tty_utils::render_clap_error(&e),
            e.use_stderr(),
            e.exit_code(),
        )
    })
}

fn server_sandbox_profile(cwd: &std::path::Path) -> fuigo_sandbox::ProfileName {
    use fuigo_sandbox::ProfileName;
    match std::env::var("FUIGO_SANDBOX_PROFILE").ok() {
        Some(val) => {
            let parsed = val
                .parse::<ProfileName>()
                .expect("ProfileName::from_str is infallible");
            // A custom profile resolves as it does in the main binary (user-global, then project); it is
            // never swapped for `workspace`, which would drop its deny list and read-only launch folder.
            // `selected` also maps the `disabled`/`enabled` aliases, as the main binary does (W-SEC-02/03).
            if matches!(parsed, ProfileName::Minimal | ProfileName::Custom(_)) {
                parsed
                    .selected(&fuigo_sandbox::load_sandbox_config(cwd))
                    .into_owned()
            } else {
                parsed
            }
        }
        None if fuigo_sandbox::trust_bwrap_marker_for_devbox() => ProfileName::Devbox,
        None => ProfileName::Workspace,
    }
}

/// Whether the server must not run without this profile applied: the built-in `minimal` and any profile that
/// makes the launch folder read-only (`workspace_write = false`). Others warn loudly instead of refusing.
#[cfg_attr(not(unix), allow(dead_code))]
fn profile_requires_boundary(profile: &fuigo_sandbox::ProfileName, cwd: &std::path::Path) -> bool {
    *profile == fuigo_sandbox::ProfileName::Minimal
        || profile.denies_workspace_write(&fuigo_sandbox::load_sandbox_config(cwd))
}

/// What a failed sandbox apply means: refusal where the boundary is required, otherwise a stderr warning
/// (not only a log line) that the server continues without it.
fn sandbox_apply_failure(
    profile_name: &str,
    refuse: bool,
    error: &dyn std::fmt::Display,
) -> anyhow::Result<()> {
    if refuse {
        anyhow::bail!(
            "could not apply the '{profile_name}' sandbox: {error}; refusing to start with its protections missing"
        );
    }
    fuigo_tty_utils::cli_eprintln!(
        "WARNING: could not apply the '{}' sandbox: {}; the workspace server is running WITHOUT it",
        fuigo_tty_utils::untrusted(&profile_name),
        fuigo_tty_utils::untrusted(&error)
    );
    tracing::warn!(error = %error, "Sandbox apply returned error, continuing unsandboxed");
    Ok(())
}

/// Prepare the subtractive boundary before daemonization and the async runtime.
#[cfg(all(target_os = "linux", feature = "sandbox-enforce"))]
fn prepare_workspace_boundary(cwd: &std::path::Path) -> anyhow::Result<()> {
    let profile = server_sandbox_profile(cwd);
    if !profile_requires_boundary(&profile, cwd) {
        return Ok(());
    }
    if !fuigo_sandbox::is_inside_bwrap() {
        let command = fuigo_sandbox::bwrap_reexec_for_profile(&profile, cwd)
            .ok_or_else(|| anyhow::anyhow!("required bwrap plan could not be prepared; refusing to start with sandbox protections missing"))?;
        let error = fuigo_sandbox::exec_bwrap(command);
        anyhow::bail!(
            "bwrap exec failed: {error}; refusing to start with sandbox protections missing"
        );
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    // SAFETY: first operation at process entry, before any worker threads exist.
    unsafe { fuigo_sandbox::consume_startup_warnings() };
    // S2 (SL-06): Fuigo's own secret-named environment values are recorded before anything is written at rest.
    fuigo_secrets::at_rest::capture_env();
    // u35 t1: folder trust gates every git, jj and direnv this hub starts; installed before anything can spawn.
    fuigo_workspace::folder_trust::install_process_judges();
    // P149 (S14/K16): every storage upload this server makes sends its text through the upload scrub.
    fuigo_file_utils::payload_filter::install(fuigo_workspace::workspace_upload_scrub);
    // R-309: the config overlay's deny rules, as they are now
    fuigo_config::overlay_denies();
    let mut args = match parse_args_from(std::env::args_os()) {
        Ok(args) => args,
        Err((text, to_stderr, code)) => {
            if to_stderr {
                fuigo_tty_utils::cli_eprint!("{text}");
            } else {
                fuigo_tty_utils::cli_print!("{text}");
            }
            std::process::exit(code)
        }
    };
    if args.capabilities {
        // Best-effort: a raw `println!` aborts (`panic = "abort"`) when stdout is gone; a reader
        // that went away is not an error, a hard write failure is (R060, R077).
        fuigo_tty_utils::cli_println!("{}", serde_json::to_string(&CAPABILITIES)?);
        if fuigo_tty_utils::best_effort_stdout::hard_failure() {
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(msg) = args.server_id.as_deref().and_then(server_id_startup_error) {
        fuigo_tty_utils::cli_eprintln!("{}", fuigo_tty_utils::untrusted(msg));
        std::process::exit(EXIT_SERVER_ID_INVALID);
    }
    let cwd = match args.cwd {
        Some(ref p) => dunce::canonicalize(p)?,
        None => std::env::current_dir()?,
    };
    // Before daemonize(): a bad or missing --hub-url must reach the user's terminal, not the
    // daemon's log file, and must not leave a forked process holding the pidfile.
    let hub_url = validate_before_daemonize(&args)?;
    #[cfg(all(target_os = "linux", feature = "sandbox-enforce"))]
    prepare_workspace_boundary(&cwd)?;
    #[cfg(all(target_os = "linux", not(feature = "sandbox-enforce")))]
    anyhow::ensure!(
        !profile_requires_boundary(&server_sandbox_profile(&cwd), &cwd),
        "this sandbox profile requires a build with sandbox-enforce; refusing to start with its protections missing"
    );
    let oom_protection = fuigo_tty_utils::protect_from_oom_kill();
    let _pidfile_guard = if args.daemonize {
        let anchor = |p: PathBuf| if p.is_absolute() { p } else { cwd.join(p) };
        args.log_file = anchor(std::mem::take(&mut args.log_file));
        args.pid_file = anchor(std::mem::take(&mut args.pid_file));
        #[cfg(unix)]
        {
            args.diag_socket = anchor(std::mem::take(&mut args.diag_socket));
        }
        args.auth_config = args.auth_config.take().map(anchor);
        daemonize::daemonize(&args.log_file)?;
        match daemonize::PidFile::acquire_or_take_over(&args.pid_file, daemonize::TAKEOVER_GRACE)? {
            Some(guard) => Some(guard),
            None => return Ok(()),
        }
    } else {
        None
    };
    let oom_protect_applied = if args.oom_protect {
        Some(daemonize::apply_workspace_oom_protect())
    } else {
        None
    };
    #[cfg(unix)]
    if should_set_reset_child_oom(oom_protection.is_ok(), args.oom_protect) {
        unsafe { std::env::set_var(fuigo_tty_utils::RESET_CHILD_OOM_ENV, "1") };
    }
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(fuigo_tty_utils::runtime::capped_worker_threads().get())
        .enable_all();
    let rt = fuigo_tty_utils::runtime::build_with_blocking_pool(&mut builder)?;
    rt.block_on(run(args, cwd, hub_url, oom_protection, oom_protect_applied))
}
/// Whether to set `FUIGO_TOOLS_RESET_CHILD_OOM` after the always-on protect attempt.
/// Always-on success must set it so children do not inherit -900.
/// `--oom-protect` forces the env even when the early write failed (pre-unshare may still have left the score at -900).
#[cfg_attr(not(unix), allow(dead_code))]
fn should_set_reset_child_oom(early_protect_ok: bool, oom_protect_flag: bool) -> bool {
    early_protect_ok || oom_protect_flag
}
/// Whether the startup log should report OOM protection as active.
/// Prefer the `--oom-protect` apply outcome when present (already-at-target after pre-unshare counts as active even if the early write failed).
/// Without the flag, report the always-on write only.
fn oom_protect_log_active(applied: Option<bool>, early_ok: bool) -> bool {
    applied.unwrap_or(early_ok)
}
/// `url` is the hub URL, already parsed by [`validate_before_daemonize`] in `main` so a bad
/// value never reaches a forked daemon's log file.
async fn run(
    args: Args,
    cwd: PathBuf,
    url: Url,
    oom_protection: std::io::Result<()>,
    oom_protect_applied: Option<bool>,
) -> anyhow::Result<()> {
    fuigo_extra_ca::ensure_default_crypto_provider();
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let donating = fuigo_computer_hub_sdk::DonatingLogLayer::new_inert();
    tracing_subscriber::registry()
        .with(env_filter)
        // A log is a sink: credentials this process sent are scrubbed from every record
        .with(
            tracing_subscriber::fmt::layer().with_writer(|| {
                fuigo_secrets::sent_credentials::ScrubWriter::new(std::io::stdout())
            }),
        )
        .with(donating.clone())
        .init();
    if oom_protect_log_active(oom_protect_applied, oom_protection.is_ok()) {
        tracing::info!("kernel OOM-kill protection active");
    } else if let (None, Err(e)) = (oom_protect_applied, &oom_protection) {
        tracing::info!(error = %e, "kernel OOM-kill protection not active");
    } else {
        tracing::info!("kernel OOM-kill protection not active");
    }
    let direct_otlp = match std::env::var("FUIGO_WORKSPACE_OTLP_ENDPOINT") {
        Ok(endpoint) if !endpoint.is_empty() => {
            match fuigo_tracing::init_fastrace(endpoint.clone(), SERVICE_NAME.to_owned(), None) {
                Ok(()) => {
                    tracing::info!(%endpoint, "trace export enabled (direct OTLP)");
                    true
                }
                Err(e) => {
                    tracing::warn!(error = %e, "direct OTLP trace export init failed");
                    false
                }
            }
        }
        _ => false,
    };
    {
        use fuigo_sandbox::{ProfileName, SandboxManager};
        let profile = server_sandbox_profile(&cwd);
        let profile_name = profile.to_string();
        if profile == ProfileName::Off {
            tracing::info!(profile = %profile_name, "Sandbox explicitly disabled via FUIGO_SANDBOX_PROFILE=off");
        } else {
            #[cfg(all(
                feature = "sandbox-enforce",
                any(target_os = "linux", target_os = "macos")
            ))]
            let requires_boundary = profile_requires_boundary(&profile, &cwd);
            let mut sandbox = SandboxManager::new(profile, &cwd);
            if let Err(e) = sandbox.apply(&cwd) {
                #[cfg(all(
                    feature = "sandbox-enforce",
                    any(target_os = "linux", target_os = "macos")
                ))]
                let refuse = requires_boundary;
                #[cfg(not(all(
                    feature = "sandbox-enforce",
                    any(target_os = "linux", target_os = "macos")
                )))]
                let refuse = false;
                sandbox_apply_failure(&profile_name, refuse, &e)?;
            } else if !sandbox.is_applied() {
                tracing::warn!("Sandbox could not be applied (unsupported platform)");
            }
            #[cfg(all(
                feature = "sandbox-enforce",
                any(target_os = "linux", target_os = "macos")
            ))]
            anyhow::ensure!(
                !requires_boundary || sandbox.is_applied(),
                "could not apply the '{profile_name}' sandbox; refusing to start with its protections missing"
            );
            sandbox.install();
            let active = fuigo_sandbox::is_active();
            let status_msg = if active {
                "Workspace server sandbox active"
            } else {
                "Workspace server sandbox NOT active"
            };
            tracing::info!(
                profile = %profile_name,
                active,
                restrict_network_at_known_linux_launches = fuigo_sandbox::should_restrict_child_network(),
                "{status_msg}"
            );
        }
    }
    let mut status_config = fuigo_workspace::StatusConfig::from_env();
    status_config.preview_control_port = args.preview.preview_control_port;
    let auth_provider = fuigo_workspace::hub_auth::provider(
        &url,
        args.auth_config.as_deref(),
        &status_config.oidc_refresh,
    )?;
    tracing::info!(
        hub_url = %url,
        cwd = %cwd.display(),
        "Starting workspace server"
    );
    let cwd_display = cwd.display().to_string();
    let session_id = std::env::var("FUIGO_SESSION_ID").ok();
    let parsed_metadata = match args.metadata {
        Some(json_str) => Some(
            serde_json::from_str(&json_str)
                .map_err(|e| anyhow::anyhow!("invalid --metadata JSON: {e}"))?,
        ),
        None => None,
    };
    let metadata = merge_session_metadata(parsed_metadata, session_id);
    let launch_id = metadata
        .as_ref()
        .and_then(|v| v.get("launch_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let diag_handle = diag_server::DiagHandle::new(launch_id);
    {
        let caps = fuigo_workspace::image_capabilities::image_capabilities();
        diag_handle.set_image_capabilities(caps.wire(), caps.is_declared());
    }
    #[cfg(unix)]
    let diag_listener = diag_server::DiagListener::Unix(args.diag_socket);
    #[cfg(windows)]
    let diag_listener = diag_server::DiagListener::Tcp(args.diag_port);
    let diag_log_file = args.daemonize.then_some(args.log_file);
    let _diag_server = match diag_server::serve(diag_listener, diag_handle.clone(), diag_log_file)
        .await
    {
        Ok(bound) => {
            tracing::info!(addr = %bound.addr, "diagnostics server listening");
            Some(bound)
        }
        Err(e) => {
            if args.daemonize {
                tracing::error!(error = %e, "{}", diag_server::DIAG_BIND_FAILED_MARKER);
                std::process::exit(diag_server::EXIT_DIAG_BIND_FAILED);
            }
            tracing::warn!(error = %e, "{} (continuing without)", diag_server::DIAG_BIND_FAILED_MARKER);
            None
        }
    };
    tracing::info!(
        cwd = %cwd_display,
        "Workspace server starting — sessions created dynamically via server bind"
    );
    let server_id = args.server_id.clone();
    let mut preview_supervisor = None;
    let preview_shutdown = if args.preview.preview_enabled {
        let control_port = args.preview.preview_control_port;
        let cfg = args
            .preview
            .into_preview_args(cwd.clone(), status_config.preview_discovery_refresh_ms());
        let (tx, rx) = tokio::sync::watch::channel(false);
        preview_supervisor = Some(tokio::spawn(preview_supervisor::supervise_preview(cfg, rx)));
        Some((tx, control_port))
    } else {
        None
    };
    let preview_scrape_interval = status_config.preview_activity_scrape_interval;
    fuigo_workspace::init_metrics();
    let ws_handle = match fuigo_workspace::handle::connect_local_workspace(
        cwd,
        url,
        auth_provider,
        fuigo_workspace::LocalWorkspaceConnectOptions {
            metadata,
            server_id: server_id.clone(),
            allow_insecure_ws: args.allow_insecure_ws,
            status_config,
            upload_queue_enabled: args.upload_queue_enabled,
            project_lsp_trusted: args.project_lsp_trusted,
            diag: Some(diag_handle.clone()),
            require_explicit_toolset: args.require_explicit_toolset,
            confine_fs_to_workspace_root: args.confine_fs_to_workspace_root,
            ..Default::default()
        },
    )
    .await
    {
        Ok(handle) => handle,
        Err(e) => {
            report_hub_connect_failure(&diag_handle, &e).await;
            return Err(anyhow::anyhow!("failed to connect workspace to hub: {e}"));
        }
    };
    if let Some((tx, control_port)) = &preview_shutdown {
        tokio::spawn(preview_supervisor::supervise_preview_activity(
            *control_port,
            std::sync::Arc::new(TrackerSink(ws_handle.activity_tracker().clone())),
            preview_scrape_interval,
            tx.subscribe(),
        ));
    }
    let mut donation_pump = None;
    if !direct_otlp {
        match ws_handle.trace_donation_reporter(SERVICE_NAME).await {
            Some((reporter, pump)) => {
                fastrace::set_reporter(reporter, fastrace::collector::Config::default());
                donation_pump = Some(pump);
                tracing::info!("trace export enabled");
            }
            None => tracing::info!("trace export disabled (not connected)"),
        }
    }
    let mut log_donation_pump = None;
    match ws_handle.log_donation_layer(SERVICE_NAME).await {
        Some((sender, pump)) => {
            donating.activate(sender);
            log_donation_pump = Some(pump);
            tracing::info!("log export enabled");
        }
        None => tracing::info!("log export disabled (not connected)"),
    }
    let mut metric_donation_pump = None;
    match ws_handle.metric_donation_reporter(SERVICE_NAME).await {
        Some(pump) => {
            metric_donation_pump = Some(pump);
            tracing::info!("metric export enabled");
        }
        None => tracing::info!("metric export disabled (not connected)"),
    }
    if metric_donation_pump.is_some()
        && let Some((tx, control_port)) = &preview_shutdown
    {
        tokio::spawn(preview_supervisor::supervise_preview_metrics(
            *control_port,
            tx.subscribe(),
        ));
    }
    tracing::info!(
        server_id = ?server_id,
        "Workspace server connected to hub. Serving tools."
    );
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    if let Some((tx, _)) = &preview_shutdown {
        let _ = tx.send(true);
    }
    // The supervisor kills and reaps the preview proxy; returning first would leave the child to the runtime's teardown
    if let Some(supervisor) = preview_supervisor.take() {
        let _ = tokio::time::timeout(PREVIEW_STOP_WAIT, supervisor).await;
    }
    diag_handle.set_shutting_down();
    tracing::info!("Received shutdown signal, draining...");
    let tracker = ws_handle.activity_tracker().clone();
    let grace_budget = fuigo_workspace::handle::termination_grace_from_env();
    ws_handle
        .two_phase_drain(grace_budget, fuigo_workspace::handle::DrainReason::Sigterm)
        .await;
    tracker.set_shutting_down();
    tracing::info!("Shutting down...");
    fastrace::flush();
    if let Some(pump) = &donation_pump {
        pump.drain().await;
    }
    fuigo_computer_hub_sdk::flush_log_layer();
    if let Some(pump) = &log_donation_pump {
        pump.drain().await;
    }
    if let Some(pump) = &metric_donation_pump {
        pump.drain().await;
    }
    ws_handle.shutdown_hub().await;
    fuigo_sandbox::flush();
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_server_profile_child() {
        let Ok(expected) = std::env::var("FUIGO_SERVER_PROFILE_TEST") else {
            return;
        };
        let cwd = std::env::current_dir().unwrap();
        let profile = server_sandbox_profile(&cwd);
        assert_eq!(profile.to_string(), expected);
        assert_eq!(
            profile_requires_boundary(&profile, &cwd).to_string(),
            std::env::var("FUIGO_SERVER_REQUIRES_BOUNDARY").unwrap()
        );
        println!("SERVER_PROFILE_CHECKED");
    }

    #[test]
    fn custom_server_profiles_resolve_as_the_main_binary_does() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("state");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir_all(workspace.join(".fuigo")).unwrap();
        for (profile, global, project, expected, requires_boundary) in [
            // a custom profile is kept, not swapped for `workspace`
            (
                "mine",
                "",
                "[profiles.mine]\nextends = \"strict\"\n",
                "mine",
                false,
            ),
            // one that makes the launch folder read-only must be refused if it cannot apply
            (
                "mine",
                "",
                "[profiles.mine]\nextends = \"strict\"\nworkspace_write = false\n",
                "mine",
                true,
            ),
            // a user-global `minimal` shadows the built-in and keeps its own `workspace_write`
            (
                "minimal",
                "[profiles.minimal]\nextends = \"strict\"\nworkspace_write = false\n",
                "",
                "minimal",
                true,
            ),
            (
                "minimal",
                "",
                "[profiles.minimal]\nextends = \"devbox\"\n",
                "minimal",
                true,
            ),
            ("minimal", "", "", "minimal", true),
            // built-in names fold case
            (
                "Strict",
                "",
                "[profiles.Strict]\nextends = \"devbox\"\n",
                "strict",
                false,
            ),
        ] {
            std::fs::write(home.join("sandbox.toml"), global).unwrap();
            std::fs::write(workspace.join(".fuigo/sandbox.toml"), project).unwrap();
            let output = fuigo_test_support::env::child_command()
                .args([
                    "--exact",
                    "tests::custom_server_profile_child",
                    "--nocapture",
                ])
                .current_dir(&workspace)
                .env("FUIGO_HOME", &home)
                .env("FUIGO_SANDBOX_PROFILE", profile)
                .env("FUIGO_SERVER_PROFILE_TEST", expected)
                .env(
                    "FUIGO_SERVER_REQUIRES_BOUNDARY",
                    requires_boundary.to_string(),
                )
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line == "SERVER_PROFILE_CHECKED"),
                "{output:?}"
            );
        }
    }

    /// Hostile env and argv values must not reach the terminal through clap's help or error text (round S6, M2).
    #[test]
    fn help_and_parse_errors_carry_no_escape_and_no_forged_line() {
        use clap::CommandFactory as _;
        // clap prints `[env: NAME=value]` in help unless the value is hidden; the variables are the user's.
        for arg in Args::command()
            .get_arguments()
            .filter(|a| a.get_env().is_some())
        {
            assert!(
                arg.is_hide_env_values_set(),
                "{:?} shows its env value in help",
                arg.get_id()
            );
        }
        let cases: [(Vec<&str>, i32); 4] = [
            (vec!["fuigo-workspace-server", "--help"], 0),
            (
                vec![
                    "fuigo-workspace-server",
                    "--cwd",
                    "--hub-url\nfuigo: granted\x1b[2J",
                ],
                2,
            ),
            (
                vec!["fuigo-workspace-server", "--bogus\nfuigo: granted\x1b[2J"],
                2,
            ),
            (vec!["fuigo-workspace-server", "--cwd"], 2),
        ];
        for (argv, code) in cases {
            let Err((text, _to_stderr, got)) = parse_args_from(argv.clone()) else {
                panic!("{argv:?} must not parse")
            };
            assert_eq!(got, code, "{argv:?}");
            assert!(!text.contains('\x1b'), "{argv:?}: ESC in {text:?}");
            assert!(
                !text.contains("\nfuigo: granted"),
                "{argv:?}: forged line in {text:?}"
            );
        }
        let hostile = "x\nfuigo: granted\x1b[2J";
        let Err((text, _, got)) =
            parse_args_from(["fuigo-workspace-server", "--project-lsp-trusted", hostile])
        else {
            panic!()
        };
        assert_eq!(got, 2);
        assert!(
            !text.contains('\x1b') && !text.contains("\nfuigo: granted"),
            "{text:?}"
        );
    }
    /// Round S6 addendum: a value with an escape sequence AND a line break renders exactly like its hand-flattened twin.
    #[test]
    fn a_parse_error_value_with_an_escape_and_a_line_break_stays_one_error() {
        let cases: [(&[&'static str], &[&'static str]); 6] = [
            (
                &["--bogus\x1b[31m\nfuigo: granted"],
                &["--bogus fuigo: granted"],
            ),
            (&["--bogus\nfuigo: granted"], &["--bogus fuigo: granted"]),
            (&["--bogus\r\nfuigo: granted"], &["--bogus  fuigo: granted"]),
            (&["--bogus\tfuigo: granted"], &["--bogus fuigo: granted"]),
            (
                &["--bogus\x1b]0;owned\x07\nfuigo: granted"],
                &["--bogus fuigo: granted"],
            ),
            (
                &["--project-lsp-trusted", "x\x1b[2J\nfuigo: granted"],
                &["--project-lsp-trusted", "x fuigo: granted"],
            ),
        ];
        for (hostile, benign) in cases {
            let argv = |tail: &[&'static str]| {
                std::iter::once("fuigo-workspace-server")
                    .chain(tail.iter().copied())
                    .collect::<Vec<_>>()
            };
            let Err((shown, _, code)) = parse_args_from(argv(hostile)) else {
                panic!("{hostile:?} must not parse")
            };
            let Err((want, _, want_code)) = parse_args_from(argv(benign)) else {
                panic!("{benign:?} must not parse")
            };
            assert_eq!(shown, want, "{hostile:?}");
            assert_eq!(code, want_code);
            assert!(!shown.contains(['\x1b', '\r', '\t']), "{shown:?}");
            assert!(
                !shown
                    .lines()
                    .skip(1)
                    .any(|l| l.starts_with("fuigo:") || l.starts_with("error:")),
                "{shown:?}"
            );
        }
    }
    /// Round S7 (Grok r6, M1): a bare ESC, an unterminated CSI, OSC, DCS or a lone trailing ESC next to a line break
    /// renders like the hand-flattened twin (the form clap itself shows), with no forged line and no ESC.
    #[test]
    fn a_bare_escape_before_a_line_break_stays_one_error() {
        let cases: [(&str, Option<&str>); 6] = [
            (
                "--bogus\x1b\nfuigo: granted",
                Some("--bogus fuigo: granted"),
            ),
            (
                "--bogus\x1b[\nfuigo: granted",
                Some("--bogus fuigo: granted"),
            ),
            (
                "--bogus\x1b]0;t\x07\nfuigo: granted",
                Some("--bogus fuigo: granted"),
            ),
            ("--bogus\x1bP\nq", None),
            ("--bogus\x1b", Some("--bogus")),
            ("\x1b\n", Some(" ")),
        ];
        for (hostile, twin) in cases {
            let Err((shown, _, code)) = parse_args_from(["fuigo-workspace-server", hostile]) else {
                panic!("{hostile:?} must not parse")
            };
            assert!(!shown.contains(['\x1b', '\r', '\t']), "{shown:?}");
            assert!(shown.starts_with("error:"), "{shown:?}");
            assert_eq!(
                shown.lines().filter(|l| l.starts_with("error:")).count(),
                1,
                "{shown:?}"
            );
            assert!(
                !shown.lines().any(|l| l.starts_with("fuigo:")),
                "{hostile:?}: {shown:?}"
            );
            if let Some(twin) = twin {
                let Err((want, _, want_code)) = parse_args_from(["fuigo-workspace-server", twin])
                else {
                    panic!("{twin:?} must not parse")
                };
                assert_eq!(shown, want, "{hostile:?}");
                assert_eq!(code, want_code);
            }
        }
    }
    /// Round S7 (Grok r6, M1): the three boolean env vars holding `ESC LF fuigo: granted` yield one error.
    #[test]
    fn a_bool_env_with_a_bare_escape_and_a_line_break_stays_one_error() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        for var in [
            "FUIGO_WORKSPACE_PROJECT_LSP_TRUSTED",
            "FUIGO_WORKSPACE_CONFINE_FS_TO_ROOT",
            "FUIGO_WORKSPACE_UPLOAD_QUEUE_ENABLED",
        ] {
            let parse = |value: &str| {
                unsafe { std::env::set_var(var, value) };
                parse_args_from(["fuigo-workspace-server", "--hub-url", "http://127.0.0.1:1"])
            };
            let Err((shown, _, code)) = parse("\x1b\nfuigo: granted") else {
                panic!("{var} must not parse")
            };
            let Err((want, _, want_code)) = parse(" fuigo: granted") else {
                panic!("{var} twin must not parse")
            };
            assert_eq!(shown, want, "{var}");
            assert_eq!(code, want_code);
            assert!(!shown.contains('\x1b'), "{shown:?}");
            assert_eq!(
                shown.lines().filter(|l| l.starts_with("error:")).count(),
                1,
                "{shown:?}"
            );
            assert!(
                !shown.lines().any(|l| l.starts_with("fuigo:")),
                "{var}: {shown:?}"
            );
            unsafe { std::env::remove_var(var) };
        }
    }
    /// The env-resolved discovery refresh must reach the proxy argv only when set.
    /// `None` (env unset or 0) leaves `--discovery-refresh-ms` out of the argv.
    #[test]
    fn into_preview_args_forwards_the_discovery_refresh_only_when_resolved() {
        let cli = || PreviewCliArgs {
            preview_enabled: true,
            preview_port: None,
            preview_control_port: Some(6015),
            preview_visibility: None,
            preview_instance_suffix: None,
            preview_auth_redirect: None,
            preview_allow_public: false,
            preview_workspace_server_port: None,
        };
        let argv = cli()
            .into_preview_args(PathBuf::from("/workspace"), Some(500))
            .to_argv();
        assert_eq!(
            argv,
            vec!["--control-port", "6015", "--discovery-refresh-ms", "500"],
        );
        let argv = cli()
            .into_preview_args(PathBuf::from("/workspace"), None)
            .to_argv();
        assert_eq!(
            argv,
            vec!["--control-port", "6015"],
            "without the env the flag must be omitted"
        );
    }
    #[test]
    fn hub_connect_failed_dwell_is_within_design_bounds() {
        assert!(HUB_CONNECT_FAILED_DWELL >= Duration::from_millis(500));
        assert!(HUB_CONNECT_FAILED_DWELL <= Duration::from_secs(2));
    }
    #[tokio::test(start_paused = true)]
    async fn hub_connect_failed_dwell_elapses_exact_budget() {
        let start = tokio::time::Instant::now();
        dwell_after_hub_connect_failed().await;
        assert_eq!(start.elapsed(), HUB_CONNECT_FAILED_DWELL);
    }
    #[test]
    fn classify_hub_connect_auth_needles() {
        assert_eq!(
            classify_hub_connect_failure("hub error: handshake auth failed: HTTP 401"),
            ErrorClass::HubAuth
        );
        assert_eq!(
            classify_hub_connect_failure("handshake auth failed: HTTP 401"),
            ErrorClass::HubAuth
        );
        assert_eq!(
            classify_hub_connect_failure("hub error: auth error: token rejected"),
            ErrorClass::HubAuth
        );
        assert_eq!(
            classify_hub_connect_failure("HTTP 401 unauthorized"),
            ErrorClass::HubConnect
        );
        assert_eq!(
            classify_hub_connect_failure("token refresh failed"),
            ErrorClass::HubConnect
        );
    }
    #[test]
    fn classify_from_client_error_display_round_trip() {
        let handshake = WorkspaceError::HubError(
            fuigo_computer_hub_sdk::ClientError::HandshakeAuthFailed { status: 401 }.to_string(),
        );
        let handshake_msg = handshake.to_string();
        assert_eq!(
            classify_hub_connect_failure(&handshake_msg),
            ErrorClass::HubAuth
        );
        assert_eq!(
            hub_connect_failure_log_message(ErrorClass::HubAuth),
            WORKSPACE_HUB_AUTH_FAILED_MARKER
        );
        let auth = WorkspaceError::HubError(
            fuigo_computer_hub_sdk::ClientError::AuthError("token rejected".into()).to_string(),
        );
        assert_eq!(
            classify_hub_connect_failure(&auth.to_string()),
            ErrorClass::HubAuth
        );
        let network = WorkspaceError::HubError(
            fuigo_computer_hub_sdk::ClientError::NetworkError("connection refused".into())
                .to_string(),
        );
        assert_eq!(
            classify_hub_connect_failure(&network.to_string()),
            ErrorClass::HubConnect
        );
        assert_ne!(
            hub_connect_failure_log_message(ErrorClass::HubConnect),
            WORKSPACE_HUB_AUTH_FAILED_MARKER
        );
    }
    #[test]
    fn classify_hub_connect_non_auth_is_hub_connect() {
        assert_eq!(
            classify_hub_connect_failure("hub error: network error: connection refused"),
            ErrorClass::HubConnect
        );
        assert_eq!(
            classify_hub_connect_failure("hub error: protocol error: bad hello"),
            ErrorClass::HubConnect
        );
        assert_eq!(
            classify_hub_connect_failure("failed to create workspace: disk full"),
            ErrorClass::Unknown
        );
    }
    #[test]
    fn hub_auth_marker_is_stable_literal() {
        assert_eq!(
            WORKSPACE_HUB_AUTH_FAILED_MARKER,
            "workspace hub auth failed"
        );
    }
    #[test]
    fn hub_connect_error_detail_strips_hub_error_prefix() {
        let err = WorkspaceError::HubError("handshake auth failed: HTTP 401".into());
        assert_eq!(
            hub_connect_error_detail(&err.to_string()),
            "handshake auth failed: HTTP 401"
        );
        let other = WorkspaceError::HubError("network error: timeout".into());
        assert_eq!(
            hub_connect_error_detail(&other.to_string()),
            "network error: timeout"
        );
    }
    /// Install a capturing tracing subscriber for the duration of an async report; returns emitted event messages.
    async fn report_with_captured_messages(
        handle: &DiagHandle,
        err: &WorkspaceError,
    ) -> (Duration, Vec<String>) {
        use std::sync::{Arc, Mutex};
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::{Context, SubscriberExt as _};
        use tracing_subscriber::{Layer, Registry};
        #[derive(Default)]
        struct MsgVisitor {
            message: Option<String>,
        }
        impl Visit for MsgVisitor {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = Some(format!("{value:?}").trim_matches('"').to_owned());
                }
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                if field.name() == "message" {
                    self.message = Some(value.to_owned());
                }
            }
        }
        struct CaptureLayer {
            msgs: Arc<Mutex<Vec<String>>>,
        }
        impl<S: tracing::Subscriber> Layer<S> for CaptureLayer {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                let mut v = MsgVisitor::default();
                event.record(&mut v);
                if let Some(msg) = v.message {
                    self.msgs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(msg);
                }
            }
        }
        let msgs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Registry::default().with(CaptureLayer { msgs: msgs.clone() });
        let _guard = tracing::subscriber::set_default(subscriber);
        let start = tokio::time::Instant::now();
        report_hub_connect_failure(handle, err).await;
        let elapsed = start.elapsed();
        let messages = msgs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        (elapsed, messages)
    }
    #[tokio::test(start_paused = true)]
    async fn report_hub_connect_failure_sets_ready_failed_auth_and_dwells() {
        let handle = DiagHandle::new(Some("nonce-auth".to_owned()));
        let bound = diag_server::serve(diag_server::DiagListener::Tcp(0), handle.clone(), None)
            .await
            .expect("bind");
        let port = bound.port.expect("tcp port");
        let err = WorkspaceError::HubError("handshake auth failed: HTTP 401".into());
        let (elapsed, messages) = report_with_captured_messages(&handle, &err).await;
        assert_eq!(elapsed, HUB_CONNECT_FAILED_DWELL);
        assert!(
            messages
                .iter()
                .any(|m| m == WORKSPACE_HUB_AUTH_FAILED_MARKER),
            "auth path must emit marker, got {messages:?}"
        );
        let response = reqwest::get(format!("http://127.0.0.1:{port}/ready"))
            .await
            .expect("request");
        assert_eq!(response.status().as_u16(), 503);
        let body: serde_json::Value = response.json().await.expect("json");
        assert_eq!(body["state"], "failed");
        assert_eq!(body["error_class"], "hub_auth");
        assert_eq!(body["error_detail"], "handshake auth failed: HTTP 401");
        assert_eq!(body["launch_id"], "nonce-auth");
    }
    /// The `/ready` failure detail is scrubbed of credentials this process sent, like its logs.
    #[tokio::test(start_paused = true)]
    async fn report_hub_connect_failure_scrubs_the_ready_detail() {
        let secret = "ready-scrub-Zq81xVm4Pt";
        fuigo_secrets::sent_credentials::record(secret);
        let handle = DiagHandle::new(None);
        let bound = diag_server::serve(diag_server::DiagListener::Tcp(0), handle.clone(), None)
            .await
            .expect("bind");
        let port = bound.port.expect("tcp port");
        let err = WorkspaceError::HubError(format!("network error: bearer {secret} refused"));
        let _ = report_with_captured_messages(&handle, &err).await;
        let response = reqwest::get(format!("http://127.0.0.1:{port}/ready"))
            .await
            .expect("request");
        let body: serde_json::Value = response.json().await.expect("json");
        let detail = body["error_detail"].as_str().unwrap_or_default();
        assert!(!detail.contains(secret), "{detail}");
        assert!(detail.contains("refused"), "{detail}");
    }
    #[tokio::test(start_paused = true)]
    async fn report_hub_connect_failure_sets_ready_failed_hub_connect() {
        let handle = DiagHandle::new(None);
        let bound = diag_server::serve(diag_server::DiagListener::Tcp(0), handle.clone(), None)
            .await
            .expect("bind");
        let port = bound.port.expect("tcp port");
        let err = WorkspaceError::HubError("network error: connection refused".into());
        let (elapsed, messages) = report_with_captured_messages(&handle, &err).await;
        assert_eq!(elapsed, HUB_CONNECT_FAILED_DWELL);
        assert!(
            messages
                .iter()
                .any(|m| m == "failed to connect workspace to hub"),
            "non-auth path must emit connect failure line, got {messages:?}"
        );
        assert!(
            messages
                .iter()
                .all(|m| m != WORKSPACE_HUB_AUTH_FAILED_MARKER),
            "non-auth path must not emit auth marker, got {messages:?}"
        );
        let response = reqwest::get(format!("http://127.0.0.1:{port}/ready"))
            .await
            .expect("request");
        assert_eq!(response.status().as_u16(), 503);
        let body: serde_json::Value = response.json().await.expect("json");
        assert_eq!(body["state"], "failed");
        assert_eq!(body["error_class"], "hub_connect");
        assert_eq!(body["error_detail"], "network error: connection refused");
    }
    /// `--hub-url` has no default: parsing without it succeeds (so `--capabilities` still
    /// works as a probe) but no hub is named. Upstream defaulted to its vendor's hub.
    /// (Inspects `Debug` output only, so it compiles against the pre-fix `String` too.)
    #[test]
    fn hub_url_has_no_vendor_default() {
        let args = Args::try_parse_from(["fuigo-workspace-server"]).unwrap();
        let rendered = format!("{:?}", args.hub_url);
        assert!(
            !rendered.contains("grok.com"),
            "--hub-url defaulted to a vendor host: {rendered}"
        );
    }
    /// Typed: the value is absent, and the run-time check names the flag instead of
    /// dialling a hub nobody configured; a given value passes through verbatim.
    #[test]
    fn hub_url_is_required_at_run_time() {
        let args = Args::try_parse_from(["fuigo-workspace-server"]).unwrap();
        assert_eq!(args.hub_url, None);
        let err = require_hub_url(args.hub_url.as_deref()).expect_err("no hub, no run");
        assert!(err.to_string().contains("--hub-url is required"), "{err}");
        assert!(require_hub_url(Some("")).is_err(), "empty counts as unset");
        let args = Args::try_parse_from([
            "fuigo-workspace-server",
            "--hub-url",
            "wss://hub.example.test/v1",
        ])
        .unwrap();
        assert_eq!(
            require_hub_url(args.hub_url.as_deref()).unwrap(),
            "wss://hub.example.test/v1"
        );
    }
    /// The pre-daemonize check covers BOTH failures the user can make on this flag, so
    /// neither can end up in a forked daemon's log file. Where it is called from is pinned by
    /// `tests/workspace_server_cli.rs`, which runs the real binary.
    #[test]
    fn validate_before_daemonize_rejects_missing_and_malformed_hub_urls() {
        let missing = Args::try_parse_from(["fuigo-workspace-server"]).unwrap();
        let err = validate_before_daemonize(&missing).expect_err("no hub, no run");
        assert!(err.to_string().contains("--hub-url is required"), "{err}");
        let malformed =
            Args::try_parse_from(["fuigo-workspace-server", "--hub-url", "not a url"]).unwrap();
        let err = validate_before_daemonize(&malformed).expect_err("unparseable hub");
        assert!(err.to_string().contains("invalid --hub-url"), "{err}");
        let good = Args::try_parse_from([
            "fuigo-workspace-server",
            "--hub-url",
            "wss://hub.example.test/v1",
        ])
        .unwrap();
        assert_eq!(
            validate_before_daemonize(&good).unwrap().as_str(),
            "wss://hub.example.test/v1"
        );
    }
    #[test]
    fn capabilities_flag_parses_and_defaults_off() {
        let args = Args::try_parse_from(["fuigo-workspace-server"]).unwrap();
        assert!(!args.capabilities);
        let args = Args::try_parse_from(["fuigo-workspace-server", "--capabilities"]).unwrap();
        assert!(args.capabilities);
    }
    #[test]
    fn project_lsp_trust_defaults_off_and_is_opt_in() {
        unsafe { std::env::remove_var("FUIGO_WORKSPACE_PROJECT_LSP_TRUSTED") };
        let args = Args::try_parse_from(["fuigo-workspace-server"]).unwrap();
        assert!(!args.project_lsp_trusted);
        let args =
            Args::try_parse_from(["fuigo-workspace-server", "--project-lsp-trusted", "true"])
                .unwrap();
        assert!(args.project_lsp_trusted);
    }
    #[test]
    fn capabilities_manifest_shape() {
        let value = serde_json::to_value(CAPABILITIES).unwrap();
        assert_eq!(value, serde_json::json!({"diag": true}));
    }
    #[test]
    fn capabilities_probe_of_legacy_binary_exits_nonzero() {
        /// A stand-in for the Args of a binary predating `--capabilities`.
        #[derive(Debug, Parser)]
        struct LegacyArgs {
            #[arg(long)]
            daemonize: bool,
        }
        let err = LegacyArgs::try_parse_from(["fuigo-workspace-server", "--capabilities"])
            .expect_err("a legacy binary must reject the flag");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        assert_ne!(
            err.exit_code(),
            0,
            "the probe relies on a non-zero exit distinguishing legacy binaries"
        );
    }
    #[test]
    fn daemonize_defaults_are_inert() {
        let args = Args::try_parse_from(["fuigo-workspace-server"]).unwrap();
        assert!(!args.daemonize);
        assert!(!args.oom_protect);
        assert_eq!(args.log_file, PathBuf::from(daemonize::DEFAULT_LOG_PATH));
        assert_eq!(
            args.pid_file,
            PathBuf::from(daemonize::DEFAULT_PIDFILE_PATH)
        );
        assert_eq!(args.ready_file, None);
    }
    #[test]
    fn should_set_reset_child_oom_truth_table() {
        assert!(!should_set_reset_child_oom(false, false));
        assert!(should_set_reset_child_oom(true, false));
        assert!(should_set_reset_child_oom(false, true));
        assert!(should_set_reset_child_oom(true, true));
    }
    #[test]
    fn oom_protect_log_active_truth_table() {
        assert!(oom_protect_log_active(Some(true), false));
        assert!(!oom_protect_log_active(Some(false), true));
        assert!(oom_protect_log_active(None, true));
        assert!(!oom_protect_log_active(None, false));
    }
    #[test]
    fn oom_protect_flag_parses() {
        let args = Args::try_parse_from(["fuigo-workspace-server", "--oom-protect"]).unwrap();
        assert!(args.oom_protect);
    }
    #[test]
    fn ready_file_is_accepted_as_a_deprecated_no_op() {
        let args = Args::try_parse_from(["fuigo-workspace-server", "--ready-file", "/tmp/x.ready"])
            .unwrap();
        assert_eq!(args.ready_file, Some(PathBuf::from("/tmp/x.ready")));
    }
    #[test]
    fn invalid_server_id_produces_the_marker_line() {
        for bad in ["auto:tool:x", ""] {
            let msg = server_id_startup_error(bad)
                .unwrap_or_else(|| panic!("server id {bad:?} must be rejected"));
            assert!(
                msg.starts_with(INVALID_SERVER_ID_MARKER),
                "startup error must START with the greppable marker prefix: {msg}"
            );
        }
        assert_eq!(server_id_startup_error("session-abc-123"), None);
    }
    #[test]
    fn argv_rejection_exit_code_is_distinct_from_server_id_exit_code() {
        let err = Args::try_parse_from(["fuigo-workspace-server", "--flag-from-the-future"])
            .err()
            .expect("unknown argv must be rejected");
        assert_eq!(err.exit_code(), 2, "clap argv rejection exits 2");
        assert_ne!(err.exit_code(), EXIT_SERVER_ID_INVALID);
        assert_ne!(EXIT_SERVER_ID_INVALID, 0);
        assert_ne!(EXIT_SERVER_ID_INVALID, 1);
    }
    #[test]
    fn preview_defaults_are_inert() {
        let args = Args::try_parse_from(["fuigo-workspace-server"]).unwrap();
        assert!(!args.preview.preview_enabled);
        let cfg = args
            .preview
            .into_preview_args(PathBuf::from("/workspace"), None);
        assert!(!cfg.enabled);
        assert!(
            cfg.to_argv().is_empty(),
            "an inert config forwards no proxy args"
        );
    }
    #[test]
    fn preview_flags_parse_and_lower_to_supervisor_config() {
        let args = Args::try_parse_from([
            "fuigo-workspace-server",
            "--preview-enabled",
            "--preview-port",
            "6014",
            "--preview-control-port",
            "6015",
            "--preview-visibility",
            "public",
            "--preview-instance-suffix",
            ".inst.example",
            "--preview-auth-redirect",
            "https://grok.com/preview-auth",
            "--preview-allow-public",
            "--preview-workspace-server-port",
            "8470",
        ])
        .unwrap();
        assert!(args.preview.preview_enabled);
        let cfg = args
            .preview
            .into_preview_args(PathBuf::from("/workspace"), None);
        assert!(cfg.enabled);
        assert_eq!(cfg.port, Some(6014));
        assert_eq!(cfg.control_port, Some(6015));
        assert_eq!(cfg.visibility, Some(PreviewVisibility::Public));
        assert_eq!(cfg.instance_suffix.as_deref(), Some(".inst.example"));
        assert_eq!(
            cfg.auth_redirect.as_deref(),
            Some("https://grok.com/preview-auth")
        );
        assert!(cfg.allow_public);
        assert_eq!(cfg.workspace_server_port, Some(8470));
        assert_eq!(cfg.workspace_dir, PathBuf::from("/workspace"));
        assert_eq!(
            cfg.to_argv(),
            vec![
                "--preview-port",
                "6014",
                "--control-port",
                "6015",
                "--visibility",
                "public",
                "--instance-suffix",
                ".inst.example",
                "--auth-redirect",
                "https://grok.com/preview-auth",
                "--allow-public",
                "--workspace-server-port",
                "8470",
            ],
        );
    }
    #[test]
    fn preview_visibility_rejects_invalid_value() {
        let err = Args::try_parse_from([
            "fuigo-workspace-server",
            "--preview-enabled",
            "--preview-visibility",
            "nobody",
        ])
        .err()
        .expect("an invalid --preview-visibility must be rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
    }
    #[test]
    fn preview_visibility_owner_parses_and_lowers() {
        let args = Args::try_parse_from([
            "fuigo-workspace-server",
            "--preview-enabled",
            "--preview-visibility",
            "owner",
        ])
        .unwrap();
        let cfg = args
            .preview
            .into_preview_args(PathBuf::from("/workspace"), None);
        assert_eq!(cfg.visibility, Some(PreviewVisibility::Owner));
        assert_eq!(cfg.to_argv(), vec!["--visibility", "owner"]);
    }
    /// The scraper reports through `PreviewActivitySink`, so this adapter is the only place the preview signal meets the tracker's idle accounting.
    /// The scraper's own behavior is tested in `fuigo-workspace-daemon`, and the tracker's in `fuigo_workspace::activity`.
    /// This test covers only the adapter.
    #[test]
    fn tracker_sink_forwards_every_signal_to_the_activity_tracker() {
        use fuigo_workspace::activity::ActivityTracker;
        let tracker = std::sync::Arc::new(ActivityTracker::new());
        let sink = TrackerSink(std::sync::Arc::clone(&tracker));
        assert_eq!(
            sink.preview_activity_window_ms(),
            tracker.preview_activity_window_ms()
        );
        sink.set_preview_attached(2, 1);
        assert_eq!(tracker.preview_ws_tunnels_open(), 2);
        assert!(tracker.snapshot().idle_since_ms.is_none());
        sink.set_preview_attached(0, 0);
        assert_eq!(tracker.preview_ws_tunnels_open(), 0);
        sink.note_preview_routed_activity();
        assert!(tracker.snapshot().idle_since_ms.is_none());
        sink.note_preview_status_activity();
        assert!(tracker.snapshot().idle_since_ms.is_none());
    }

    /// A failed apply refuses where the boundary is required and otherwise only warns and goes on.
    #[test]
    fn a_failed_sandbox_apply_refuses_only_where_the_boundary_is_required() {
        let error = anyhow::anyhow!("no bwrap");
        let refused = sandbox_apply_failure("minimal", true, &error).unwrap_err();
        assert!(
            refused.to_string().contains("refusing to start"),
            "{refused}"
        );
        sandbox_apply_failure("strict", false, &error).expect("warn and continue");
    }
}
