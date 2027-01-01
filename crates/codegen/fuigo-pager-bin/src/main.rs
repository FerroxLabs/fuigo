#![allow(
    unused_imports,
    unused_variables,
    unused_mut,
    unreachable_code,
    dead_code
)]
// CLI output goes through `fuigo_tty_utils::cli_println!`/`cli_print!`: a raw `println!` panics when
// stdout's reader is gone and `panic = "abort"` makes that a SIGABRT (R060). Build scripts and the
// best-effort macros themselves are the only places that write stdout directly.
#![deny(clippy::print_stdout)]
// Diagnostics go through `fuigo_tty_utils::cli_eprintln!`/`cli_eprint!` for the same reason: a raw
// `eprintln!` (or `dbg!`) panics when fd 2 is a dead pipe, a closed pane or a full disk (R070).
// Denied outside tests, where a failed harness stderr is not a shipped crash.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::dbg_macro))]
#[cfg(all(feature = "jemalloc", unix))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
#[cfg(all(feature = "jemalloc", feature = "release-dist", unix))]
mod jemalloc_malloc_conf {
    /// jemalloc looks up `extern const char *malloc_conf`, a thin pointer, not a Rust `&[u8]` fat pointer.
    #[repr(transparent)]
    struct MallocConfPtr(*const u8);
    unsafe impl Sync for MallocConfPtr {}
    static CONF: [u8; 63] = *b"prof:true,prof_active:false,lg_prof_sample:19,prof_final:false\0";
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    #[used]
    #[unsafe(export_name = "malloc_conf")]
    static MALLOC_CONF: MallocConfPtr = MallocConfPtr(CONF.as_ptr());
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    #[used]
    #[unsafe(export_name = "_rjem_malloc_conf")]
    static MALLOC_CONF: MallocConfPtr = MallocConfPtr(CONF.as_ptr());
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod start_env;
use anyhow::Result;
use fuigo_pager::app::{
    AgentCmd, Command, EARLY_PREFETCH_WAIT, HeadlessArgs, LeaderMgmtArgs, LeaderMgmtCommand,
    LeaderMode, LeaderTargetArgs, PagerArgs, resolve_leader_mode, resolve_use_leader,
    warn_leader_disabled_by_sandbox,
};
use fuigo_pager::app::{WorkspaceMgmtArgs, WorkspaceMgmtCommand, WorkspaceStartArgs};
use fuigo_pager::client_identity::PAGER_CLIENT_VERSION;
use fuigo_pager::headless::{HeadlessOutcome, OutputFormat};
use fuigo_shell::agent::app::{run_headless, run_leader, run_stdio_agent};
use fuigo_shell::agent::config::Config as AgentConfig;
use fuigo_shell::leader::{
    ClientCapabilities, ClientMode, ControlCommand, LeaderCapabilities, LeaderDescriptor,
    LeaderRegistration, LeaderTarget, leader_is_older_than,
};
use fuigo_shell::leader::{
    ControlPayload, LeaderClient, LeaderEnvUrls, connect_or_spawn, socket_path_for_ws_url,
};
use fuigo_telemetry::process_info::{
    Entrypoint, Interactivity, ProcessIdentity, ReleaseChannel, set_identity, set_release_channel,
};
use std::io::{IsTerminal as _, Write as _};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use tokio_util::sync::CancellationToken;
fn process_identity(command: Option<&Command>, is_interactive: bool) -> Option<ProcessIdentity> {
    use fuigo_telemetry::process_info::LeaderMode::Standalone;
    let (entrypoint, interactivity) = match command {
        Some(Command::Agent(_)) => return None,
        Some(Command::Dashboard | Command::GenerateRule { .. }) => return None,
        Some(Command::Login { .. }) => (Entrypoint::Cli, Interactivity::Interactive),
        Some(
            Command::About { .. }
            | Command::Inspect { .. }
            | Command::Doctor(_)
            | Command::Leader(_)
            | Command::Logout { .. }
            | Command::Mcp(_)
            | Command::Plugin(_)
            | Command::Memory(_)
            | Command::Models { .. }
            | Command::Sessions(_)
            | Command::Usage(_)
            | Command::Setup { .. }
            | Command::Share(_)
            | Command::Wrap(_)
            | Command::Export(_)
            | Command::Trace(_)
            | Command::Update { .. }
            | Command::Version { .. }
            | Command::Completions { .. }
            | Command::Worktree(_)
            | Command::DiskUsage(_)
            | Command::Policy(_)
            | Command::Remote(_)
            | Command::Workspace(_),
        ) => (Entrypoint::Cli, Interactivity::Unattended),
        None if is_interactive => return None,
        None => (Entrypoint::Headless, Interactivity::Unattended),
    };
    Some(ProcessIdentity {
        entrypoint,
        leader: Standalone,
        interactivity,
    })
}
/// What `fuigo update` does about the startup sandbox.
#[derive(Debug, PartialEq, Eq)]
enum UpdateSandbox {
    /// Not an update, or no special handling: install the sandbox as usual.
    Apply,
    /// Update runs unconfined, like `fuigo wrap`: it must write the install under the Fuigo home.
    Skip,
    /// Already running confined (re-exec'd inside the sandbox): an update would inherit the confinement and fail.
    RefuseConfined,
}
fn update_sandbox_plan(command: Option<&Command>, inside_bwrap: bool) -> UpdateSandbox {
    match command {
        Some(Command::Update { check: true, .. }) => UpdateSandbox::Skip,
        Some(Command::Update { .. }) if inside_bwrap => UpdateSandbox::RefuseConfined,
        Some(Command::Update { .. }) => UpdateSandbox::Skip,
        // Sign-in and sign-out write `auth.json` under the Fuigo home, which strict and minimal make read-only.
        Some(Command::Login { .. } | Command::Logout { .. }) => UpdateSandbox::Skip,
        _ => UpdateSandbox::Apply,
    }
}
/// True when this command later boots an agent (`spawn_fuigo_shell` / agent subcommand) that heals managed policy after `apply_sandbox`.
fn command_needs_pre_sandbox_policy_heal(command: Option<&Command>) -> bool {
    match command {
        None
        | Some(Command::Agent(_))
        | Some(Command::Dashboard | Command::GenerateRule { .. })
        | Some(Command::Models { .. })
        | Some(Command::Worktree(_)) => true,
        Some(
            Command::About { .. }
            | Command::Inspect { .. }
            | Command::Doctor(_)
            | Command::Leader(_)
            | Command::Logout { .. }
            | Command::Login { .. }
            | Command::Mcp(_)
            | Command::Plugin(_)
            | Command::Memory(_)
            | Command::Sessions(_)
            | Command::Usage(_)
            | Command::Setup { .. }
            | Command::Share(_)
            | Command::Wrap(_)
            | Command::Export(_)
            | Command::Trace(_)
            | Command::Update { .. }
            | Command::Version { .. }
            | Command::Completions { .. }
            | Command::DiskUsage(_)
            | Command::Policy(_)
            | Command::Remote(_)
            | Command::Workspace(_),
        ) => false,
    }
}
use fuigo_update::{UpdateConfig, auto_update, enforce_version_policy_or_exit};
use std::env;
/// Apply headless args to an existing config, only overriding values that are explicitly set.
/// Unset args leave the environment defaults in place.
fn apply_headless_args_to_config(args: &HeadlessArgs, config: &mut AgentConfig) {
    apply_headless_url_args(args, &mut config.fuigo_com_config);
}
/// [`apply_headless_args_to_config`] on the relay URLs alone.
fn apply_headless_url_args(args: &HeadlessArgs, config: &mut fuigo_shell::auth::FuigoComConfig) {
    if let Some(v) = &args.fuigo_ws_origin {
        config.fuigo_ws_origin = v.clone();
    }
    if let Some(v) = &args.fuigo_ws_url {
        config.fuigo_ws_url = v.clone();
    }
}
/// Apply global endpoint CLI args to an existing config.
fn apply_agent_endpoint_args(agent_args: &fuigo_pager::app::AgentArgs, config: &mut AgentConfig) {
    if let Some(v) = &agent_args.cli_chat_proxy_base_url {
        config.endpoints.cli_chat_proxy_base_url = Some(v.clone());
    }
    if let Some(v) = &agent_args.fuigo_api_base_url {
        config.endpoints.fuigo_api_base_url = v.clone();
        // The browser sign-in gate reads the disk config, which the flag does not touch.
        fuigo_shell::auth::flux_signin::set_api_base_override(v);
    }
}
/// Resolve --agent-profile path: canonicalize and verify the file exists.
fn resolve_agent_profile_path(path: &std::path::Path) -> std::path::PathBuf {
    match dunce::canonicalize(path) {
        Ok(abs) if abs.is_file() => abs,
        Ok(abs) => {
            fuigo_tty_utils::cli_eprintln!(
                "error: --agent-profile path is not a file: {}",
                fuigo_tty_utils::untrusted(abs.display())
            );
            std::process::exit(1);
        }
        Err(e) => {
            fuigo_tty_utils::cli_eprintln!(
                "error: --agent-profile path '{}': {}",
                fuigo_tty_utils::untrusted(path.display()),
                fuigo_tty_utils::untrusted(e)
            );
            std::process::exit(1);
        }
    }
}
/// The warning for a `--bind` that is not loopback, or `None` for a loopback bind.
/// The server speaks plain `ws://` with no TLS, so on a reachable address anyone on the network path sees the
/// secret (it can travel in the URL) and can then drive the agent as this user.
fn serve_bind_warning(bind_addr: SocketAddr) -> Option<String> {
    if bind_addr.ip().is_loopback() {
        return None;
    }
    Some(format!(
        "WARNING: binding {bind_addr}, which is not a loopback address. The agent server uses plain ws:// \
         (no TLS), so the secret and every prompt, tool call and file write cross the network in cleartext and \
         anyone who can reach this address and learns the secret controls this agent as you. Use 127.0.0.1 \
         (the default) with an SSH tunnel or a TLS-terminating proxy instead."
    ))
}

/// Print startup information for the serve command.
fn print_serve_startup_info(bind_addr: SocketAddr, secret: &str) {
    if let Some(warning) = serve_bind_warning(bind_addr) {
        fuigo_tty_utils::cli_eprintln!();
        fuigo_tty_utils::cli_eprintln!("   {warning}");
    }
    fuigo_tty_utils::cli_eprintln!();
    fuigo_tty_utils::cli_eprintln!("   Fuigo agent server starting...");
    fuigo_tty_utils::cli_eprintln!();
    fuigo_tty_utils::cli_eprintln!("   Address:  {}:{}", bind_addr.ip(), bind_addr.port());
    fuigo_tty_utils::cli_eprintln!("   Secret:   {}", fuigo_tty_utils::untrusted(secret));
    fuigo_tty_utils::cli_eprintln!();
    fuigo_tty_utils::cli_eprintln!(
        "   WebSocket URL: ws://{}/ws?server-key={}",
        bind_addr,
        fuigo_tty_utils::untrusted(secret)
    );
    fuigo_tty_utils::cli_eprintln!();
}
/// Entrypoint tag for `fuigo -p`; keys the quiet stderr default in `init_tracing_simple`.
const HEADLESS_ENTRYPOINT: &str = "headless";
/// Initialize simple tracing for non-TUI agent modes.
/// The stderr log layer. tracing-subscriber 0.3.23 escapes ESC, BEL, BS, FF, DEL and C1 in messages and field values
/// (its `EscapeGuard`) in a message but not in a `%` field, and never CR, LF, line separators or bidi controls, so each record also goes through
/// [`fuigo_tty_utils::scrub_log_record`] (every escape is dropped; the layer is built with `with_ansi(false)`). A field recorded with `%` is NOT
/// escaped by 0.3.23 (a test pins this), so the record filter is what stops an OSC or erase there.
fn stderr_log_layer<S, W>(
    make_writer: impl Fn() -> W + 'static,
) -> tracing_subscriber::fmt::Layer<
    S,
    tracing_subscriber::fmt::format::DefaultFields,
    tracing_subscriber::fmt::format::Format,
    impl Fn() -> LogRecordWriter<W> + 'static,
>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    W: std::io::Write,
{
    tracing_subscriber::fmt::layer()
        .with_target(false)
        // No style at all (round S5, L4): the formatter's own faint/reset/colour are not emitted, so no ESC in a record
        // can be the formatter's and `scrub_log_record` drops every one.
        .with_ansi(false)
        .log_internal_errors(false)
        .with_writer(move || LogRecordWriter(make_writer()))
}

/// Applies [`fuigo_tty_utils::scrub_log_record`] to each record the fmt layer writes (one `write` call per event).
struct LogRecordWriter<W>(W);

impl<W: std::io::Write> std::io::Write for LogRecordWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        self.0
            .write_all(fuigo_tty_utils::scrub_log_record(&text).as_bytes())?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn init_tracing_simple(app_entrypoint: &'static str) {
    use fuigo_telemetry::debug_log::RMCP_SSE_NOISE_TARGET;
    use tracing_subscriber::{EnvFilter, Layer as _, fmt, layer::SubscriberExt as _};
    let default_filter = if app_entrypoint == HEADLESS_ENTRYPOINT {
        "off"
    } else {
        "error"
    };
    let env_filter = match EnvFilter::try_from_default_env() {
        Ok(filter) => filter.add_directive(
            format!("{RMCP_SSE_NOISE_TARGET}=error")
                .parse()
                .expect("static rmcp directive must parse"),
        ),
        Err(_) => EnvFilter::new(default_filter),
    };
    // `log_internal_errors(false)`: when the writer fails, tracing-subscriber reports that with
    // a raw `eprintln!`; here the writer IS stderr, so a dead fd 2 would turn the first logged
    // error into a panic (SIGABRT under `panic = "abort"`). It is the layer's default today;
    // pinned so a dependency bump cannot bring the abort back.
    let fmt_layer = stderr_log_layer(|| {
        // P70b: a log sink; credentials this process sent upstream are replaced (exact match).
        fuigo_telemetry::sent_credentials::ScrubWriter::new(std::io::stderr())
    });
    let registry = tracing_subscriber::registry()
        .with(fmt_layer.with_filter(env_filter))
        .with(fuigo_telemetry::sampling_log::layer())
        .with(fuigo_telemetry::span_profile::layer(app_entrypoint))
        .with(fuigo_telemetry::instrumentation::layer())
        .with(fuigo_telemetry::hooks_log::layer())
        .with(fuigo_telemetry::otel_layer::build_otel_layer(
            fuigo_telemetry::otel_layer::OtelClientInfo {
                client_name: "fuigo-pager",
                client_version: fuigo_version::VERSION,
                service_version: env!("VERSION_WITH_COMMIT"),
                app_entrypoint,
            },
            fuigo_shell::auth::credential_provider::build_default_otel_layer_config(),
        ));
    fuigo_telemetry::debug_log::install_firehose(registry, app_entrypoint);
    fuigo_telemetry::external::init(fuigo_shell::agent::config::resolve_external_otel_config(
        fuigo_telemetry::external::config::ExternalClientInfo {
            service_version: env!("VERSION_WITH_COMMIT").to_owned(),
            client_version: fuigo_version::VERSION.to_owned(),
            app_entrypoint: app_entrypoint.to_owned(),
        },
    ));
}
/// `fuigo setup`: rendering and exit codes only; fetch logic lives in `fuigo_shell::managed_config`.
/// `json` prints the served configuration instead of installing it.
#[tracing::instrument(level = "debug", skip_all)]
async fn run_setup_command(json: bool) {
    use fuigo_shell::managed_config::{self, SetupOutcome};
    if !managed_config::has_principal() {
        let key_line = if cfg!(unix) {
            "  export FUIGO_DEPLOYMENT_KEY=<your-key>"
        } else {
            "  $env:FUIGO_DEPLOYMENT_KEY=\"<your-key>\""
        };
        // Best-effort: fd 2 may be a closed terminal pane, and a raw stderr print panics on a
        // failed write (SIGABRT under `panic = "abort"`).
        let report = format!(
            "No deployment key or team sign-in found.\n\n\
             To install managed configuration, sign in with a team using `fuigo login`,\n\
             or set a deployment key:\n\n\
             {key_line}\n  fuigo setup\n\n\
             Or add the key to ~/.fuigo/config.toml:\n\n\
             \x20 [endpoints]\n  deployment_key = \"<your-key>\"\n\n\
             If you don't have a deployment key, contact your organization's Fuigo administrator."
        );
        fuigo_tty_utils::cli_eprintln!("{report}");
        std::process::exit(1);
    }
    if json {
        match managed_config::fetch_setup_report().await {
            Ok(report) => {
                let out = serde_json::to_string_pretty(&report)
                    .expect("setup report has no non-serializable values");
                fuigo_tty_utils::cli_println!("{out}");
                if !report.configured {
                    fuigo_tty_utils::cli_eprintln!(
                        "Your team doesn't have a managed configuration yet."
                    );
                }
            }
            Err(e) => {
                fuigo_tty_utils::cli_eprintln!(
                    "Couldn't fetch managed configuration. {}",
                    fuigo_tty_utils::untrusted(e)
                );
                std::process::exit(1);
            }
        }
        return;
    }
    match managed_config::run_setup().await {
        SetupOutcome::Installed => fuigo_tty_utils::cli_eprintln!("Applied managed configuration."),
        SetupOutcome::NothingConfigured => {
            fuigo_tty_utils::cli_eprintln!("Your team doesn't have a managed configuration yet.");
        }
        SetupOutcome::Skipped => {
            fuigo_tty_utils::cli_eprintln!(
                "Managed configuration was not applied this run (another process held the apply lock, or the credential changed during the fetch). Run `fuigo setup` again."
            );
        }
        SetupOutcome::Staged => {
            fuigo_tty_utils::cli_eprintln!(
                "Managed configuration update verified; it takes effect the next time Fuigo starts."
            );
        }
        SetupOutcome::Failed(e) => {
            fuigo_tty_utils::cli_eprintln!(
                "Couldn't apply managed configuration. {}",
                fuigo_tty_utils::untrusted(e)
            );
            std::process::exit(1);
        }
    }
}
#[tracing::instrument(level = "debug", skip_all)]
async fn run_leader_mgmt(args: LeaderMgmtArgs) -> Result<()> {
    match args.command {
        LeaderMgmtCommand::Kill => kill_leaders().await,
        LeaderMgmtCommand::List { json } => {
            let leaders = fuigo_shell::leader::discover_leaders().await;
            if json {
                let payload: Vec<_> = leaders.iter().map(leader_descriptor_json).collect();
                fuigo_tty_utils::cli_println!(
                    "{}",
                    serde_json::to_string(&serde_json::Value::Array(payload))?
                );
            } else if leaders.is_empty() {
                fuigo_tty_utils::cli_println!("No leader candidates found.");
            } else {
                for d in &leaders {
                    print_leader_descriptor(d);
                }
            }
            Ok(())
        }
        LeaderMgmtCommand::Info { target, json } => {
            let (descriptor, client) = connect_to_leader(&target).await?;
            let info = match ensure_control_caps(client.registration()) {
                Ok(_) => client
                    .send_control(ControlCommand::GetLeaderInfo)
                    .await
                    .ok()
                    .and_then(|r| r.ok()),
                Err(_) => None,
            };
            if json {
                let payload = leader_info_json(&descriptor, client.registration(), info.as_ref())?;
                fuigo_tty_utils::cli_println!("{}", serde_json::to_string(&payload)?);
            } else if let Some(info) = info {
                fuigo_tty_utils::cli_println!("{info:#?}");
            } else {
                print_leader_descriptor(&descriptor);
                fuigo_tty_utils::cli_eprintln!(
                    "  (detailed info unavailable — leader does not advertise control capabilities)"
                );
            }
            client.cancel();
            Ok(())
        }
    }
}
#[tracing::instrument(level = "debug", skip_all)]
async fn kill_leaders() -> Result<()> {
    let leaders = fuigo_shell::leader::discover_leaders().await;
    if leaders.is_empty() {
        fuigo_tty_utils::cli_eprintln!("No leader candidates found.");
        return Ok(());
    }
    let mut killed = 0u32;
    #[cfg_attr(windows, allow(unused_mut))]
    let mut cleaned = 0u32;
    for d in &leaders {
        use fuigo_shell::leader::{LeaderKillPlan, leader_kill_plan};
        let plan = leader_kill_plan(cfg!(windows), d.live_info.is_some(), leader_pid(d));
        match plan {
            LeaderKillPlan::CannotIdentify => {
                if !cfg!(windows) {
                    continue; // unix: no pid known, nothing to say (unchanged)
                }
                fuigo_tty_utils::cli_eprintln!(
                    "  A Fuigo background process could not be identified safely, so it was not stopped. Close the other Fuigo windows to let it exit."
                );
                if let Some(ref lock) = d.lock_path {
                    fuigo_tty_utils::cli_eprintln!(
                        "  Its lock file is {}",
                        fuigo_tty_utils::untrusted(lock.display().to_string())
                    );
                }
                continue;
            }
            LeaderKillPlan::ViaPipeConnection => {
                #[cfg(windows)]
                {
                    use fuigo_shell::leader::{KillByConnection, kill_leader_by_connection};
                    let Some(ref sock) = d.socket_path else {
                        continue;
                    };
                    match kill_leader_by_connection(sock).await {
                        KillByConnection::Killed(pid) => {
                            fuigo_tty_utils::cli_eprintln!("  Killed leader PID {pid}");
                            killed += 1;
                        }
                        KillByConnection::NotAnswering => {
                            fuigo_tty_utils::cli_eprintln!(
                                "  The background process did not answer, so it was not stopped. Close the other Fuigo windows to let it exit."
                            );
                        }
                        KillByConnection::Refused => {
                            fuigo_tty_utils::cli_eprintln!(
                                "  The background process could not be identified safely as Fuigo, so it was not stopped."
                            );
                        }
                        KillByConnection::Failed(e) => {
                            fuigo_tty_utils::cli_eprintln!(
                                "  warning: failed to stop it: {}",
                                fuigo_tty_utils::untrusted(e)
                            );
                        }
                    }
                }
                continue;
            }
            LeaderKillPlan::ByPid(pid) => {
                #[cfg(not(windows))]
                {
                    if !fuigo_shell::util::is_fuigo_process(pid) {
                        if let Some(ref lock) = d.lock_path {
                            fuigo_tty_utils::cli_eprintln!(
                                "  PID {pid} is not a fuigo process, removing stale lock"
                            );
                            let _ = std::fs::remove_file(lock);
                            cleaned += 1;
                        }
                        if let Some(ref sock) = d.socket_path {
                            let _ = std::fs::remove_file(sock);
                        }
                        continue;
                    }
                    fuigo_tty_utils::cli_eprintln!("  Killing leader PID {pid}");
                    if let Err(e) = fuigo_shell::util::kill_process_by_pid(pid) {
                        fuigo_tty_utils::cli_eprintln!(
                            "  warning: failed to terminate PID {pid}: {}",
                            fuigo_tty_utils::untrusted(e)
                        );
                        continue;
                    }
                    killed += 1;
                }
                #[cfg(windows)]
                let _ = pid; // never produced on Windows
            }
        }
    }
    if killed > 0 {
        fuigo_tty_utils::cli_eprintln!("Killed {killed} leader process(es).");
    } else if cleaned > 0 {
        fuigo_tty_utils::cli_eprintln!(
            "No live leader processes found (cleaned up {cleaned} stale lock(s))."
        );
    } else {
        fuigo_tty_utils::cli_eprintln!("No live leader processes found.");
    }
    Ok(())
}
fn resolve_target(args: &LeaderTargetArgs) -> LeaderTarget {
    match args.pid {
        Some(pid) => LeaderTarget::Pid(pid),
        None => LeaderTarget::Environment(fuigo_shell::env::FuigoBuildEnvironment::Production),
    }
}
#[tracing::instrument(skip_all)]
async fn connect_to_leader(
    args: &LeaderTargetArgs,
) -> Result<(LeaderDescriptor, fuigo_shell::leader::LeaderClient)> {
    let target = resolve_target(args);
    let selection = fuigo_shell::leader::resolve_leader_target(target)
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.message))?;
    let socket_path = selection
        .socket_path()
        .ok_or_else(|| anyhow::anyhow!("resolved leader target did not include a socket path"))?;
    let client = fuigo_shell::leader::LeaderClient::connect(
        socket_path.to_path_buf(),
        "fuigo-pager-leader-cli",
        ClientMode::Stdio,
        ClientCapabilities::default(),
    )
    .await?;
    Ok((selection.descriptor, client))
}
/// Prefer the PID verified live over the socket; the lock file's PID may have been recycled.
fn leader_pid(d: &LeaderDescriptor) -> Option<u32> {
    d.live_info.as_ref().map(|li| li.pid).or(d.pid_from_lock)
}
fn print_leader_descriptor(d: &LeaderDescriptor) {
    let pid = leader_pid(d)
        .map(|p| p.to_string())
        .unwrap_or_else(|| "?".into());
    let sock = d
        .socket_path
        .as_deref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "?".into());
    let state = format!("{:?}", d.classification);
    fuigo_tty_utils::cli_eprintln!(
        "  PID {pid} ({state}) -- {}",
        fuigo_tty_utils::untrusted(sock)
    );
}
fn leader_descriptor_json(d: &LeaderDescriptor) -> serde_json::Value {
    serde_json::json!({
        "pid": leader_pid(d),
        "pidFromLock": d.pid_from_lock,
        "pidLive": d.live_info.as_ref().map(|li| li.pid),
        "classification": format!("{:?}", d.classification),
        "socketPath": d.socket_path.as_deref().map(|p| p.display().to_string()),
        "lockPath": d.lock_path.as_deref().map(|p| p.display().to_string()),
        "wsUrlSuffix": d.ws_url_suffix,
    })
}
fn leader_info_json(
    d: &LeaderDescriptor,
    reg: &LeaderRegistration,
    info: Option<&fuigo_shell::leader::ControlPayload>,
) -> Result<serde_json::Value> {
    let mut val = leader_descriptor_json(d);
    val["clientId"] = serde_json::json!(reg.client_id);
    if let Some(info) = info {
        val["info"] = serde_json::to_value(info)?;
    }
    Ok(val)
}
fn ensure_control_caps(reg: &LeaderRegistration) -> Result<&LeaderCapabilities> {
    reg.leader_capabilities
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Leader does not advertise capabilities (legacy version)"))
}
/// Env override for the `fuigo workspace` gate: any truthy value enables the command locally, a falsy one disables it.
/// Either way it bypasses the remote settings flag.
const WORKSPACE_COMMAND_ENV: &str = "FUIGO_WORKSPACE_COMMAND";
/// Resolution of the `fuigo workspace` gate.
/// `Unknown` is kept separate from `Disabled` so we don't tell the user the flag is off when the settings were never read.
/// Both fail closed, but `Unknown` earns an honest message.
#[derive(Debug, PartialEq, Eq)]
enum WorkspaceGate {
    Enabled,
    Disabled,
    Unknown,
}
/// The `FUIGO_WORKSPACE_COMMAND` override, if set (`Some(true)`/`Some(false)`); `None` defers to the remote settings flag.
fn workspace_command_env_override() -> Option<bool> {
    std::env::var(WORKSPACE_COMMAND_ENV)
        .ok()
        .map(|v| env_flag_enabled(&v))
}
/// Resolve the gate.
/// Precedence: the env override, then remote `Some(true)`, then loaded-but-off (`Disabled`), then settings-not-loaded (`Unknown`).
fn workspace_command_gate(
    env_override: Option<bool>,
    remote_settings: Option<&fuigo_shell::util::config::RemoteSettings>,
) -> WorkspaceGate {
    if let Some(enabled) = env_override {
        return if enabled {
            WorkspaceGate::Enabled
        } else {
            WorkspaceGate::Disabled
        };
    }
    match remote_settings {
        Some(rs) if rs.workspace_command_enabled.unwrap_or(false) => WorkspaceGate::Enabled,
        Some(_) => WorkspaceGate::Disabled,
        None => WorkspaceGate::Unknown,
    }
}
/// Truthy parse for fuigo on/off env vars: everything enables except the common falsy spellings (`0`, `false`, `off`, `no`, empty).
fn env_flag_enabled(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "off" | "no"
    )
}
/// Blocking fetch of remote settings via the startup prefetch path,
/// capped at the early-prefetch wait so a slow endpoint cannot stall the CLI.
fn fetch_remote_settings() -> Option<fuigo_shell::util::config::RemoteSettings> {
    fuigo_shell::agent::models::startup_prefetch::begin(None);
    fuigo_shell::agent::models::startup_prefetch::wait_settings(EARLY_PREFETCH_WAIT)
}
#[tracing::instrument(level = "debug", skip_all)]
async fn run_workspace_mgmt(args: WorkspaceMgmtArgs) -> Result<()> {
    let activates = matches!(
        &args.command,
        WorkspaceMgmtCommand::Start(_)
            | WorkspaceMgmtCommand::Restart(_)
            | WorkspaceMgmtCommand::Resume { .. }
    );
    if activates && let Some(why) = fuigo_pager::app::overlay_denies_need_no_leader() {
        anyhow::bail!(
            "`fuigo workspace` requires leader mode, which is off because {why}.\n\
             Put the rules in `[permission] deny` in ~/.fuigo/config.toml instead, and take them out of the overlay."
        );
    }
    if activates && let Some(profile) = fuigo_sandbox::requested_confinement_profile() {
        anyhow::bail!(
            "`fuigo workspace` start/restart/resume is unavailable under sandbox profile '{profile}': \
             those commands (re)activate shared-leader workspace exposure that this session cannot \
             prove is confined by that profile. Disable the profile at the source that selected it \
             (CLI, env, config, or a managed requirement)."
        );
    }
    let env_override = workspace_command_env_override();
    let remote_settings = if env_override.is_none() {
        fetch_remote_settings()
    } else {
        None
    };
    match workspace_command_gate(env_override, remote_settings.as_ref()) {
        WorkspaceGate::Enabled => {}
        WorkspaceGate::Disabled => {
            anyhow::bail!(
                "`fuigo workspace` is not enabled for this account \
             (gated by a server-side feature flag that is currently off)."
            )
        }
        WorkspaceGate::Unknown => {
            anyhow::bail!(
                "Could not load your settings for `fuigo workspace`. Check your \
             network connection (run `fuigo login` if you are signed out), then \
             try again."
            )
        }
    }
    match args.command {
        WorkspaceMgmtCommand::Start(a) => {
            workspace_start(a, false, remote_settings.or_else(fetch_remote_settings)).await
        }
        WorkspaceMgmtCommand::Restart(a) => {
            workspace_start(a, true, remote_settings.or_else(fetch_remote_settings)).await
        }
        WorkspaceMgmtCommand::Pause { target, json } => {
            workspace_control(&target, json, ControlCommand::WorkspacePause).await
        }
        WorkspaceMgmtCommand::Resume { target, json } => {
            workspace_control(&target, json, ControlCommand::WorkspaceResume).await
        }
        WorkspaceMgmtCommand::Stop { target, json } => {
            workspace_control(&target, json, ControlCommand::WorkspaceStop).await
        }
        WorkspaceMgmtCommand::Status { target, json } => {
            workspace_control(&target, json, ControlCommand::WorkspaceStatus).await
        }
    }
}
fn ensure_workspace_caps(reg: &LeaderRegistration) -> Result<()> {
    let caps = ensure_control_caps(reg)?;
    if !caps.workspace_exposure {
        anyhow::bail!(
            "the running leader does not support workspace exposure — stop the \
             leader process and re-run to pick up the new version"
        );
    }
    Ok(())
}
#[tracing::instrument(level = "debug", skip_all)]
async fn connect_workspace_control(
    agent_config: &AgentConfig,
    target: &LeaderTargetArgs,
) -> Result<LeaderClient> {
    if target.pid.is_some() {
        let (_descriptor, client) = connect_to_leader(target).await?;
        return Ok(client);
    }
    let ws_url = &agent_config.fuigo_com_config.fuigo_ws_url;
    let socket = socket_path_for_ws_url(ws_url);
    LeaderClient::connect(
        socket,
        "fuigo-workspace-cli",
        ClientMode::Stdio,
        ClientCapabilities::default(),
    )
    .await
    .map_err(|e| {
        anyhow::anyhow!(
            "no running leader for this environment ({e}). \
             Start a fuigo session, or run `fuigo workspace start`."
        )
    })
}
#[tracing::instrument(level = "debug", skip_all)]
async fn workspace_control(
    target: &LeaderTargetArgs,
    json: bool,
    command: ControlCommand,
) -> Result<()> {
    let agent_config = fuigo_shell::config::load_agent_config_disk_only()
        .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
    let client = connect_workspace_control(&agent_config, target).await?;
    ensure_workspace_caps(client.registration())?;
    let payload = client.send_control(command).await??;
    render_workspace_payload(&payload, json);
    client.cancel();
    Ok(())
}
/// A leader connect where losing the respawn race to an older leader is not a failure. That case is `Ok(None)` with
/// one warning naming both versions (`then` says what the client does next); anything else is passed through.
fn older_leader_won_race_ok<C>(
    result: Result<C, fuigo_shell::leader::ConnectionError>,
    then: &str,
) -> Result<Option<C>, fuigo_shell::leader::ConnectionError> {
    match result {
        Ok(conn) => Ok(Some(conn)),
        Err(fuigo_shell::leader::ConnectionError::OlderLeaderWonRace {
            leader_version,
            client_version,
        }) => {
            fuigo_tty_utils::cli_eprintln!(
                "fuigo: an older Fuigo leader (version {leader_version}) won the leader respawn race; this client \
                 (version {client_version}) {then}"
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
/// `fuigo workspace`'s leader step. `connect` connects or spawns; then `attach` reaches the leader serving the
/// socket. The workspace cannot run without a leader, so a lost race to an older leader goes on to `attach` (it reaches
/// that leader) after the notice; any other connect error fails before `attach`.
async fn workspace_attach<T>(
    connect: impl std::future::Future<
        Output = Result<
            fuigo_shell::leader::LeaderConnection,
            fuigo_shell::leader::ConnectionError,
        >,
    >,
    attach: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    drop(
        older_leader_won_race_ok(connect.await, "attaches to it")
            .map_err(|e| anyhow::anyhow!("failed to start or connect to leader: {e}"))?,
    );
    attach.await
}
fn ignored_flag_notice(flag: &str) -> String {
    format!("fuigo: {flag} is ignored in leader mode. Use `agent --no-leader stdio` to apply it.")
}
/// The flags a leader-mode stdio bridge ignores, in the order of the `set` array [`leader_ignored_flag_notices`] takes.
const LEADER_IGNORED_FLAGS: [&str; 7] = [
    "--reasoning-effort",
    "--max-turns",
    "--disable-web-search",
    "--compaction-mode",
    "--compaction-detail",
    "--no-memory",
    "--experimental-memory",
];
/// One notice per ignored flag that is `set` (same order as [`LEADER_IGNORED_FLAGS`]).
fn leader_ignored_flag_notices(set: [bool; 7]) -> Vec<String> {
    LEADER_IGNORED_FLAGS
        .into_iter()
        .zip(set)
        .filter(|(_, set)| *set)
        .map(|(flag, _)| ignored_flag_notice(flag))
        .collect()
}
/// The stdio/headless bridge's leader step. `Some` keeps the leader, and only then are `leader_mode_notices`
/// (flags leader mode ignores) printed through `print`. `None` is a lost race to an older leader: the caller falls
/// through to the embedded agent, which applies those flags, so nothing says they are ignored.
fn bridge_leader<C>(
    result: Result<C, fuigo_shell::leader::ConnectionError>,
    leader_mode_notices: &[String],
    mut print: impl FnMut(&str),
) -> Result<Option<C>, fuigo_shell::leader::ConnectionError> {
    let conn = older_leader_won_race_ok(result, "runs without the leader")?;
    if conn.is_some() {
        for notice in leader_mode_notices {
            print(notice);
        }
    }
    Ok(conn)
}
#[tracing::instrument(level = "debug", skip_all)]
async fn workspace_start(
    args: WorkspaceStartArgs,
    restart: bool,
    remote_settings: Option<fuigo_shell::util::config::RemoteSettings>,
) -> Result<()> {
    use fuigo_shell::auth::ensure_authenticated;
    fuigo_shell::util::config::set_remote_campaigns_from_settings(remote_settings.as_ref());
    let raw_config = fuigo_shell::config::load_effective_config()
        .map_err(|e| anyhow::anyhow!("Failed to load config: {e}"))?;
    let agent_config = AgentConfig::new_from_toml_cfg(&raw_config)
        .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
    let (use_leader, _) = resolve_use_leader(
        args.leader,
        args.no_leader,
        &raw_config,
        remote_settings.as_ref(),
        true,
        fuigo_sandbox::requested_confinement_profile(),
    );
    // 1.0.36 item a: a launch policy runs Fuigo standalone, so the leader-only workspace command cannot run.
    if fuigo_workspace::permission::launch_policy::has_process_policy() {
        fuigo_pager::app::exit_leader_conflict();
    }
    if !use_leader {
        anyhow::bail!(
            "`fuigo workspace` requires leader mode (the workspace is shared via the leader).\n\
             Enable it with `[cli] use_leader = true` in ~/.fuigo/config.toml, or pass --leader."
        );
    }
    ensure_authenticated(
        &agent_config.fuigo_com_config,
        false,
        Some("No cached credentials found. Run `fuigo login` first."),
    )
    .await?;
    let env_urls = LeaderEnvUrls::from(&agent_config.fuigo_com_config);
    let capabilities = ClientCapabilities {
        client_version: Some(PAGER_CLIENT_VERSION.to_string()),
        ..Default::default()
    };
    let target = LeaderTargetArgs::default();
    let client = workspace_attach(
        connect_or_spawn(
            "fuigo-workspace-cli",
            ClientMode::Stdio,
            &env_urls,
            capabilities,
        ),
        connect_workspace_control(&agent_config, &target),
    )
    .await?;
    ensure_workspace_caps(client.registration())?;
    if restart {
        let _ = client.send_control(ControlCommand::WorkspaceStop).await;
    }
    let cwd = match args.cwd {
        Some(p) => p,
        None => std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("cannot determine current directory: {e}"))?,
    };
    let cwd = std::path::absolute(&cwd).unwrap_or(cwd);
    let payload = client
        .send_control(ControlCommand::WorkspaceStart {
            hub_url: args.hub_url.clone(),
            cwd: cwd.display().to_string(),
        })
        .await??;
    render_workspace_payload(&payload, args.json);
    client.cancel();
    Ok(())
}
fn render_workspace_payload(payload: &ControlPayload, json: bool) {
    let ControlPayload::WorkspaceStatus {
        state,
        hub_url,
        cwd,
        uptime_ms,
        active_tool_calls,
        sessions,
        pid,
    } = payload
    else {
        fuigo_tty_utils::cli_eprintln!(
            "unexpected control response: {}",
            fuigo_tty_utils::untrusted(format!("{payload:?}"))
        );
        return;
    };
    if json {
        let value = serde_json::json!({
            "state": state,
            "hubUrl": hub_url,
            "cwd": cwd,
            "uptimeMs": uptime_ms,
            "activeToolCalls": active_tool_calls,
            "sessions": sessions,
            "pid": pid,
        });
        fuigo_tty_utils::cli_println!("{}", serde_json::to_string(&value).unwrap_or_default());
        return;
    }
    if state == "none" {
        fuigo_tty_utils::cli_println!("Workspace exposure: not running (leader PID {pid})");
        return;
    }
    fuigo_tty_utils::cli_println!("Workspace exposure: {}", fuigo_tty_utils::untrusted(state));
    if let Some(url) = hub_url {
        fuigo_tty_utils::cli_println!("  hub:      {}", fuigo_tty_utils::untrusted(url));
    }
    if let Some(dir) = cwd {
        fuigo_tty_utils::cli_println!("  cwd:      {}", fuigo_tty_utils::untrusted(dir));
    }
    fuigo_tty_utils::cli_println!("  uptime:   {}s", uptime_ms / 1000);
    fuigo_tty_utils::cli_println!("  active:   {active_tool_calls} tool call(s)");
    let session_list = if sessions.is_empty() {
        "-".to_string()
    } else {
        fuigo_tty_utils::scrub_unsafe_display(&sessions.join(", "), Some(' ')).into_owned()
    };
    fuigo_tty_utils::cli_println!("  sessions: {} ({session_list})", sessions.len());
    fuigo_tty_utils::cli_println!("  leader:   PID {pid}");
}
/// How to rebuild one session's `session/load` after a leader reconnect.
#[derive(Default, Clone)]
struct CachedSession {
    /// Verbatim `session/load` request JSON (preferred replay form: preserves the client's exact cwd / mcpServers / meta).
    /// `None` when the session was only ever created via `session/new`; the load is synthesized.
    load_request_json: Option<String>,
    /// `cwd` captured from `session/new` / `session/load` params.
    cwd: Option<String>,
    /// `mcpServers` captured from `session/new` / `session/load` params.
    mcp_servers_json: Option<String>,
}
/// ACP state cached from the stdio stream for replay after leader reconnect.
///
/// Tracks EVERY session the external client has open (IDE clients drive multiple sessions over one bridge), not just the most recent one.
/// A leader crash must restore all of them or the others die with "unknown session id" on their next prompt.
#[derive(Default, Clone)]
struct StdioReplayState {
    initialize_json: Option<String>,
    /// Sessions to restore on reconnect, keyed by session id, in first-seen order (Vec keeps replay order deterministic).
    sessions: Vec<(String, CachedSession)>,
    /// cwd/mcp from the most recent `session/new` REQUEST whose response has not been observed yet.
    /// Folded into `sessions` when the response carrying the assigned session id arrives.
    /// Never replayed while unconfirmed (the id is unknown; the client's own request died with the old leader and is its to retry).
    pending_new: Option<CachedSession>,
    /// Most recently created/loaded session id, reported in `fuigo/leader_reconnected` as the primary restored session.
    last_session_id: Option<String>,
}
impl StdioReplayState {
    fn upsert_session(&mut self, sid: &str, cached: CachedSession) {
        if let Some((_, existing)) = self.sessions.iter_mut().find(|(id, _)| id == sid) {
            *existing = cached;
        } else {
            self.sessions.push((sid.to_string(), cached));
        }
    }
    fn remove_session(&mut self, sid: &str) {
        self.sessions.retain(|(id, _)| id != sid);
        if self.last_session_id.as_deref() == Some(sid) {
            self.last_session_id = None;
        }
    }
    /// A resume names a session the client is already attached to, so an entry from its original `session/load` is the better one to replay.
    /// That entry carries the client's `_meta`, which a synthesized load cannot reproduce.
    fn insert_session_if_new(&mut self, sid: &str, cached: CachedSession) {
        if !self.sessions.iter().any(|(id, _)| id == sid) {
            self.sessions.push((sid.to_string(), cached));
        }
    }
}
/// Read `sessionId`, `cwd`, and `mcpServers` off a session request's params.
fn cached_session_from_params(
    params: &serde_json::Value,
    verbatim: Option<&str>,
) -> Option<(String, CachedSession)> {
    let sid = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(|v| v.as_str())?;
    Some((
        sid.to_string(),
        CachedSession {
            load_request_json: verbatim.map(str::to_string),
            cwd: params
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            mcp_servers_json: params
                .get("mcpServers")
                .and_then(|m| serde_json::to_string(m).ok()),
        },
    ))
}
/// Methods whose requests the replay cache reads.
/// One list shared by the prefilter and the match below so the two cannot drift apart.
/// Quoted JSON spellings so prose mentioning a method does not trigger a parse.
const CACHED_METHODS: &[&str] = &[
    "\"initialize\"",
    "\"session/new\"",
    "\"session/load\"",
    "\"session/resume\"",
    "\"session/close\"",
    "\"fuigo/session/close\"",
    "\"_fuigo/session/close\"",
];
fn cache_outgoing_acp_state(msg: &str, state: &std::sync::Mutex<StdioReplayState>) {
    cache_outgoing_acp_state_parsed(msg, None, state);
}

/// [`cache_outgoing_acp_state`] reusing a parse the bridge already made of `msg` (`parsed`), if any.
fn cache_outgoing_acp_state_parsed(
    msg: &str,
    parsed: Option<&serde_json::Value>,
    state: &std::sync::Mutex<StdioReplayState>,
) {
    if !CACHED_METHODS.iter().any(|m| msg.contains(m)) {
        return;
    }
    let owned;
    let json = match parsed {
        Some(json) => json,
        None => {
            let Ok(json) = serde_json::from_str::<serde_json::Value>(msg) else {
                return;
            };
            owned = json;
            &owned
        }
    };
    let method = json
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or_default();
    match method {
        "initialize" => {
            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
            s.initialize_json = Some(msg.to_string());
        }
        "session/load" => {
            let Some(params) = json.get("params") else {
                return;
            };
            let Some((sid, cached)) = cached_session_from_params(params, Some(msg)) else {
                return;
            };
            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
            s.upsert_session(&sid, cached);
            s.last_session_id = Some(sid);
        }
        "session/resume" => {
            let Some(params) = json.get("params") else {
                return;
            };
            let Some((sid, cached)) = cached_session_from_params(params, None) else {
                return;
            };
            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
            s.insert_session_if_new(&sid, cached);
            s.last_session_id = Some(sid);
        }
        "session/new" => {
            let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
            let params = json.get("params");
            s.pending_new = Some(CachedSession {
                load_request_json: None,
                cwd: params
                    .and_then(|p| p.get("cwd"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                mcp_servers_json: params
                    .and_then(|p| p.get("mcpServers"))
                    .and_then(|m| serde_json::to_string(m).ok()),
            });
        }
        "session/close" | "fuigo/session/close" | "_fuigo/session/close" => {
            if let Some(sid) = json
                .get("params")
                .and_then(|p| p.get("sessionId").or_else(|| p.get("session_id")))
                .and_then(|v| v.as_str())
            {
                let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                s.remove_session(sid);
            }
        }
        _ => {}
    }
}
fn cache_incoming_session_id(msg: &str, state: &std::sync::Mutex<StdioReplayState>) {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(msg) else {
        return;
    };
    if let Some(sid) = json
        .get("result")
        .and_then(|r| r.get("sessionId").or_else(|| r.get("session_id")))
        .and_then(|v| v.as_str())
    {
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pending) = s.pending_new.take() {
            s.upsert_session(sid, pending);
        }
        s.last_session_id = Some(sid.to_string());
    }
}
/// Synthetic JSON-RPC id for the `session/load` the bridge constructs itself (when the external client only ever sent `session/new`).
/// A string id can never collide with a numeric id the external client may have in flight.
const REPLAY_LOAD_REQUEST_ID: &str = "fuigo/leader-replay/session-load";
/// Max silence between two messages from the leader during a replayed request.
/// A `session/load` streams replay notifications continuously once it starts.
/// The phase before the replay (MCP resolution, session file reads) can be quiet for a while on large sessions.
const REPLAY_RECV_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Overall deadline for one replayed request's response.
const REPLAY_RESPONSE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);
/// Outcome of one replayed request (see [`replay_request_until_response`]).
enum ReplayOutcome {
    /// The response for the replayed request arrived with a `result`.
    ResponseOk,
    /// The response arrived but carried an `error` (e.g. session not found).
    ResponseErr,
    /// The connection closed / timed out / stdout broke before the response.
    Failed,
}
/// True when `msg` is the JSON-RPC *response* to the request with `expected_id` (no `method` key and a matching `id`).
fn parse_replay_response(msg: &str, expected_id: &serde_json::Value) -> Option<ReplayOutcome> {
    let json = serde_json::from_str::<serde_json::Value>(msg).ok()?;
    if json.get("method").is_some() {
        return None;
    }
    if json.get("id") != Some(expected_id) {
        return None;
    }
    if json.get("error").is_some() {
        Some(ReplayOutcome::ResponseErr)
    } else {
        Some(ReplayOutcome::ResponseOk)
    }
}
/// Send one replayed request to the (new) leader and pump messages until its response arrives.
///
/// `session/load` emits the full replay stream (session/update notifications) BEFORE its response.
/// Waiting for the next message is therefore not waiting for the response.
/// Everything that is not the response itself is forwarded verbatim to the external client's stdout.
/// That is exactly what the stream would have carried before the reconnect.
/// Only the response to the replayed request is swallowed.
/// The external client already received a response for its original send and must not see a duplicate or unknown-id response.
///
/// Returning before the `session/load` response is the root cause of the "unknown session id" failures after a leader crash.
/// The bridge declared the reconnect complete while the new leader was still loading the session.
/// The client's next `session/prompt` then raced the load and lost.
#[tracing::instrument(level = "debug", skip_all)]
async fn replay_request_until_response(
    tx: &tokio::sync::mpsc::UnboundedSender<String>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    stdout: &mut (impl tokio::io::AsyncWrite + Unpin),
    request_json: &str,
    what: &str,
) -> ReplayOutcome {
    use tokio::io::AsyncWriteExt as _;
    let expected_id = serde_json::from_str::<serde_json::Value>(request_json)
        .ok()
        .and_then(|v| v.get("id").cloned());
    if tx.send(request_json.to_string()).is_err() {
        tracing::warn!(what, "replay: failed to send request");
        return ReplayOutcome::Failed;
    }
    let Some(expected_id) = expected_id else {
        return ReplayOutcome::ResponseOk;
    };
    let deadline = tokio::time::Instant::now() + REPLAY_RESPONSE_DEADLINE;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            tracing::warn!(what, "replay: response deadline exceeded");
            return ReplayOutcome::Failed;
        }
        let per_recv = REPLAY_RECV_TIMEOUT.min(deadline - now);
        match tokio::time::timeout(per_recv, rx.recv()).await {
            Ok(Some(msg)) => {
                if let Some(outcome) = parse_replay_response(&msg, &expected_id) {
                    tracing::debug!(
                        what,
                        ok = matches!(outcome, ReplayOutcome::ResponseOk),
                        "replay: response received"
                    );
                    return outcome;
                }
                if stdout.write_all(msg.as_bytes()).await.is_err()
                    || stdout.write_all(b"\n").await.is_err()
                    || stdout.flush().await.is_err()
                {
                    tracing::warn!(what, "replay: stdout closed while forwarding");
                    return ReplayOutcome::Failed;
                }
            }
            Ok(None) => {
                tracing::warn!(what, "replay: leader closed before response");
                return ReplayOutcome::Failed;
            }
            Err(_) => {
                tracing::warn!(what, "replay: timed out waiting for response");
                return ReplayOutcome::Failed;
            }
        }
    }
}
/// Build the `session/load` JSON to replay for one cached session.
/// Prefer the verbatim client request when available, else synthesize a load from the captured `session/new` parameters.
fn replay_load_json(sid: &str, cached: &CachedSession) -> Option<String> {
    if let Some(ref verbatim) = cached.load_request_json {
        return Some(verbatim.clone());
    }
    let cwd = cached.cwd.as_deref()?;
    let mut params = serde_json::json!({
        "sessionId": sid,
        "cwd": cwd,
    });
    if let Some(ref mcp_raw) = cached.mcp_servers_json
        && let Ok(mcp_val) = serde_json::from_str::<serde_json::Value>(mcp_raw)
    {
        params["mcpServers"] = mcp_val;
    }
    Some(
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": REPLAY_LOAD_REQUEST_ID,
            "method": "session/load",
            "params": params,
        })
        .to_string(),
    )
}
/// Wire method of the bridge's reconnect notice to the external ACP client.
/// Carries the ACP extension `_` prefix: an ACP client decoder rejects a bare `fuigo/...` custom notification as method-not-found.
const LEADER_RECONNECTED_WIRE_METHOD: &str = "_fuigo/leader_reconnected";

/// `params` is an already-serialized JSON object.
fn leader_reconnected_notification(params: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","method":"{LEADER_RECONNECTED_WIRE_METHOD}","params":{params}}}"#)
}

/// Replay the cached `initialize` and every cached `session/load` to a freshly (re-)elected leader.
/// Blocks until the leader has finished loading EACH session.
/// Loads are sent strictly sequentially, each awaiting its response; reusing the synthesized request id relies on this ordering.
///
/// Returns the primary restored session id (the most recently active one, falling back to any successfully restored session).
/// `None` when there was nothing to replay or every restore failed.
/// Callers then emit `fuigo/leader_reconnected` with empty params, signalling the external client to re-establish state itself.
#[tracing::instrument(skip_all)]
async fn replay_acp_state_after_reconnect(
    tx: &tokio::sync::mpsc::UnboundedSender<String>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    stdout: &mut (impl tokio::io::AsyncWrite + Unpin),
    state: &StdioReplayState,
) -> Option<String> {
    if let Some(ref init_json) = state.initialize_json {
        match replay_request_until_response(tx, rx, stdout, init_json, "initialize").await {
            ReplayOutcome::ResponseOk => {}
            ReplayOutcome::ResponseErr => {
                tracing::warn!("replay: initialize was rejected by new leader");
                return None;
            }
            ReplayOutcome::Failed => return None,
        }
    } else {
        tracing::debug!("replay: no cached initialize; skipping ACP replay");
        return None;
    }
    if state.sessions.is_empty() {
        tracing::debug!("replay: no sessions to replay");
        return None;
    }
    let mut restored: Vec<String> = Vec::new();
    for (sid, cached) in &state.sessions {
        let Some(load_json) = replay_load_json(sid, cached) else {
            tracing::warn!(session_id = %sid, "replay: no way to rebuild session/load; skipping");
            continue;
        };
        match replay_request_until_response(tx, rx, stdout, &load_json, "session/load").await {
            ReplayOutcome::ResponseOk => {
                tracing::info!(session_id = %sid, "replay: session restored");
                restored.push(sid.clone());
            }
            ReplayOutcome::ResponseErr => {
                tracing::warn!(
                    session_id = %sid,
                    "replay: session/load was rejected by new leader"
                );
            }
            ReplayOutcome::Failed => {
                tracing::warn!(
                    session_id = %sid,
                    "replay: transport failure during session/load; aborting remaining replays"
                );
                break;
            }
        }
    }
    state
        .last_session_id
        .as_ref()
        .filter(|sid| restored.iter().any(|r| r == *sid))
        .cloned()
        .or_else(|| restored.last().cloned())
}
/// Exit code when the tokio runtime cannot be created (EMFILE creating the I/O driver, a pre-warm
/// timeout), so Fuigo never started and nothing was run. Contract D.2.1 asks for outcomes a script
/// can tell apart by `$?` alone; `1` is the generic run failure, so a start-up failure sharing it
/// left "Fuigo never started" indistinguishable from "the run failed".
///
/// The exit-code space, so a new code is checked against all of it: `0` success, `1` generic
/// failure, `2` managed-policy requirement failure, `3` headless permission denial
/// (`fuigo_pager::headless::PERMISSION_DENIED_EXIT_CODE`), `4` this, `130`/`143` SIGINT/SIGTERM.
/// `4` is the next free code and stays clear of `126`/`127` and of `128 + n`.
const RUNTIME_STARTUP_FAILURE_EXIT_CODE: i32 = 4;
/// The fewest open files Fuigo needs to start. Below this a start-up component that opens its own descriptors
/// (tokio's signal pipe, the async-io reactor, the shared HTTP client, the config and policy files) fails with
/// EMFILE, and which one fails first depends on the exact limit: several of them `expect`, so the process aborted
/// (exit 134 with a panic message) before anything ran, or exited `1` like a failed run (K26). A limit under this
/// is refused up front with the start-up failure code instead. Measured on Linux with `fuigo -p`: every limit up
/// to 27 failed one way or another; the floor is set well above that, far below any real limit (1024 and up).
const MIN_OPEN_FILES: u64 = 64;
/// Whether an open-file soft limit of `limit` (`None` when it cannot be read, or on a platform without one) is enough
/// to start. A limit that cannot be read is let through: refusing on a guess would block a working run.
fn open_file_limit_is_enough(limit: Option<u64>) -> bool {
    limit.is_none_or(|limit| limit >= MIN_OPEN_FILES)
}
/// The current open-file soft limit, after [`raise_fd_limit`] raised it as far as the hard limit allows.
#[cfg(unix)]
fn current_open_file_limit() -> Option<u64> {
    let mut rlim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes one local struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) } != 0 {
        return None;
    }
    // `RLIM_INFINITY` is far above any minimum. `rlim_t` is not `u64` on every unix target.
    #[allow(clippy::unnecessary_cast)]
    Some(rlim.rlim_cur as u64)
}
#[cfg(not(unix))]
fn current_open_file_limit() -> Option<u64> {
    None
}
/// Refuse to start when the open-file limit is below [`MIN_OPEN_FILES`]: one stderr line, then exit
/// [`RUNTIME_STARTUP_FAILURE_EXIT_CODE`] (`4`, "Fuigo never started, nothing was run"). Nothing has run yet, so
/// there is nothing to reap or flush.
fn refuse_start_if_open_file_limit_too_low() {
    let limit = current_open_file_limit();
    if open_file_limit_is_enough(limit) {
        return;
    }
    fuigo_tty_utils::cli_eprintln!(
        "fuigo: the open-file limit is {} but Fuigo needs at least {MIN_OPEN_FILES} to start \
         (exit {RUNTIME_STARTUP_FAILURE_EXIT_CODE}: Fuigo never started, nothing was run). \
         Raise it, for example `ulimit -n 1024`, and run again.",
        limit.unwrap_or_default()
    );
    std::process::exit(RUNTIME_STARTUP_FAILURE_EXIT_CODE);
}
/// Reap owned child trees, flush observability, then exit.
/// Used by the agent/headless signal handler.
///
/// Does NOT write terminal escape codes; agent mode never enables TUI modes.
/// The TUI has its own signal handler (`app::signal_handler`) that does the full crossterm teardown.
fn shutdown_and_flush_telemetry(exit_code: i32) -> ! {
    // Match TUI teardown. process::exit skips Drop; detached terminal children
    // otherwise survive SIGTERM/HUP. Reap before a telemetry drain can stall.
    fuigo_tty_utils::global_process_scope().kill_all();
    flush_telemetry();
    std::process::exit(exit_code);
}
/// Drain every observability sink: Sentry, OTel, the debug firehose and the
/// span profile.
fn flush_telemetry() {
    fuigo_telemetry::sentry::flush_on_shutdown();
    fuigo_telemetry::otel_layer::shutdown_otel();
    fuigo_telemetry::debug_log::flush();
    finalize_span_profile();
}
/// Unified-log line recorded when an agent's parent process exits.
const PARENT_DEATH_LOG_LINE: &str = "parent process exited; terminating";
/// Parent-death hook ([`fuigo_tty_utils::set_parent_death_hook`]): the Windows
/// counterpart of the SIGTERM path above. The kernel sends no SIGTERM there, so
/// the parent-death watcher runs this — for at most
/// [`fuigo_tty_utils::PARENT_DEATH_HOOK_BOUND`] — before it reaps owned child
/// trees and terminates the process.
fn record_parent_death_and_flush_telemetry() {
    fuigo_telemetry::unified_log::info(PARENT_DEATH_LOG_LINE, None, None);
    tracing::info!("{PARENT_DEATH_LOG_LINE}");
    flush_telemetry();
}
/// Install [`record_parent_death_and_flush_telemetry`] as this process's
/// parent-death hook. Called from [`run_agent_command`] — its first statement,
/// before any early return — the only entrypoint that arms the parent-death
/// binding.
///
/// Off Windows nothing runs the hook, so deleting the call changes no other
/// test's outcome while silently costing every Windows agent its shutdown log
/// line and telemetry flush. `the_agent_entrypoint_registers_the_parent_death_hook`
/// pins it by running this entrypoint for real in a child process and reading
/// the registration back through `fuigo_tty_utils::registered_parent_death_hook`
/// (its `testing` feature, a dev-dependency here).
fn install_agent_parent_death_hook() {
    fuigo_tty_utils::set_parent_death_hook(record_parent_death_and_flush_telemetry);
}
fn finalize_span_profile() {
    if let Some(path) = fuigo_telemetry::span_profile::finalize() {
        fuigo_tty_utils::cli_eprintln!(
            "fuigo: span profile written to {}",
            fuigo_tty_utils::untrusted(path.display())
        );
    }
}
#[tracing::instrument(level = "debug", skip_all)]
async fn forward_stdio_line_to_leader(
    line: Vec<u8>,
    leader_tx: &tokio::sync::Mutex<tokio::sync::mpsc::UnboundedSender<String>>,
    replay_state: &std::sync::Mutex<StdioReplayState>,
    cancel: &CancellationToken,
) {
    let line = String::from_utf8_lossy(&line);
    let mut trimmed = line.trim_end_matches(['\r', '\n']).to_string();
    if trimmed.is_empty() {
        return;
    }
    // 1.0.36 item a (R2): a session that names a launch policy never goes to a leader (an older running leader would
    // drop the key and run the session ungoverned): answered here with `route_refused`, never forwarded.
    // The decision is made on the decoded JSON (a key spelled with escapes is the same key); the one parse is shared
    // with the replay cache.
    let parsed = bridge_parse_for_policy(&trimmed);
    if let Some(refusal) = parsed.as_ref().and_then(bridge_policy_refusal) {
        let mut out = std::io::stdout().lock();
        let _ = std::io::Write::write_all(&mut out, format!("{refusal}\n").as_bytes());
        let _ = std::io::Write::flush(&mut out);
        return;
    }
    cache_outgoing_acp_state_parsed(&trimmed, parsed.as_ref(), replay_state);
    let send_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
    loop {
        {
            let tx = leader_tx.lock().await;
            match tx.send(trimmed) {
                Ok(()) => break,
                Err(tokio::sync::mpsc::error::SendError(v)) => trimmed = v,
            }
        }
        if cancel.is_cancelled() || tokio::time::Instant::now() >= send_deadline {
            tracing::error!(
                "stdio bridge: dropping client message after reconnect retries were exhausted"
            );
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}
/// 1.0.36 item a: the client line decoded when it could name a launch policy key. A key (or `_meta`, or the method)
/// spelled with JSON escapes needs a backslash in the raw line, so a line with neither key written out literally and no
/// backslash cannot carry one and is not parsed here. `None`: nothing to refuse.
fn bridge_parse_for_policy(line: &str) -> Option<serde_json::Value> {
    use fuigo_workspace::permission::launch_policy::{META_PATH, META_SHA256};
    if !line.contains(META_PATH) && !line.contains(META_SHA256) && !line.contains('\\') {
        return None;
    }
    serde_json::from_str(line).ok()
}
/// 1.0.36 item a: the JSON-RPC error for a client line the stdio bridge must not forward to a leader: a `session/new`,
/// `session/load`, `session/resume` or `fuigo/session/fork` whose `_meta` names a launch policy. `None` otherwise (a
/// decision on the decoded line, see [`bridge_parse_for_policy`]).
fn bridge_policy_refusal(value: &serde_json::Value) -> Option<String> {
    use fuigo_workspace::permission::launch_policy::{
        META_PATH, meta_has_policy_key, route_refused,
    };
    let method = value.get("method")?.as_str()?;
    if !matches!(
        method,
        "session/new" | "session/load" | "session/resume" | "fuigo/session/fork"
    ) {
        return None;
    }
    let meta = value
        .get("params")
        .and_then(|p| p.get("_meta"))
        .and_then(serde_json::Value::as_object);
    if !meta_has_policy_key(meta) {
        return None;
    }
    let path = meta
        .and_then(|m| m.get(META_PATH))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let error = route_refused(
        path,
        "a session with a launch permission policy cannot run in a leader; start Fuigo with --no-leader",
    );
    Some(
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": value.get("id").cloned().unwrap_or(serde_json::Value::Null),
            "error": { "code": -32602, "message": error.message, "data": error.to_json() },
        })
        .to_string(),
    )
}
/// Emitted by both leader guards (server mode and leader-connect) so the two sites can't drift.
const PLUGIN_DIR_LEADER_WARNING: &str = "fuigo: --plugin-dir is ignored in leader mode; run with --no-leader to \
     load per-process plugins";
fn client_type(args: impl IntoIterator<Item = std::ffi::OsString>) -> String {
    fuigo_shell::auth::redacted_argv(args, false)
        .join(std::ffi::OsStr::new(" "))
        .to_string_lossy()
        .into_owned()
}

/// Run the `agent` subcommand, dispatching to the appropriate mode.
#[tracing::instrument(level = "debug", skip_all)]
async fn run_agent_command(
    mut agent_args: Box<fuigo_pager::app::AgentArgs>,
    args: &PagerArgs,
    cli_overrides: fuigo_shell::agent::config::CliAgentOverrides,
    update_config: &UpdateConfig,
) -> Result<()> {
    // First, before any early return: the hook must be registered for every
    // way this entrypoint can run, and registering it depends on nothing.
    install_agent_parent_death_hook();
    let permission_mode_flag = &args.permission_mode_flag;
    let memory_enabled_override = args.memory_enabled_override();
    let no_auto_update = args.no_auto_update;
    let disable_web_search = args.disable_web_search;
    if fuigo_shell::sampling::execution_budget::process_budget()
        .map_err(anyhow::Error::msg)?
        .is_some()
    {
        if agent_args.leader || matches!(agent_args.mode, Some(AgentCmd::Leader(_))) {
            anyhow::bail!("execution budgets require a private agent process, not leader mode");
        }
        agent_args.no_leader = true;
    }
    let _signal_flush = tokio::spawn(async {
        #[cfg(unix)]
        {
            use fuigo_pager::app::signal_handler::next_signal_code;
            use tokio::signal::unix::{SignalKind, signal};
            let mut term = signal(SignalKind::terminate()).ok();
            let mut hup = signal(SignalKind::hangup()).ok();
            let code = next_signal_code(&mut term, &mut hup).await;
            shutdown_and_flush_telemetry(code);
        }
        #[cfg(not(unix))]
        {
            if tokio::signal::ctrl_c().await.is_ok() {
                shutdown_and_flush_telemetry(130);
            }
        }
    });
    if matches!(
        agent_args.mode,
        Some(AgentCmd::Leader(_) | AgentCmd::Stdio | AgentCmd::Headless(_) | AgentCmd::Serve(_))
    ) {
        fuigo_shell::agent::app::suppress_otel();
    }
    init_tracing_simple("agent");
    let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
    fuigo_telemetry::instrumentation::install_panic_hook();
    if args.trust {
        match std::env::current_dir() {
            Ok(cwd) => fuigo_workspace::folder_trust::report_cli_trust_grant(
                &fuigo_workspace::folder_trust::grant_folder_trust(&cwd),
            ),
            Err(e) => {
                tracing::warn!(error = %e, "--trust: failed to resolve cwd; folder not trusted")
            }
        }
    }
    let had_prefetch = (!fuigo_shell::auth::is_launch_run()
        || !matches!(agent_args.mode, None | Some(AgentCmd::Headless(_))))
        && fuigo_shell::agent::models::startup_prefetch::begin(None);
    fuigo_shell::agent::mvp_agent::warm_async_http_client();
    let is_stdio = matches!(agent_args.mode, Some(AgentCmd::Stdio));
    let is_leader = matches!(agent_args.mode, Some(AgentCmd::Leader(_)));
    let _native_store_notice =
        matches!(agent_args.mode, None | Some(AgentCmd::Headless(_))).then(|| {
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
                fuigo_pager::headless::watch_native_store_timeout(),
            ))
        });
    // 1.0.36 item a (R2): `agent leader` under a launch policy is a conflict (exit 78).
    if is_leader && fuigo_workspace::permission::launch_policy::has_process_policy() {
        fuigo_pager::app::exit_leader_conflict();
    }
    if is_leader && let Some(deny) = fuigo_config::overlay_denies().first() {
        let source = deny.source;
        fuigo_tty_utils::cli_eprintln!(
            "fuigo: the permission.deny rules of {source} hold for every session of this leader"
        );
    }
    if !is_stdio && !is_leader {
        fuigo_tty_utils::cli_eprintln!(
            "Fuigo (pager) - v{}",
            fuigo_version::display_version_with_commit(
                env!("VERSION_WITH_COMMIT"),
                fuigo_update::channel_label(),
            )
        );
        if should_check_for_updates(no_auto_update) {
            if auto_update::other_manager_global() {
                // A registry GET that can wait 10 s must never hold up a headless run.
                let update_config = update_config.clone();
                tokio::spawn(async move {
                    auto_update::run_update_if_available(
                        auto_update::UpdateRunMode::NonBlocking,
                        false,
                        auto_update::CliUpdateTrigger::AutoBackground,
                        &update_config,
                    )
                    .await
                    .ok();
                });
            } else {
                auto_update::run_update_if_available(
                    auto_update::UpdateRunMode::NonBlocking,
                    false,
                    auto_update::CliUpdateTrigger::AutoBackground,
                    update_config,
                )
                .await
                .ok();
            }
        }
    }
    let remote_settings = if had_prefetch {
        fuigo_shell::agent::models::startup_prefetch::wait_settings(EARLY_PREFETCH_WAIT)
    } else {
        None
    };
    fuigo_shell::util::config::set_remote_campaigns_from_settings(remote_settings.as_ref());
    let (raw_config, campaign_free_config) =
        fuigo_shell::config::load_effective_config_with_campaign_free()
            .map_err(|e| anyhow::anyhow!("Failed to load config: {}", e))?;
    let mut agent_config = AgentConfig::new_from_toml_cfg(&raw_config)
        .map_err(|e| anyhow::anyhow!("Failed to create agent config: {}", e))?;
    agent_config.default_model_override = agent_args.model.clone();
    agent_config.reasoning_effort_override = agent_args
        .reasoning_effort
        .as_deref()
        .and_then(fuigo_shell::sampling::types::parse_canonical_effort_token);
    let launch_yolo = fuigo_shell::util::config::effective_yolo_for_launch(
        agent_args.yolo,
        permission_mode_flag.as_deref(),
        None,
    );
    if let Some(warning) = launch_yolo.blocked_warning {
        fuigo_tty_utils::cli_eprintln!("fuigo: {}", fuigo_tty_utils::untrusted(warning));
    }
    agent_config.default_yolo_mode = launch_yolo.yolo;
    agent_config.default_auto_mode = fuigo_shell::util::config::effective_auto_for_launch(
        agent_args.yolo,
        permission_mode_flag.as_deref(),
        None,
        fuigo_shell::util::config::PermissionMode::Ask,
    );
    agent_config.agent_profile_path = agent_args
        .agent_profile
        .as_deref()
        .map(resolve_agent_profile_path);
    let tool_flags = cli_overrides.tools.is_some() || cli_overrides.disallowed_tools.is_some();
    agent_config.cli_agent_overrides = cli_overrides;
    // An explicit `--permission-mode` is stored by the session, ask included; only the bit, like the TUI flag.
    fuigo_pager::headless::parse_permission_mode_flag(permission_mode_flag.as_deref())?;
    agent_config.permission_mode_explicit = permission_mode_flag.is_some();
    agent_config.acp_registry = agent_args.acp_registry;
    agent_config.client_version = Some(PAGER_CLIENT_VERSION.to_string());
    if is_leader && !agent_args.plugin_dirs.is_empty() {
        fuigo_tty_utils::cli_eprintln!("{PLUGIN_DIR_LEADER_WARNING}");
    } else {
        agent_config.plugins.cli_plugin_dirs = agent_args.canonical_plugin_dirs();
    }
    apply_agent_endpoint_args(&agent_args, &mut agent_config);
    agent_config.remote_settings = remote_settings.clone();
    agent_config.resolve_runtime_fields(&fuigo_shell::agent::config::RuntimeResolutionContext {
        raw_config: &raw_config,
        remote_settings: remote_settings.as_ref(),
        is_headless: !is_leader,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override,
        disable_web_search,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: Some(&campaign_free_config),
    });
    let agent_memory_config = agent_config.memory_config.clone();
    let leader_eligible = matches!(
        &agent_args.mode,
        None | Some(AgentCmd::Stdio) | Some(AgentCmd::Headless(_))
    );
    let requested_confinement = fuigo_sandbox::requested_confinement_profile();
    let LeaderMode {
        use_leader,
        policy_disable_reason,
        disabled_by_confinement,
        disabled_by_launch_policy,
        launch_policy_conflict,
    } = resolve_leader_mode(
        agent_args.leader,
        agent_args.no_leader,
        &raw_config,
        remote_settings.as_ref(),
        leader_eligible,
        requested_confinement,
    );
    tracing::info!(
        use_leader,
        ?policy_disable_reason,
        sandbox_profile = ?requested_confinement,
        leader_disabled_by_sandbox = disabled_by_confinement.is_some(),
        "leader mode resolved"
    );
    if let Some(profile) = disabled_by_confinement {
        warn_leader_disabled_by_sandbox(profile);
    }
    // 1.0.36 item a (R2): a process launch policy means standalone; an explicit `--leader` is exit 78.
    if launch_policy_conflict {
        fuigo_pager::app::exit_leader_conflict();
    }
    if disabled_by_launch_policy {
        fuigo_pager::app::warn_leader_disabled_by_launch_policy();
    }
    use fuigo_telemetry::process_info::LeaderMode::{Attached, Standalone};
    set_identity(ProcessIdentity {
        entrypoint: match &agent_args.mode {
            Some(AgentCmd::Stdio) => Entrypoint::Embedded,
            Some(AgentCmd::Leader(_)) => Entrypoint::Leader,
            Some(AgentCmd::Serve(_)) => Entrypoint::Workspace,
            Some(AgentCmd::Headless(_)) | None => Entrypoint::Headless,
        },
        leader: if use_leader || matches!(agent_args.mode, Some(AgentCmd::Leader(_))) {
            Attached
        } else {
            Standalone
        },
        interactivity: Interactivity::Unattended,
    });
    let managed_install = is_managed_install(
        std::env::current_exe().ok(),
        &fuigo_shell::util::fuigo_home::fuigo_home(),
    );
    if stdio_auto_update_enabled(
        is_stdio,
        use_leader,
        should_check_for_updates(no_auto_update),
        managed_install,
    ) {
        let update_config = update_config.clone();
        tokio::spawn(async move {
            auto_update::run_update_if_available(
                auto_update::UpdateRunMode::NonBlocking,
                false,
                auto_update::CliUpdateTrigger::AutoBackground,
                &update_config,
            )
            .await
            .ok();
        });
    } else if is_stdio && !use_leader && !managed_install {
        tracing::debug!("stdio auto-update skipped: not the managed install");
    }
    if is_stdio
        && agent_args.reasoning_effort.is_some()
        && agent_config.reasoning_effort_override.is_none()
    {
        fuigo_tty_utils::cli_eprintln!(
            "fuigo: agent stdio does not recognize this --reasoning-effort, ignoring it"
        );
    }
    // R-470 (Grok NOTE 3): printed by `bridge_leader` only once the leader connection is kept.
    let mut leader_mode_notices: Vec<String> = Vec::new();
    if is_stdio && use_leader {
        leader_mode_notices.extend(leader_ignored_flag_notices([
            agent_config.reasoning_effort_override.is_some(),
            agent_config.cli_agent_overrides.max_turns.is_some(),
            disable_web_search,
            args.compaction_mode.is_some(),
            args.compaction_detail.is_some(),
            memory_enabled_override == Some(false),
            memory_enabled_override == Some(true),
        ]));
    }
    if use_leader {
        if !agent_args.plugin_dirs.is_empty() {
            leader_mode_notices.push(PLUGIN_DIR_LEADER_WARNING.to_string());
        }
        if tool_flags {
            leader_mode_notices.push(
                "fuigo: --tools and --disallowed-tools are ignored in leader mode; run with --no-leader, or set \
                 [toolset] disabled in config.toml"
                    .to_string(),
            );
        }
        use fuigo_shell::leader::{
            ClientCapabilities, ClientMode, LeaderReconnector, ReconnectPolicy, connect_or_spawn,
        };
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;
        use tokio::sync::Mutex as TokioMutex;
        let mode = match &agent_args.mode {
            Some(AgentCmd::Stdio) => ClientMode::Stdio,
            Some(AgentCmd::Headless(_)) | None => ClientMode::Headless,
            _ => ClientMode::Stdio,
        };
        // The relay URL a headless run names on its command line (`--fuigo-ws-url`, `--fuigo-ws-origin`) is the one
        // the leader is reached and spawned for, as it is for `run_headless` without a leader (it used to be dropped
        // here, so the leader used the configured URL instead).
        let mut leader_urls_config = agent_config.fuigo_com_config.clone();
        match &agent_args.mode {
            Some(AgentCmd::Headless(a)) => apply_headless_url_args(a, &mut leader_urls_config),
            None => apply_headless_url_args(&agent_args.headless, &mut leader_urls_config),
            _ => {}
        }
        // P93: a headless client exists to have the leader bridge the agent to the relay; a relay that is not
        // FluxRouter-operated and not opted in to would be refused by the leader without this client ever hearing
        // of it, so refuse here, with the same error, before any leader is contacted.
        if matches!(mode, ClientMode::Headless)
            && let Err(refused) = fuigo_shell::agent::relay_opt_in::relay_bridge_gate(
                &leader_urls_config.fuigo_ws_url,
            )
        {
            refused.record("headless (leader client)");
            anyhow::bail!("{refused}");
        }
        let env_urls = fuigo_shell::leader::LeaderEnvUrls::from(&leader_urls_config);
        let default_model = agent_config
            .default_model_override
            .clone()
            .or(agent_config.models.default.clone());
        let client_type = client_type(std::env::args_os());
        let capabilities = ClientCapabilities {
            yolo_mode: launch_yolo.yolo,
            auto_mode: agent_config.default_auto_mode && !launch_yolo.yolo,
            default_model,
            client_version: Some(PAGER_CLIENT_VERSION.to_string()),
            code_nav_enabled: false,
            terminal: false,
            fs_read: false,
            fs_write: false,
            status_line: false,
            user_message_echo: false,
            inline_image_previews: false,
            relay_refusal_state: true,
            // P142: this bridge hands the stream to a raw ACP client (an editor) or a remote driver, neither of which
            // shows `_fuigo/leader/notice`; not asking leaves each notice for a TUI that attaches.
            leader_notices: false,
        };
        // Bind this bridge to its parent before the leader connect, not after:
        // a cold leader spawn takes seconds, and a client that dies inside that
        // window would otherwise leave the bridge running with nothing to
        // notice. Linux: PR_SET_PDEATHSIG. Windows: the parent-handle watcher
        // (hook, telemetry flush, then terminate). macOS: stdin EOF only.
        // `ClientMode::Stdio` only — a headless run owns its own lifetime.
        if matches!(mode, ClientMode::Stdio)
            && let Err(error) = fuigo_tty_utils::kill_current_process_on_parent_death()
        {
            tracing::warn!(
                %error,
                "failed to bind to parent death; stdio bridge will not die \
                 with its parent — stdin EOF remains the only cleanup"
            );
        }
        let conn = connect_or_spawn(&client_type, mode, &env_urls, capabilities.clone()).await;
        // An older leader that won the respawn race is not joined; this bridge runs without the leader below.
        if let Some(conn) = bridge_leader(conn, &leader_mode_notices, |notice| {
            fuigo_tty_utils::cli_eprintln!("{notice}")
        })? {
            let (tx, rx) = conn.into_channels();
            let (status_tx, _status_rx) = LeaderReconnector::status_channel();
            let reconnector = LeaderReconnector::new(
                &client_type,
                mode,
                env_urls.clone(),
                capabilities,
                status_tx,
            );
            let cancel = CancellationToken::new();
            match mode {
                ClientMode::Stdio => {
                    let replay_state = Arc::new(std::sync::Mutex::new(StdioReplayState::default()));
                    let leader_tx = Arc::new(TokioMutex::new(tx));
                    let leader_tx_stdin = leader_tx.clone();
                    let replay_state_stdin = replay_state.clone();
                    let cancel_stdin = cancel.clone();
                    let stdin_task = tokio::spawn(async move {
                        let mut stdin_lines = fuigo_acp_lib::spawn_stdin_line_reader();
                        loop {
                            tokio::select! {
                                biased;
                                _ = cancel_stdin.cancelled() => break,
                                maybe_line = stdin_lines.recv() => {
                                    let Some(line) = maybe_line else { break };
                                    forward_stdio_line_to_leader(
                                        line,
                                        &leader_tx_stdin,
                                        &replay_state_stdin,
                                        &cancel_stdin,
                                    )
                                    .await;
                                }
                            }
                        }
                    });
                    let cancel_stdout = cancel.clone();
                    let stdout_task = tokio::spawn(async move {
                        let mut stdout = tokio::io::stdout();
                        let mut rx = rx;
                        loop {
                            match rx.recv().await {
                                Some(ref msg) => {
                                    if msg.contains("\"sessionId\"")
                                        || msg.contains("\"session_id\"")
                                    {
                                        cache_incoming_session_id(msg, &replay_state);
                                    }
                                    if stdout.write_all(msg.as_bytes()).await.is_err()
                                        || stdout.write_all(b"\n").await.is_err()
                                        || stdout.flush().await.is_err()
                                    {
                                        break;
                                    }
                                }
                                None => {
                                    tracing::warn!(
                                        "Leader disconnected (stdio), attempting reconnect..."
                                    );
                                    match reconnector
                                        .reconnect(ReconnectPolicy::bounded(), &cancel_stdout)
                                        .await
                                    {
                                        Ok((new_tx, mut new_rx, _disconnect_rx)) => {
                                            tracing::info!("Reconnected to leader (stdio)");
                                            let replayed_session_id = {
                                                let mut tx_guard = leader_tx.lock().await;
                                                *tx_guard = new_tx;
                                                let state = replay_state
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner())
                                                    .clone();
                                                replay_acp_state_after_reconnect(
                                                    &tx_guard,
                                                    &mut new_rx,
                                                    &mut stdout,
                                                    &state,
                                                )
                                                .await
                                            };
                                            rx = new_rx;
                                            reconnector.notify_connected();
                                            let params = match replayed_session_id {
                                                Some(ref sid) => {
                                                    serde_json::json!({ "sessionId": sid })
                                                        .to_string()
                                                }
                                                None => "{}".to_string(),
                                            };
                                            let notification =
                                                leader_reconnected_notification(&params);
                                            let _ = stdout.write_all(notification.as_bytes()).await;
                                            let _ = stdout.write_all(b"\n").await;
                                            let _ = stdout.flush().await;
                                            continue;
                                        }
                                        Err(e) => {
                                            tracing::error!(error = %e, "Failed to reconnect (stdio)");
                                            cancel_stdout.cancel();
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    });
                    tokio::select! {
                        _ = stdin_task => {}
                        _ = stdout_task => {}
                    }
                    return Ok(());
                }
                ClientMode::Headless => {
                    drop(tx);
                    let mut rx = rx;
                    loop {
                        match rx.recv().await {
                            Some(_) => continue,
                            None => {
                                tracing::warn!(
                                    "Leader disconnected (headless), attempting reconnect..."
                                );
                                match reconnector
                                    .reconnect(ReconnectPolicy::bounded(), &cancel)
                                    .await
                                {
                                    Ok((_new_tx, new_rx, _disconnect_rx)) => {
                                        tracing::info!("Reconnected to leader (headless)");
                                        rx = new_rx;
                                        reconnector.notify_connected();
                                        continue;
                                    }
                                    Err(e) => {
                                        tracing::error!(error = %e, "Failed to reconnect (headless)");
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }
    }
    match agent_args.mode {
        Some(AgentCmd::Stdio) => run_stdio_agent(&agent_config, None, agent_memory_config).await,
        Some(AgentCmd::Headless(a)) => {
            let mut agent_config = agent_config.clone();
            apply_headless_args_to_config(&a, &mut agent_config);
            run_headless(
                &agent_config,
                agent_args.reauthenticate,
                agent_memory_config,
            )
            .await
        }
        Some(AgentCmd::Serve(a)) => {
            let mut agent_config = agent_config.clone();
            apply_headless_args_to_config(&a.headless, &mut agent_config);
            let secret = a.get_secret();
            let server_config = fuigo_shell::agent::ServerConfig {
                bind_addr: a.bind,
                secret: secret.clone(),
            };
            print_serve_startup_info(a.bind, &secret);
            fuigo_shell::agent::run_agent_server(server_config, agent_config).await
        }
        Some(AgentCmd::Leader(a)) => {
            let mut agent_config = agent_config.clone();
            apply_headless_args_to_config(&a.headless, &mut agent_config);
            let leader_auto_update = if !should_check_for_updates(
                no_auto_update || a.no_auto_update,
            ) {
                tracing::info!("Leader auto-update disabled");
                None
            } else {
                let update_config_for_leader = update_config.clone();
                Some(fuigo_shell::agent::app::LeaderAutoUpdateConfig {
                    check_interval: std::time::Duration::from_secs(60 * 60),
                    check_fn: Box::new(move || {
                        let uc = update_config_for_leader.clone();
                        Box::pin(async move {
                            let current_config = fuigo_shell::util::config::load_config().await;
                            if current_config.cli.auto_update == Some(false) {
                                return false;
                            }
                            match auto_update::ensure_latest_on_disk(&uc).await {
                                Ok(outcome) => {
                                    if let Some(v) = &outcome.installed {
                                        if let Err(e) = fuigo_shell::managed_config::sync().await {
                                            tracing::warn!(
                                                "Leader auto-update: managed config refresh failed: {e}"
                                            );
                                        }
                                        tracing::info!(
                                            "Leader auto-update: v{v} installed successfully"
                                        );
                                    } else if outcome.relaunch_needed {
                                        tracing::info!(
                                            "Leader auto-update: newer binary already on disk, \
                                             relaunching without download"
                                        );
                                    }
                                    outcome.relaunch_needed
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "Leader auto-update: check/download failed, \
                                         staying alive: {e:#}"
                                    );
                                    false
                                }
                            }
                        })
                    }),
                })
            };
            run_leader(
                &agent_config,
                a.no_exit_on_disconnect,
                a.relay_on_demand,
                leader_auto_update,
                agent_memory_config,
            )
            .await
        }
        None => {
            let mut agent_config = agent_config.clone();
            apply_headless_args_to_config(&agent_args.headless, &mut agent_config);
            run_headless(
                &agent_config,
                agent_args.reauthenticate,
                agent_memory_config,
            )
            .await
        }
    }
}
/// Raise the per-process fd soft limit toward the hard limit.
///
/// Default soft limits (256 macOS, commonly 1024 Linux) are easily exceeded.
/// Each session thread's runtime costs ~3 fds, and a wide parallel subagent wave adds transient fds during the spawn burst.
/// A 1024 limit fails with EMFILE under a ~100-session wave.
/// Targets 65536 on Linux (hard limits are typically at least 1M) and 8192 on macOS (`kern.maxfilesperproc` is often ~10k).
/// No known in-tree `select(2)` users (Rust std/tokio use epoll/kqueue).
/// Residual third-party `FD_SETSIZE` risk is accepted; the prior 8192 cap already exceeded FD_SETSIZE.
///
/// Best-effort: never blocks startup (containers/cgroups may pin limits).
#[cfg(unix)]
fn raise_fd_limit() {
    #[cfg(target_os = "macos")]
    const TARGET: libc::rlim_t = 8192;
    #[cfg(not(target_os = "macos"))]
    const TARGET: libc::rlim_t = 65536;
    unsafe {
        let mut rlim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) != 0 {
            return;
        }
        let new_cur = rlim.rlim_max.min(TARGET);
        if new_cur <= rlim.rlim_cur {
            return;
        }
        let old = rlim.rlim_cur;
        rlim.rlim_cur = new_cur;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &rlim) == 0 {
            tracing::trace!(old, new = new_cur, "raised RLIMIT_NOFILE");
        }
    }
}
#[cfg(not(unix))]
fn raise_fd_limit() {}
/// Single audit point for the `Command::Dashboard` soft-subcommand.
/// Sets `FUIGO_OPEN_DASHBOARD_AT_STARTUP=1` if the user asked for `fuigo dashboard`.
/// Clears `args.command` so the regular subcommand match doesn't try to handle it.
///
/// The dashboard is independent of leader mode: it renders local sessions and, when a leader happens to be present, shows the leader roster too.
/// So `fuigo dashboard` does NOT force leader mode and is compatible with `--no-leader`.
///
/// The only gate is the feature flag: a disabled dashboard (`[dashboard].enabled = false` / `FUIGO_AGENT_DASHBOARD=0`) is a CLI error.
/// It fires here, before the TUI starts, because the welcome view silently drops the equivalent runtime toast.
fn flag_dashboard_at_startup_if_requested(args: &mut PagerArgs) -> Result<()> {
    if !matches!(args.command, Some(Command::Dashboard)) {
        return Ok(());
    }
    if !fuigo_pager::views::dashboard::dashboard_enabled() {
        anyhow::bail!(
            "the Agent Dashboard is disabled. Enable it by removing \
             `[dashboard] enabled = false` from ~/.fuigo/config.toml and \
             unsetting FUIGO_AGENT_DASHBOARD=0."
        );
    }
    args.command = None;
    unsafe { std::env::set_var("FUIGO_OPEN_DASHBOARD_AT_STARTUP", "1") };
    Ok(())
}
const RUNTIME_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
const FUIGO_WORKER_THREADS_ENV: &str = "FUIGO_WORKER_THREADS";
/// tokio defaults to one worker per logical CPU.
/// On a host with hundreds of CPUs that can exhaust a cgroup thread budget at startup and abort under `panic = "abort"`.
/// A terminal UI is I/O-bound, so cap at 8.
const DEFAULT_MAX_WORKER_THREADS: NonZeroUsize = NonZeroUsize::new(8).unwrap();
/// How `FUIGO_WORKER_THREADS` resolved.
#[derive(Debug, PartialEq, Eq)]
enum WorkerCount {
    Accepted(NonZeroUsize),
    Clamped {
        requested: i128,
        used: NonZeroUsize,
        cores: NonZeroUsize,
    },
    Ignored {
        value: String,
        used: NonZeroUsize,
    },
}
impl WorkerCount {
    fn used(&self) -> NonZeroUsize {
        match self {
            Self::Accepted(used) | Self::Clamped { used, .. } | Self::Ignored { used, .. } => *used,
        }
    }
    fn notice(&self) -> Option<String> {
        match self {
            Self::Accepted(_) => None,
            Self::Clamped {
                requested,
                used,
                cores,
            } => Some(format!(
                "fuigo: clamped {FUIGO_WORKER_THREADS_ENV}={requested} to {used} (valid range is 1..={cores})"
            )),
            Self::Ignored { value, .. } => Some(format!(
                "fuigo: ignoring {FUIGO_WORKER_THREADS_ENV}={value:?} (not a valid integer)"
            )),
        }
    }
}
fn cli_worker_threads() -> NonZeroUsize {
    let cores = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    let resolved = match std::env::var(FUIGO_WORKER_THREADS_ENV) {
        Ok(value) => worker_threads_from(Some(&value), cores),
        Err(std::env::VarError::NotPresent) => worker_threads_from(None, cores),
        Err(std::env::VarError::NotUnicode(value)) => WorkerCount::Ignored {
            value: value.to_string_lossy().into_owned(),
            used: default_worker_threads(cores),
        },
    };
    if let Some(notice) = resolved.notice() {
        fuigo_tty_utils::cli_eprintln!("{}", fuigo_tty_utils::untrusted(notice));
    }
    resolved.used()
}
fn worker_threads_from(env_override: Option<&str>, cores: NonZeroUsize) -> WorkerCount {
    match env_override {
        Some(value) => resolve_worker_override(value, cores),
        None => WorkerCount::Accepted(default_worker_threads(cores)),
    }
}
fn default_worker_threads(cores: NonZeroUsize) -> NonZeroUsize {
    cores.min(DEFAULT_MAX_WORKER_THREADS)
}
fn resolve_worker_override(value: &str, cores: NonZeroUsize) -> WorkerCount {
    let Ok(requested) = value.trim().parse::<i128>() else {
        return WorkerCount::Ignored {
            value: value.to_owned(),
            used: default_worker_threads(cores),
        };
    };
    let clamped = requested.clamp(1, cores.get() as i128) as usize;
    let used = NonZeroUsize::new(clamped).expect("clamp floor of 1 guarantees non-zero");
    if requested == used.get() as i128 {
        WorkerCount::Accepted(used)
    } else {
        WorkerCount::Clamped {
            requested,
            used,
            cores,
        }
    }
}
/// A plain runtime drop blocks forever on an uncancellable in-flight blocking task.
/// `shutdown_timeout` abandons it after `grace` so exit can't hang.
fn run_and_shutdown<F: std::future::Future>(
    runtime: tokio::runtime::Runtime,
    fut: F,
    grace: std::time::Duration,
) -> F::Output {
    let output = runtime.block_on(fut);
    runtime.shutdown_timeout(grace);
    output
}
/// Return freed-but-retained jemalloc pages to the OS.
///
/// `arena.<MALLCTL_ARENAS_ALL>.purge` madvises away all dirty/muzzy pages in every arena.
/// The pager invokes this (via the `memory_release` hook) right after known memory cliffs, e.g. dropping a session load's replay transient.
/// Resuming a long session then doesn't leave hundreds of MB of dead pages counted against the process for its lifetime.
/// (macOS keeps `MADV_FREE`d pages in RSS until systemwide pressure.)
#[cfg(all(feature = "jemalloc", unix))]
fn purge_jemalloc_retained_pages() {
    static NAME: &[u8] = b"arena.4096.purge\0";
    let ret = unsafe {
        tikv_jemalloc_sys::mallctl(
            NAME.as_ptr().cast(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 {
        static WARN_ONCE: std::sync::Once = std::sync::Once::new();
        WARN_ONCE.call_once(|| {
            tracing::warn!(
                errno = ret,
                "jemalloc arena purge mallctl failed; retained-page release is inert"
            );
        });
    }
}
/// Allocator gauges for the memory trace (`memory_trace` hook): advance the jemalloc epoch so the `stats.*` reads are current, then read each gauge.
/// Returns `None` if any mallctl fails (trace records the absence).
/// Uses the `tikv-jemalloc-ctl` raw helpers (shared with the heap-profile hooks below) instead of hand-rolled mallctl.
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_allocator_stats() -> Option<fuigo_pager::memory_trace::AllocatorStats> {
    /// SAFETY: callers pass fixed NUL-terminated `stats.*` size_t ctl names.
    unsafe fn gauge(name: &[u8]) -> Option<u64> {
        unsafe {
            tikv_jemalloc_ctl::raw::read::<usize>(name)
                .ok()
                .map(|v| v as u64)
        }
    }
    unsafe {
        tikv_jemalloc_ctl::raw::write(b"epoch\0", 1u64).ok()?;
        Some(fuigo_pager::memory_trace::AllocatorStats {
            allocated: gauge(b"stats.allocated\0")?,
            active: gauge(b"stats.active\0")?,
            resident: gauge(b"stats.resident\0")?,
            mapped: gauge(b"stats.mapped\0")?,
            retained: gauge(b"stats.retained\0")?,
            metadata: gauge(b"stats.metadata\0")?,
        })
    }
}
/// Full jemalloc statistics dump for threshold snapshots (`malloc_stats_print` default human-readable format, arena detail included).
/// This is the artifact the GCS memory-trace upload ships for offline analysis.
/// Raw `tikv_jemalloc_sys` because jemalloc-ctl has no callback-form stats_print.
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_stats_dump() -> String {
    unsafe extern "C" fn append(opaque: *mut std::ffi::c_void, msg: *const std::ffi::c_char) {
        unsafe {
            let out = &mut *opaque.cast::<String>();
            out.push_str(&std::ffi::CStr::from_ptr(msg).to_string_lossy());
        }
    }
    let mut out = String::new();
    unsafe {
        tikv_jemalloc_sys::malloc_stats_print(
            Some(append),
            (&raw mut out).cast(),
            std::ptr::null(),
        );
    }
    out
}
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_heap_stats() -> Option<fuigo_shell::heap_profile::JemallocStats> {
    unsafe {
        tikv_jemalloc_ctl::raw::write(b"epoch\0", 1u64).ok()?;
        let allocated = tikv_jemalloc_ctl::raw::read::<usize>(b"stats.allocated\0").ok()? as u64;
        let resident = tikv_jemalloc_ctl::raw::read::<usize>(b"stats.resident\0").ok()? as u64;
        Some(fuigo_shell::heap_profile::JemallocStats {
            allocated,
            resident,
        })
    }
}
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_set_prof_active(active: bool) -> bool {
    unsafe { tikv_jemalloc_ctl::raw::write(b"prof.active\0", active).is_ok() }
}
#[cfg(all(test, feature = "jemalloc", unix))]
fn jemalloc_read_prof_active() -> Option<bool> {
    unsafe { tikv_jemalloc_ctl::raw::read::<bool>(b"prof.active\0").ok() }
}
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_prof_available() -> bool {
    unsafe { tikv_jemalloc_ctl::raw::read::<bool>(b"opt.prof\0").unwrap_or(false) }
}
#[cfg(all(feature = "jemalloc", unix))]
fn jemalloc_dump_to_path(path: &std::path::Path) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    if !jemalloc_prof_available() {
        return Err("opt.prof false".into());
    }
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    unsafe { tikv_jemalloc_ctl::raw::write(b"prof.dump\0", c.as_ptr()) }.map_err(|e| e.to_string())
}
#[cfg(all(feature = "jemalloc", unix))]
fn install_heap_profile_hooks() {
    fuigo_shell::heap_profile::install(fuigo_shell::heap_profile::HeapProfileHooks {
        stats: jemalloc_heap_stats,
        set_prof_active: jemalloc_set_prof_active,
        dump_to_path: jemalloc_dump_to_path,
        prof_available: jemalloc_prof_available,
    });
}
fn version_text(channel_label: &str) -> String {
    // The first line stays what release tooling parses; only an unstamped build adds a second one.
    let dev = if fuigo_workspace::folder_trust::folder_trust_inert() {
        format!("{}\n", fuigo_workspace::folder_trust::DEV_BUILD_NOTICE)
    } else {
        String::new()
    };
    format!(
        "fuigo {}\n{dev}",
        fuigo_version::display_version_with_commit(fuigo_version::full_version(), channel_label,)
    )
}
fn write_version(writer: &mut impl std::io::Write, channel_label: &str) -> std::io::Result<()> {
    writer.write_all(version_text(channel_label).as_bytes())
}
fn dispatch_version_if_requested(args: &PagerArgs) -> bool {
    if !args.version {
        return false;
    }
    if let Err(error) = write_version(&mut std::io::stdout().lock(), fuigo_update::channel_label())
    {
        fuigo_tty_utils::cli_eprintln!("Error: {}", fuigo_tty_utils::untrusted(error));
        std::process::exit(1);
    }
    true
}
/// `fuigo completions <shell>` runs from shell rc files: answer before the Fuigo home is created or any doc extracted.
fn dispatch_completions_if_requested(args: &PagerArgs) -> bool {
    let Some(Command::Completions { shell }) = &args.command else {
        return false;
    };
    fuigo_pager::completions_cmd::run(*shell);
    true
}
/// `fuigo du` only reads: it runs before the home is created, so a machine without `~/.fuigo` reports empty and stays that way.
fn dispatch_disk_usage_if_requested(args: &PagerArgs) -> bool {
    let Some(Command::DiskUsage(disk_usage_args)) = &args.command else {
        return false;
    };
    // No tracing setup here: its debug-log sink creates `<home>/debug`.
    if let Err(error) = fuigo_pager::disk_usage_cmd::run(disk_usage_args.clone()) {
        fuigo_tty_utils::cli_eprintln!(
            "error: {}",
            fuigo_tty_utils::untrusted(format!("{error:#}"))
        );
        std::process::exit(1);
    }
    true
}
/// `fuigo policy check <file> [--json]` (1.0.36 item a): the same loader as `FUIGO_POLICY_PATH`, no hash, no pin.
/// Exit 0 with the counts and sha256; else exit 78 with the error as one JSON line on stderr.
fn dispatch_policy_if_requested(args: &PagerArgs) -> bool {
    let Some(Command::Policy(policy_args)) = &args.command else {
        return false;
    };
    let fuigo_pager::app::cli::PolicyCommand::Check { file, json } = &policy_args.command;
    use fuigo_workspace::permission::launch_policy::check_file;
    match check_file(file) {
        Ok((rules, sha256)) => {
            let count = |action| rules.iter().filter(|r| r.action == action).count();
            use fuigo_workspace::permission::types::RuleAction;
            let (deny, ask, allow) = (
                count(RuleAction::Deny),
                count(RuleAction::Ask),
                count(RuleAction::Allow),
            );
            if *json {
                fuigo_tty_utils::cli_println!(
                    "{}",
                    serde_json::json!({ "ok": true, "path": file, "sha256": sha256, "deny": deny, "ask": ask, "allow": allow })
                );
            } else {
                fuigo_tty_utils::cli_println!(
                    "ok: {} rules (deny {deny}, ask {ask}, allow {allow}) sha256 {sha256}",
                    rules.len()
                );
            }
            true
        }
        Err(error) => error.exit(),
    }
}
fn dispatch_doctor_if_requested(args: &PagerArgs) -> bool {
    let Some(Command::Doctor(doctor_args)) = &args.command else {
        return false;
    };
    if let Err(error) = fuigo_pager::doctor_cmd::run(doctor_args.clone()) {
        fuigo_tty_utils::cli_eprintln!(
            "Error: {}",
            fuigo_tty_utils::untrusted(format!("{error:#}"))
        );
        std::process::exit(1);
    }
    true
}
/// Startup requirements gate (P183): prints non-fatal warnings (tracing is not up yet, so a warning printed nowhere else would
/// never be seen) and exits 2 with the update/admin guidance when a requirements layer refuses start. Every command that
/// reaches config uses it, so a refusal is always exit 2.
fn validate_requirements_or_exit() {
    let requirements = fuigo_config::validate_requirements_with_warnings();
    for warning in requirements.as_ref().map(Vec::as_slice).unwrap_or_default() {
        fuigo_tty_utils::cli_eprintln!("Warning: {}", fuigo_tty_utils::untrusted(warning));
    }
    if let Err(e) = requirements {
        fuigo_tty_utils::cli_eprintln!("Couldn't start Fuigo: {}", fuigo_tty_utils::untrusted(e));
        fuigo_tty_utils::cli_eprintln!();
        fuigo_tty_utils::cli_eprintln!(
            "Update Fuigo to a version the policy allows, or ask your administrator \
             to fix the managed requirements."
        );
        std::process::exit(2);
    }
}
/// Subscription auth is dispatched before telemetry, session housekeeping and agent startup.
fn dispatch_subscription_if_requested(args: &PagerArgs) -> bool {
    use fuigo_shell::auth::subscription;
    let Some(command) = args.command.as_ref() else {
        return false;
    };
    use fuigo_pager::app::cli::LoginTarget;
    let early_login = matches!(
        command,
        Command::Login {
            provider: Some(LoginTarget::Chatgpt | LoginTarget::Xai | LoginTarget::Plan),
            status: false,
            ..
        }
    );
    if !(early_login
        || matches!(
            command,
            Command::Logout {
                provider: Some(_),
                ..
            } | Command::Models { provider: Some(_) }
        ))
    {
        return false;
    }
    // P183: the same requirements gate as the main path (warnings printed, exit 2 on refusal); this path returns before it
    validate_requirements_or_exit();
    let result = (|| -> anyhow::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            match command {
                Command::Login {
                    provider: Some(target),
                    ..
                } => {
                    let provider = match target {
                        LoginTarget::Chatgpt => subscription::SubscriptionProvider::Chatgpt,
                        LoginTarget::Plan => subscription::SubscriptionProvider::Plan,
                        _ => subscription::SubscriptionProvider::Xai,
                    };
                    subscription::cli_login(provider).await?;
                }
                Command::Logout {
                    provider: Some(provider),
                    account,
                } => {
                    subscription::default_store()?
                        .logout(*provider, account.as_deref())
                        .await?;
                    fuigo_tty_utils::cli_println!(
                        "{} subscription credentials removed from Fuigo.",
                        provider.name()
                    );
                }
                Command::Models {
                    provider: Some(provider),
                } => subscription::cli_models(*provider).await?,
                _ => unreachable!("subscription command checked above"),
            }
            Ok(())
        })
    })();
    if let Err(error) = result {
        fuigo_tty_utils::cli_eprintln!(
            "Fuigo subscription command failed: {}",
            fuigo_tty_utils::untrusted(format!("{error:#}"))
        );
        std::process::exit(1);
    }
    true
}
/// Install the crash recorder and, once it is running, register the hook that lets a remote
/// switch-off delivered mid-session stop it (fuigo-shell calls back through the hook, so it needs
/// no dependency on the crash crate). Returns whether recording started.
fn install_crash_recorder(crash_dir: &std::path::Path) -> bool {
    let installed = fuigo_crash_handler::install(fuigo_crash_handler::CrashHandlerConfig {
        app_version: env!("VERSION_WITH_COMMIT").to_string(),
        crash_dir: crash_dir.to_path_buf(),
    });
    if installed {
        fuigo_shell::util::config::set_crash_recording_stop_hook(fuigo_crash_handler::release_slot);
    }
    installed
}

/// Whether to start process-memory tracing (`$FUIGO_HOME/memtrace/*.jsonl`, on by default).
///
/// `--no-memory` means the embedder owns memory (Murage, Contract E.1) and nothing memory-shaped may
/// be written, so it turns the trace off and nothing in the environment turns it back on: an inherited
/// `FUIGO_MEMTRACE=1` must not defeat the flag. Run without `--no-memory` to investigate a leak.
fn memory_trace_wanted(memory_override: Option<bool>) -> bool {
    memory_override != Some(false)
}
fn install_cli_openrouter_attribution(args: &PagerArgs) -> bool {
    let enabled = !matches!(
        args.command,
        Some(Command::Agent(_) | Command::Leader(_) | Command::Workspace(_))
    ) && match std::env::var("FUIGO_OPENROUTER_ATTRIBUTION") {
        Err(std::env::VarError::NotPresent) => true,
        Ok(value) => value == "1" || value.eq_ignore_ascii_case("true"),
        Err(std::env::VarError::NotUnicode(_)) => false,
    };
    fuigo_shell::sampling::install_openrouter_attribution(enabled)
}

fn main() {
    fuigo_workspace::dispatch_pdf_read();
    // SAFETY: normal startup is still single-threaded.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    unsafe {
        start_env::harden()
    };
    // SAFETY: as above.
    unsafe { fuigo_sandbox::consume_startup_warnings() };
    // S2 (SL-06): Fuigo's own secret-named environment values are recorded before anything is written at rest.
    fuigo_secrets::at_rest::capture_env();
    // u35 t1: folder trust gates every git, jj and direnv Fuigo starts; installed before anything can spawn.
    fuigo_workspace::folder_trust::install_process_judges();
    fuigo_version::set_full_version(env!("VERSION_WITH_COMMIT"));
    fuigo_telemetry::startup::mark_process_start();
    // Persist every trust-set write to the unified log from the first one, rather
    // than relying on a Config path having run. See `TrustRecordSink`.
    fuigo_shell::agent::config::install_trust_record_sink();
    fuigo_shell::agent::folder_trust::install_project_agent_trust();
    if let Some(code) = fuigo_pager::app::mermaid_worker::maybe_run_render_subprocess() {
        std::process::exit(code);
    }
    if let Some(code) = fuigo_pager::voice::maybe_run_capture_subprocess() {
        std::process::exit(code);
    }
    set_release_channel(ReleaseChannel::from_label(
        fuigo_update::channel_name().unwrap_or_default(),
    ));
    let mut args = PagerArgs::parse_cli();
    if let Err(error) = args.resolve_launch(fuigo_pager::app::cli::LaunchIo {
        stdin_tty: std::io::stdin().is_terminal(),
        stdout_tty: std::io::stdout().is_terminal(),
        read_stdin: || std::io::read_to_string(std::io::stdin().lock()),
    }) {
        if let Some(usage_error) = fuigo_pager::app::cli::launch_usage_error(&error) {
            fuigo_tty_utils::cli_eprintln!("{}", fuigo_tty_utils::untrusted(usage_error));
            std::process::exit(usage_error.exit_code());
        }
        fuigo_tty_utils::cli_eprintln!("error: {}", fuigo_tty_utils::untrusted(error));
        std::process::exit(1);
    }
    install_cli_openrouter_attribution(&args);
    if dispatch_version_if_requested(&args)
        || dispatch_doctor_if_requested(&args)
        || dispatch_policy_if_requested(&args)
        || dispatch_completions_if_requested(&args)
        || dispatch_disk_usage_if_requested(&args)
    {
        exit_nonzero_if_stdout_failed();
        return;
    }
    // The config overlay's deny rules, as they are now, for every subcommand.
    fuigo_config::overlay_denies();
    // 1.0.36 item a: the launch permission policy, read once, verified against the launcher's hash and pinned before any
    // subcommand runs (a bad file is exit 78 with one JSON line on stderr). Unset: one environment read, nothing else.
    if let Err(error) = fuigo_workspace::permission::launch_policy::init_process_from_env() {
        error.exit();
    }
    // Create the Fuigo home (mode 0700 whatever the umask) before anything else can create it implicitly.
    let _ = fuigo_config::fuigo_home();
    fuigo_shell::agent::config::install_system_proxy();
    // P195 (K26): raise the open-file limit, then refuse a start under the floor, BEFORE the subscription
    // commands (`login`, `logout`, `models`) and the requirements gate, so those never fail with a generic error or EMFILE.
    raise_fd_limit();
    refuse_start_if_open_file_limit_too_low();
    if dispatch_subscription_if_requested(&args) {
        exit_nonzero_if_stdout_failed();
        return;
    }
    if let Some(Command::Remote(command)) = &args.command {
        use fuigo_pager::app::cli::RemoteCommand;
        use fuigo_shell::phone::cli;

        validate_requirements_or_exit();
        let home = fuigo_config::fuigo_home();
        let result = match command {
            RemoteCommand::Status => {
                cli::status(&home);
                Ok(())
            }
            RemoteCommand::Devices => {
                cli::devices(&home);
                Ok(())
            }
            RemoteCommand::Login | RemoteCommand::Logout => {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|runtime| {
                        runtime.block_on(async {
                            if matches!(command, RemoteCommand::Login) {
                                cli::login(&home).await
                            } else {
                                cli::logout(&home).await
                            }
                        })
                    })
            }
        };
        if let Err(error) = result {
            fuigo_tty_utils::cli_eprintln!("error: {}", fuigo_tty_utils::untrusted(error));
            std::process::exit(1);
        }
        exit_nonzero_if_stdout_failed();
        return;
    }
    fuigo_pager_minimal::install();
    #[cfg(all(feature = "jemalloc", unix))]
    fuigo_pager::memory_release::install_release_hook(purge_jemalloc_retained_pages);
    #[cfg(all(feature = "jemalloc", unix))]
    {
        fuigo_pager::memory_trace::install_allocator_stats_provider(jemalloc_allocator_stats);
        fuigo_pager::memory_trace::install_allocator_dump_provider(jemalloc_stats_dump);
    }
    #[cfg(all(feature = "jemalloc", unix))]
    install_heap_profile_hooks();
    if memory_trace_wanted(args.memory_enabled_override()) {
        fuigo_pager::memory_trace::start(fuigo_pager::memory_trace::default_dir());
    }
    validate_requirements_or_exit();
    let _sentry_guard = fuigo_telemetry::sentry::init(fuigo_telemetry::sentry::Config {
        client: "fuigo-pager",
        client_version: PAGER_CLIENT_VERSION,
        release: env!("VERSION_WITH_COMMIT"),
        disabled: fuigo_shell::agent::config::is_error_reporting_disabled_sync(),
    });
    fuigo_pager::docs::extract_user_guide_docs(&fuigo_shell::util::fuigo_home::fuigo_home());
    fuigo_crash_handler::install_terminal_restore_only();
    // On by default; `[diagnostics] crash_handler = false` or FUIGO_CRASH_HANDLER=0 turns it off.
    // Each session writes only its own slot under $FUIGO_HOME/crash/, and a session reports only
    // slots whose owner process is dead, so concurrent sessions never steal each other's evidence.
    // Reports stay on disk; nothing is uploaded.
    if fuigo_shell::util::config::load_crash_handler_enabled_sync() {
        let crash_dir = fuigo_shell::util::fuigo_home::fuigo_home().join("crash");
        // Only a session with a person at the terminal claims and announces earlier crashes; a
        // headless run, editor (ACP) child or leader would consume the report where nobody sees
        // the notice. Every process still records its own crash.
        // Every process sweeps empty slots of dead sessions (killed runs; on Windows every
        // ordinary exit), which never touches a written blob or a live slot.
        let reports = if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
            fuigo_crash_handler::check_previous_crashes(&crash_dir, env!("VERSION_WITH_COMMIT"))
        } else {
            fuigo_crash_handler::sweep_dead_slots(&crash_dir);
            Vec::new()
        };
        // Benign panics (a closed output pipe, a full disk) keep their report but get no notice.
        if let Some(notice) = fuigo_crash_handler::startup_notice(&reports) {
            // fd 2 may be a dead pane; a panicking eprintln! would itself abort.
            for line in notice.lines() {
                fuigo_pager::best_effort_stderr::eprint_line(
                    &fuigo_tty_utils::scrub_unsafe_display(line, Some(' ')),
                );
            }
            fuigo_pager::best_effort_stderr::eprint_line("");
        }
        if !install_crash_recorder(&crash_dir) {
            fuigo_pager::best_effort_stderr::eprint_line(&format!(
                "warning: crash recording is on but could not start (check permissions on {})",
                fuigo_tty_utils::untrusted(crash_dir.display())
            ));
        }
    }
    let crashed = fuigo_active_sessions::collect_crashed().unwrap_or_default();
    if !crashed.is_empty() {
        tracing::info!(
            count = crashed.len(),
            "Found crashed sessions from a previous run"
        );
    }
    let workers = cli_worker_threads();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(workers.get()).enable_all();
    let runtime =
        fuigo_tty_utils::runtime::build_with_blocking_pool(&mut builder).unwrap_or_else(|e| {
            fuigo_tty_utils::cli_eprintln!(
                "fuigo: failed to start tokio runtime: {} (exit {RUNTIME_STARTUP_FAILURE_EXIT_CODE}: \
                 Fuigo never started, nothing was run)",
                fuigo_tty_utils::untrusted(e)
            );
            shutdown_and_flush_telemetry(RUNTIME_STARTUP_FAILURE_EXIT_CODE);
        });
    let result = run_and_shutdown(runtime, async_main(args), RUNTIME_SHUTDOWN_GRACE);
    fuigo_telemetry::debug_log::flush();
    match result {
        // A permission denial ended the run: report it in one English line with its remedy
        // (Contract D.2.3) and exit with the dedicated code (D.2.1). This arm sits ahead of the
        // generic `Err` arm on purpose — a run blocked by policy must never be reported as
        // `exit(1)`, which is what a crash reports (D.3). The line is written for every
        // `--output-format` and is not gated on a TTY.
        Ok(HeadlessOutcome::PermissionDenied(denial)) => {
            fuigo_tty_utils::restore_native_stderr();
            finalize_span_profile();
            // A tool refusal already printed its one line (rule and remedy) when it happened.
            if !denial.reported {
                fuigo_pager::best_effort_stderr::eprint_line(
                    &fuigo_tty_utils::scrub_unsafe_display(&denial.human_line(), Some(' ')),
                );
            }
            drop(_sentry_guard);
            std::process::exit(denial.exit_code());
        }
        // A closed stdout (`fuigo export | head`) surfaces as a propagated BrokenPipe: nobody is reading, so end quietly
        Err(e) if fuigo_tty_utils::best_effort_stdout::error_chain_is_gone_reader(e.as_ref()) => {
            fuigo_tty_utils::best_effort_stdout::note_reader_gone();
            fuigo_tty_utils::restore_native_stderr();
            finalize_span_profile();
            drop(_sentry_guard);
            std::process::exit(0);
        }
        Err(e) => {
            fuigo_tty_utils::restore_native_stderr();
            finalize_span_profile();
            // fd 2 is very likely the pane the user just closed; a panicking write would abort the process
            // An interrupt (SIGINT/SIGTERM/SIGHUP) keeps its signal exit code, and the owned child
            // trees are reaped first: process::exit skips Drop, so nothing else would.
            let exit_code = match e.downcast_ref::<fuigo_pager::headless::HeadlessInterrupted>() {
                Some(interrupt) => {
                    fuigo_tty_utils::global_process_scope().kill_all();
                    interrupt.exit_code()
                }
                None => 1,
            };
            let report = headless_error_report(&e);
            fuigo_pager::best_effort_stderr::eprint_line(&report);
            drop(_sentry_guard);
            std::process::exit(exit_code);
        }
        Ok(HeadlessOutcome::Finished) => {
            if fuigo_tty_utils::best_effort_stdout::hard_failure() {
                // Same shutdown order as the `Err` arm: profile, then the Sentry guard's own flush.
                finalize_span_profile();
                drop(_sentry_guard);
                std::process::exit(STDOUT_FAILURE_EXIT_CODE);
            }
        }
    }
    finalize_span_profile();
}
/// The stderr report of a failed headless run. P149 (S8): it is a display sink like the TUI and ACP ones, so the
/// credentials this process sent are replaced in it (a provider that echoes the key in its error text).
fn headless_error_report(e: &anyhow::Error) -> String {
    let report = match e.downcast_ref::<fuigo_pager::app::StartupFailure>() {
        Some(startup) => startup.user_report(),
        None => format!("Error: {}", fuigo_tty_utils::untrusted(format!("{e:#}"))),
    };
    fuigo_telemetry::sent_credentials::scrub_owned(report)
}
/// Exit code when a CLI print failed for a reason other than a gone reader (EIO, disk full, a tty
/// stuck non-blocking): the output is truncated and the note already went to stderr once, so the
/// run must not report success. A gone reader is not a failure: nobody was reading.
const STDOUT_FAILURE_EXIT_CODE: i32 = 1;
/// The exit code a successful CLI path ends with once its stdout writes are accounted for.
fn stdout_exit_code() -> i32 {
    if fuigo_tty_utils::best_effort_stdout::hard_failure() {
        STDOUT_FAILURE_EXIT_CODE
    } else {
        0
    }
}
/// [`stdout_exit_code`] for the pre-runtime dispatches (`--version`, `doctor`, subscription
/// commands), which return from `main` before any guard exists.
fn exit_nonzero_if_stdout_failed() {
    let code = stdout_exit_code();
    if code != 0 {
        std::process::exit(code);
    }
}
fn headless_output(args: &PagerArgs) -> Result<(OutputFormat, Option<serde_json::Value>)> {
    let schema = args
        .json_schema
        .as_deref()
        .map(fuigo_pager::headless::parse_json_schema)
        .transpose()?;
    let format = match args.output_format {
        OutputFormat::Plain if schema.is_some() => OutputFormat::Json,
        format => format,
    };
    Ok((format, schema))
}
/// The process the user started, and signals, is the sandbox wrapper: when it ends, so does this one, as on SIGTERM. A
/// Fuigo started by a program inside a sandbox has another parent, and may outlive it.
#[cfg(target_os = "linux")]
fn end_with_sandbox_wrapper() {
    if !fuigo_sandbox::is_inside_bwrap() {
        return;
    }
    let wrapper = std::os::unix::process::parent_id();
    if !std::fs::read_to_string(format!("/proc/{wrapper}/comm"))
        .is_ok_and(|name| name.trim_end() == "bwrap")
    {
        return;
    }
    if let Err(error) = fuigo_tty_utils::kill_current_process_on_parent_death() {
        tracing::warn!(%error, "Fuigo will not end with its sandbox wrapper");
    } else if std::os::unix::process::parent_id() != wrapper {
        // It ended before the line above, which then sends nothing
        // SAFETY: raise with a valid signal number only
        unsafe { libc::raise(libc::SIGTERM) };
    }
}
/// Returns [`HeadlessOutcome`] rather than `()` so a headless permission denial reaches the exit
/// path as itself. Every other command finishes with `HeadlessOutcome::Finished` (via
/// `From<()>`), which is why the conversion is one call per delegating `return` and the compiler
/// refuses to let a new command path forget to say what it finished as.
///
/// Contract D.2.1: the denial may **not** travel in `Err`, because `main` reports every `Err` as
/// `exit(1)` and a blocked run would then be indistinguishable from a crash (D.3).
#[tracing::instrument(level = "debug", skip_all)]
async fn async_main(args: PagerArgs) -> Result<HeadlessOutcome> {
    fuigo_extra_ca::ensure_default_crypto_provider();
    let mut args = args.apply_cwd()?;
    if fuigo_shell::auth::launch_credential().is_some_and(|launch| launch.token().is_some()) {
        fuigo_shell::config::load_agent_config_disk_only()
            .map_err(anyhow::Error::msg)?
            .create_auth_manager()
            .check_launch_token()?;
    }
    if let Some(ref mode) = args.compaction_mode {
        unsafe { std::env::set_var("FUIGO_COMPACTION_MODE", mode) };
    }
    if let Some(ref detail) = args.compaction_detail {
        unsafe { std::env::set_var("FUIGO_COMPACTION_DETAIL", detail) };
    }
    if args.chat() {
        unsafe {
            std::env::set_var(fuigo_shell::agent::chat_modes::FUIGO_CHAT_MODE_ENV, "1");
        }
    }
    if let Some(ref socket) = args.leader_socket {
        unsafe { std::env::set_var(fuigo_shell::leader::LEADER_SOCKET_ENV, socket) };
    }
    if let Some(ref path) = args.debug_file {
        unsafe {
            std::env::set_var("FUIGO_DEBUG_LOG", path);
            std::env::remove_var("FUIGO_LOG_FILE");
        }
    }
    if args.debug || args.debug_file.is_some() {
        let set_if_unset = |k: &str, v: &str| {
            if std::env::var_os(k).is_none() {
                unsafe { std::env::set_var(k, v) };
            }
        };
        set_if_unset("FUIGO_DEBUG_LOG", "1");
        set_if_unset("FUIGO_HOOKS_LOG", "1");
    }
    if let Some(Command::Completions { shell }) = &args.command {
        fuigo_pager::completions_cmd::run(*shell);
        return Ok(HeadlessOutcome::Finished);
    }
    if let Some(Command::Wrap(ref wrap_args)) = args.command {
        // `wrap` returns before `apply_sandbox`; on Windows its command runs unsandboxed, so say so first.
        if let Some(line) = fuigo_shell::config::wrap_sandbox_warning_line() {
            fuigo_tty_utils::cli_eprintln!("{}", line);
        }
        return fuigo_pager::wrap_cmd::run(wrap_args).map(HeadlessOutcome::from);
    }
    if let Err(error) = args.pin_local_resume_target() {
        if args.is_headless() && (args.continue_last_session || args.is_ranked_resume()) {
            let (format, _) = headless_output(&args)?;
            fuigo_pager::headless::emit_startup_error(format, &format!("{error:#}"));
        }
        return Err(error);
    }
    let saved_profile = args.saved_resume_profile();
    let sandbox_profile_arg = match args.startup_sandbox_profile(saved_profile.as_deref()) {
        fuigo_pager::app::cli::SandboxStartup::Apply(profile) => profile,
        fuigo_pager::app::cli::SandboxStartup::Conflict { requested, saved } => {
            fuigo_tty_utils::cli_eprintln!(
                "{}",
                fuigo_pager::app::cli::sandbox_conflict_message(&requested, &saved)
            );
            std::process::exit(1);
        }
    };
    if args.trust {
        match std::env::current_dir() {
            Ok(cwd) => fuigo_workspace::folder_trust::report_cli_trust_grant(
                &fuigo_workspace::folder_trust::grant_folder_trust(&cwd),
            ),
            Err(e) => {
                fuigo_tty_utils::cli_eprintln!(
                    "warning: --trust: failed to resolve cwd; folder not trusted: {}",
                    fuigo_tty_utils::untrusted(e)
                );
            }
        }
    }
    if args.is_headless() {
        // Latch SIGINT/SIGTERM/SIGHUP before the startup work below, so the headless run reports them.
        fuigo_pager::headless::arm_interrupt_watch();
    }
    if command_needs_pre_sandbox_policy_heal(args.command.as_ref()) {
        match fuigo_shell::config::load_agent_config_disk_only() {
            Ok(agent_cfg) => {
                let auth_manager = std::sync::Arc::new(fuigo_shell::auth::AuthManager::new(
                    &fuigo_shell::util::fuigo_home::fuigo_home(),
                    agent_cfg.fuigo_com_config.clone(),
                ));
                auth_manager.configure_refresher(
                    agent_cfg.fuigo_com_config.auth_provider_command.clone(),
                    None,
                );
                fuigo_shell::managed_config::ensure_managed_policy_present(&auth_manager).await;
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "managed policy: skipped session-start heal (disk config load failed)"
                );
            }
        }
    }
    // F12: a headless run without session persistence turns the switch on before the sandbox installs, since
    // installing flushes the sandbox event log under FUIGO_HOME/sessions (headless.rs sets it again; idempotent).
    if args.no_session_persistence && args.command.is_none() && args.is_headless() {
        fuigo_shell::session::disable_session_persistence();
    }
    match update_sandbox_plan(args.command.as_ref(), fuigo_sandbox::is_confined()) {
        UpdateSandbox::Apply => fuigo_shell::config::apply_sandbox(
            None,
            sandbox_profile_arg.as_deref(),
            args.cwd.as_deref(),
        ),
        UpdateSandbox::Skip => {}
        UpdateSandbox::RefuseConfined => {
            fuigo_tty_utils::cli_eprintln!(
                "error: Fuigo is running confined in a sandbox, so `fuigo update` cannot install here. \
                 Run `fuigo update` outside the sandbox."
            );
            std::process::exit(1);
        }
    }
    #[cfg(target_os = "linux")]
    end_with_sandbox_wrapper();
    flag_dashboard_at_startup_if_requested(&mut args)?;
    let is_interactive = args.command.is_none() && !args.is_headless();
    fuigo_shell::http::set_client_name(if is_interactive {
        fuigo_workspace::permission::ClientType::FuigoPager
    } else {
        fuigo_workspace::permission::ClientType::Generic
    });
    if let Some(identity) = process_identity(args.command.as_ref(), is_interactive) {
        set_identity(identity);
    }
    let update_config = build_update_config();
    if let Some(command) = args.command.take() {
        match command {
            Command::Remote(_) => unreachable!("Remote commands use early dispatch"),
            Command::GenerateRule { .. } => unreachable!("resolved into an interactive prompt"),
            Command::About { json } => {
                fuigo_pager::about_cmd::run(json)?;
                return Ok(HeadlessOutcome::Finished);
            }
            Command::Version { json } => {
                if json {
                    let payload = serde_json::json!({
                        "currentVersion": env!("VERSION_WITH_COMMIT"),
                        "channel": fuigo_update::channel_name().unwrap_or("unknown"),
                    });
                    fuigo_tty_utils::cli_println!("{}", serde_json::to_string(&payload)?);
                } else {
                    write_version(&mut std::io::stdout().lock(), fuigo_update::channel_label())?;
                }
                return Ok(HeadlessOutcome::Finished);
            }
            Command::Agent(agent_args) => {
                if args.leader || args.no_leader {
                    let flag = if args.leader {
                        "--leader"
                    } else {
                        "--no-leader"
                    };
                    anyhow::bail!(
                        "top-level {flag} applies to the pager TUI, not the agent subcommand. \
                         Use `fuigo-pager agent {flag}` instead."
                    );
                }
                enforce_version_policy_or_exit();
                return run_agent_command(
                    agent_args,
                    &args,
                    fuigo_shell::agent::config::CliAgentOverrides {
                        tools: fuigo_pager::headless::parse_comma_list(Some(
                            &args.cli_tools.join(","),
                        )),
                        disallowed_tools: fuigo_pager::headless::parse_comma_list(Some(
                            &args.cli_disallowed_tools.join(","),
                        )),
                        max_turns: args.max_turns,
                        ..Default::default()
                    },
                    &update_config,
                )
                .await
                .map(HeadlessOutcome::from);
            }
            Command::Doctor(_) => {
                unreachable!("doctor was consumed before runtime startup")
            }
            Command::Policy(_) => {
                unreachable!("policy was consumed before runtime startup")
            }
            Command::Inspect { json } => {
                let cwd = std::env::current_dir().unwrap_or_default();
                fuigo_shell::inspect::inspect(&cwd, json).await?;
                return Ok(HeadlessOutcome::Finished);
            }
            Command::Setup { json } => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                run_setup_command(json).await;
                return Ok(HeadlessOutcome::Finished);
            }
            Command::Mcp(mcp_args) => {
                init_tracing_simple("cli");
                return fuigo_pager::mcp_cmd::run(mcp_args)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::Plugin(plugin_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                return fuigo_pager::plugin_cmd::run(plugin_args)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::Models { .. } => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                let agent_config = fuigo_shell::config::load_agent_config_disk_only()
                    .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
                return fuigo_pager::models::list_available_models(&agent_config)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::Leader(leader_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                return run_leader_mgmt(leader_args)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::Worktree(worktree_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                let agent_config = fuigo_shell::config::load_agent_config_disk_only()
                    .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
                return fuigo_pager::worktree_cmd::run(worktree_args, &agent_config)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::DiskUsage(disk_usage_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                return fuigo_pager::disk_usage_cmd::run(disk_usage_args)
                    .map(HeadlessOutcome::from);
            }
            Command::Workspace(workspace_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                return run_workspace_mgmt(workspace_args)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::Sessions(sessions_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                let agent_config = fuigo_shell::config::load_agent_config_disk_only()
                    .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
                return fuigo_pager::sessions_cmd::run(sessions_args, &agent_config)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::Usage(usage_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                return fuigo_pager::usage_cmd::run(usage_args).map(HeadlessOutcome::from);
            }
            Command::Share(ref share_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                let agent_config = fuigo_shell::config::load_agent_config_disk_only()
                    .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
                return fuigo_pager::share_cmd::run(share_args, &agent_config)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::Export(export_args) => {
                init_tracing_simple("cli");
                return fuigo_pager::export_cmd::run(export_args).map(HeadlessOutcome::from);
            }
            Command::Trace(trace_args) => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                let agent_config = fuigo_shell::config::load_agent_config_disk_only()
                    .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
                return fuigo_pager::trace_cmd::run(trace_args, &agent_config)
                    .await
                    .map(HeadlessOutcome::from);
            }
            Command::Memory(memory_args) => {
                return fuigo_pager::memory_cmd::run(memory_args).map(HeadlessOutcome::from);
            }
            Command::Update {
                check,
                json,
                force_reinstall,
                version,
                version_arg,
                alpha,
                stable,
                enterprise,
                trigger,
                auto,
            } => {
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                let channel_switch = get_channel_switch(alpha, stable, enterprise);
                let trigger = resolve_update_trigger(trigger.as_deref(), auto);
                return run_update_command(
                    check,
                    json,
                    force_reinstall,
                    version.or(version_arg),
                    channel_switch,
                    trigger,
                    &update_config,
                )
                .await
                .map(HeadlessOutcome::from);
            }
            Command::Login {
                acp_terminal,
                provider,
                status,
                legacy: _,
                oauth,
                device_auth,
                devbox,
            } => {
                if acp_terminal {
                    fuigo_pager::login_cmd::run_acp_terminal_login().await?;
                    return Ok(HeadlessOutcome::Finished);
                }
                // Explicit OIDC flags are the old path; everything else goes through the picker
                // module (`--provider`, `--status`, or the picker itself).
                let old_sso_flags =
                    provider.is_none() && !status && (oauth || device_auth || devbox);
                if !old_sso_flags {
                    match fuigo_pager::login_cmd::run(provider, status).await? {
                        fuigo_pager::login_cmd::Next::Done => return Ok(HeadlessOutcome::Finished),
                        fuigo_pager::login_cmd::Next::Exit(code) => std::process::exit(code),
                        fuigo_pager::login_cmd::Next::Sso => {}
                    }
                }
                init_tracing_simple("cli");
                let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
                let config = fuigo_shell::config::load_agent_config_disk_only()
                    .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
                fuigo_shell::auth::run_cli_login(&config, oauth, device_auth, devbox).await?;
                fuigo_tty_utils::cli_println!();
                fuigo_shell::instrumentation::finalize_and_exit(stdout_exit_code());
            }
            Command::Logout { provider, account } => {
                if let Some(provider) = provider {
                    fuigo_shell::auth::subscription::default_store()?
                        .logout(provider, account.as_deref())
                        .await?;
                    fuigo_tty_utils::cli_println!(
                        "{} subscription credentials removed from Fuigo.",
                        provider.name()
                    );
                    return Ok(HeadlessOutcome::Finished);
                }
                init_tracing_simple("cli");
                let subscriptions = fuigo_shell::auth::subscription::default_store()?
                    .logout_all()
                    .await;
                let mut failure = None;
                match subscriptions {
                    Err(fuigo_shell::auth::subscription::SubscriptionError::Revocation) => {
                        fuigo_tty_utils::cli_eprintln!(
                            "{}",
                            fuigo_shell::auth::subscription::SubscriptionError::Revocation
                        );
                    }
                    Err(error) => failure = Some(error),
                    Ok(()) if fuigo_shell::auth::subscription::plan_enabled() => {
                        fuigo_tty_utils::cli_println!(
                            "Signed out of ChatGPT plan. Other subscription credentials were removed locally only."
                        );
                    }
                    Ok(()) => fuigo_tty_utils::cli_println!(
                        "All subscription credentials removed locally; provider tokens were not revoked."
                    ),
                }
                let config = fuigo_shell::config::load_agent_config_disk_only()
                    .map_err(|e| anyhow::anyhow!("Failed to create agent config: {e}"))?;
                let logout = fuigo_shell::auth::run_cli_logout(&config).await;
                if let Some(error) = failure {
                    if let Err(other) = logout {
                        anyhow::bail!("{error}. {other}");
                    }
                    return Err(error.into());
                }
                logout?;
                fuigo_shell::instrumentation::finalize_and_exit(stdout_exit_code());
            }
            Command::Wrap(ref wrap_args) => {
                return fuigo_pager::wrap_cmd::run(wrap_args).map(HeadlessOutcome::from);
            }
            Command::Completions { shell } => {
                fuigo_pager::completions_cmd::run(shell);
                return Ok(HeadlessOutcome::Finished);
            }
            Command::Dashboard => {
                args.command = Some(Command::Dashboard);
                flag_dashboard_at_startup_if_requested(&mut args)?;
            }
        }
    }
    if args.is_headless() {
        let headless_prompt = fuigo_pager::headless::HeadlessPrompt::from_launch(&args)?;
        if fuigo_shell::auth::is_launch_run()
            && let Some(fuigo_pager::headless::HeadlessPrompt::Text(text)) = &headless_prompt
            && matches!(text.split_whitespace().next(), Some("/login" | "/logout"))
            && !args.verbatim
        {
            fuigo_tty_utils::cli_eprintln!("{}", fuigo_shell::auth::launch_auth_refusal());
            return Ok(HeadlessOutcome::Finished);
        }
        if args.memory_flush
            && headless_prompt.is_none()
            && args.resume_session.is_none()
            && args.load_session.is_none()
            && !args.continue_last_session
        {
            anyhow::bail!("--memory-flush without a prompt requires --resume/-r or --continue/-c");
        }
        init_tracing_simple(HEADLESS_ENTRYPOINT);
        let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
        enforce_version_policy_or_exit();
        let launch_yolo = fuigo_shell::util::config::effective_yolo_for_launch(
            args.yolo,
            args.permission_mode_flag.as_deref(),
            None,
        );
        if let Some(warning) = launch_yolo.blocked_warning {
            fuigo_tty_utils::cli_eprintln!("fuigo: {}", fuigo_tty_utils::untrusted(warning));
        }
        let (output_format, json_schema) = headless_output(&args)?;
        // Resolved before the options struct partially moves `args`.
        let total_timeout = args.headless_total_timeout();
        let memory_enabled_override = args.memory_enabled_override();
        let memory_flush = args.memory_flush;
        let peer = args.peer;
        return fuigo_pager::headless::run_single_turn(
            headless_prompt,
            args.verbatim,
            fuigo_pager::headless::HeadlessOptions {
                session_id: args.session_id.clone(),
                resume: args.resume_session.or(args.load_session),
                resume_title_pinned: args.resume_target_pinned,
                pinned_local_resume_cwd: args.pinned_local_resume_cwd,
                cwd: args.cwd,
                yolo: launch_yolo.yolo,
                trust: args.trust,
                output_format,
                include_partial_messages: args.include_partial_messages,
                json_schema,
                model: args.model,
                rules: args.rules,
                system_prompt_override: args.system_prompt_override.clone(),
                continue_last_session: args.continue_last_session,
                fork_session: args.fork_session,
                worktree: args.worktree,
                worktree_ref: args.worktree_ref,
                restore_code: args.restore_code,
                agent: args.agent.clone(),
                agents_json: args.agents_json.clone(),
                cli_tools: (!args.cli_tools.is_empty()).then(|| args.cli_tools.join(",")),
                cli_disallowed_tools: (!args.cli_disallowed_tools.is_empty())
                    .then(|| args.cli_disallowed_tools.join(",")),
                disable_web_search: args.disable_web_search,
                allow_rules: args.allow_rules.clone(),
                deny_rules: args.deny_rules.clone(),
                max_turns: args.max_turns,
                permission_mode_flag: args.permission_mode_flag.clone(),
                reasoning_effort: args.reasoning_effort.clone(),
                wait_for_background: !args.no_wait_for_background,
                background_wait_timeout: std::time::Duration::from_secs(
                    args.background_wait_timeout_secs,
                ),
                total_timeout,
                memory_flush,
                peer,
                memory_enabled_override,
                no_session_persistence: args.no_session_persistence,
                no_subagents: args.no_subagents,
                no_plan: args.no_plan,
            },
        )
        .await;
    }
    if args.no_session_persistence {
        // Warn, don't refuse: an interactive session is saved as usual.
        fuigo_tty_utils::cli_eprintln!(
            "fuigo: warning: --no-session-persistence only applies to headless runs (-p); this session is saved as usual"
        );
    }
    enforce_version_policy_or_exit();
    let _otel_guard = fuigo_telemetry::otel_layer::otel_guard();
    type UpdateWaitHandle = tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>;
    let bg_update_wait: std::sync::Arc<tokio::sync::Mutex<Option<UpdateWaitHandle>>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let bg_update_rx: Option<tokio::sync::oneshot::Receiver<Option<auto_update::UpdateAvailable>>> =
        if should_check_for_updates(args.no_auto_update) {
            let update_config = update_config.clone();
            let wait_slot = bg_update_wait.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let check = auto_update::check_update_background(&update_config).await;
                if let Some(mut child) = check.download {
                    *wait_slot.lock().await = Some(tokio::spawn(async move { child.wait().await }));
                }
                let _ = tx.send(check.update);
            });
            Some(rx)
        } else {
            None
        };
    // Subscription model lists older than a day refresh in the background; never blocks startup.
    fuigo_shell::auth::subscription::catalog::spawn_startup_refresh();
    let result = fuigo_pager::app::run(args, bg_update_rx).await;
    fuigo_sandbox::flush();
    match result {
        Ok(true) => {
            let adopted = bg_update_wait.lock().await.take();
            if finish_update_on_exit(adopted, &update_config).await {
                fuigo_tty_utils::cli_eprintln!("Update installed. Run `fuigo` to start.");
            } else {
                fuigo_tty_utils::cli_eprintln!(
                    "Update did not complete. Run `fuigo update` to retry."
                );
            }
            Ok(HeadlessOutcome::Finished)
        }
        Ok(false) => Ok(HeadlessOutcome::Finished),
        Err(e) => Err(e),
    }
}
/// Complete the update after a quit-for-update (Ctrl+U) exit.
/// Returns `true` when an update path completed without a reported failure.
///
/// Prefers awaiting the parked waiter for the background `fuigo update` child spawned at startup; the download is usually already done or in flight.
/// It falls back to a fresh blocking `fuigo update` only when there is no waiter or the child failed.
/// (No waiter means the spawn failed or no download was needed because the target was already on disk.)
/// The blocking run itself resolves to "Already up to date" without downloading when the disk is current.
#[tracing::instrument(level = "debug", skip_all)]
async fn finish_update_on_exit(
    adopted: Option<tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>>,
    update_config: &UpdateConfig,
) -> bool {
    let run_blocking = |reason: Option<String>| async move {
        if let Some(reason) = reason {
            fuigo_tty_utils::cli_eprintln!("{}", fuigo_tty_utils::untrusted(reason));
        }
        auto_update::run_update_if_available(
            auto_update::UpdateRunMode::Blocking,
            false,
            auto_update::CliUpdateTrigger::UserCommand,
            update_config,
        )
        .await
        .is_ok()
    };
    match adopted {
        Some(handle) => {
            fuigo_tty_utils::cli_eprintln!("Waiting for the update download to finish...");
            match handle.await {
                Ok(Ok(status)) if status.success() => true,
                Ok(Ok(status)) => {
                    run_blocking(Some(format!(
                        "Background update exited with {status}; retrying..."
                    )))
                    .await
                }
                Ok(Err(e)) => {
                    run_blocking(Some(format!(
                        "Could not wait for the background update ({e}); retrying..."
                    )))
                    .await
                }
                Err(join_err) => {
                    run_blocking(Some(format!(
                        "Background update waiter failed ({join_err}); retrying..."
                    )))
                    .await
                }
            }
        }
        None => run_blocking(None).await,
    }
}
/// Build an [`UpdateConfig`] from the current environment and config files.
fn build_update_config() -> UpdateConfig {
    let environment = fuigo_shell::env::FuigoBuildEnvironment::from_flags(false, false);
    let mut config = UpdateConfig::from_environment(&environment);
    config.deployment_key = fuigo_shell::agent::config::EndpointsConfig::default().deployment_key;
    config.npm_registry = std::env::var(obfstr::obfstr!("FUIGO_NPM_REGISTRY"))
        .ok()
        .or_else(fuigo_shell::util::config::load_npm_registry_sync);
    if let Ok(root) = fuigo_shell::config::load_effective_config_disk_only()
        && let Some(ch) = fuigo_shell::util::config::channel_from_toml_opt(&root)
    {
        config.channel = ch;
    }
    config
}
/// Central gate for auto-update checks; add new suppression rules here, not at call sites.
fn should_check_for_updates(no_auto_update_flag: bool) -> bool {
    if cfg!(debug_assertions) {
        return false;
    }
    if no_auto_update_flag {
        return false;
    }
    !std::env::var_os("FUIGO_DISABLE_AUTOUPDATER")
        .is_some_and(|v| env_flag_enabled(&v.to_string_lossy()))
}
/// Gate for the stdio agent's background auto-update: only the direct stdio agent, from the managed install.
/// Other modes update in `run_agent_command`.
fn stdio_auto_update_enabled(
    is_stdio: bool,
    use_leader: bool,
    updates_enabled: bool,
    managed_install: bool,
) -> bool {
    is_stdio && !use_leader && updates_enabled && managed_install
}
/// True when `exe` is the binary `<fuigo_home>/bin/fuigo` resolves to, the
/// install that adopts a staged update on respawn. Both sides are
/// canonicalized; any failure reports unmanaged and skips the update. The
/// npm shim hardcodes `~/.fuigo`, so a custom `FUIGO_HOME` skips here too.
fn is_managed_install(exe: Option<std::path::PathBuf>, fuigo_home: &std::path::Path) -> bool {
    if fuigo_home.as_os_str().is_empty() {
        return false;
    }
    let Some(exe) = exe else {
        return false;
    };
    let managed = fuigo_config::fuigo_application_in(fuigo_home);
    match (dunce::canonicalize(&exe), dunce::canonicalize(&managed)) {
        (Ok(exe), Ok(managed)) => exe == managed,
        _ => false,
    }
}
/// Map the mutually-exclusive channel flags to a channel name.
/// clap enforces that at most one is set, so the order is irrelevant.
fn get_channel_switch(alpha: bool, stable: bool, enterprise: bool) -> Option<&'static str> {
    if alpha {
        Some("alpha")
    } else if stable {
        Some("stable")
    } else if enterprise {
        Some("enterprise")
    } else {
        None
    }
}
/// Handle `fuigo-pager update [--check] [--json] [--force-reinstall] [--version X] [--alpha|--stable|--enterprise]`.
/// --trigger is the one representation; --auto is the compat alias from older parents.
/// Unknown values fall back to user_command (a human is the only caller that can produce them).
fn resolve_update_trigger(flag: Option<&str>, auto: bool) -> auto_update::CliUpdateTrigger {
    if let Some(flag) = flag {
        match flag.parse() {
            Ok(t) => return t,
            Err(e) => tracing::warn!("{e}; recording user_command"),
        }
    }
    if auto {
        auto_update::CliUpdateTrigger::AutoBackground
    } else {
        auto_update::CliUpdateTrigger::UserCommand
    }
}
#[tracing::instrument(level = "debug", skip_all)]
async fn run_update_command(
    check: bool,
    json: bool,
    force_reinstall: bool,
    version: Option<String>,
    channel_switch: Option<&str>,
    trigger: auto_update::CliUpdateTrigger,
    base_update_config: &UpdateConfig,
) -> Result<()> {
    if json && !check {
        anyhow::bail!("--json requires --check");
    }
    let mut update_config = base_update_config.clone();
    if check {
        if version.is_some() {
            anyhow::bail!("--version cannot be used with --check");
        }
        auto_update::apply_channel_switch(channel_switch, &mut update_config).await;
        let status = auto_update::check_update_status(&update_config).await;
        auto_update::print_update_status(&status, json)?;
        // P145: a check that could not check fails (exit 1), so scripts and CI see it; the one-line reason is already
        // printed (or in the JSON "error" field).
        if auto_update::update_check_failed_fatally(&status) {
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(ref v) = version
        && semver::Version::parse(v).is_err()
    {
        anyhow::bail!(
            "'{}' is not a valid version. Expected semver like 0.1.150",
            v
        );
    }
    let telemetry_cfg = fuigo_shell::config::load_agent_config_disk_only()
        .map_err(|e| tracing::warn!("fuigo update: telemetry init skipped (agent config: {e})"))
        .ok();
    if let Some(agent_cfg) = telemetry_cfg {
        let auth_manager = std::sync::Arc::new(fuigo_shell::auth::AuthManager::new(
            &fuigo_shell::util::fuigo_home::fuigo_home(),
            agent_cfg.fuigo_com_config.clone(),
        ));
        fuigo_shell::agent::init::update_telemetry_config(&agent_cfg, &auth_manager);
    }
    let result = auto_update::run_update(
        force_reinstall,
        version.as_deref(),
        channel_switch,
        &mut update_config,
        trigger,
    )
    .await;
    if let Ok(Some(installed_version)) = &result {
        signal_leaders_to_relaunch(installed_version).await;
        // An explicit downgrade only (P124 r1 #2): the user asked for a version (`--version`, `--force`) and it is lower than the
        // binary running this command. An ordinary update, or one that installed nothing, never stops a leader.
        let explicit = version.is_some() || force_reinstall;
        if fuigo_shell::leader::is_explicit_downgrade(
            explicit,
            installed_version,
            fuigo_version::VERSION,
        ) {
            stop_leaders_after_downgrade(installed_version).await;
        }
    }
    fuigo_telemetry::session_ctx::drain_pending(fuigo_telemetry::session_ctx::CLI_DRAIN).await;
    result?;
    Ok(())
}
/// After a successful `fuigo update`, ask any running leader on this machine that is older than `installed_version` to relaunch onto the new binary.
/// (Bounded grace; running sessions close and reconnect via `session/load`.)
///
/// Best-effort and non-fatal: discovery/connect/control failures are logged and skipped.
/// The leader re-checks the directional version guard authoritatively; the pager-side `live_info` check just avoids connecting to newer leaders.
#[tracing::instrument(level = "debug", skip_all)]
async fn signal_leaders_to_relaunch(installed_version: &str) {
    for d in fuigo_shell::leader::discover_leaders().await {
        if d.classification != fuigo_shell::leader::LeaderDiscoveryState::Reachable {
            continue;
        }
        let Some(socket_path) = d.socket_path.clone() else {
            continue;
        };
        if let Some(ref live) = d.live_info
            && !leader_is_older_than(&live.leader_binary_version, installed_version)
        {
            continue;
        }
        let client = match fuigo_shell::leader::LeaderClient::connect(
            socket_path,
            "fuigo-pager-update",
            ClientMode::Stdio,
            ClientCapabilities::default(),
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(error = %e, "Could not connect to leader to signal relaunch");
                continue;
            }
        };
        if !client.registration().supports_relaunch() {
            client.cancel();
            continue;
        }
        match client
            .send_control(ControlCommand::RelaunchForUpdate {
                to_version: installed_version.to_string(),
            })
            .await
        {
            Ok(Ok(fuigo_shell::leader::ControlPayload::Relaunching {
                from_version,
                to_version,
                ..
            })) => {
                fuigo_tty_utils::cli_eprintln!(
                    "  ↻ Relaunching shared session (leader {} → {})…",
                    fuigo_tty_utils::untrusted(from_version),
                    fuigo_tty_utils::untrusted(to_version)
                );
            }
            Ok(Ok(fuigo_shell::leader::ControlPayload::RelaunchDeclined { reason })) => {
                tracing::debug!(%reason, "Leader declined relaunch");
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::debug!(error = %e.message, "Leader relaunch control error");
            }
            Err(e) => {
                tracing::debug!(error = %e, "Leader relaunch ack not received (leader may be exiting)");
            }
        }
        client.cancel();
    }
}
/// After a successful `fuigo update` that installed a version OLDER than a running leader (an explicit downgrade: `--version X`,
/// `--force`, or a gh-release/internal rollback), ask that leader to stop (P124). The ordinary relaunch above never goes down, so
/// without this the newer leader kept serving every new client from the newer binary while `fuigo --version` said otherwise.
/// Clients of the stopped leader reconnect and the next connect spawns a leader from the installed binary. A leader that
/// predates the control gets a one-line pointer to `fuigo leader kill`. Best-effort and non-fatal.
#[tracing::instrument(level = "debug", skip_all)]
async fn stop_leaders_after_downgrade(installed_version: &str) {
    use fuigo_shell::leader::{DowngradeStopResult, stop_leader_for_downgrade};
    for d in fuigo_shell::leader::discover_leaders().await {
        if d.classification != fuigo_shell::leader::LeaderDiscoveryState::Reachable {
            continue;
        }
        let Some(socket_path) = d.socket_path.clone() else {
            continue;
        };
        if let Some(ref live) = d.live_info
            && !fuigo_shell::leader::leader_is_newer_than(
                &live.leader_binary_version,
                installed_version,
            )
        {
            continue;
        }
        match stop_leader_for_downgrade(socket_path, installed_version).await {
            DowngradeStopResult::Stopping { from_version } => {
                fuigo_tty_utils::cli_eprintln!(
                    "  ↻ Stopping shared session (leader {} is newer than the installed {}); it restarts on {}.",
                    fuigo_tty_utils::untrusted(from_version),
                    fuigo_tty_utils::untrusted(installed_version),
                    fuigo_tty_utils::untrusted(installed_version)
                );
            }
            DowngradeStopResult::Unsupported { leader_version } => {
                fuigo_tty_utils::cli_eprintln!(
                    "  Shared session (leader {}) is newer than the installed {} and cannot be stopped remotely. Run `fuigo leader kill` to restart it on {}.",
                    fuigo_tty_utils::untrusted(leader_version),
                    fuigo_tty_utils::untrusted(installed_version),
                    fuigo_tty_utils::untrusted(installed_version)
                );
            }
            DowngradeStopResult::Declined(reason) => {
                tracing::debug!(%reason, "Leader left running after downgrade");
            }
            DowngradeStopResult::Unreachable(error) => {
                tracing::debug!(%error, "Could not ask leader to stop after downgrade");
            }
        }
    }
}
#[cfg(test)]
mod tests {
    fn r470_lost_race()
    -> Result<fuigo_shell::leader::LeaderConnection, fuigo_shell::leader::ConnectionError> {
        Err(fuigo_shell::leader::ConnectionError::OlderLeaderWonRace {
            leader_version: "1.0.50".into(),
            client_version: "1.0.53",
        })
    }
    /// R-470 (Grok NOTE 2): `fuigo workspace` loses the race to an older leader and still attaches: `workspace_attach`
    /// goes on to the attach step and returns what it reached. Any other connect error fails before the attach.
    #[tokio::test]
    async fn workspace_cli_attaches_to_the_older_leader_that_won_the_race() {
        let attached = std::sync::atomic::AtomicBool::new(false);
        let attach = async {
            attached.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok("older leader")
        };
        let reached = super::workspace_attach(async { r470_lost_race() }, attach).await;
        assert_eq!(reached.ok(), Some("older leader"));
        assert!(attached.load(std::sync::atomic::Ordering::SeqCst));
        let attached = std::sync::atomic::AtomicBool::new(false);
        let attach = async {
            attached.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        };
        let timeout = super::workspace_attach(
            async { Err(fuigo_shell::leader::ConnectionError::Timeout) },
            attach,
        )
        .await;
        assert!(timeout.is_err());
        assert!(!attached.load(std::sync::atomic::Ordering::SeqCst));
    }
    /// R-470 (Grok NOTE 3): when the leader connection is kept, `bridge_leader` prints every leader-mode notice, in order,
    /// with the text a user sees for `--no-memory`, `--compaction-mode` and `--compaction-detail`.
    #[test]
    fn stdio_bridge_prints_the_leader_mode_notices_when_the_leader_is_kept() {
        let flags = super::LEADER_IGNORED_FLAGS;
        let notices = super::leader_ignored_flag_notices([true; 7]);
        assert_eq!(notices.len(), flags.len(), "one notice per flag");
        let mut printed = Vec::new();
        let kept = super::bridge_leader(Ok(()), &notices, |n| printed.push(n.to_string()));
        assert!(matches!(kept, Ok(Some(()))));
        assert_eq!(printed, notices);
        for flag in flags {
            assert!(
                printed
                    .iter()
                    .any(|n| n.contains(&format!("{flag} is ignored in leader mode"))),
                "{printed:?}"
            );
        }
    }
    /// R-470: the stdio/headless bridge loses the race to an older leader: `bridge_leader` gives no
    /// connection (the caller falls through to the embedded run) and prints none of the "ignored in leader mode" notices,
    /// because the embedded run applies those flags. A sandbox refusal still fails it, with no notice either.
    #[test]
    fn stdio_bridge_runs_embedded_without_leader_notices_when_an_older_leader_won_the_race() {
        let notices = vec!["fuigo: --max-turns is ignored in leader mode.".to_string()];
        let mut printed = Vec::new();
        let lost =
            super::bridge_leader(r470_lost_race(), &notices, |n| printed.push(n.to_string()));
        assert!(matches!(lost, Ok(None)), "{:?}", lost.err());
        let refused = super::bridge_leader(
            Err::<(), _>(fuigo_shell::leader::ConnectionError::SandboxConfinement(
                "strict",
            )),
            &notices,
            |n| printed.push(n.to_string()),
        );
        assert!(matches!(
            refused,
            Err(fuigo_shell::leader::ConnectionError::SandboxConfinement(_))
        ));
        assert!(printed.is_empty(), "{printed:?}");
    }
    #[test]
    fn openrouter_attribution_install_child() {
        use clap::Parser as _;
        let Ok(mode) = std::env::var("FUIGO_TEST_ATTRIBUTION_LAUNCH") else {
            return;
        };
        let argv = match mode.as_str() {
            "direct" => &["fuigo"][..],
            "tui" => &["fuigo", "--no-leader"],
            "one-shot" => &["fuigo", "-p", "hello"],
            "stdio" => &["fuigo", "agent", "stdio"],
            "murage" => &[
                "fuigo",
                "--permission-mode",
                "default",
                "--no-memory",
                "agent",
                "--no-leader",
                "stdio",
            ],
            "registry" => &["fuigo", "agent", "--acp-registry", "stdio"],
            "agent-headless" => &["fuigo", "agent", "headless"],
            "serve" => &["fuigo", "agent", "serve"],
            "shared-leader" => &["fuigo", "agent", "leader"],
            "leader-control" => &["fuigo", "leader", "list"],
            "workspace-control" => &["fuigo", "workspace", "start"],
            _ => panic!("unknown launch fixture"),
        };
        let mut args = PagerArgs::try_parse_from(argv.iter().copied()).expect("startup argv");
        args.resolve_launch(fuigo_pager::app::cli::LaunchIo {
            stdin_tty: true,
            stdout_tty: true,
            read_stdin: || panic!("startup choice must not consume stdin"),
        })
        .expect("resolve launch");
        let expected = std::env::var_os("FUIGO_TEST_ATTRIBUTION_EXPECT_ON").is_some();
        assert_eq!(super::install_cli_openrouter_attribution(&args), expected);
        assert_eq!(
            fuigo_shell::sampling::install_openrouter_attribution(!expected),
            expected
        );
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "waits for each test child before returning"
    )]
    fn openrouter_attribution_startup_truth_table() {
        use std::ffi::OsStr;
        let cases = [
            (None, true),
            (Some("1"), true),
            (Some("TrUe"), true),
            (Some("0"), false),
            (Some("FALSE"), false),
            (Some(""), false),
            (Some("yes"), false),
            (Some(" true"), false),
        ];
        let run = |mode: &str, value: Option<&OsStr>, enabled| {
            let mut child =
                std::process::Command::new(std::env::current_exe().expect("test binary"));
            child
                .args(["--exact", "tests::openrouter_attribution_install_child"])
                .env("FUIGO_TEST_ATTRIBUTION_LAUNCH", mode)
                .env_remove("FUIGO_TEST_ATTRIBUTION_EXPECT_ON")
                .env_remove("FUIGO_OPENROUTER_ATTRIBUTION");
            if let Some(value) = value {
                child.env("FUIGO_OPENROUTER_ATTRIBUTION", value);
            }
            if enabled {
                child.env("FUIGO_TEST_ATTRIBUTION_EXPECT_ON", "1");
            }
            let result = child.output().expect("startup test child");
            assert!(
                result.status.success(),
                "attribution choice mismatched for {mode}"
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        };
        for mode in ["direct", "tui", "one-shot"] {
            for (value, enabled) in cases {
                run(mode, value.map(OsStr::new), enabled);
            }
        }
        for mode in [
            "stdio",
            "murage",
            "registry",
            "agent-headless",
            "serve",
            "shared-leader",
            "leader-control",
            "workspace-control",
        ] {
            for (value, _) in cases {
                run(mode, value.map(OsStr::new), false);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            for mode in ["direct", "registry"] {
                run(mode, Some(OsStr::from_bytes(b"\xff")), false);
            }
        }
    }

    #[test]
    fn serve_bind_warns_only_off_loopback() {
        for loopback in ["127.0.0.1:2419", "[::1]:2419"] {
            assert!(
                super::serve_bind_warning(loopback.parse().unwrap()).is_none(),
                "{loopback}"
            );
        }
        for open in ["0.0.0.0:9000", "192.168.1.5:2419", "[::]:2419"] {
            let warning = super::serve_bind_warning(open.parse().unwrap()).expect(open);
            assert!(
                warning.contains("cleartext") && warning.contains("ws://"),
                "{warning}"
            );
        }
    }

    /// P181 (tracing): tracing-subscriber 0.3.23 escapes ESC, BEL and C1 in a field value and a message, and
    /// the layer's record filter removes what it leaves (CR, LF inside the record, bidi, line separators). Asserts on
    /// the bytes written.
    #[test]
    fn the_stderr_log_layer_writes_no_raw_escape_from_a_field_or_a_message() {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::SubscriberExt as _;
        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let sink = buf.clone();
        let subscriber =
            tracing_subscriber::registry().with(super::stderr_log_layer(move || sink.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(field = %"a\x1b]0;x\x07b\u{202e}c\rd\ne", "msg \x1b[2J \u{9b}31m\nforged line");
        });
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let body = out.trim_end_matches('\n');
        assert_eq!(
            out.matches('\n').count(),
            1,
            "one record, one line: {out:?}"
        );
        // the only raw ESC bytes are the formatter's own SGR (`ESC [ digits m`)
        let raw_esc = body
            .match_indices('\x1b')
            .filter(|(i, _)| {
                !body[*i..].starts_with("\x1b[")
                    || !body[*i + 2..]
                        .trim_start_matches(|c: char| c.is_ascii_digit() || c == ';')
                        .starts_with('m')
            })
            .count();
        assert_eq!(raw_esc, 0, "{out:?}");
        // the message is escaped by tracing-subscriber; the `%` field is NOT (the raw ESC was in the bytes before the
        // record filter), and both stay readable as inert text
        assert!(
            body.contains("a ]0;x bc d e") && body.contains("msg \\x1b[2J"),
            "{out:?}"
        );
        assert!(
            !body.contains('\u{202e}') && !body.contains('\r') && !body.contains('\u{9b}'),
            "{out:?}"
        );
    }

    /// P149 (S8, live lane C2 D1): `fuigo -p`'s `Error:` line replaces a credential this process sent that the
    /// provider echoed back, wherever in the error chain it sits.
    #[test]
    fn headless_error_report_redacts_a_sent_credential() {
        const SENT: &str = "fuigo-p149-SYNTH-main-report-key-01";
        fuigo_telemetry::sent_credentials::record(SENT);
        let e = anyhow::anyhow!(
            "Internal error: API error (status 402 Payment Required): Credit limit reached for key {SENT}"
        )
        .context("headless turn");
        let report = headless_error_report(&e);
        assert!(!report.contains(SENT), "{report}");
        assert!(
            report.starts_with("Error: headless turn"),
            "control: {report}"
        );
        assert!(
            report.contains("Credit limit reached for key <redacted>"),
            "control: {report}"
        );
    }
    use super::*;

    #[test]
    fn no_memory_turns_process_memory_tracing_off() {
        assert!(memory_trace_wanted(None));
        assert!(memory_trace_wanted(Some(true)));
        assert!(!memory_trace_wanted(Some(false)));
    }

    /// Contract D.2.1, pinned in the crate that owns every `process::exit` site so renumbering the
    /// code breaks a test in the same file as the call. `2` is the managed-policy requirement
    /// failure a few hundred lines up, and a script must be able to branch on the two differently.
    #[test]
    fn a_headless_permission_denial_exits_three_and_collides_with_no_other_code() {
        let denial = fuigo_pager::headless::HeadlessDenial {
            rule: fuigo_pager::headless::HeadlessDenialRule::HeadlessNeverApproves,
            tool_title: Some("Write src/main.rs".to_owned()),
            tool_call_id: "tc-1".to_owned(),
            offered_option_kinds: vec!["reject_once".to_owned()],
            tool_kind: None,
            agent_message: None,
            reported: false,
        };
        assert_eq!(denial.exit_code(), 3);
        for taken in [0, 1, 2, 130, 143] {
            assert_ne!(
                denial.exit_code(),
                taken,
                "{taken} already means something else"
            );
        }
        assert!(
            denial.human_line().contains(denial.rule.remedy()),
            "the stderr line carries the remedy: {}",
            denial.human_line()
        );
    }

    /// The runtime start-up failure code is its own code: not success, not the generic failure, not
    /// the managed-policy failure, not the denial, not a signal.
    #[test]
    fn a_runtime_startup_failure_exit_code_collides_with_no_other_code() {
        assert_eq!(RUNTIME_STARTUP_FAILURE_EXIT_CODE, 4);
        let denial = fuigo_pager::headless::HeadlessDenial {
            rule: fuigo_pager::headless::HeadlessDenialRule::HeadlessNeverApproves,
            tool_title: None,
            tool_call_id: "tc-1".to_owned(),
            offered_option_kinds: vec![],
            tool_kind: None,
            agent_message: None,
            reported: false,
        };
        for taken in [0, 1, 2, denial.exit_code(), 130, 143] {
            assert_ne!(
                RUNTIME_STARTUP_FAILURE_EXIT_CODE, taken,
                "{taken} already means something else"
            );
        }
    }

    /// K26: the open-file floor. Pure, so the boundary is pinned without lowering this test process's own limit.
    #[test]
    fn the_open_file_floor_refuses_below_and_accepts_at_and_above() {
        assert!(!open_file_limit_is_enough(Some(0)));
        assert!(!open_file_limit_is_enough(Some(MIN_OPEN_FILES - 1)));
        assert!(open_file_limit_is_enough(Some(MIN_OPEN_FILES)));
        assert!(open_file_limit_is_enough(Some(1024)));
        assert!(
            open_file_limit_is_enough(None),
            "an unreadable limit is not a reason to refuse"
        );
    }

    /// On Windows the parent-death hook is the only record that an agent was
    /// torn down because its parent exited.
    #[test]
    fn parent_death_hook_records_the_exit_in_the_unified_log() {
        fuigo_telemetry::unified_log::redirect_to_temp_for_tests();
        record_parent_death_and_flush_telemetry();
        let log = fuigo_telemetry::unified_log::snapshot_log()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        assert!(
            log.lines().any(|line| line.contains(PARENT_DEATH_LOG_LINE)),
            "the parent-death hook wrote no {PARENT_DEATH_LOG_LINE:?} line; unified log: {log:?}"
        );
    }

    /// Env marker (value: the report path) for the re-exec'd child that runs
    /// the real agent entrypoint.
    const AGENT_HOOK_CHILD_ENV: &str = "__FUIGO_PAGER_BIN_AGENT_HOOK_CHILD";

    /// Child: run [`run_agent_command`] — the real entrypoint, not the
    /// registration helper — and report which parent-death hook it left
    /// registered.
    ///
    /// `--leader` under a process execution budget is refused by the
    /// entrypoint immediately after its startup registrations, so this runs
    /// the real function while touching nothing else: no tracing init, no
    /// config load, no leader spawn. It lives in a child process because the
    /// budget is read once per process into a `OnceLock`.
    #[test]
    fn agent_parent_death_hook_child_entry() {
        let Some(report) = std::env::var_os(AGENT_HOOK_CHILD_ENV) else {
            return; // skip when not invoked as the re-exec'd child
        };
        let mut args =
            PagerArgs::try_parse_from(["fuigo", "--no-auto-update", "agent", "--leader"])
                .expect("parse `fuigo agent --leader`");
        let Some(Command::Agent(agent_args)) = args.command.take() else {
            panic!("`fuigo agent --leader` did not parse as the agent subcommand");
        };
        let update_config = build_update_config();
        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime")
            .block_on(run_agent_command(
                agent_args,
                &args,
                Default::default(),
                &update_config,
            ));
        let registered = match fuigo_tty_utils::registered_parent_death_hook() {
            None => "none",
            Some(hook)
                if std::ptr::fn_addr_eq(hook, record_parent_death_and_flush_telemetry as fn()) =>
            {
                "installed"
            }
            Some(_) => "other",
        };
        let returned = match outcome {
            Ok(()) => "ok".to_owned(),
            Err(error) => format!("err: {error}"),
        };
        std::fs::write(report, format!("hook={registered} entrypoint={returned}"))
            .expect("write the hook report");
    }

    /// The agent entrypoint must register the parent-death hook: on Windows the
    /// watcher runs it in place of the SIGTERM handler Linux gets, and nothing
    /// else registers one — so deleting the call is invisible to every other
    /// test. Pinned by running the entrypoint itself, so moving the call under
    /// a dead branch, or renaming it, fails here too.
    #[test]
    fn the_agent_entrypoint_registers_the_parent_death_hook() {
        let report = std::env::temp_dir().join(format!(
            "fuigo-agent-hook-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--exact")
            .arg("tests::agent_parent_death_hook_child_entry")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(AGENT_HOOK_CHILD_ENV, &report)
            // Makes `process_budget()` Some, so `--leader` is refused right
            // after the startup registrations.
            .env("FUIGO_MAX_MODEL_CALLS", "1")
            .env("FUIGO_DISABLE_AUTOUPDATER", "1")
            .env_remove("TEST_SHARD_INDEX")
            .env_remove("TEST_TOTAL_SHARDS")
            .env_remove("TEST_SHARD_STATUS_FILE")
            .env_remove("TESTBRIDGE_TEST_ONLY")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = cmd.output().expect("run the agent-entrypoint child");
        let reported = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        assert!(
            child.status.success(),
            "the agent-entrypoint child failed ({}); stdout: {}; stderr: {}",
            child.status,
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(
            reported.starts_with("hook=installed"),
            "running the real agent entrypoint left no parent-death hook of this \
             binary registered ({reported:?}): a Windows agent would be terminated \
             by the watcher with no log line and no telemetry flush"
        );
    }
    /// Env marker (value: the report path) for the re-exec'd child that runs
    /// the real leader-bridge entrypoint.
    const STDIO_BRIDGE_ARM_CHILD_ENV: &str = "__FUIGO_PAGER_BIN_STDIO_BRIDGE_ARM_CHILD";

    /// Child: run [`run_agent_command`] as `fuigo agent --leader stdio` — the
    /// real entrypoint — and report whether the leader bridge armed the
    /// parent-death binding.
    ///
    /// The bridge never returns on its own (it pumps stdio until its client or
    /// its leader goes away), so the observation runs on this thread while the
    /// entrypoint runs on another, and the process exits as soon as the answer
    /// is known. A no-op when run as an ordinary test of this suite.
    #[test]
    fn stdio_leader_bridge_arm_child_entry() {
        let Some(report) = std::env::var_os(STDIO_BRIDGE_ARM_CHILD_ENV) else {
            return; // skip when not invoked as the re-exec'd child
        };
        let mut args = PagerArgs::try_parse_from([
            "fuigo",
            "--no-memory",
            "--no-auto-update",
            "--compaction-mode=segments",
            "--compaction-detail=minimal",
            "agent",
            "--leader",
            "stdio",
        ])
        .expect("parse `fuigo agent --leader stdio`");
        let Some(Command::Agent(agent_args)) = args.command.take() else {
            panic!("`fuigo agent --leader stdio` did not parse as the agent subcommand");
        };
        let before = fuigo_tty_utils::parent_death_arm_calls();
        std::thread::Builder::new()
            .name("stdio-bridge-entry".into())
            .spawn(move || {
                let update_config = build_update_config();
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("multi-thread runtime");
                let _ = runtime.block_on(run_agent_command(
                    agent_args,
                    &args,
                    Default::default(),
                    &update_config,
                ));
            })
            .expect("spawn the entrypoint thread");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        let armed = loop {
            let calls = fuigo_tty_utils::parent_death_arm_calls().saturating_sub(before);
            if calls > 0 || std::time::Instant::now() >= deadline {
                break calls;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        std::fs::write(report, format!("arm_calls={armed}")).expect("write the arm report");
        // The entrypoint thread is still bringing the bridge up; nothing there
        // is worth draining, and the answer is already on disk.
        std::process::exit(0);
    }

    /// The `ClientMode::Stdio` leader bridge must bind itself to its parent's
    /// lifetime: it is the second of the two production lines that arm the
    /// Windows parent-death watcher (the other is `run_stdio_agent`), and
    /// deleting it is invisible to every other test — the bridge would then
    /// outlive a killed client with no watcher and no log line. Pinned through
    /// the real entrypoint, so moving the call under a dead branch, or renaming
    /// it, fails here too.
    #[test]
    fn the_stdio_leader_bridge_arms_the_parent_death_binding() {
        let unique = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        );
        let report = std::env::temp_dir().join(format!("fuigo-bridge-arm-{unique}.txt"));
        let home = std::env::temp_dir().join(format!("fuigo-bridge-arm-home-{unique}"));
        std::fs::create_dir_all(&home).expect("create the child's FUIGO_HOME");
        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--exact")
            .arg("tests::stdio_leader_bridge_arm_child_entry")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(STDIO_BRIDGE_ARM_CHILD_ENV, &report)
            .env("FUIGO_HOME", &home)
            .env("FUIGO_DISABLE_AUTOUPDATER", "1")
            // The arm under test must really run: it is what binds the child to
            // this test process, so the child cannot outlive the suite either.
            .env_remove(fuigo_tty_utils::PARENT_DEATH_DISABLE_ENV)
            // A process execution budget refuses leader mode outright.
            .env_remove("FUIGO_MAX_MODEL_CALLS")
            .env_remove("TEST_SHARD_INDEX")
            .env_remove("TEST_TOTAL_SHARDS")
            .env_remove("TEST_SHARD_STATUS_FILE")
            .env_remove("TESTBRIDGE_TEST_ONLY")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let child = cmd.output().expect("run the leader-bridge child");
        let reported = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        let _ = std::fs::remove_dir_all(&home);
        assert!(
            child.status.success(),
            "the leader-bridge child failed ({}); stdout: {}; stderr: {}",
            child.status,
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
        assert_eq!(
            reported,
            "arm_calls=1",
            "the stdio leader bridge must call \
             fuigo_tty_utils::kill_current_process_on_parent_death exactly once; \
             child stdout: {}; stderr: {}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
    }
    #[test]
    fn embedded_agent_commands_heal_managed_policy_before_sandboxing() {
        for args in [
            vec!["fuigo"],
            vec!["fuigo", "agent", "stdio"],
            vec!["fuigo", "dashboard"],
            vec!["fuigo", "models"],
            vec!["fuigo", "worktree", "list"],
        ] {
            let args = PagerArgs::try_parse_from(args).unwrap();
            assert!(
                command_needs_pre_sandbox_policy_heal(args.command.as_ref()),
                "{args:?}"
            );
        }
    }
    #[test]
    fn update_runs_unconfined_unless_already_confined() {
        let plan = |argv: &[&str], inside_bwrap: bool| {
            let args = PagerArgs::try_parse_from(argv).unwrap();
            update_sandbox_plan(args.command.as_ref(), inside_bwrap)
        };
        assert_eq!(plan(&["fuigo", "update"], false), UpdateSandbox::Skip);
        assert_eq!(
            plan(&["fuigo", "update"], true),
            UpdateSandbox::RefuseConfined
        );
        assert_eq!(
            plan(&["fuigo", "update", "--check"], true),
            UpdateSandbox::Skip
        );
        // Every other command, and the interactive default, still installs the sandbox.
        for argv in [
            vec!["fuigo"],
            vec!["fuigo", "version"],
            vec!["fuigo", "models"],
            vec!["fuigo", "agent", "stdio"],
        ] {
            assert_eq!(plan(&argv, false), UpdateSandbox::Apply, "{argv:?}");
            assert_eq!(plan(&argv, true), UpdateSandbox::Apply, "{argv:?}");
        }
    }
    /// Sign-in and sign-out write `auth.json` under the Fuigo home, which strict and minimal make read-only: they run
    /// unconfined, like `update`.
    #[test]
    fn login_and_logout_run_unconfined() {
        let plan = |argv: &[&str], inside_bwrap: bool| {
            let args = PagerArgs::try_parse_from(argv).unwrap();
            update_sandbox_plan(args.command.as_ref(), inside_bwrap)
        };
        for argv in [
            vec!["fuigo", "login"],
            vec!["fuigo", "login", "--status"],
            vec!["fuigo", "logout"],
        ] {
            assert_eq!(plan(&argv, false), UpdateSandbox::Skip, "{argv:?}");
            assert_eq!(plan(&argv, true), UpdateSandbox::Skip, "{argv:?}");
        }
    }
    /// `fuigo completions` (run from shell rc files) answers before the Fuigo home is created or any doc is extracted.
    #[test]
    fn completions_dispatch_precedes_home_setup() {
        let src = include_str!("main.rs");
        let body = &src[src.find("\nfn main() {").expect("fn main")..];
        let dispatch = body
            .find("dispatch_completions_if_requested(&args)")
            .expect("main dispatches completions early");
        let home = body
            .find("let _ = fuigo_config::fuigo_home();")
            .expect("main creates the home");
        let docs = body
            .find("extract_user_guide_docs(")
            .expect("main extracts docs");
        assert!(dispatch < home && dispatch < docs);
    }
    #[test]
    fn utility_commands_skip_managed_policy_heal() {
        for args in [
            vec!["fuigo", "inspect"],
            vec!["fuigo", "mcp", "list"],
            vec!["fuigo", "sessions", "list"],
            vec!["fuigo", "version"],
        ] {
            let args = PagerArgs::try_parse_from(args).unwrap();
            assert!(
                !command_needs_pre_sandbox_policy_heal(args.command.as_ref()),
                "{args:?}"
            );
        }
    }
    #[test]
    fn default_caps_the_core_count() {
        let nz = |n| NonZeroUsize::new(n).unwrap();
        assert_eq!(default_worker_threads(nz(360)), DEFAULT_MAX_WORKER_THREADS);
        assert_eq!(default_worker_threads(nz(4)), nz(4));
    }
    #[test]
    fn worker_threads_from_selects_default_or_override() {
        let nz = |n| NonZeroUsize::new(n).unwrap();
        let cores = nz(360);
        assert_eq!(
            worker_threads_from(None, cores),
            WorkerCount::Accepted(default_worker_threads(cores))
        );
        assert_eq!(
            worker_threads_from(Some("16"), cores),
            WorkerCount::Accepted(nz(16))
        );
    }
    #[test]
    fn override_in_range_is_used_without_a_notice() {
        let nz = |n| NonZeroUsize::new(n).unwrap();
        let cores = nz(360);
        assert_eq!(
            resolve_worker_override("16", cores),
            WorkerCount::Accepted(nz(16))
        );
        assert_eq!(resolve_worker_override("16", cores).notice(), None);
        assert_eq!(resolve_worker_override(" 8 ", cores).used().get(), 8);
        assert_eq!(
            resolve_worker_override("360", cores),
            WorkerCount::Accepted(cores)
        );
    }
    #[test]
    fn override_out_of_range_is_clamped_with_a_notice() {
        let nz = |n| NonZeroUsize::new(n).unwrap();
        let cores = nz(360);
        assert_eq!(
            resolve_worker_override("100000", cores),
            WorkerCount::Clamped {
                requested: 100000,
                used: cores,
                cores
            }
        );
        assert_eq!(
            resolve_worker_override("0", cores),
            WorkerCount::Clamped {
                requested: 0,
                used: nz(1),
                cores
            }
        );
        assert_eq!(
            resolve_worker_override("-1", cores),
            WorkerCount::Clamped {
                requested: -1,
                used: nz(1),
                cores
            }
        );
        assert_eq!(
            resolve_worker_override("100000", cores).notice().unwrap(),
            "fuigo: clamped FUIGO_WORKER_THREADS=100000 to 360 (valid range is 1..=360)"
        );
    }
    #[test]
    fn override_unparseable_is_ignored_with_a_notice() {
        let cores = NonZeroUsize::new(360).unwrap();
        for value in ["abc", "", "99999999999999999999999999999999999999999"] {
            let ignored = resolve_worker_override(value, cores);
            assert!(matches!(ignored, WorkerCount::Ignored { .. }), "{value}");
            assert_eq!(ignored.used(), default_worker_threads(cores), "{value}");
        }
        assert_eq!(
            resolve_worker_override("abc", cores).notice().unwrap(),
            "fuigo: ignoring FUIGO_WORKER_THREADS=\"abc\" (not a valid integer)"
        );
    }
    #[test]
    fn version_output_writer_preserves_channel_aware_contract() {
        fuigo_version::set_full_version(env!("VERSION_WITH_COMMIT"));
        for (label, expected_suffix) in [
            (" [alpha]", " [alpha]\n"),
            (" [stable]", " [stable]\n"),
            ("", ")\n"),
        ] {
            let mut output = Vec::new();
            write_version(&mut output, label).unwrap();
            let output = String::from_utf8(output).unwrap();
            let (first, dev) = output.split_once('\n').unwrap();
            let (dev, output) = (dev.to_owned(), format!("{first}\n"));
            // Unit tests are unstamped builds: the second line is there exactly when the build trusts every folder.
            assert_eq!(
                dev,
                if fuigo_workspace::folder_trust::folder_trust_inert() {
                    "dev build: trusts every folder\n"
                } else {
                    ""
                }
            );
            assert!(output.starts_with("fuigo "));
            assert!(output.contains(env!("VERSION_WITH_COMMIT")));
            assert!(output.ends_with(expected_suffix), "{output:?}");
        }
    }
    /// The stamp must name the same version `fuigo_version::VERSION` does.
    ///
    /// The test above only checks the stamp against itself, which is true no
    /// matter which version it carries -- it passed on a build that printed
    /// `1.0.1` from a tree whose single source of truth said `1.0.2`, because
    /// build.rs read this crate's `CARGO_PKG_VERSION` instead of that source.
    /// CI caught it after the tag was already pushed. This catches it at
    /// `cargo test`.
    #[test]
    fn the_stamped_version_is_the_one_source_of_truth() {
        let stamp = env!("VERSION_WITH_COMMIT");
        let (version, rest) = stamp
            .split_once(' ')
            .unwrap_or_else(|| panic!("stamp is not `<version> (<commit>)`: {stamp:?}"));
        assert_eq!(
            version,
            fuigo_version::VERSION,
            "build.rs stamped {version:?} but fuigo_version::VERSION is {:?}",
            fuigo_version::VERSION
        );
        assert!(rest.starts_with('(') && rest.ends_with(')'), "{stamp:?}");
    }
    #[test]
    fn version_flags_and_doctor_are_distinct_early_intents() {
        let version = PagerArgs::try_parse_from(["fuigo", "--version"]).unwrap();
        assert!(version.version);
        assert!(version.command.is_none());
        let short = PagerArgs::try_parse_from(["fuigo", "-v"]).unwrap();
        assert!(short.version);
        assert!(short.command.is_none());
        let subcommand = PagerArgs::try_parse_from(["fuigo", "version"]).unwrap();
        assert!(!subcommand.version);
        assert!(matches!(
            subcommand.command,
            Some(Command::Version { json: false })
        ));
    }
    #[cfg(all(feature = "jemalloc", unix))]
    struct TempHeapDump(std::path::PathBuf);
    #[cfg(all(feature = "jemalloc", unix))]
    impl TempHeapDump {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "fuigo-jemalloc-{label}-{}-{}.heap",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            Self(path)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn assert_nonempty_dump(&self) {
            let meta = std::fs::metadata(&self.0).expect("dump file missing after prof.dump");
            assert!(meta.len() > 0, "empty dump file");
        }
    }
    #[cfg(all(feature = "jemalloc", unix))]
    impl Drop for TempHeapDump {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    #[cfg(all(feature = "jemalloc", unix))]
    fn require_opt_prof() -> bool {
        if jemalloc_prof_available() {
            return true;
        }
        fuigo_tty_utils::cli_eprintln!(
            "skip jemalloc prof checks: opt.prof false \
             (release-dist static conf, or MALLOC_CONF=prof:true,prof_active:false,lg_prof_sample={})",
            fuigo_shell::heap_profile::LG_PROF_SAMPLE
        );
        false
    }
    #[cfg(all(feature = "jemalloc", unix))]
    fn assert_prof_active(expected: bool) {
        assert_eq!(jemalloc_read_prof_active(), Some(expected));
    }
    /// Restores process-global `prof.active` on drop (panic-safe for serial tests).
    #[cfg(all(feature = "jemalloc", unix))]
    struct ProfActiveGuard {
        previous: bool,
    }
    #[cfg(all(feature = "jemalloc", unix))]
    impl ProfActiveGuard {
        fn set(active: bool) -> Self {
            let previous = jemalloc_read_prof_active().unwrap_or(false);
            assert!(
                jemalloc_set_prof_active(active),
                "failed to set prof.active={active}"
            );
            Self { previous }
        }
    }
    #[cfg(all(feature = "jemalloc", unix))]
    impl Drop for ProfActiveGuard {
        fn drop(&mut self) {
            let _ = jemalloc_set_prof_active(self.previous);
        }
    }
    #[cfg(all(feature = "jemalloc", unix))]
    fn assert_stats_sane(stats: fuigo_shell::heap_profile::JemallocStats) {
        assert!(stats.allocated > 0, "allocated={}", stats.allocated);
        assert!(stats.resident > 0, "resident={}", stats.resident);
        assert!(
            stats.resident >= stats.allocated,
            "resident {} < allocated {}",
            stats.resident,
            stats.allocated
        );
    }
    #[cfg(all(feature = "jemalloc", unix))]
    #[test]
    #[serial_test::serial(jemalloc_heap_profile)]
    fn jemalloc_stats_readable_after_epoch() {
        assert_stats_sane(jemalloc_heap_stats().expect("stats readable"));
    }
    #[cfg(all(feature = "jemalloc", unix))]
    #[test]
    #[serial_test::serial(jemalloc_heap_profile)]
    fn jemalloc_prof_active_round_trip_and_dump() {
        if !require_opt_prof() {
            return;
        }
        assert_prof_active(false);
        {
            let _guard = ProfActiveGuard::set(true);
            assert_prof_active(true);
        }
        assert_prof_active(false);
        let dump = TempHeapDump::new("direct");
        jemalloc_dump_to_path(dump.path()).expect("prof.dump");
        dump.assert_nonempty_dump();
    }
    #[cfg(all(feature = "jemalloc", unix))]
    #[test]
    #[serial_test::serial(jemalloc_heap_profile)]
    fn jemalloc_dump_rejects_interior_nul_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;
        if !require_opt_prof() {
            return;
        }
        let path = Path::new(OsStr::from_bytes(b"/tmp/fuigo-jemalloc-\0.heap"));
        let err = jemalloc_dump_to_path(path).expect_err("interior NUL must fail");
        assert!(
            err.to_ascii_lowercase().contains("nul"),
            "unexpected error: {err}"
        );
    }
    #[cfg(all(feature = "jemalloc", unix))]
    #[test]
    #[serial_test::serial(jemalloc_heap_profile)]
    fn install_heap_profile_hooks_wires_shell_apis() {
        install_heap_profile_hooks();
        assert_stats_sane(fuigo_shell::heap_profile::stats().expect("shell stats after install"));
        if !require_opt_prof() {
            assert!(!fuigo_shell::heap_profile::prof_available());
            return;
        }
        assert!(fuigo_shell::heap_profile::prof_available());
        assert_prof_active(false);
        {
            let _guard = ProfActiveGuard::set(true);
            assert_prof_active(true);
            assert!(fuigo_shell::heap_profile::set_prof_active(true));
            assert_prof_active(true);
        }
        assert_prof_active(false);
        assert!(fuigo_shell::heap_profile::set_prof_active(false));
        assert_prof_active(false);
        let dump = TempHeapDump::new("shell");
        fuigo_shell::heap_profile::dump_to_path(dump.path()).expect("shell dump");
        dump.assert_nonempty_dump();
    }
    #[cfg(unix)]
    #[test]
    fn is_managed_install_matches_only_the_bin_fuigo_target() {
        let home = std::env::temp_dir().join(format!(
            "fuigo-pager-managed-install-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::create_dir_all(home.join("downloads")).unwrap();
        assert!(!is_managed_install(
            Some(home.join("bin").join("fuigo")),
            &home
        ));
        assert!(!is_managed_install(None, &home));
        assert!(!is_managed_install(
            Some(home.join("bin").join("fuigo")),
            std::path::Path::new("")
        ));
        let target = home.join("downloads").join("grok-1.2.3");
        std::fs::write(&target, b"binary").unwrap();
        std::os::unix::fs::symlink(&target, home.join("bin").join("fuigo")).unwrap();
        assert!(is_managed_install(
            Some(home.join("bin").join("fuigo")),
            &home
        ));
        assert!(is_managed_install(Some(target.clone()), &home));
        let pinned = home.join("bin").join("grok-9.9.9");
        std::fs::write(&pinned, b"binary").unwrap();
        assert!(!is_managed_install(Some(pinned), &home));
        let _ = std::fs::remove_dir_all(&home);
    }
    /// Pins the gate composition; a dropped conjunct fails its named case.
    #[test]
    fn stdio_auto_update_requires_direct_stdio_enabled_and_managed() {
        assert!(stdio_auto_update_enabled(true, false, true, true));
        assert!(
            !stdio_auto_update_enabled(true, true, true, true),
            "leader bridge"
        );
        assert!(
            !stdio_auto_update_enabled(false, false, true, true),
            "non-stdio"
        );
        assert!(
            !stdio_auto_update_enabled(true, false, false, true),
            "updates off"
        );
        assert!(
            !stdio_auto_update_enabled(true, false, true, false),
            "pinned binary"
        );
    }
    use clap::Parser as _;
    #[test]
    fn launch_credential_overrides_leader_config_but_conflicts_with_explicit_leader() {
        const CHILD: &str = "FUIGO_TEST_LEADER_LAUNCH_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let name = concat!(
                module_path!(),
                "::launch_credential_overrides_leader_config_but_conflicts_with_explicit_leader"
            )
            .split_once("::")
            .unwrap()
            .1;
            #[allow(clippy::disallowed_methods)] // Isolate the launch OnceLock in a child.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success());
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let launch = |argv: &[&str]| -> anyhow::Result<PagerArgs> {
            let mut args = PagerArgs::try_parse_from(argv)?;
            args.resolve_launch(fuigo_pager::app::cli::LaunchIo {
                stdin_tty: true,
                stdout_tty: true,
                read_stdin: || unreachable!(),
            })?;
            Ok(args)
        };
        let marker = format!("fixture-{}", std::process::id());
        for argv in [
            vec!["fuigo", "--leader", "--api-key", &marker],
            vec![
                "fuigo",
                "--auth-token",
                &marker,
                "agent",
                "--leader",
                "stdio",
            ],
            vec!["fuigo", "--api-key", &marker, "agent", "leader"],
        ] {
            assert!(launch(&argv).unwrap_err().to_string().contains("leader"));
        }
        let args = launch(&["fuigo", "--api-key", &marker]).unwrap();
        let cfg = "{ cli = { use_leader = true } }".parse().unwrap();
        assert!(resolve_leader_mode(false, false, &cfg, None, true, None).use_leader);
        assert!(
            args.no_leader
                && !resolve_leader_mode(false, args.no_leader, &cfg, None, true, None).use_leader
        );
    }

    #[test]
    fn client_type_hides_launch_values() {
        let marker = format!("fixture-{}", std::process::id());
        for flag in [
            "--api-key",
            "--auth-token",
            "--api-key-file",
            "--auth-token-file",
        ] {
            let value = client_type(
                ["fuigo", flag, &marker, &format!("{flag}={marker}"), "agent"]
                    .map(std::ffi::OsString::from),
            );
            assert!(!value.contains(&marker));
            assert_eq!(
                value,
                format!("fuigo {flag} <redacted> {flag}=<redacted> agent")
            );
        }
    }

    /// `fuigo dashboard` flags the startup hook without forcing leader mode.
    /// The dashboard is independent of leader mode, so the launch keeps whatever leader setting the user (or config) chose.
    #[serial_test::serial(FUIGO_AGENT_DASHBOARD)]
    #[test]
    fn dashboard_subcommand_flags_startup_without_forcing_leader() {
        let mut args = PagerArgs::try_parse_from(["fuigo", "dashboard"]).unwrap();
        assert!(!args.leader, "fixture: no explicit --leader");
        flag_dashboard_at_startup_if_requested(&mut args).unwrap();
        assert!(!args.leader, "dashboard must NOT force leader mode");
        assert!(
            args.command.is_none(),
            "soft subcommand must be consumed so the interactive path runs",
        );
        assert_eq!(
            std::env::var("FUIGO_OPEN_DASHBOARD_AT_STARTUP").as_deref(),
            Ok("1"),
            "startup hook flag must be set",
        );
        unsafe { std::env::remove_var("FUIGO_OPEN_DASHBOARD_AT_STARTUP") };
    }
    /// `fuigo dashboard --no-leader` is allowed.
    /// The dashboard does not require a leader, so the combination launches into the dashboard in non-leader mode.
    #[serial_test::serial(FUIGO_AGENT_DASHBOARD)]
    #[test]
    fn dashboard_subcommand_allows_no_leader() {
        let mut args = PagerArgs::try_parse_from(["fuigo", "--no-leader", "dashboard"]).unwrap();
        flag_dashboard_at_startup_if_requested(&mut args)
            .expect("--no-leader + dashboard must be allowed");
        assert!(args.no_leader, "--no-leader must be preserved");
        assert!(!args.leader, "dashboard must not force leader mode");
        assert!(
            args.command.is_none(),
            "soft subcommand must be consumed so the interactive path runs",
        );
        assert_eq!(
            std::env::var("FUIGO_OPEN_DASHBOARD_AT_STARTUP").as_deref(),
            Ok("1"),
            "startup hook flag must be set",
        );
        unsafe { std::env::remove_var("FUIGO_OPEN_DASHBOARD_AT_STARTUP") };
    }
    /// `FUIGO_AGENT_DASHBOARD=0` disables the feature; the subcommand must error visibly before the TUI starts.
    #[serial_test::serial(FUIGO_AGENT_DASHBOARD)]
    #[test]
    fn dashboard_subcommand_errors_when_disabled() {
        unsafe { std::env::set_var("FUIGO_AGENT_DASHBOARD", "0") };
        let mut args = PagerArgs::try_parse_from(["fuigo", "dashboard"]).unwrap();
        let result = flag_dashboard_at_startup_if_requested(&mut args);
        unsafe { std::env::remove_var("FUIGO_AGENT_DASHBOARD") };
        let err = result.expect_err("disabled dashboard must error");
        assert!(err.to_string().contains("disabled"), "got: {err}");
        assert!(
            std::env::var("FUIGO_OPEN_DASHBOARD_AT_STARTUP").is_err(),
            "failure path must not flag the startup hook",
        );
    }
    #[test]
    fn workspace_command_gate_resolution() {
        use fuigo_shell::util::config::RemoteSettings;
        let on = RemoteSettings {
            workspace_command_enabled: Some(true),
            ..RemoteSettings::default()
        };
        let off = RemoteSettings::default();
        assert_eq!(
            workspace_command_gate(None, Some(&on)),
            WorkspaceGate::Enabled
        );
        assert_eq!(
            workspace_command_gate(None, Some(&off)),
            WorkspaceGate::Disabled
        );
        assert_eq!(workspace_command_gate(None, None), WorkspaceGate::Unknown);
        assert_eq!(
            workspace_command_gate(Some(true), Some(&off)),
            WorkspaceGate::Enabled
        );
        assert_eq!(
            workspace_command_gate(Some(true), None),
            WorkspaceGate::Enabled
        );
        assert_eq!(
            workspace_command_gate(Some(false), Some(&on)),
            WorkspaceGate::Disabled
        );
        assert_eq!(
            workspace_command_gate(Some(false), None),
            WorkspaceGate::Disabled
        );
    }
    #[serial_test::serial(FUIGO_WORKSPACE_COMMAND)]
    #[test]
    fn workspace_command_env_override_parsing() {
        unsafe { std::env::remove_var("FUIGO_WORKSPACE_COMMAND") };
        assert_eq!(workspace_command_env_override(), None);
        unsafe { std::env::set_var("FUIGO_WORKSPACE_COMMAND", "1") };
        assert_eq!(workspace_command_env_override(), Some(true));
        unsafe { std::env::set_var("FUIGO_WORKSPACE_COMMAND", "off") };
        assert_eq!(workspace_command_env_override(), Some(false));
        unsafe { std::env::remove_var("FUIGO_WORKSPACE_COMMAND") };
    }
    fn make_state() -> std::sync::Mutex<StdioReplayState> {
        std::sync::Mutex::new(StdioReplayState::default())
    }
    #[test]
    fn cache_initialize_request() {
        let state = make_state();
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        cache_outgoing_acp_state(msg, &state);
        let s = state.lock().unwrap();
        assert_eq!(s.initialize_json.as_deref(), Some(msg));
    }
    #[test]
    fn cache_session_load_preserves_full_request() {
        let state = make_state();
        let msg = r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s1","cwd":"/tmp","mcpServers":[]}}"#;
        cache_outgoing_acp_state(msg, &state);
        let s = state.lock().unwrap();
        let (sid, cached) = &s.sessions[0];
        assert_eq!(sid, "s1");
        assert_eq!(cached.load_request_json.as_deref(), Some(msg));
        assert_eq!(cached.cwd.as_deref(), Some("/tmp"));
        assert!(cached.mcp_servers_json.is_some());
        assert_eq!(s.last_session_id.as_deref(), Some("s1"));
    }
    #[test]
    fn cache_session_new_is_pending_until_response_assigns_id() {
        let state = make_state();
        let load = r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s1","cwd":"/tmp"}}"#;
        cache_outgoing_acp_state(load, &state);
        let new = r#"{"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"/home"}}"#;
        cache_outgoing_acp_state(new, &state);
        {
            let s = state.lock().unwrap();
            assert_eq!(s.sessions.len(), 1);
            assert_eq!(s.sessions[0].0, "s1");
            assert!(s.pending_new.is_some());
            assert_eq!(
                s.pending_new.as_ref().unwrap().cwd.as_deref(),
                Some("/home")
            );
        }
        cache_incoming_session_id(
            r#"{"jsonrpc":"2.0","id":3,"result":{"sessionId":"s2"}}"#,
            &state,
        );
        let s = state.lock().unwrap();
        assert!(s.pending_new.is_none());
        assert_eq!(s.sessions.len(), 2);
        assert_eq!(s.sessions[1].0, "s2");
        assert_eq!(s.sessions[1].1.cwd.as_deref(), Some("/home"));
        assert_eq!(s.last_session_id.as_deref(), Some("s2"));
    }
    #[test]
    fn cache_session_close_stops_replaying_it() {
        let state = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s1","cwd":"/tmp"}}"#,
            &state,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":3,"method":"_fuigo/session/close","params":{"sessionId":"s1"}}"#,
            &state,
        );
        let s = state.lock().unwrap();
        assert!(s.sessions.is_empty(), "closed session must not be replayed");
        assert!(s.last_session_id.is_none());
    }
    /// The standard close spelling must stop the replay exactly like the `fuigo/` extension spelling.
    /// Adopting `session/close` without teaching the cache would resurrect closed sessions on every leader reconnect.
    #[test]
    fn cache_standard_session_close_stops_replaying_it() {
        let state = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s1","cwd":"/tmp"}}"#,
            &state,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":3,"method":"session/close","params":{"sessionId":"s1"}}"#,
            &state,
        );
        let s = state.lock().unwrap();
        assert!(s.sessions.is_empty(), "closed session must not be replayed");
        assert!(s.last_session_id.is_none());
    }
    /// A session only ever resumed must survive a leader restart: the cache synthesizes a load entry, since a new leader has no turn to reattach to.
    #[test]
    fn cache_session_resume_registers_unknown_sessions_for_replay() {
        let state = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":"s1","cwd":"/proj"}}"#,
            &state,
        );
        let s = state.lock().unwrap();
        let (sid, cached) = &s.sessions[0];
        assert_eq!(sid, "s1");
        assert_eq!(
            cached.load_request_json, None,
            "a resume must not be replayed verbatim; the replay synthesizes a load"
        );
        assert_eq!(cached.cwd.as_deref(), Some("/proj"));
        assert_eq!(s.last_session_id.as_deref(), Some("s1"));
    }
    /// A resume must not displace the original load's entry: that entry carries the client's `_meta`, which a synthesized load cannot reproduce.
    #[test]
    fn cache_session_resume_does_not_displace_the_original_load() {
        let state = make_state();
        let load = r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s1","cwd":"/tmp","_meta":{"noReplay":true}}}"#;
        cache_outgoing_acp_state(load, &state);
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":3,"method":"session/resume","params":{"sessionId":"s1","cwd":"/tmp"}}"#,
            &state,
        );
        let s = state.lock().unwrap();
        assert_eq!(s.sessions.len(), 1, "one session, one replay entry");
        assert_eq!(
            s.sessions[0].1.load_request_json.as_deref(),
            Some(load),
            "the original load, with its _meta, must survive the resume"
        );
    }
    /// An UNCONFIRMED `session/new` (leader died before its response) must not be replayed, since its id was never assigned.
    /// Previously loaded sessions still restore.
    #[tokio::test]
    async fn replay_after_unconfirmed_session_new_restores_prior_sessions() {
        let state = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &state,
        );
        let load_a = r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"session-A","cwd":"/old"}}"#;
        cache_outgoing_acp_state(load_a, &state);
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"/new"}}"#,
            &state,
        );
        let (leader_tx, mut leader_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let responder = tokio::spawn(async move {
            let _init = leader_rx.recv().await.unwrap();
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string())
                .unwrap();
            let load = leader_rx.recv().await.unwrap();
            assert!(load.contains("session-A"), "unexpected replay: {load}");
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#.to_string())
                .unwrap();
        });
        let s = state.lock().unwrap().clone();
        let mut sink = Vec::new();
        let result =
            replay_acp_state_after_reconnect(&leader_tx, &mut response_rx, &mut sink, &s).await;
        assert_eq!(
            result.as_deref(),
            Some("session-A"),
            "prior session must be restored even though the new one was unconfirmed"
        );
        responder.await.unwrap();
    }
    #[test]
    fn fallback_replay_json_escapes_special_chars() {
        let cached = CachedSession {
            load_request_json: None,
            cwd: Some(r#"C:\Users\test path"#.into()),
            mcp_servers_json: None,
        };
        let json = replay_load_json(r#"session"with"quotes"#, &cached)
            .expect("cwd present → load synthesized");
        let parsed: serde_json::Value =
            serde_json::from_str(&json).expect("fallback replay JSON must be valid");
        assert_eq!(
            parsed["params"]["sessionId"].as_str().unwrap(),
            r#"session"with"quotes"#
        );
        assert_eq!(
            parsed["params"]["cwd"].as_str().unwrap(),
            r#"C:\Users\test path"#
        );
        assert_eq!(parsed["id"].as_str(), Some(REPLAY_LOAD_REQUEST_ID));
    }
    #[test]
    fn cache_incoming_session_id_from_response() {
        let state = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp"}}"#,
            &state,
        );
        let msg = r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"abc123"}}"#;
        cache_incoming_session_id(msg, &state);
        let s = state.lock().unwrap();
        assert_eq!(s.last_session_id.as_deref(), Some("abc123"));
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(s.sessions[0].0, "abc123");
    }
    /// A multi-session client (IDE driving several sessions over one bridge)
    /// gets EVERY session replayed after a reconnect, in first-seen order.
    #[tokio::test]
    async fn replay_restores_all_cached_sessions() {
        let state = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &state,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"sess-1","cwd":"/a"}}"#,
            &state,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"/b"}}"#,
            &state,
        );
        cache_incoming_session_id(
            r#"{"jsonrpc":"2.0","id":3,"result":{"sessionId":"sess-2"}}"#,
            &state,
        );
        let (leader_tx, mut leader_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let responder = tokio::spawn(async move {
            let _init = leader_rx.recv().await.unwrap();
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string())
                .unwrap();
            let load1 = leader_rx.recv().await.unwrap();
            assert!(load1.contains("sess-1"), "expected sess-1 first: {load1}");
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#.to_string())
                .unwrap();
            let load2 = leader_rx.recv().await.unwrap();
            assert!(load2.contains("sess-2"), "expected sess-2 second: {load2}");
            let load2_json: serde_json::Value = serde_json::from_str(&load2).unwrap();
            assert_eq!(load2_json["id"].as_str(), Some(REPLAY_LOAD_REQUEST_ID));
            response_tx
                .send(
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": REPLAY_LOAD_REQUEST_ID,
                        "result": {}
                    })
                    .to_string(),
                )
                .unwrap();
        });
        let s = state.lock().unwrap().clone();
        let mut sink = Vec::new();
        let result =
            replay_acp_state_after_reconnect(&leader_tx, &mut response_rx, &mut sink, &s).await;
        assert_eq!(result.as_deref(), Some("sess-2"));
        responder.await.unwrap();
    }
    /// One broken session must not doom the rest: a rejected load is skipped and the remaining sessions still restore.
    #[tokio::test]
    async fn replay_skips_rejected_session_and_restores_the_rest() {
        let state = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &state,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"sess-bad","cwd":"/a"}}"#,
            &state,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":3,"method":"session/load","params":{"sessionId":"sess-good","cwd":"/b"}}"#,
            &state,
        );
        let (leader_tx, mut leader_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let responder = tokio::spawn(async move {
            let _init = leader_rx.recv().await.unwrap();
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string())
                .unwrap();
            let _bad = leader_rx.recv().await.unwrap();
            response_tx
                .send(
                    r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"Invalid params","data":"unknown session id"}}"#
                        .to_string(),
                )
                .unwrap();
            let good = leader_rx.recv().await.unwrap();
            assert!(good.contains("sess-good"));
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#.to_string())
                .unwrap();
        });
        let s = state.lock().unwrap().clone();
        let mut sink = Vec::new();
        let result =
            replay_acp_state_after_reconnect(&leader_tx, &mut response_rx, &mut sink, &s).await;
        assert_eq!(result.as_deref(), Some("sess-good"));
        responder.await.unwrap();
    }
    #[test]
    fn cache_incoming_ignores_non_session_response() {
        let state = make_state();
        let msg = r#"{"jsonrpc":"2.0","id":1,"result":{"models":[]}}"#;
        cache_incoming_session_id(msg, &state);
        let s = state.lock().unwrap();
        assert!(s.last_session_id.is_none());
        assert!(s.sessions.is_empty());
    }
    #[tokio::test]
    async fn replay_with_no_cached_state_returns_none() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = StdioReplayState::default();
        let mut sink = Vec::new();
        let result = replay_acp_state_after_reconnect(&tx, &mut rx, &mut sink, &state).await;
        assert!(result.is_none());
    }
    #[tokio::test]
    async fn replay_sends_initialize_and_session_load() {
        let (leader_tx, mut leader_rx) = tokio::sync::mpsc::unbounded_channel();
        let (response_tx, response_rx) = tokio::sync::mpsc::unbounded_channel();
        let state_mutex = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &state_mutex,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"s1","cwd":"/tmp"}}"#,
            &state_mutex,
        );
        let state = state_mutex.lock().unwrap().clone();
        let responder = tokio::spawn(async move {
            let _init = leader_rx.recv().await.unwrap();
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string())
                .unwrap();
            let _load = leader_rx.recv().await.unwrap();
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1"}}"#.to_string())
                .unwrap();
        });
        let mut rx = response_rx;
        let mut sink = Vec::new();
        let result = replay_acp_state_after_reconnect(&leader_tx, &mut rx, &mut sink, &state).await;
        assert_eq!(result.as_deref(), Some("s1"));
        assert!(
            sink.is_empty(),
            "responses to replayed requests must be swallowed, not forwarded"
        );
        responder.await.unwrap();
    }
    /// Regression test for the "unknown session id" bug after a leader crash.
    ///
    /// `session/load` streams replay notifications BEFORE its response.
    /// The old drain logic consumed exactly one message per replayed request and returned.
    /// That declared the reconnect complete while the new leader was still loading the session.
    /// The replay must instead:
    ///   1. wait for the actual `session/load` RESPONSE (matched by id),
    ///   2. forward interleaved notifications to the client verbatim,
    ///   3. swallow only the responses to the replayed requests.
    #[tokio::test]
    async fn replay_waits_for_load_response_through_notifications() {
        let (leader_tx, mut leader_rx) = tokio::sync::mpsc::unbounded_channel();
        let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel();
        let state_mutex = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{}}"#,
            &state_mutex,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":8,"method":"session/load","params":{"sessionId":"s9","cwd":"/tmp"}}"#,
            &state_mutex,
        );
        let state = state_mutex.lock().unwrap().clone();
        let responder = tokio::spawn(async move {
            let _init = leader_rx.recv().await.unwrap();
            response_tx
                .send(
                    r#"{"jsonrpc":"2.0","method":"_fuigo/leader/version_mismatch","params":{}}"#
                        .to_string(),
                )
                .unwrap();
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#.to_string())
                .unwrap();
            let _load = leader_rx.recv().await.unwrap();
            for i in 0..3 {
                response_tx
                    .send(
                        format!(
                        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s9","n":{i}}}}}"#
                    ),
                    )
                    .unwrap();
            }
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":8,"result":{}}"#.to_string())
                .unwrap();
        });
        let mut sink = Vec::new();
        let result =
            replay_acp_state_after_reconnect(&leader_tx, &mut response_rx, &mut sink, &state).await;
        assert_eq!(
            result.as_deref(),
            Some("s9"),
            "replay must succeed once the load response arrives"
        );
        let forwarded = String::from_utf8(sink).unwrap();
        let lines: Vec<&str> = forwarded.lines().collect();
        assert_eq!(
            lines.len(),
            4,
            "expected exactly the 4 notifications, got: {lines:?}"
        );
        assert!(lines[0].contains("version_mismatch"));
        assert!(lines[1].contains(r#""n":0"#));
        assert!(lines[2].contains(r#""n":1"#));
        assert!(lines[3].contains(r#""n":2"#));
        assert!(!forwarded.contains(r#""id":7"#), "init response leaked");
        assert!(!forwarded.contains(r#""id":8"#), "load response leaked");
        responder.await.unwrap();
    }
    /// The reconnect notice must carry the ACP extension `_` prefix: an ACP client decoder only turns
    /// `_`-prefixed custom methods into ext notifications and rejects a bare `fuigo/...` one.
    #[test]
    fn leader_reconnected_notification_carries_ext_prefix() {
        let line = leader_reconnected_notification(r#"{"sessionId":"s1"}"#);
        let json: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(json["method"], "_fuigo/leader_reconnected");
        assert_eq!(json["params"]["sessionId"], "s1");
        assert!(json.get("id").is_none(), "must stay a notification");
        let empty: serde_json::Value =
            serde_json::from_str(&leader_reconnected_notification("{}")).unwrap();
        assert_eq!(empty["method"], "_fuigo/leader_reconnected");
    }

    /// A `session/load` rejected by the new leader (error response) must surface as a failed replay (`None`).
    /// The bridge then emits `fuigo/leader_reconnected` with empty params and the external client knows to re-establish state itself.
    #[tokio::test]
    async fn replay_returns_none_when_load_is_rejected() {
        let (leader_tx, mut leader_rx) = tokio::sync::mpsc::unbounded_channel();
        let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel();
        let state_mutex = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &state_mutex,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"gone","cwd":"/tmp"}}"#,
            &state_mutex,
        );
        let state = state_mutex.lock().unwrap().clone();
        let responder = tokio::spawn(async move {
            let _init = leader_rx.recv().await.unwrap();
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string())
                .unwrap();
            let _load = leader_rx.recv().await.unwrap();
            response_tx
                .send(
                    r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"Invalid params","data":"unknown session id"}}"#
                        .to_string(),
                )
                .unwrap();
        });
        let mut sink = Vec::new();
        let result =
            replay_acp_state_after_reconnect(&leader_tx, &mut response_rx, &mut sink, &state).await;
        assert!(result.is_none(), "rejected load must not claim success");
        responder.await.unwrap();
    }
    /// The synthetic fallback `session/load` (client only ever sent `session/new`) uses a string request id.
    /// That id cannot collide with the external client's numeric ids, and the response matcher honors it.
    #[tokio::test]
    async fn replay_fallback_load_uses_reserved_string_id() {
        let (leader_tx, mut leader_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (response_tx, mut response_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let state_mutex = make_state();
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &state_mutex,
        );
        cache_outgoing_acp_state(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/tmp"}}"#,
            &state_mutex,
        );
        cache_incoming_session_id(
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s-new"}}"#,
            &state_mutex,
        );
        let state = state_mutex.lock().unwrap().clone();
        let responder = tokio::spawn(async move {
            let _init = leader_rx.recv().await.unwrap();
            response_tx
                .send(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string())
                .unwrap();
            let load = leader_rx.recv().await.unwrap();
            let load_json: serde_json::Value = serde_json::from_str(&load).unwrap();
            assert_eq!(
                load_json["id"].as_str(),
                Some(REPLAY_LOAD_REQUEST_ID),
                "fallback load must use the reserved string id"
            );
            response_tx
                .send(
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": REPLAY_LOAD_REQUEST_ID,
                        "result": {}
                    })
                    .to_string(),
                )
                .unwrap();
        });
        let mut sink = Vec::new();
        let result =
            replay_acp_state_after_reconnect(&leader_tx, &mut response_rx, &mut sink, &state).await;
        assert_eq!(result.as_deref(), Some("s-new"));
        responder.await.unwrap();
    }
    fn multi_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build runtime")
    }
    #[test]
    fn run_and_shutdown_is_fast_without_blocking_work() {
        use std::time::{Duration, Instant};
        let runtime = multi_thread_runtime();
        let grace = Duration::from_secs(5);
        let start = Instant::now();
        let out = run_and_shutdown(runtime, async { 42_u32 }, grace);
        let elapsed = start.elapsed();
        assert_eq!(out, 42, "must pass the future's output through");
        assert!(
            elapsed < grace,
            "clean teardown took {elapsed:?}; grace must be a ceiling, not a floor",
        );
    }
}

#[cfg(test)]
mod crash_recorder_wiring {
    /// `main` starts recording through `install_crash_recorder`, which registers the stop hook.
    #[test]
    fn main_installs_the_recorder_through_the_hooked_path() {
        let src = include_str!("main.rs");
        let body = &src[src.find("\nfn main() {").expect("fn main")..];
        let body = &body[..body.find("\n}\n").expect("end of main")];
        assert!(body.contains("install_crash_recorder(&crash_dir)"));
        assert!(
            !body.contains("fuigo_crash_handler::install("),
            "main must not bypass the hook registration"
        );
    }

    /// Child half of the isolated tests below: runs only when re-executed with
    /// `FUIGO_P05C_WIRING_MODE` set, in a private `FUIGO_HOME`, so applying remote settings never
    /// touches a developer's real `$FUIGO_HOME/crash/remote-gate`.
    #[test]
    #[ignore]
    fn isolated_wiring_child() {
        let Ok(mode) = std::env::var("FUIGO_P05C_WIRING_MODE") else {
            return;
        };
        // FUIGO_HOME/HOME isolate the user layers; machine policy (/etc/fuigo, MDM) cannot be
        // redirected, so the host must not set the gate there. Fail loudly rather than pass
        // vacuously on a host that does.
        let requirement = fuigo_config::load_merged_requirements().and_then(|v| {
            v.get("diagnostics")?
                .get("crash_handler")
                .map(|c| c.to_string())
        });
        assert_eq!(
            requirement, None,
            "this test needs a host without a requirements crash_handler policy"
        );
        let managed = fuigo_config::load_system_managed_config()
            .ok()
            .and_then(|v| {
                v.get("diagnostics")?
                    .get("crash_handler")
                    .map(|c| c.to_string())
            });
        assert_eq!(
            managed, None,
            "this test needs a host without a system managed crash_handler policy"
        );
        let dir = fuigo_shell::util::fuigo_home::fuigo_home().join("crash");
        assert!(super::install_crash_recorder(&dir), "recorder installs");
        let slot = fuigo_crash_handler::installed_slot_path().expect("slot");
        assert!(slot.exists());
        let settings = fuigo_shell::util::config::RemoteSettings {
            crash_handler_enabled: Some(false),
            ..Default::default()
        };
        fuigo_shell::agent::config::apply_remote_settings_side_effects(Some(&settings));
        match mode.as_str() {
            // Nothing outranks the remote tier: recording stops now.
            "switch_off" => {
                assert!(!slot.exists(), "the slot is closed and deleted mid-session");
                assert!(fuigo_crash_handler::installed_slot_path().is_none());
            }
            // FUIGO_CRASH_HANDLER=1 outranks the remote tier: recording continues.
            "env_keeps_on" => {
                assert!(slot.exists(), "a higher tier keeps recording on");
                assert!(fuigo_crash_handler::installed_slot_path().is_some());
            }
            other => panic!("unknown mode {other}"),
        }
        eprintln!("P05C_WIRING_OK {mode}");
    }

    #[allow(clippy::disallowed_methods)] // the child is waited on before returning
    fn run_isolated(mode: &str, env_gate: Option<&str>) -> String {
        let home = tempfile_dir(mode);
        let mut cmd = std::process::Command::new(std::env::current_exe().expect("exe"));
        cmd.args([
            "--ignored",
            "--exact",
            "--nocapture",
            "crash_recorder_wiring::isolated_wiring_child",
        ])
        .env("FUIGO_P05C_WIRING_MODE", mode)
        .env("FUIGO_HOME", &home)
        .env("HOME", &home)
        .env_remove("FUIGO_CRASH_HANDLER");
        if let Some(v) = env_gate {
            cmd.env("FUIGO_CRASH_HANDLER", v);
        }
        let out = cmd.output().expect("run child");
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        let _ = std::fs::remove_dir_all(&home);
        assert!(out.status.success(), "{mode}: {:?}\n{err}", out.status);
        err
    }

    fn tempfile_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fuigo-crash-wiring-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// The production path: the recorder is installed, then the agent applies remote settings
    /// with `crash_handler_enabled = false`, and this session's slot is closed and deleted.
    #[test]
    fn remote_switch_off_stops_the_installed_recorder() {
        assert!(run_isolated("switch_off", None).contains("P05C_WIRING_OK switch_off"));
    }

    /// A higher tier keeps recording on through the same remote switch-off.
    #[test]
    fn remote_switch_off_respects_a_higher_tier() {
        assert!(run_isolated("env_keeps_on", Some("1")).contains("P05C_WIRING_OK env_keeps_on"));
    }
}

#[cfg(test)]
mod interrupt_exit_reaps_children {
    /// An interrupted headless run leaves through `process::exit`, which skips Drop. Normally the
    /// `AgentShutdownGuard` drop (cancel + bounded join, so session actors reap their background
    /// tasks) has run by then; when that join times out or the worker is wedged it has not, and only
    /// the `kill_all` in this arm stops the detached children outliving the process. A process test
    /// cannot wedge the in-process agent, so the call is pinned at the source, like
    /// `main_installs_the_trust_record_sink_first`.
    #[test]
    fn the_interrupt_arm_kills_owned_process_trees_before_exiting() {
        let src = include_str!("main.rs");
        let body = &src[src.find("\nfn main() {").expect("fn main")..];
        let arm = body
            .find("Some(interrupt) => {")
            .expect("main must special-case HeadlessInterrupted");
        let window = &body[arm..arm + 400];
        assert!(
            window.contains("global_process_scope().kill_all()"),
            "the interrupt arm must reap owned children before process::exit"
        );
        assert!(window.contains("interrupt.exit_code()"));
    }
}

#[cfg(test)]
mod trust_record_sink_wiring {
    #[test]
    fn subscription_commands_refuse_requirements_with_exit_2_p183r4() {
        // A source check, like the one below: provider login/logout/models must stop on a requirements error with the same
        // exit 2 and guidance as the main path, not the generic exit 1.
        let src = include_str!("main.rs");
        let start = src
            .find("\nfn dispatch_subscription_if_requested(")
            .expect("dispatch fn");
        let body = &src[start..start + src[start..].find("\n}\n").expect("fn end")];
        assert!(
            body.contains("validate_requirements_or_exit()"),
            "provider path must use the exit-2 gate"
        );
        let main_body = &src[src.find("\nfn main() {").expect("fn main")..];
        assert!(
            main_body.contains("validate_requirements_or_exit()"),
            "main must use the exit-2 gate"
        );
    }

    /// P195 (K26): the open-file refusal precedes the requirements gate on BOTH paths: in `main` the raise and the
    /// refuse come before the subscription dispatch and before `main`'s own `validate_requirements_or_exit()`; the
    /// subscription dispatch (which validates) is only called after them. A source check, like the ones around it.
    #[test]
    fn the_open_file_refusal_precedes_the_requirements_gate_on_both_paths() {
        let src = include_str!("main.rs");
        let start = src.find("\nfn main() {").expect("fn main");
        let body = &src[start..start + src[start..].find("\n}\n").expect("fn end")];
        let raise = body
            .find("\n    raise_fd_limit();")
            .expect("main raises the limit");
        let refuse = body
            .find("\n    refuse_start_if_open_file_limit_too_low();")
            .expect("main refuses");
        let dispatch = body
            .find("dispatch_subscription_if_requested(&args)")
            .expect("subscription dispatch");
        let validate = body
            .find("\n    validate_requirements_or_exit();")
            .expect("main validates");
        assert!(raise < refuse, "raise before refuse");
        assert!(
            refuse < dispatch,
            "refuse before the subscription path (which validates)"
        );
        assert!(refuse < validate, "refuse before main's requirements gate");
        assert_eq!(
            body.matches("refuse_start_if_open_file_limit_too_low();")
                .count(),
            1,
            "one refusal in main"
        );
    }

    /// 1.0.36 item a (design test 9): the bridge answers a session request naming a launch policy itself.
    #[test]
    fn bridge_refuses_session_requests_with_a_launch_policy() {
        let line = r#"{"jsonrpc":"2.0","id":7,"method":"session/new","params":{"cwd":"/x","mcpServers":[],"_meta":{"fuigo/permissionPolicyPath":"/p.toml","fuigo/permissionPolicySha256":"ab"}}}"#;
        let refuse = |line: &str| {
            crate::bridge_parse_for_policy(line)
                .as_ref()
                .and_then(crate::bridge_policy_refusal)
        };
        let refusal: serde_json::Value =
            serde_json::from_str(&refuse(line).expect("refused")).unwrap();
        assert_eq!(refusal["id"], 7);
        assert_eq!(refusal["error"]["code"], -32602);
        assert_eq!(refusal["error"]["data"]["policy_error"], "route_refused");
        // Keys (and `_meta`, and the method) spelled with JSON escapes are the same keys once decoded.
        for escaped in [
            r#"{"jsonrpc":"2.0","id":8,"method":"session/new","params":{"cwd":"/x","mcpServers":[],"_meta":{"fuigo\/permissionPolicyPath":"/p.toml","fuigo\/permissionPolicySha256":"ab"}}}"#,
            r#"{"jsonrpc":"2.0","id":9,"method":"session/load","params":{"sessionId":"s","_meta":{"fuigo\u002fpermissionPolicySha256":"ab"}}}"#,
            r#"{"jsonrpc":"2.0","id":10,"method":"session\/new","params":{"\u005fmeta":{"fuigo\/permissionPolicyPath":"/p.toml"}}}"#,
        ] {
            let refusal: serde_json::Value =
                serde_json::from_str(&refuse(escaped).expect(escaped)).unwrap();
            assert_eq!(
                refusal["error"]["data"]["policy_error"], "route_refused",
                "{escaped}"
            );
        }
        for other in [
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/x","mcpServers":[]}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"_meta":{"fuigo/permissionPolicyPath":"/p"}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"a\nb"}]}}"#,
            "not json fuigo/permissionPolicyPath",
        ] {
            assert!(refuse(other).is_none(), "{other}");
        }
        // No key written out and no backslash: not parsed at all.
        assert!(
            crate::bridge_parse_for_policy(
                r#"{"jsonrpc":"2.0","id":4,"method":"session/new","params":{}}"#
            )
            .is_none()
        );
    }

    /// `main` must install the trust-record sink before anything can write the
    /// trust set. A source check, because `main` cannot be run from a unit test.
    #[test]
    fn main_installs_the_trust_record_sink_first() {
        let src = include_str!("main.rs");
        let body = &src[src.find("\nfn main() {").expect("fn main")..];
        let install = body
            .find("fuigo_shell::agent::config::install_trust_record_sink()")
            .expect("main() must install the trust-record sink");
        for earlier in ["PagerArgs::parse_cli()", "validate_requirements_or_exit()"] {
            assert!(
                install < body.find(earlier).expect(earlier),
                "sink must precede {earlier}"
            );
        }
    }
}
