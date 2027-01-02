pub use crate::headless::OutputFormat;
use clap::{ArgAction, Parser, Subcommand, ValueHint};
use clap_complete::Shell;
use fuigo_shell::auth::LaunchCredential;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
/// What `fuigo login --provider` accepts. `sso` is the deployment's OIDC / external-provider path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginTarget {
    Flux,
    Chatgpt,
    Plan,
    Xai,
    Openai,
    Anthropic,
    Google,
    Groq,
    Openrouter,
    Deepseek,
    Mistral,
    Sso,
}

impl clap::ValueEnum for LoginTarget {
    fn value_variants<'a>() -> &'a [Self] {
        use LoginTarget::*;
        const ALL: &[LoginTarget] = &[
            Flux, Chatgpt, Xai, Openai, Anthropic, Google, Groq, Openrouter, Deepseek, Mistral,
            Sso, Plan,
        ];
        if fuigo_shell::auth::subscription::plan_enabled() {
            ALL
        } else {
            &ALL[..ALL.len() - 1]
        }
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        use clap::builder::PossibleValue;
        Some(match self {
            Self::Flux => PossibleValue::new("flux"),
            Self::Chatgpt => PossibleValue::new("chatgpt"),
            Self::Plan => PossibleValue::new("chatgpt-plan"),
            Self::Xai => PossibleValue::new("xai").alias("grok"),
            Self::Sso => PossibleValue::new("sso"),
            key => PossibleValue::new(key.key_provider_id()?),
        })
    }
}

impl LoginTarget {
    /// The `key_discovery` provider id for a bring-your-own-key target.
    pub fn key_provider_id(self) -> Option<&'static str> {
        Some(match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Google => "google",
            Self::Groq => "groq",
            Self::Openrouter => "openrouter",
            Self::Deepseek => "deepseek",
            Self::Mistral => "mistral",
            _ => return None,
        })
    }
}

/// `fuigo policy`.
#[derive(Debug, Clone, clap::Args)]
pub struct PolicyArgs {
    #[command(subcommand)]
    pub command: PolicyCommand,
}

/// `fuigo policy` subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum PolicyCommand {
    /// Check a launch policy file the way `FUIGO_POLICY_PATH` loads it: exit 0 with its rule counts and sha256, else 78
    /// with the error as one JSON line on stderr
    Check {
        /// Absolute path of the policy file.
        file: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Top-level commands for the pager binary.
#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Show version, account and system information.
    About {
        #[arg(long)]
        json: bool,
    },
    /// Start an interactive session to write a project or user rule.
    GenerateRule {
        #[arg(long, conflicts_with = "user")]
        project: bool,
        #[arg(long)]
        user: bool,
        name: Option<String>,
    },
    /// Run Fuigo without the interactive UI
    Agent(Box<AgentArgs>),
    /// Show the configuration Fuigo discovers for this directory
    Inspect {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Check terminal, clipboard, color, and input support without starting Fuigo
    Doctor(crate::doctor_cmd::DoctorArgs),
    /// Manage running leader processes
    Leader(LeaderMgmtArgs),
    /// Clear the current Fuigo session and all locally stored subscription credentials
    ///
    /// With --provider, clear only that subscription provider (or --account).
    /// Subscription tokens are deleted locally, not revoked at the provider.
    /// Configured API keys and environment variables are unchanged.
    Logout {
        /// Clear only this Fuigo-owned subscription provider.
        #[arg(long, value_enum)]
        provider: Option<fuigo_shell::auth::subscription::SubscriptionProvider>,
        /// Clear only this account (requires --provider).
        #[arg(long, requires = "provider")]
        account: Option<String>,
    },
    /// Choose how Fuigo reaches a model: Flux Router, a ChatGPT or Grok subscription, or a provider key
    Login {
        /// Interactive sign-in launched by an ACP registry client.
        #[arg(long, hide = true, exclusive = true)]
        acp_terminal: bool,
        /// Skip the picker and sign in to this provider; never imports another application's credentials.
        #[arg(long, value_enum, conflicts_with_all = ["legacy", "oauth", "device_auth"])]
        provider: Option<LoginTarget>,
        /// List every provider's state without signing in or touching the network.
        #[arg(long)]
        status: bool,
        /// Ignored (kept for backwards compatibility). OAuth2 is now the only auth method.
        #[arg(long, hide = true)]
        legacy: bool,
        /// Sign in through the deployment's configured OAuth2/OIDC issuer in the browser (the default).
        #[arg(long = "oauth", alias = "oidc", conflicts_with_all = ["device_auth"])]
        oauth: bool,
        /// Use device-code authentication for headless/remote environments.
        #[arg(
            long = "device-auth",
            visible_alias = "device-code",
            conflicts_with_all = ["oauth"]
        )]
        device_auth: bool,
        /// Authenticate for remote development environments (hidden).
        ///
        /// Field is always present so match arms stay feature-unification-safe
        /// across Bazel/cargo graphs; clap only registers `--devbox` when
        /// `devbox-login` is enabled (`arg(skip)` otherwise → always false).
        #[arg(skip)]
        devbox: bool,
    },
    /// Manage MCP server configurations
    Mcp(crate::mcp_cmd::McpArgs),
    /// Manage plugins and marketplace sources
    Plugin(crate::plugin_cmd::PluginArgs),
    /// Manage cross-session memory
    Memory(crate::memory_cmd::MemoryArgs),
    /// List available models and exit
    Models {
        /// List models returned for this subscription account.
        #[arg(long, value_enum)]
        provider: Option<fuigo_shell::auth::subscription::SubscriptionProvider>,
    },
    /// List, search, or restore sessions
    Sessions(crate::sessions_cmd::SessionsArgs),
    /// Print persisted token and cost usage for a session
    Usage(crate::usage_cmd::UsageArgs),
    /// Fetch and install managed configuration
    Setup {
        /// Print the fetched configuration as JSON instead of installing it; writes nothing to ~/.fuigo.
        #[arg(long)]
        json: bool,
    },
    /// Share a session and print the share URL
    #[command(hide = true)]
    Share(crate::share_cmd::ShareArgs),
    /// Run any command with local clipboard support (forwards OSC 52 to the system clipboard).
    #[cfg_attr(not(any(unix, windows)), command(hide = true))]
    #[command(long_about = "\
Run any command inside a local PTY that forwards its clipboard to yours.

Wraps an arbitrary command (for example `docker exec`, `kubectl exec`, or a
remote shell) in a local pseudo-terminal, intercepts OSC 52 clipboard escape
sequences from its output, and writes them to your local system clipboard. This
makes copy work when the program runs somewhere that cannot reach your
clipboard (containers, SSH) and your terminal does not handle OSC 52 itself
(for example Apple Terminal). The wrapped command's terminal is also kept in
sync with your window size.

Examples:
  fuigo wrap docker exec -it my-container bash
  fuigo wrap kubectl exec -it my-pod -- bash

See ~/.fuigo/README.md for more information.
")]
    Wrap(WrapArgs),
    /// Export a session transcript as Markdown
    Export(crate::export_cmd::ExportArgs),
    /// Export or upload session trace data
    Trace(crate::trace_cmd::TraceArgs),
    /// Check for updates or install a specific version
    #[command(visible_alias = "install")]
    Update {
        /// Check for updates without installing.
        #[arg(long)]
        check: bool,
        /// Emit machine-readable JSON output (for --check).
        #[arg(long)]
        json: bool,
        /// Force re-download and install even if already up to date.
        #[arg(long)]
        force_reinstall: bool,
        /// Install a specific version (e.g. 0.1.150 or 0.1.151-alpha.2).
        #[arg(long)]
        version: Option<String>,
        /// Install a specific version (alias: `fuigo install <version>`); same as `--version`.
        #[arg(value_name = "VERSION", conflicts_with = "version")]
        version_arg: Option<String>,
        /// Switch to the alpha release channel (faster updates, may have bugs).
        #[arg(long, conflicts_with_all = ["stable", "enterprise"])]
        alpha: bool,
        /// Switch to the stable release channel (default, weekly releases).
        #[arg(long, conflicts_with_all = ["alpha", "enterprise"])]
        stable: bool,
        /// Switch to the enterprise release channel.
        #[arg(long, conflicts_with_all = ["alpha", "stable"], hide = true)]
        enterprise: bool,
        /// Internal: what spawned this `fuigo update` (`user_command`, `auto_background`, `leader_converge`). Hidden.
        #[arg(long, hide = true)]
        trigger: Option<String>,
        /// Internal compat alias for `--trigger=auto_background` (older parents still spawn children with it).
        #[arg(long, hide = true)]
        auto: bool,
    },
    /// Print version information
    #[command(visible_alias = "v")]
    Version {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completion scripts (bash, zsh, fish, powershell, ...)
    Completions {
        /// Target shell
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Manage git worktrees
    Worktree(crate::worktree_cmd::WorktreeArgs),
    /// Show what the fuigo home (~/.fuigo) uses on disk
    #[command(name = "du", visible_alias = "disk-usage")]
    DiskUsage(crate::disk_usage_cmd::DiskUsageArgs),
    /// Launch permission policies (`FUIGO_POLICY_PATH`)
    Policy(PolicyArgs),
    /// Expose this workspace to the Computer Hub (via the leader).
    ///
    /// Disabled by default and enabled server-side per account; set `FUIGO_WORKSPACE_COMMAND=1` to enable it locally for testing.
    #[command(hide = true)]
    Workspace(WorkspaceMgmtArgs),
    /// Open the Agent Dashboard view at startup.
    ///
    /// The dashboard shows every session, top-level and subagents.
    /// Disabled when `[dashboard].enabled = false` in `~/.fuigo/config.toml` or when the `FUIGO_AGENT_DASHBOARD=0` env var is set.
    Dashboard,
    /// Manage phone remote control.
    #[command(subcommand)]
    Remote(RemoteCommand),
}

#[derive(Debug, Clone, Subcommand)]
pub enum RemoteCommand {
    /// Show local Remote status.
    Status,
    /// List locally paired phones.
    Devices,
    /// Sign in with an emailed Murage code.
    Login,
    /// Sign out of Murage Remote.
    Logout,
}

/// Arguments for the `wrap` subcommand: the command to run, then its args.
#[derive(Debug, clap::Args, Clone)]
pub struct WrapArgs {
    /// Command to run, followed by its arguments (e.g. `docker exec -it my-container bash`).
    /// On Unix a single quoted string or an aliased command runs via `$SHELL -i -c`.
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "CMD"
    )]
    pub command: Vec<String>,
}
/// Targets a running leader process by PID (used by `fuigo leader` / `fuigo workspace`).
#[derive(Debug, clap::Args, Clone, Default)]
pub struct LeaderTargetArgs {
    /// Leader process ID from `fuigo leader list`.
    #[arg(long)]
    pub pid: Option<u32>,
}
#[derive(Debug, clap::Args, Clone)]
pub struct LeaderMgmtArgs {
    #[command(subcommand)]
    pub command: LeaderMgmtCommand,
}
#[derive(Debug, Subcommand, Clone)]
pub enum LeaderMgmtCommand {
    /// List running leader processes
    List {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Show details for a leader process
    Info {
        #[command(flatten)]
        target: LeaderTargetArgs,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Stop all running leader processes
    Kill,
}
#[derive(Debug, clap::Args, Clone)]
pub struct WorkspaceMgmtArgs {
    #[command(subcommand)]
    pub command: WorkspaceMgmtCommand,
}
#[derive(Debug, Subcommand, Clone)]
pub enum WorkspaceMgmtCommand {
    /// Start (or update) the workspace-to-hub exposure.
    Start(WorkspaceStartArgs),
    /// Drain and disconnect from the hub, keeping the exposure warm.
    Pause {
        #[command(flatten)]
        target: LeaderTargetArgs,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Reconnect a paused exposure to the hub.
    Resume {
        #[command(flatten)]
        target: LeaderTargetArgs,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Stop exposing the workspace (the leader keeps running).
    Stop {
        #[command(flatten)]
        target: LeaderTargetArgs,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Restart the exposure (stop, then start with the given options).
    Restart(WorkspaceStartArgs),
    /// Show the current workspace-exposure status.
    #[command(visible_alias = "list")]
    Status {
        #[command(flatten)]
        target: LeaderTargetArgs,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}
#[derive(Debug, clap::Args, Clone)]
pub struct WorkspaceStartArgs {
    /// Computer Hub WebSocket URL (default: `[hub].url`, then the prod hub).
    #[arg(long, value_name = "URL")]
    pub hub_url: Option<String>,
    /// Workspace root directory to expose. Defaults to the current directory.
    #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub cwd: Option<PathBuf>,
    /// Force leader mode for this command, overriding config.
    #[arg(long, conflicts_with = "no_leader")]
    pub leader: bool,
    /// Refuse to start even when config enables leader mode.
    #[arg(long, conflicts_with = "leader")]
    pub no_leader: bool,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}
/// Arguments for the `agent` subcommand.
#[derive(clap::Args, Clone)]
pub struct AgentArgs {
    /// Run authentication before starting the agent
    #[arg(
        long = "reauth",
        visible_alias = "--reauthenticate",
        default_value = "false"
    )]
    pub reauthenticate: bool,
    /// Model ID to use
    #[arg(short = 'm', long = "model", value_name = "MODEL")]
    pub model: Option<String>,
    /// Reasoning effort for reasoning models
    #[clap(
        long = "reasoning-effort",
        visible_alias = "effort",
        value_name = "EFFORT",
        overrides_with = "reasoning_effort"
    )]
    pub reasoning_effort: Option<String>,
    /// Auto-approve all tool executions
    #[arg(long = "always-approve", alias = "yolo")]
    pub yolo: bool,
    /// Path to an agent profile file.
    #[arg(long = "agent-profile", value_name = "PATH")]
    pub agent_profile: Option<PathBuf>,
    /// Load a plugin from this directory for this process only (repeatable).
    /// Highest-priority plugin scope; always trusted: hooks and MCP servers activate without a prompt.
    /// Used by the Agent SDKs to inject per-connection plugins.
    #[arg(long = "plugin-dir", value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub plugin_dirs: Vec<PathBuf>,
    /// Connect to a shared leader process instead of starting a new agent.
    /// Allows multiple clients to share one backend.
    /// Defaults to [cli] use_leader in config.toml.
    #[arg(long, conflicts_with = "no_leader")]
    pub leader: bool,
    /// Start a new agent even when config enables leader mode.
    #[arg(long, conflicts_with = "leader")]
    pub no_leader: bool,
    /// Enable registry terminal sign-in for a standalone stdio agent.
    #[arg(long, conflicts_with = "leader")]
    pub acp_registry: bool,
    #[command(flatten)]
    pub headless: HeadlessArgs,
    /// Override the CLI chat proxy base URL.
    #[arg(long = "cli-chat-proxy-base-url")]
    pub cli_chat_proxy_base_url: Option<String>,
    /// Override the public Ferrox Labs API base URL.
    #[arg(long = "fuigo-api-base-url")]
    pub fuigo_api_base_url: Option<String>,
    /// Agent runtime mode
    #[command(subcommand)]
    pub mode: Option<AgentCmd>,
}
/// Hand-written `Debug` (P70a): the two base-URL overrides may carry a key in their userinfo or query, so they print
/// through `redact_url`. The destructure is exhaustive, so a new field fails to compile here until its Debug output
/// is decided.
impl std::fmt::Debug for AgentArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            reauthenticate,
            model,
            reasoning_effort,
            yolo,
            agent_profile,
            plugin_dirs,
            leader,
            no_leader,
            acp_registry,
            headless,
            cli_chat_proxy_base_url,
            fuigo_api_base_url,
            mode,
        } = self;
        f.debug_struct("AgentArgs")
            .field("reauthenticate", reauthenticate)
            .field("model", model)
            .field("reasoning_effort", reasoning_effort)
            .field("yolo", yolo)
            .field("agent_profile", agent_profile)
            .field("plugin_dirs", plugin_dirs)
            .field("leader", leader)
            .field("no_leader", no_leader)
            .field("acp_registry", acp_registry)
            .field("headless", headless)
            .field(
                "cli_chat_proxy_base_url",
                &cli_chat_proxy_base_url
                    .as_deref()
                    .map(fuigo_auth::redact_url),
            )
            .field(
                "fuigo_api_base_url",
                &fuigo_api_base_url.as_deref().map(fuigo_auth::redact_url),
            )
            .field("mode", mode)
            .finish()
    }
}
impl AgentArgs {
    /// Canonicalized `--plugin-dir` paths, warning to stderr and skipping anything that isn't an existing directory.
    /// stderr is safe: JSON-RPC uses stdout.
    pub fn canonical_plugin_dirs(&self) -> Vec<PathBuf> {
        self.plugin_dirs
            .iter()
            .filter_map(|p| match dunce::canonicalize(p) {
                Ok(canonical) if canonical.is_dir() => Some(canonical),
                Ok(_) => {
                    fuigo_tty_utils::cli_eprintln!(
                        "fuigo: --plugin-dir {}: not a directory; skipping",
                        fuigo_tty_utils::untrusted(p.display())
                    );
                    None
                }
                Err(e) => {
                    fuigo_tty_utils::cli_eprintln!(
                        "fuigo: --plugin-dir {}: {}; skipping",
                        fuigo_tty_utils::untrusted(p.display()),
                        fuigo_tty_utils::untrusted(e)
                    );
                    None
                }
            })
            .collect()
    }
}
/// Agent sub-subcommands.
#[derive(Debug, Subcommand, Clone)]
pub enum AgentCmd {
    /// Run the agent over stdio
    Stdio,
    /// Run the agent headlessly over the Fuigo WebSocket relay
    Headless(HeadlessArgs),
    /// Run the agent as a WebSocket server
    Serve(ServeArgs),
    /// Run as the shared leader process for other clients
    Leader(LeaderArgs),
}
/// WebSocket URL override arguments, used by headless / leader / serve modes.
#[derive(clap::Args, Clone, Default)]
pub struct HeadlessArgs {
    #[arg(long = "fuigo-ws-origin")]
    pub fuigo_ws_origin: Option<String>,
    #[arg(long = "fuigo-ws-url")]
    pub fuigo_ws_url: Option<String>,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for HeadlessArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            fuigo_ws_origin,
            fuigo_ws_url,
        } = self;
        f.debug_struct("HeadlessArgs")
            .field(
                "fuigo_ws_origin",
                &fuigo_ws_origin.as_deref().map(fuigo_auth::redact_url),
            )
            .field(
                "fuigo_ws_url",
                &fuigo_ws_url.as_deref().map(fuigo_auth::redact_url),
            )
            .finish()
    }
}
/// Arguments for the `agent serve` subcommand.
#[derive(clap::Args, Clone)]
pub struct ServeArgs {
    /// Address for the server to listen on
    #[arg(long, default_value = "127.0.0.1:2419")]
    pub bind: SocketAddr,
    /// Secret token for client authentication (auto-generated if not provided). Prefer the `FUIGO_AGENT_SECRET`
    /// environment variable: a value given as a flag is visible to other local users in the process list.
    #[arg(long, env = "FUIGO_AGENT_SECRET", hide_env_values = true)]
    pub secret: Option<String>,
    /// Remote agent URL for proxy mode
    #[arg(long)]
    pub remote: Option<String>,
    /// Authentication and WebSocket URL overrides
    #[command(flatten)]
    pub headless: HeadlessArgs,
}

/// Hand-written `Debug` (P70): credential values print as `<redacted>` (headers and query parameters by name only), so a `{:?}` of this type in a log, panic or error cannot disclose them.
/// The destructure is exhaustive, so a new field fails to compile here until its Debug output is decided.
impl std::fmt::Debug for ServeArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            bind,
            secret,
            remote,
            headless,
        } = self;
        f.debug_struct("ServeArgs")
            .field("bind", bind)
            .field("secret", &secret.as_ref().map(|_| "<redacted>"))
            .field("remote", &remote.as_deref().map(fuigo_auth::redact_url))
            .field("headless", headless)
            .finish()
    }
}
impl ServeArgs {
    /// Get the secret, generating a random one if not provided.
    pub fn get_secret(&self) -> String {
        let secret = self
            .secret
            .clone()
            .unwrap_or_else(|| generate_random_key(SERVE_SECRET_LEN));
        // Clients present it to the server, so a log line or error that echoes it is scrubbed (audit X1-F5).
        fuigo_telemetry::sent_credentials::record(&secret);
        secret
    }
}
/// Length of the auto-generated serve secret: 32 hex characters, the whole of a v4 UUID's random bits.
const SERVE_SECRET_LEN: usize = 32;
/// Generate a random alphanumeric key of the given length.
fn generate_random_key(len: usize) -> String {
    let raw = uuid::Uuid::new_v4().to_string().replace('-', "");
    raw.chars().cycle().take(len).collect()
}
/// Arguments for the `agent leader` subcommand.
#[derive(Debug, clap::Args, Clone)]
pub struct LeaderArgs {
    /// Keep the leader running after the last client disconnects.
    #[arg(long)]
    pub no_exit_on_disconnect: bool,
    /// Defer the relay WebSocket until the first headless IPC client registers.
    /// Without this flag the leader connects the relay eagerly at startup.
    /// Bare leaders (headless remote env / systemd) need the eager connect: they receive remote prompts *through* the relay.
    /// Passed by leaders auto-spawned from interactive clients (TUI/IDE), which only need the relay if a headless client appears.
    #[arg(long)]
    pub relay_on_demand: bool,
    /// Disable periodic auto-update checks for the leader.
    #[arg(long)]
    pub no_auto_update: bool,
    /// All environment URL overrides (passed from follower process)
    #[command(flatten)]
    pub headless: HeadlessArgs,
}
#[derive(Clone)]
pub(super) struct LaunchValue(OsString);

impl From<OsString> for LaunchValue {
    fn from(value: OsString) -> Self {
        Self(value)
    }
}

impl std::fmt::Debug for LaunchValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

const LITERAL_WARNING: &str = "warning: a key given on the command line is visible to other processes and saved in shell history; prefer --api-key-file or FUIGO_API_KEY.";
#[cfg(unix)]
const READABLE_FILE_WARNING: &str = "warning: a credential file is readable by group or others.";

fn uses_stdin(path: &LaunchValue) -> bool {
    path.0 == "-" || path.0 == "/dev/stdin"
}

fn launch_value(
    literal: Option<LaunchValue>,
    file: Option<LaunchValue>,
    cwd: Option<&std::path::Path>,
    token_file: bool,
    handoff: &mut bool,
    _warn: &mut impl FnMut(&'static str),
) -> anyhow::Result<Option<String>> {
    use std::io::Read;
    if let Some(value) = literal {
        let value = value
            .0
            .into_string()
            .map_err(|_| anyhow::anyhow!("credential must be UTF-8"))?;
        let value = value.trim();
        anyhow::ensure!(
            !value.is_empty() && !value.contains(char::is_control),
            "expected a non-empty, single-line credential"
        );
        return Ok(Some(value.to_owned()));
    }
    let Some(file) = file else {
        return Ok(None);
    };
    let path = cwd.unwrap_or(std::path::Path::new("")).join(&file.0);
    const MAX: usize = 64 * 1024;
    let fd = path
        .strip_prefix("/dev/fd")
        .ok()
        .and_then(|name| name.to_str()?.parse::<i32>().ok())
        .filter(|fd| cfg!(unix) && *fd > 2);
    let token_handoff = token_file && fd.is_some();
    let header_max = fuigo_shell::auth::LAUNCH_TOKEN_HEADER_MAX;
    let read_max = MAX
        + if token_handoff {
            header_max
        } else {
            usize::from(fd.is_some())
        };
    let mut bytes = Vec::new();
    if uses_stdin(&file) {
        std::io::stdin()
            .lock()
            .take(read_max as u64 + 1)
            .read_to_end(&mut bytes)
    } else {
        std::fs::File::open(&path).and_then(|f| {
            #[cfg(unix)]
            if let Some(fd) = fd {
                // SAFETY: do not pass an inherited credential descriptor on to tools or hooks.
                if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let metadata = f.metadata()?;
                if metadata.is_file() && metadata.permissions().mode() & 0o044 != 0 {
                    _warn(READABLE_FILE_WARNING);
                }
            }
            f.take(read_max as u64 + 1).read_to_end(&mut bytes)
        })
    }
    .map_err(|e| anyhow::anyhow!("credential file '{}': {e}", path.display()))?;
    if fd.is_some() && bytes.first() == Some(&0) {
        *handoff = true;
        if !token_file {
            return std::str::from_utf8(&bytes[1..])
                .ok()
                .filter(|value| !value.is_empty() && !value.contains(char::is_control))
                .map(|value| Some(value.to_owned()))
                .ok_or_else(|| anyhow::anyhow!("invalid launch key handoff"));
        }
        anyhow::ensure!(
            bytes
                .iter()
                .position(|&b| b == b'\n')
                .is_some_and(|end| end < header_max && bytes.len() - end - 1 <= MAX),
            "invalid launch token handoff length"
        );
        return String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("launch token handoff must be UTF-8"));
    }
    anyhow::ensure!(
        bytes.len() <= MAX,
        "credential file '{}' exceeds 64 KiB",
        path.display()
    );
    let first = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
    let value = std::str::from_utf8(first).unwrap_or_default().trim();
    anyhow::ensure!(
        !value.is_empty() && !value.contains(char::is_control),
        "credential file '{}' needs a non-empty UTF-8 first line",
        path.display()
    );
    Ok(Some(value.to_owned()))
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "fuigo",
    args_override_self = true,
    version = fuigo_version::full_version(),
    about = "Fuigo TUI",
    disable_version_flag = true,
    next_display_order = None,
    help_template = "\
{before-help}{about-with-newline}
{usage-heading} {usage}

Arguments:
{positionals}

Options:
{options}

Commands:
{subcommands}{after-help}\
"
)]
pub struct PagerArgs {
    /// Flux API key for this launch. Visible in process listings and shell history. Prefer --api-key-file.
    #[arg(long, value_name = "KEY", conflicts_with = "api_key_file")]
    pub(super) api_key: Option<LaunchValue>,
    /// Read the API key from the first line of FILE (64 KiB maximum, - for stdin).
    #[arg(long, value_name="FILE", value_hint=ValueHint::FilePath)]
    pub(super) api_key_file: Option<LaunchValue>,
    /// Session bearer token for this launch. Visible in process listings and shell history. Prefer --auth-token-file.
    #[arg(long, value_name = "TOKEN", conflicts_with = "auth_token_file")]
    pub(super) auth_token: Option<LaunchValue>,
    /// Read the session token from the first line of FILE (64 KiB maximum, - for stdin).
    #[arg(long, value_name="FILE", value_hint=ValueHint::FilePath)]
    pub(super) auth_token_file: Option<LaunchValue>,
    /// Print version
    #[arg(short = 'v', short_alias = 'V', long = "version", action = ArgAction::SetTrue)]
    pub version: bool,
    /// Working directory.
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Use a custom leader socket path instead of the default `~/.fuigo/leader.sock`.
    #[arg(
        long = "leader-socket",
        value_name = "PATH",
        global = true,
        value_hint = ValueHint::FilePath
    )]
    pub leader_socket: Option<PathBuf>,
    /// Enable debug logging.
    #[arg(long = "debug", global = true)]
    pub debug: bool,
    /// Write debug logs to FILE.
    #[arg(
        long = "debug-file",
        value_name = "FILE",
        global = true,
        value_hint = ValueHint::FilePath
    )]
    pub debug_file: Option<PathBuf>,
    /// Auto-approve all tool executions.
    #[clap(
        long = "always-approve",
        alias = "yolo",
        alias = "dangerously-skip-permissions"
    )]
    pub yolo: bool,
    /// Trust this folder (its repository): load its settings and run shell commands there without asking each time.
    /// Saved in ~/.fuigo/trusted_folders.toml; home and root folders can't be trusted.
    #[arg(long = "trust", alias = "trust-folder")]
    pub trust: bool,
    /// Permission allow rule (compat alias: --allowedTools).
    #[arg(
        long = "allow",
        alias = "allowedTools",
        value_name = "RULE",
        value_delimiter = ','
    )]
    pub allow_rules: Vec<String>,
    /// Permission deny rule (compat alias: --disallowedTools).
    #[arg(
        long = "deny",
        alias = "disallowedTools",
        value_name = "RULE",
        value_delimiter = ','
    )]
    pub deny_rules: Vec<String>,
    /// Run one prompt and exit. Without prompt text, read piped stdin.
    #[clap(
        short = 'p',
        long = "single",
        alias = "print",
        num_args = 0..=1,
        default_missing_value = "",
        value_name = "PROMPT",
        conflicts_with_all = &["prompt_json",
        "prompt_file"]
    )]
    pub single: Option<String>,
    /// Single-turn prompt as JSON content blocks.
    #[clap(
        long = "prompt-json",
        value_name = "JSON",
        conflicts_with_all = &["single",
        "prompt_file"]
    )]
    pub prompt_json: Option<String>,
    /// Single-turn prompt from a file.
    #[clap(
        long = "prompt-file",
        value_name = "PATH",
        conflicts_with_all = &["single",
        "prompt_json"],
        value_hint = ValueHint::FilePath
    )]
    pub prompt_file: Option<PathBuf>,
    /// Append an image to a headless prompt (repeatable).
    #[arg(long = "image", value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub images: Vec<PathBuf>,
    /// Send the prompt exactly as given.
    #[clap(long)]
    pub verbatim: bool,
    /// Output format for headless mode.
    #[clap(long = "output-format", value_enum, default_value = "plain")]
    pub output_format: OutputFormat,
    /// Emit incremental `stream_event` lines (text/thinking deltas) alongside whole messages.
    /// Only affects `--output-format streaming-messages-json`.
    #[clap(long = "include-partial-messages", alias = "stream-partial-output")]
    pub include_partial_messages: bool,
    /// JSON Schema for structured output. When set, the model is constrained to produce JSON matching this schema.
    /// Implies --output-format json.
    /// Example: --json-schema '{"type":"object","properties":{"name":{"type":"string"}}}'
    #[clap(long = "json-schema", value_name = "SCHEMA")]
    pub json_schema: Option<String>,
    /// Model ID to use.
    #[clap(short = 'm', long = "model", value_name = "MODEL")]
    pub model: Option<String>,
    /// Reasoning effort for reasoning models
    #[clap(
        long = "reasoning-effort",
        visible_alias = "effort",
        value_name = "EFFORT",
        overrides_with = "reasoning_effort"
    )]
    pub reasoning_effort: Option<String>,
    /// Extra rules to append to the system prompt.
    #[clap(long = "rules", alias = "append-system-prompt")]
    pub rules: Option<String>,
    /// Compaction mode [summary|transcript|segments].
    /// `summary` adds no pointer; `transcript` points at the raw transcript; `segments` (default) persists per-segment markdown to grep.
    /// Sets `FUIGO_COMPACTION_MODE`.
    #[clap(long = "compaction-mode", value_name = "MODE", hide = true)]
    pub compaction_mode: Option<String>,
    /// Segments verbatim detail [none|minimal|balanced|verbose] (default `verbose`).
    /// Only affects `--compaction-mode segments`. Sets `FUIGO_COMPACTION_DETAIL`.
    #[clap(long = "compaction-detail", value_name = "DETAIL", hide = true)]
    pub compaction_detail: Option<String>,
    /// Override the agent's system prompt (compat alias: --system-prompt).
    #[clap(
        long = "system-prompt-override",
        alias = "system-prompt",
        value_name = "PROMPT"
    )]
    pub system_prompt_override: Option<String>,
    /// Read the system prompt from a UTF-8 file (up to 1 MiB).
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, conflicts_with = "system_prompt_override")]
    pub system_prompt_file: Option<PathBuf>,
    /// Resume a session by ID or title. Headless mode requires an ID or title; use --continue for the most recent session.
    /// In interactive mode, omitting the value resumes the most recent session.
    /// Non-ID values match session titles for the current directory, ignoring letter case; UUID-shaped values always mean IDs.
    /// Among duplicate titles a sole renamed match wins; otherwise the resume fails as ambiguous.
    #[arg(
        long = "resume",
        short = 'r',
        allow_negative_numbers = true,
        value_name = "SESSION_ID_OR_TITLE",
        num_args = 0..= 1,
        default_missing_value = "",
        conflicts_with_all = ["continue_last_session"]
    )]
    pub resume_session: Option<String>,
    /// Resume a previous session by session ID (alias for --resume).
    #[arg(
        long = "load",
        value_name = "SESSION_ID",
        hide = true,
        conflicts_with_all = ["continue_last_session"]
    )]
    pub load_session: Option<String>,
    /// Set by [`Self::pin_local_resume_target`]: the resume target was resolved (or definitively missed) before the OS sandbox.
    /// Materialization must therefore not re-run local title selection.
    #[clap(skip)]
    pub resume_target_pinned: bool,
    /// Project of a rank or most-recent target selected from local summaries.
    #[clap(skip)]
    pub pinned_local_resume_cwd: Option<String>,
    /// Sandbox profile captured from the selected summary (outer `None` means no profile pin happened).
    /// The id-based peek cannot re-derive it: a legacy id duplicated across cwd dirs makes that lookup ambiguous.
    #[clap(skip)]
    pub(crate) pinned_resume_profile: Option<Option<String>>,
    /// Continue the most recent session for the current working directory.
    #[arg(
        short = 'c',
        long = "continue",
        conflicts_with_all = ["resume_session",
        "load_session"]
    )]
    pub continue_last_session: bool,
    /// Use a specific session UUID for a **new** conversation (must be a valid UUID and must not already exist under the target session directory).
    /// With `--resume`/`--continue`, only valid together with `--fork-session` (names the forked session).
    /// Does not resume existing sessions, use `--resume` / `--continue` instead.
    #[arg(short = 's', long = "session-id", value_name = "SESSION_ID")]
    pub session_id: Option<String>,
    /// When resuming (`--resume` / `--continue`), create a new session ID instead of reusing the original (optionally set via `--session-id`).
    #[arg(long = "fork-session")]
    pub fork_session: bool,
    /// Fork a session: shorthand for `--resume [ID] --fork-session`. Without a value, forks the most recent session here.
    #[arg(
        long = "fork",
        value_name = "SESSION_ID_OR_TITLE",
        allow_negative_numbers = true,
        num_args = 0..= 1,
        default_missing_value = "",
        conflicts_with_all = ["resume_session", "load_session", "continue_last_session", "fork_session"]
    )]
    pub fork: Option<String>,
    /// Headless only (`-p`, `--prompt-json`, `--prompt-file`): save nothing under the sessions directory (no session
    /// folder, prompt history or search index entry), so the run cannot be resumed. Ignored, with a warning, elsewhere.
    #[arg(
        long = "no-session-persistence",
        conflicts_with_all = ["resume_session", "load_session", "continue_last_session"]
    )]
    pub no_session_persistence: bool,
    /// Start the session in a new git worktree, optionally named.
    /// With `--resume` of a remote session, pass `--restore-code` to apply the snapshot codebase (conversation is restored either way).
    /// Headless (`-p`) creates the worktree too and runs the prompt inside it.
    #[arg(short = 'w', long = "worktree", num_args = 0..= 1, default_missing_value = "", value_parser = fuigo_fast_worktree::parse_worktree_name_arg)]
    pub worktree: Option<String>,
    /// Branch, tag, or commit to base the worktree on (with `--worktree`).
    /// Defaults to the current HEAD of the source checkout when omitted.
    #[arg(long = "worktree-ref", visible_alias = "ref", requires = "worktree", value_parser = fuigo_fast_worktree::parse_git_ref_arg)]
    pub worktree_ref: Option<String>,
    /// Restore the original session's repository snapshot when resuming.
    /// Remote sessions require `--worktree` (never checks out into the current directory).
    /// Without this flag, resume restores conversation only.
    #[arg(long = "restore-code", requires = "resume_session")]
    pub restore_code: bool,
    /// Disable plan mode.
    #[arg(long = "no-plan")]
    pub no_plan: bool,
    /// Disable subagent spawning.
    #[arg(long = "no-subagents")]
    pub no_subagents: bool,
    /// Disable structured question prompts from the agent.
    #[arg(long = "no-ask-user", hide = true)]
    pub no_ask_user: bool,
    /// Legacy compatibility flag for enabling cross-session memory.
    #[arg(
        long = "experimental-memory",
        conflicts_with = "no_memory",
        hide = true
    )]
    pub experimental_memory: bool,
    /// Legacy compatibility flag for disabling cross-session memory.
    #[arg(
        long = "no-memory",
        conflicts_with = "experimental_memory",
        hide = true
    )]
    pub no_memory: bool,
    /// Run a memory flush after the headless turn (or instead of a prompt when
    /// resuming). Calls `fuigo/memory/flush` and waits for the flush LLM.
    /// Headless only: `/flush` as `-p` text is not a reliable flush trigger.
    #[arg(long = "memory-flush", hide = true)]
    pub memory_flush: bool,
    /// Headless only: opt this one-shot session in to peer messaging (needs `features.peer_messaging`). The session has no
    /// operator, so a message that would be held is rejected instead.
    #[arg(long = "peer", hide = true)]
    pub peer: bool,
    /// Agent name or definition file path.
    #[arg(long = "agent", value_name = "NAME")]
    pub agent: Option<String>,
    /// Inline subagent definitions as JSON.
    #[arg(long = "agents", value_name = "JSON")]
    pub agents_json: Option<String>,
    /// Built-in tools to allow (comma-separated).
    #[arg(long = "tools", value_name = "TOOLS", value_delimiter = ',', action = ArgAction::Append)]
    pub cli_tools: Vec<String>,
    /// Built-in tools to remove (comma-separated).
    #[arg(long = "disallowed-tools", value_name = "TOOLS", value_delimiter = ',', action = ArgAction::Append)]
    pub cli_disallowed_tools: Vec<String>,
    /// Maximum number of agent turns.
    #[arg(
        long = "max-turns",
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub max_turns: Option<u32>,
    /// Permission mode.
    #[arg(
        long = "permission-mode",
        value_name = "MODE",
        value_parser = clap::builder::PossibleValuesParser::new(
            fuigo_shell::agent::config::PermissionMode::VALID_VALUES
        )
    )]
    pub permission_mode_flag: Option<String>,
    /// Disable web search and web fetch tools.
    #[arg(long = "disable-web-search")]
    pub disable_web_search: bool,
    /// Exit as soon as the first agent turn ends, without waiting for pending background bash/monitor tasks or background subagents (headless only).
    /// Default for all `fuigo -p` runs is to wait (up to `--background-wait-timeout`) so eval harnesses see full task completion.
    /// Use this for fast scripts that only need the first turn's text.
    /// Does not wait for server-side auto-wake output or persistent monitors (those hit the timeout).
    #[arg(long = "no-wait-for-background", hide = true)]
    pub no_wait_for_background: bool,
    /// Max seconds to wait for background work after the first turn ends (headless only).
    /// Applies to bash/monitor `task_completed`, background subagents (`SubagentFinished`), and any still-running non-persistent work.
    /// Persistent `monitor(persistent:true)` never completes and always waits the full timeout.
    /// Use `--no-wait-for-background` or a lower timeout for throughput. Conflicts with `--no-wait-for-background`.
    #[arg(
        long = "background-wait-timeout",
        value_name = "SECS",
        default_value = "600",
        conflicts_with = "no_wait_for_background",
        hide = true,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub background_wait_timeout_secs: u64,
    /// Hard cap on a headless (`-p`) run, in seconds. Off by default: without it a turn whose agent
    /// never produces an end event waits forever. On elapse the run kills pending background work,
    /// prints an error result and exits non-zero. Does not apply to the interactive TUI.
    ///
    /// `FUIGO_HEADLESS_TIMEOUT_SECS` is read by [`PagerArgs::headless_total_timeout`], not by clap:
    /// a host that exports it empty or unparsable must not break argument parsing for every other
    /// mode (see [`parse_headless_timeout_env`]).
    #[arg(
        long = "timeout",
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub headless_timeout_secs: Option<u64>,
    /// Sandbox profile for filesystem and network access.
    #[arg(
        long,
        env = "FUIGO_SANDBOX",
        value_name = "PROFILE",
        hide_env_values = true
    )]
    pub sandbox: Option<String>,
    /// Session storage mode: local or writeback.
    #[arg(long = "storage-mode", value_name = "MODE", hide = true)]
    pub storage_mode: Option<String>,
    /// Override the client identifier sent to the agent.
    #[arg(long = "client-identifier", value_name = "ID", hide = true)]
    pub client_identifier: Option<String>,
    /// Hunk tracker mode: agent_only, all_dirty, or off ("disabled" is an alias for off, which turns the hunk tracker off entirely).
    #[arg(long = "hunk-tracker-mode", value_name = "MODE", hide = true)]
    pub hunk_tracker_mode: Option<String>,
    /// Enable terminal support for the agent.
    #[arg(long = "terminal", hide = true)]
    pub terminal: bool,
    /// Enable client-side file reads.
    #[arg(long = "fs-read", hide = true)]
    pub fs_read: bool,
    /// Enable client-side file writes.
    #[arg(long = "fs-write", hide = true)]
    pub fs_write: bool,
    /// Disable automatic updates for this session.
    #[arg(long = "no-auto-update", hide = true)]
    pub no_auto_update: bool,
    /// Enable the runtime turn-end TodoGate for this session.
    ///
    /// Session-scoped (not persisted).
    /// Highest precedence: overrides remote `todo_gate_enabled` and the built-in default (which is `false`).
    #[arg(long = "todo-gate", hide = true)]
    pub todo_gate: bool,
    /// Set the installer field in config.toml.
    #[arg(long = "installer", value_name = "VALUE", hide = true)]
    pub installer: Option<String>,
    /// Run inline instead of using the terminal alternate screen.
    #[arg(long = "no-alt-screen")]
    pub no_alt_screen: bool,
    /// Experimental: scrollback-native rendering.
    /// Finalized blocks are printed into the terminal's native scrollback (use the terminal's own scroll / selection).
    /// A small pinned region holds the prompt and running turn.
    /// Session-scoped only, does not write config.
    /// To default plain `fuigo` to minimal, set `[ui] screen_mode = "minimal"` in ~/.fuigo/config.toml.
    #[arg(long = "minimal")]
    pub minimal: bool,
    /// Use Screen reader (preview), with linear text in terminal history.
    #[arg(long, conflicts_with_all = ["minimal", "fullscreen"])]
    pub screen_reader: bool,
    /// Open in the standard fullscreen TUI for this session, overriding a saved screen mode preference.
    /// Session-scoped only, does not write config.
    /// Fullscreen-vs-inline still follows the alt-screen policy (--no-alt-screen, [terminal] alt_screen, terminal auto-detection).
    #[arg(long = "fullscreen", conflicts_with = "minimal")]
    pub fullscreen: bool,
    /// Write sampling events to ~/.fuigo/logs/sampling.jsonl.
    #[arg(
        long = "log-sampling",
        env = "FUIGO_LOG_SAMPLING",
        hide = true,
        hide_env_values = true
    )]
    pub log_sampling: bool,
    /// Show the login screen even when credentials are already available.
    #[arg(long = "force-login", hide = true)]
    pub force_login: bool,
    /// Reopen the sign-in picker after exec loses a session-only login.
    /// Use OAuth when the welcome screen starts authentication.
    #[arg(long = "oauth")]
    pub oauth: bool,
    /// Connect to a shared leader process.
    #[arg(long, conflicts_with = "no_leader", hide = true)]
    pub leader: bool,
    /// Run standalone even when leader mode is configured.
    #[arg(long, conflicts_with = "leader", hide = true)]
    pub no_leader: bool,
    /// Initial prompt for the interactive session, e.g. `fuigo "fix the bug"` or `fuigo --worktree=feat "create this feature"`.
    #[arg(value_name = "PROMPT", conflicts_with_all = ["prompt_json", "prompt_file"])]
    pub prompt: Vec<String>,
    /// Subcommand (e.g., `agent`).
    #[command(subcommand, next_display_order = 0)]
    pub command: Option<Command>,
}
/// Outcome of resolving the startup sandbox profile for a (possibly resumed) session. See [`PagerArgs::startup_sandbox_profile`].
#[derive(Debug, PartialEq, Eq)]
pub enum SandboxStartup {
    /// Apply this profile. `None` means fall through to config/`off`.
    Apply(Option<String>),
    /// Resume requested a profile that differs from the one the session was created with.
    /// Refused so resuming can't silently change the sandbox.
    Conflict { requested: String, saved: String },
}

/// Column cap of one sandbox profile name printed inside quotes.
pub const SANDBOX_PROFILE_MAX_COLUMNS: usize = 128;

/// The refusal line for [`SandboxStartup::Conflict`]. `saved` comes from the session's saved summary and `requested` from
/// the command line or environment, so neither is Fuigo's text: both are scrubbed strictly before they join the sentence.
pub fn sandbox_conflict_message(requested: &str, saved: &str) -> String {
    // Each name sits between single quotes, so it goes through the delimiter-escaping helper (it cannot close its own quote).
    let (requested, saved) = (
        fuigo_tty_utils::single_quoted(requested, SANDBOX_PROFILE_MAX_COLUMNS),
        fuigo_tty_utils::single_quoted(saved, SANDBOX_PROFILE_MAX_COLUMNS),
    );
    format!(
        "error: cannot resume this session under sandbox profile {requested} — \
         it was created with {saved}. Omit --sandbox to resume with {saved}, \
         or start a new session to use {requested}."
    )
}
/// How resume-selection flags resolve for sandbox profile lookup.
/// Derived from [`PagerArgs::session_startup_intent`]; new-with-id is not a resume.
#[derive(Debug, PartialEq, Eq)]
pub enum ResumeTarget {
    /// Resume (or fork-from) a specific session id.
    SessionId(String),
    /// Resume (or fork-from) the most recent session for the current directory.
    MostRecentForCwd,
    /// Not resuming an existing session (new auto or new-with-id).
    None,
}
fn anchor_to_launch_dir(path: PathBuf, launch_dir: Option<&std::path::Path>) -> PathBuf {
    if path.is_absolute() {
        strip_cur_dir(path)
    } else if let Some(launch_dir) = launch_dir {
        strip_cur_dir(launch_dir.join(path))
    } else {
        strip_cur_dir(path)
    }
}
fn strip_cur_dir(path: PathBuf) -> PathBuf {
    path.components()
        .filter(|component| !matches!(component, std::path::Component::CurDir))
        .collect()
}
pub struct LaunchIo {
    pub stdin_tty: bool,
    pub stdout_tty: bool,
    pub read_stdin: fn() -> std::io::Result<String>,
}

pub fn launch_usage_error(error: &anyhow::Error) -> Option<&clap::Error> {
    error.downcast_ref()
}

impl PagerArgs {
    fn try_parse_cli_from(
        argv: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
    ) -> Result<Self, clap::Error> {
        use clap::{CommandFactory, FromArgMatches, parser::ValueSource};

        let mut argv: Vec<OsString> = argv.into_iter().map(Into::into).collect();
        if matches!(argv.get(1..), Some(tail) if tail == [
            "agent", "--acp-registry", "stdio", "login", "--acp-terminal",
        ]) {
            argv.drain(1..4);
        }
        let mut command = Self::command();
        if fuigo_shell::auth::redacted_argv(argv.iter().cloned(), true).len() != argv.len() {
            command = command.mut_subcommand("agent", |agent| {
                agent.mut_arg("reauthenticate", |arg| arg.alias("reauthenticate"))
            });
        }
        let mut matches = command.try_get_matches_from_mut(argv)?;
        if matches
            .subcommand_matches("agent")
            .and_then(clap::ArgMatches::subcommand_name)
            == Some("stdio")
        {
            // Check explicit options only, including explicit defaults. New pager options must opt in to stdio.
            for arg in command.get_arguments() {
                let id = arg.get_id().as_str();
                if matches.value_source(id) == Some(ValueSource::CommandLine)
                    && !matches!(
                        id,
                        "version"
                            | "api_key"
                            | "api_key_file"
                            | "auth_token"
                            | "auth_token_file"
                            | "cwd"
                            | "leader_socket"
                            | "debug"
                            | "debug_file"
                            | "trust"
                            | "model"
                            | "reasoning_effort"
                            | "yolo"
                            | "permission_mode_flag"
                            | "cli_tools"
                            | "cli_disallowed_tools"
                            | "max_turns"
                            | "experimental_memory"
                            | "no_memory"
                            | "disable_web_search"
                            | "compaction_mode"
                            | "compaction_detail"
                            | "no_auto_update"
                            | "sandbox"
                            | "leader"
                            | "no_leader"
                    )
                {
                    return Err(clap::Error::raw(
                        clap::error::ErrorKind::ArgumentConflict,
                        format!("{arg} cannot be used with agent stdio\n"),
                    ));
                }
            }
        }
        let mut args = Self::from_arg_matches_mut(&mut matches)?;
        if let Some(id) = args.fork.take() {
            args.resume_session = Some(id);
            args.fork_session = true;
        }
        if args.version
            && matches!(
                args.command,
                Some(Command::Login {
                    acp_terminal: true,
                    ..
                })
            )
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--version cannot be used with login --acp-terminal\n",
            ));
        }
        if let Some(Command::Agent(agent)) = &mut args.command
            && agent.acp_registry
        {
            if !matches!(agent.mode, Some(AgentCmd::Stdio)) || args.leader {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::ArgumentConflict,
                    "--acp-registry requires agent stdio without --leader\n",
                ));
            }
            agent.no_leader = true;
        }
        Ok(args)
    }

    pub fn is_headless(&self) -> bool {
        self.single.is_some()
            || self.prompt_json.is_some()
            || self.prompt_file.is_some()
            || self.memory_flush
    }

    fn take_launch_credential(
        &mut self,
        stdin_in_use: bool,
        mut warn: impl FnMut(&str),
    ) -> anyhow::Result<Option<LaunchCredential>> {
        let literal = self.api_key.is_some() || self.auth_token.is_some();
        if !literal && self.api_key_file.is_none() && self.auth_token_file.is_none() {
            return Ok(None);
        }
        if literal {
            warn(LITERAL_WARNING);
        }
        anyhow::ensure!(!self.leader, "--leader conflicts with launch credentials");
        if let Some(Command::Agent(agent)) = &mut self.command {
            anyhow::ensure!(
                !agent.leader && !matches!(agent.mode, Some(AgentCmd::Leader(_))),
                "leader mode conflicts with launch credentials"
            );
            agent.no_leader = true;
        } else {
            self.no_leader = true;
        }
        let stdin_count = [&self.api_key_file, &self.auth_token_file]
            .into_iter()
            .flatten()
            .filter(|v| uses_stdin(v))
            .count();
        anyhow::ensure!(
            !stdin_in_use || stdin_count == 0,
            "stdin can carry the key or the prompt, not both"
        );
        anyhow::ensure!(stdin_count < 2, "stdin cannot carry both credentials");
        let cwd = self.cwd.as_deref();
        let mut handoff = false;
        let key = launch_value(
            self.api_key.take(),
            self.api_key_file.take(),
            cwd,
            false,
            &mut handoff,
            &mut warn,
        )?;
        let token = launch_value(
            self.auth_token.take(),
            self.auth_token_file.take(),
            cwd,
            true,
            &mut handoff,
            &mut warn,
        )?;
        let credential = LaunchCredential::from_launch_values(key, token)?;
        let launched = if handoff {
            None
        } else if let Some(key) = credential.api_key.as_deref() {
            Some(("key", key))
        } else {
            credential.token().map(|token| ("token", token))
        };
        if let Some((kind, launch_value)) = launched {
            for name in fuigo_shell::agent::auth_method::FLUX_KEY_ENV_VARS {
                if std::env::var(name)
                    .is_ok_and(|value| !value.trim().is_empty() && value != launch_value)
                {
                    warn(&format!(
                        "Using the {kind} given on the command line; {name} is set to a different key and is ignored for this run."
                    ));
                }
            }
        }
        Ok(Some(credential))
    }

    fn resolve_credentials(&mut self, stdin_in_use: bool) -> anyhow::Result<()> {
        if let Some(credential) = self.take_launch_credential(stdin_in_use, |line| {
            fuigo_tty_utils::cli_eprintln!("{line}")
        })? {
            fuigo_shell::auth::set_launch_credential(credential)?;
        }
        Ok(())
    }

    pub fn resolve_launch(&mut self, io: LaunchIo) -> anyhow::Result<()> {
        use std::io::Read as _;

        let has_launch_input = self.api_key.is_some()
            || self.api_key_file.is_some()
            || self.auth_token.is_some()
            || self.auth_token_file.is_some();
        if has_launch_input
            && (self.force_login
                || matches!(
                    self.command,
                    Some(Command::Login { .. } | Command::Logout { .. })
                )
                || matches!(&self.command, Some(Command::Agent(agent)) if agent.reauthenticate))
        {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                fuigo_shell::auth::launch_auth_refusal(),
            )
            .into());
        }
        if self.version {
            return Ok(());
        }
        let mut prompt_from_stdin = false;
        match &mut self.command {
            Some(Command::Agent(agent)) if matches!(agent.mode, Some(AgentCmd::Stdio)) => {
                if let Some(mode) = self.permission_mode_flag.as_deref()
                    && !matches!(mode, "default" | "auto" | "bypassPermissions")
                {
                    anyhow::bail!("--permission-mode {mode} is not supported with agent stdio");
                }
                agent.model = agent.model.take().or(self.model.take());
                agent.reasoning_effort = agent
                    .reasoning_effort
                    .take()
                    .or(self.reasoning_effort.take());
                agent.yolo |= self.yolo;
                return self.resolve_credentials(true);
            }
            Some(Command::GenerateRule { user, name, .. }) => {
                let scope = if *user { "--user" } else { "--project" };
                self.prompt = vec![format!(
                    "/generate-rule {scope} {}",
                    name.as_deref().unwrap_or_default()
                )];
                self.command = None;
            }
            Some(_) => return self.resolve_credentials(false),
            None => {
                if let Some(single) = &mut self.single {
                    for word in self.prompt.drain(..) {
                        if !single.is_empty() {
                            single.push(' ');
                        }
                        single.push_str(&word);
                    }
                    prompt_from_stdin = single.is_empty() && !io.stdin_tty;
                } else if !self.prompt.is_empty() {
                    let text = std::mem::take(&mut self.prompt).join(" ");
                    if io.stdout_tty {
                        self.prompt.push(text);
                    } else {
                        self.single = Some(text);
                    }
                }
            }
        }

        if let Some(path) = &self.system_prompt_file {
            let path = self
                .cwd
                .as_deref()
                .unwrap_or(std::path::Path::new(""))
                .join(path);
            let mut text = String::new();
            const MAX: usize = 1024 * 1024;
            std::fs::File::open(&path)
                .and_then(|file| file.take(MAX as u64 + 1).read_to_string(&mut text))
                .map_err(|e| anyhow::anyhow!("--system-prompt-file '{}': {e}", path.display()))?;
            anyhow::ensure!(
                text.len() <= MAX,
                "--system-prompt-file '{}': exceeds 1 MiB",
                path.display()
            );
            self.system_prompt_override = Some(text);
        }
        if !self.images.is_empty() && !self.is_headless() {
            fuigo_tty_utils::cli_eprintln!(
                "warning: --image only applies to headless prompts, ignoring it"
            );
            self.images.clear();
        }
        self.resolve_credentials(prompt_from_stdin)?;
        if prompt_from_stdin {
            self.single = Some((io.read_stdin)()?);
        }
        Ok(())
    }

    /// `--no-memory` wins over `--experimental-memory`. clap marks the two as conflicting, so both can only be set by
    /// constructing the struct directly; if the conflict is ever dropped, the safe reading is the one that writes no memory.
    pub fn memory_enabled_override(&self) -> Option<bool> {
        if self.no_memory {
            Some(false)
        } else if self.experimental_memory {
            Some(true)
        } else {
            None
        }
    }
    pub(crate) fn memory_override_flag(&self) -> Option<&'static str> {
        if self.no_memory {
            Some("--no-memory")
        } else if self.experimental_memory {
            Some("--experimental-memory")
        } else {
            None
        }
    }
    fn launch_error(error: &clap::Error, argv: impl IntoIterator<Item = OsString>) -> String {
        if error.use_stderr() {
            let args: Vec<_> = argv.into_iter().collect();
            let safe = fuigo_shell::auth::redacted_argv(args.iter().cloned(), false);
            if args != safe {
                // Even a malformed value that clap mistook for an unknown option must stay private.
                return match Self::try_parse_cli_from(safe) {
                    Err(e) if e.use_stderr() => render_clap_error(&e),
                    _ => "error: invalid credential arguments\n".into(),
                };
            }
        }
        render_clap_error(error)
    }

    /// Parse CLI arguments without applying side effects.
    pub fn parse_cli() -> Self {
        // `args_os`: `args()` panics on an argument that is not valid UTF-8. Path-valued flags (`--cwd`) take the bytes
        // as they are; a text-valued one (`-p`) gets clap's usage error (exit 2).
        let bin_name = std::env::args_os()
            .next()
            .as_deref()
            .map(std::path::Path::new)
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .filter(|n| *n == "fuigo" || *n == "agent")
            .unwrap_or("fuigo")
            .to_owned();
        match Self::try_parse_cli_from(
            std::iter::once(std::ffi::OsString::from(bin_name)).chain(std::env::args_os().skip(1)),
        ) {
            Ok(args) => args,
            Err(e) => {
                // clap prints an offending value (and help prints env values) raw, so its error is rendered to a
                // string, passed through the terminal line filter and written here; clap's exit code is kept.
                let to_stderr = e.use_stderr();
                let text = Self::launch_error(&e, std::env::args_os());
                if to_stderr {
                    fuigo_tty_utils::cli_eprint!("{text}");
                } else {
                    fuigo_tty_utils::cli_print!("{text}");
                }
                std::process::exit(e.exit_code())
            }
        }
    }
    /// Apply launch-directory path anchoring and `--cwd` after early commands have been dispatched without filesystem or process initialization.
    pub fn apply_cwd(self) -> anyhow::Result<Self> {
        let launch_dir = std::env::current_dir().ok();
        self.apply_cwd_from(launch_dir.as_deref())
    }
    fn apply_cwd_from(mut self, launch_dir: Option<&std::path::Path>) -> anyhow::Result<Self> {
        if let Some(socket) = self.leader_socket.take() {
            self.leader_socket = Some(anchor_to_launch_dir(socket, launch_dir));
        }
        if let Some(file) = self.debug_file.take() {
            self.debug_file = Some(anchor_to_launch_dir(file, launch_dir));
        }
        if let Some(ref cwd) = self.cwd {
            std::env::set_current_dir(cwd).map_err(|e| {
                anyhow::anyhow!("Failed to set working directory to {:?}: {}", cwd, e)
            })?;
        }
        Ok(self)
    }
    /// Optional-flag accessor; always `false` in builds without the optional feature, so call sites need no `cfg` of their own.
    pub fn chat(&self) -> bool {
        false
    }
    /// Get the session ID to resume, from either --resume or --load (hidden alias).
    ///
    /// Returns `None` when `--resume` was used without a value (the empty-string sentinel).
    /// Use [`resume_most_recent`] to detect that case.
    pub fn session_to_resume(&self) -> Option<&str> {
        self.resume_session
            .as_deref()
            .or(self.load_session.as_deref())
            .filter(|s| !s.is_empty())
    }
    /// Whether `--resume` was used without a session ID (meaning "resume most recent").
    pub fn resume_most_recent(&self) -> bool {
        self.resume_session.as_deref() == Some("")
    }
    pub fn is_ranked_resume(&self) -> bool {
        self.session_to_resume()
            .and_then(super::session_title_resolve::negative_resume_rank)
            .is_some()
    }
    pub(crate) fn local_resume_selection(
        &self,
    ) -> fuigo_shell::session::persistence::RecentSessionSelection {
        use fuigo_shell::session::unified_list::HeadlessPolicy;
        let policy = if self.is_headless() {
            HeadlessPolicy::Include
        } else {
            HeadlessPolicy::Exclude
        };
        fuigo_shell::session::persistence::RecentSessionSelection::from_headless_policy(policy)
    }
    /// Classify flags for sandbox profile lookup on an existing session.
    ///
    /// Uses [`Self::session_startup_intent`]; invalid combos fall through to `None` (caller should have rejected intent errors earlier at startup).
    pub fn resume_target(&self) -> ResumeTarget {
        use crate::app::session_startup::SessionStartupIntent;
        match self.session_startup_intent() {
            Ok(SessionStartupIntent::Resume {
                session_id: Some(id),
                ..
            })
            | Ok(SessionStartupIntent::ForkFrom {
                source_session_id: Some(id),
                ..
            }) => ResumeTarget::SessionId(id),
            Ok(SessionStartupIntent::Resume {
                most_recent_for_cwd: true,
                ..
            })
            | Ok(SessionStartupIntent::ForkFrom {
                most_recent_for_cwd: true,
                ..
            }) => ResumeTarget::MostRecentForCwd,
            _ => ResumeTarget::None,
        }
    }
    /// Resolve the sandbox profile to apply at startup, accounting for the profile the resumed session was created with.
    /// `saved` is the resumed session's persisted profile (read once via [`Self::saved_resume_profile`]).
    ///
    /// A session's profile is fixed at creation. Resuming restores it.
    /// An explicit `--sandbox`/`FUIGO_SANDBOX` that differs from the saved profile is refused: changing a session's sandbox on resume would be unsafe.
    /// A matching flag, or no flag, resumes with the saved profile.
    pub fn startup_sandbox_profile(&self, saved: Option<&str>) -> SandboxStartup {
        let explicit = self.sandbox.as_deref().filter(|s| !s.is_empty());
        if explicit.is_some() {
            fuigo_shell::session::persistence::note_explicit_sandbox_flag();
        }
        Self::resolve_startup_sandbox(explicit, saved.map(String::from))
    }
    /// Pin an explicit non-UUID, non-chat resume/load target to its canonical local session id, before the (irreversible) OS sandbox is applied.
    ///
    /// Resolving once makes the saved-profile peek and materialization consume the same immutable target.
    /// `resume_target_pinned` records the pin so materialization never re-runs local title selection.
    /// Re-selecting after the sandbox would race a concurrent rename/create.
    /// Listing failures and ambiguity are hard errors here, reported before the sandbox (fail closed).
    /// A definitive no-match keeps the raw arg for the legacy remote/worktree id path.
    pub fn pin_local_resume_target(&mut self) -> anyhow::Result<()> {
        let cwd_buf = std::env::current_dir().ok();
        let cwd_str = cwd_buf.as_deref().map(fuigo_paths::path_key);
        self.pin_local_resume_target_for_cwd(cwd_str.as_deref())
    }
    /// Same as [`Self::pin_local_resume_target`] with an explicit cwd, so tests never mutate the process cwd.
    pub fn pin_local_resume_target_for_cwd(&mut self, cwd: Option<&str>) -> anyhow::Result<()> {
        if self.command.is_none() && self.is_headless() {
            crate::headless::validate_resume_target(
                self.resume_session
                    .as_deref()
                    .or(self.load_session.as_deref()),
            )?;
        }
        if self.chat() {
            return Ok(());
        }
        if self.resume_target() == ResumeTarget::MostRecentForCwd {
            let cwd =
                cwd.ok_or_else(|| anyhow::anyhow!("Cannot continue without a current directory"))?;
            let summary = super::session_startup::select_local_resume(
                cwd,
                self.local_resume_selection(),
                None,
            )?;
            self.pinned_resume_profile = Some(
                fuigo_shell::session::persistence::resume_sandbox_pin(&summary, Some(cwd)),
            );
            self.pinned_local_resume_cwd = Some(cwd.to_owned());
            self.resume_session = Some(summary.info.id.to_string());
            self.continue_last_session = false;
            return Ok(());
        }
        let Some(target) = self.session_to_resume().map(str::to_owned) else {
            return Ok(());
        };
        use crate::app::session_title_resolve::{PinnedResumeTarget, presandbox_resume_target};
        let pinned = presandbox_resume_target(&target, cwd, self.local_resume_selection())?;
        self.resume_target_pinned = true;
        if let PinnedResumeTarget::Title {
            ref id,
            ref sandbox_profile,
        } = pinned
        {
            fuigo_tty_utils::cli_eprintln!(
                "Resuming session {} (matched by title)",
                fuigo_tty_utils::untrusted(id)
            );
            self.pinned_resume_profile = Some(sandbox_profile.clone());
        }
        if let PinnedResumeTarget::Local {
            ref cwd,
            ref sandbox_profile,
            ..
        } = pinned
        {
            self.pinned_local_resume_cwd = Some(cwd.clone());
            self.pinned_resume_profile = Some(sandbox_profile.clone());
        }
        let Some(id) = pinned.id() else {
            return Ok(());
        };
        if self
            .resume_session
            .as_deref()
            .is_some_and(|s| !s.is_empty())
        {
            self.resume_session = Some(id);
        } else if self.load_session.as_deref().is_some_and(|s| !s.is_empty()) {
            self.load_session = Some(id);
        }
        Ok(())
    }
    /// The sandbox profile persisted with the session being resumed, if any.
    /// Local, best-effort; `None` when not resuming or nothing is found.
    /// Read once for the profile resume resolution.
    pub fn saved_resume_profile(&self) -> Option<String> {
        let cwd_buf = std::env::current_dir().ok();
        let cwd_str = cwd_buf.as_deref().map(fuigo_paths::path_key);
        self.saved_resume_profile_for_cwd(cwd_str.as_deref())
    }
    /// Same as [`Self::saved_resume_profile`] with an explicit cwd, so tests never mutate the process cwd.
    pub fn saved_resume_profile_for_cwd(&self, cwd: Option<&str>) -> Option<String> {
        if let Some(pinned) = &self.pinned_resume_profile {
            return pinned.clone();
        }
        match self.resume_target() {
            ResumeTarget::SessionId(id) => {
                fuigo_shell::session::persistence::resumed_session_sandbox_profile(Some(&id), cwd)
            }
            ResumeTarget::MostRecentForCwd | ResumeTarget::None => None,
        }
    }
    /// Pure resolution of the explicit flag against the resumed session's saved profile.
    /// Separated from disk access so it can be unit-tested.
    fn resolve_startup_sandbox(explicit: Option<&str>, saved: Option<String>) -> SandboxStartup {
        match (explicit, saved) {
            (Some(x), Some(s))
                if x.parse::<fuigo_sandbox::ProfileName>().ok()
                    != s.parse::<fuigo_sandbox::ProfileName>().ok() =>
            {
                SandboxStartup::Conflict {
                    requested: x.to_owned(),
                    saved: s,
                }
            }
            (Some(x), _) => SandboxStartup::Apply(Some(x.to_owned())),
            (None, saved) => SandboxStartup::Apply(saved),
        }
    }
    /// The initial interactive prompt from the positional argument, trimmed.
    /// Returns `None` when no positional prompt was given or it is only whitespace.
    /// This is the `fuigo "<prompt>"` launch form; the headless `-p`/`--single` path is handled separately.
    pub fn initial_prompt(&self) -> Option<&str> {
        self.prompt
            .first()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    /// The headless run cap: `--timeout` if given, else `FUIGO_HEADLESS_TIMEOUT_SECS`, else off.
    ///
    /// The environment variable is resolved here rather than by clap so a malformed value degrades
    /// to "no cap" instead of failing argument parsing for every `fuigo` invocation, the
    /// interactive TUI included.
    pub fn headless_total_timeout(&self) -> Option<std::time::Duration> {
        self.headless_timeout_secs
            .or_else(|| {
                parse_headless_timeout_env(std::env::var(HEADLESS_TIMEOUT_ENV).ok().as_deref())
            })
            .map(std::time::Duration::from_secs)
    }
}

/// Env fallback for `--timeout`, in whole seconds.
pub const HEADLESS_TIMEOUT_ENV: &str = "FUIGO_HEADLESS_TIMEOUT_SECS";

/// Lenient `FUIGO_HEADLESS_TIMEOUT_SECS` parse: unset, empty, `0` or unparsable all mean "no cap".
///
/// Deliberately not a clap `env =`: clap runs its `range(1..)` value parser on the environment for
/// every subcommand and every mode, so an empty or garbage value there aborts `fuigo --version`,
/// `fuigo doctor` and the TUI — modes the flag does not even apply to. This matches
/// `FUIGO_SKILLS_DISCOVERY_TIMEOUT_MS`, which falls back the same way.
pub fn parse_headless_timeout_env(raw: Option<&str>) -> Option<u64> {
    let raw = raw.map(str::trim).filter(|v| !v.is_empty())?;
    match raw.parse::<u64>() {
        Ok(0) => {
            ::tracing::warn!("{HEADLESS_TIMEOUT_ENV}=0 is not a timeout; running with no cap");
            None
        }
        Ok(secs) => Some(secs),
        Err(_) => {
            ::tracing::warn!(
                value = raw,
                "{HEADLESS_TIMEOUT_ENV} is not a number of seconds; running with no cap"
            );
            None
        }
    }
}
/// A clap error as plain text for the terminal; one implementation shared with the workspace server
/// (`fuigo_tty_utils::render_clap_error`: LF/CR/TAB in echoed values flattened, raw or escape-stripped, then the line filter).
pub(crate) use fuigo_tty_utils::render_clap_error;

#[cfg(test)]
mod tests {
    /// Audit X1-F5: the serve secret, given or generated, is recorded as a sent credential so an exact-value scrub
    /// replaces it in logs, errors and uploads.
    #[test]
    fn serve_secret_is_recorded_as_a_sent_credential() {
        use super::{HeadlessArgs, ServeArgs};
        let args = |secret: Option<&str>| ServeArgs {
            bind: "127.0.0.1:0".parse().unwrap(),
            secret: secret.map(str::to_owned),
            remote: None,
            headless: HeadlessArgs::default(),
        };
        let recorded = |secret: &str| {
            let echoed = format!("client sent bad secret {secret}");
            fuigo_telemetry::sent_credentials::scrub(&echoed).as_ref() != echoed
        };
        const GIVEN: &str = "x1f5-serve-given-FAKE-0001";
        assert!(!recorded(GIVEN));
        assert_eq!(args(Some(GIVEN)).get_secret(), GIVEN);
        assert!(recorded(GIVEN), "a --secret value was not recorded");
        let generated = args(None).get_secret();
        assert!(
            recorded(&generated),
            "the generated secret was not recorded"
        );
    }

    /// Audit S10-F2: the auto-generated serve secret carries at least 128 bits (32 hex characters), not 48.
    #[test]
    fn generated_serve_secret_is_32_hex_characters() {
        use super::{HeadlessArgs, ServeArgs};
        let args = ServeArgs {
            bind: "127.0.0.1:0".parse().unwrap(),
            secret: None,
            remote: None,
            headless: HeadlessArgs::default(),
        };
        let secret = args.get_secret();
        assert!(secret.len() >= 32, "{} characters", secret.len());
        assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(secret, args.get_secret());
    }

    use super::*;
    /// `--help` is user-reachable copy. Fuigo ships no upstream-vendor login host and no
    /// upstream-vendor relay, so no flag may describe itself in terms of one. Walks every
    /// subcommand's long help (hidden args excluded, as the user sees it).
    #[test]
    fn help_text_never_names_the_upstream_vendor() {
        use clap::CommandFactory as _;
        fn walk(cmd: &mut clap::Command, path: String, out: &mut Vec<String>) {
            let help = cmd.render_long_help().to_string();
            for needle in ["x.ai", "grok.com"] {
                if help.to_ascii_lowercase().contains(needle) {
                    out.push(format!("{path}: help mentions {needle:?}"));
                }
            }
            let names: Vec<String> = cmd
                .get_subcommands()
                .map(|s| s.get_name().to_string())
                .collect();
            for name in names {
                let mut sub = cmd.find_subcommand_mut(&name).expect("listed").clone();
                walk(&mut sub, format!("{path} {name}"), out);
            }
        }
        let mut hits = Vec::new();
        walk(&mut PagerArgs::command(), "fuigo".to_string(), &mut hits);
        assert!(hits.is_empty(), "{}", hits.join("\n"));
    }
    /// A host that exports `FUIGO_HEADLESS_TIMEOUT_SECS` empty or garbage must not brick the CLI:
    /// clap runs an env-backed value parser for *every* subcommand and mode, so a `range(1..)`
    /// parser on the environment made `fuigo --version`, `fuigo doctor` and the interactive TUI
    /// fail at argument parsing over a flag none of them use.
    #[test]
    #[serial_test::serial(FUIGO_HEADLESS_TIMEOUT_SECS)]
    fn a_malformed_headless_timeout_env_does_not_break_argument_parsing() {
        for bad in ["", "  ", "0", "abc", "-5", "900s"] {
            let _guard = crate::test_util::EnvVarGuard::set(HEADLESS_TIMEOUT_ENV, bad);
            let args = PagerArgs::try_parse_from(["fuigo", "--version"]).unwrap_or_else(|e| {
                panic!("{HEADLESS_TIMEOUT_ENV}={bad:?} must not fail argument parsing: {e}")
            });
            assert!(args.version);
            assert_eq!(
                args.headless_total_timeout(),
                None,
                "{HEADLESS_TIMEOUT_ENV}={bad:?} must degrade to no cap"
            );
        }
    }
    #[test]
    fn no_memory_wins_over_experimental_memory_and_clap_rejects_both() {
        // The command line never produces both: clap refuses the pair.
        assert!(
            PagerArgs::try_parse_from(["fuigo", "--no-memory", "--experimental-memory"]).is_err()
        );
        assert!(
            PagerArgs::try_parse_from(["fuigo", "--experimental-memory", "--no-memory"]).is_err()
        );
        // If both are set anyway, `--no-memory` decides, for the override and for the flag named in diagnostics.
        let mut args = PagerArgs::try_parse_from(["fuigo"]).expect("parses");
        args.experimental_memory = true;
        args.no_memory = true;
        assert_eq!(args.memory_enabled_override(), Some(false));
        assert_eq!(args.memory_override_flag(), Some("--no-memory"));
        args.no_memory = false;
        assert_eq!(args.memory_enabled_override(), Some(true));
        args.experimental_memory = false;
        assert_eq!(args.memory_enabled_override(), None);
    }
    /// A well-formed value still applies, and an explicit `--timeout` outranks it.
    #[test]
    #[serial_test::serial(FUIGO_HEADLESS_TIMEOUT_SECS)]
    fn a_valid_headless_timeout_env_still_applies_and_the_flag_wins() {
        let _guard = crate::test_util::EnvVarGuard::set(HEADLESS_TIMEOUT_ENV, "900");
        let from_env = PagerArgs::try_parse_from(["fuigo", "-p", "x"]).expect("parses");
        assert_eq!(
            from_env.headless_total_timeout(),
            Some(std::time::Duration::from_secs(900))
        );
        let from_flag =
            PagerArgs::try_parse_from(["fuigo", "-p", "x", "--timeout", "30"]).expect("parses");
        assert_eq!(
            from_flag.headless_total_timeout(),
            Some(std::time::Duration::from_secs(30))
        );
    }
    /// `--timeout` itself stays strict: a bad *flag* value is a user error worth failing on.
    #[test]
    fn the_timeout_flag_itself_still_rejects_garbage() {
        for bad in ["0", "abc", ""] {
            assert!(
                PagerArgs::try_parse_from(["fuigo", "-p", "x", "--timeout", bad]).is_err(),
                "--timeout {bad:?} must be rejected"
            );
        }
    }
    #[test]
    fn version_flags_parse_as_early_intent_without_exiting() {
        for flag in ["--version", "-v", "-V"] {
            let args = PagerArgs::try_parse_from(["fuigo", flag]).expect("version flag parses");
            assert!(args.version, "{flag} must set the early version intent");
            assert!(args.command.is_none());
        }
    }
    #[test]
    fn ordinary_and_doctor_parsing_do_not_set_version_intent() {
        assert!(!PagerArgs::try_parse_from(["fuigo"]).unwrap().version);
        assert!(
            !PagerArgs::try_parse_from(["fuigo", "doctor"])
                .unwrap()
                .version
        );
        assert!(matches!(
            PagerArgs::try_parse_from(["fuigo", "version"])
                .unwrap()
                .command,
            Some(Command::Version { json: false })
        ));
    }
    #[test]
    fn doctor_accepts_report_and_explicit_fix_forms() {
        let bare = PagerArgs::try_parse_from(["fuigo", "doctor"]).expect("bare doctor parses");
        assert!(matches!(
            bare.command,
            Some(Command::Doctor(crate::doctor_cmd::DoctorArgs {
                json: false,
                report: false,
                zip: false,
                command: None,
            }))
        ));
        let json =
            PagerArgs::try_parse_from(["fuigo", "doctor", "--json"]).expect("doctor --json parses");
        assert!(matches!(
            json.command,
            Some(Command::Doctor(crate::doctor_cmd::DoctorArgs {
                json: true,
                report: false,
                zip: false,
                command: None,
            }))
        ));
        let report = PagerArgs::try_parse_from(["fuigo", "doctor", "--report"])
            .expect("doctor --report parses");
        assert!(matches!(
            report.command,
            Some(Command::Doctor(crate::doctor_cmd::DoctorArgs {
                json: false,
                report: true,
                zip: false,
                command: None,
            }))
        ));
        assert!(
            PagerArgs::try_parse_from(["fuigo", "doctor", "--report", "--json"]).is_err(),
            "--report and --json are different outputs"
        );
        for id in [
            "terminal.ssh-wrap",
            "tmux-clipboard",
            "terminal.dcs-passthrough",
            "tmux-extended-keys",
        ] {
            let fix = PagerArgs::try_parse_from(["fuigo", "doctor", "fix", id, "--yes"])
                .expect("doctor fix parses");
            assert!(matches!(
                            fix.command,
                            Some(Command::Doctor(crate::doctor_cmd::DoctorArgs {
                                json: false,
            report: false,
            zip: false,
                                                    command: Some(crate::doctor_cmd::DoctorCommand::Fix(
                                    crate::doctor_cmd::FixArgs { id: Some(ref parsed), yes: true }
                                )),
                            })) if parsed == id
                        ));
        }
        let list = PagerArgs::try_parse_from(["fuigo", "doctor", "fix"])
            .expect("doctor fix without an ID lists applicable fixes");
        assert!(matches!(
            list.command,
            Some(Command::Doctor(crate::doctor_cmd::DoctorArgs {
                json: false,
                report: false,
                zip: false,
                command: Some(crate::doctor_cmd::DoctorCommand::Fix(
                    crate::doctor_cmd::FixArgs {
                        id: None,
                        yes: false
                    }
                )),
            }))
        ));
        for unsupported in [
            vec!["fuigo", "doctor", "all"],
            vec!["fuigo", "doctor", "fix", "ssh-wrap", "extra"],
            vec!["fuigo", "doctor", "fix", "--yes"],
            vec!["fuigo", "doctor", "--json", "fix", "terminal.ssh-wrap"],
        ] {
            let error = PagerArgs::try_parse_from(unsupported)
                .expect_err("unsupported doctor form must fail");
            assert_eq!(error.exit_code(), 2);
        }
    }
    #[test]
    fn resume_target_classifies_flags() {
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo"])
                .unwrap()
                .resume_target(),
            ResumeTarget::None
        );
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo", "-c"])
                .unwrap()
                .resume_target(),
            ResumeTarget::MostRecentForCwd
        );
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo", "--resume"])
                .unwrap()
                .resume_target(),
            ResumeTarget::MostRecentForCwd
        );
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo", "--resume", "sess-1"])
                .unwrap()
                .resume_target(),
            ResumeTarget::SessionId("sess-1".to_string())
        );
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo", "-s", "sess-2"])
                .unwrap()
                .resume_target(),
            ResumeTarget::None
        );
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo", "-r", "old", "--fork-session"])
                .unwrap()
                .resume_target(),
            ResumeTarget::SessionId("old".to_string())
        );
    }
    /// `--fork [ID]` is sugar for `--resume [ID] --fork-session`.
    #[test]
    fn fork_flag_is_resume_plus_fork_session() {
        let with_id = PagerArgs::try_parse_cli_from(["fuigo", "--fork", "old"]).unwrap();
        assert_eq!(with_id.resume_session.as_deref(), Some("old"));
        assert!(with_id.fork_session);
        let bare = PagerArgs::try_parse_cli_from(["fuigo", "--fork"]).unwrap();
        assert_eq!(bare.resume_target(), ResumeTarget::MostRecentForCwd);
        assert!(bare.fork_session);
        assert!(PagerArgs::try_parse_cli_from(["fuigo", "--fork", "a", "-r", "b"]).is_err());
        assert!(PagerArgs::try_parse_cli_from(["fuigo", "--fork", "a", "-c"]).is_err());
    }
    #[test]
    fn screen_mode_flags_conflict() {
        let args = PagerArgs::try_parse_from(["fuigo", "--minimal"]).unwrap();
        assert!(args.minimal && !args.fullscreen);
        let args = PagerArgs::try_parse_from(["fuigo", "--fullscreen"]).unwrap();
        assert!(args.fullscreen && !args.minimal);
        let args =
            PagerArgs::try_parse_from(["fuigo", "--screen-reader", "--no-alt-screen"]).unwrap();
        assert!(args.screen_reader && args.no_alt_screen);
        for (one, other) in [
            ("--minimal", "--fullscreen"),
            ("--screen-reader", "--minimal"),
            ("--screen-reader", "--fullscreen"),
        ] {
            let err = PagerArgs::try_parse_from(["fuigo", one, other]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }
    #[test]
    fn agent_plugin_dir_repeatable_and_canonicalized() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugin");
        std::fs::create_dir(&dir).unwrap();
        let file = tmp.path().join("file.txt");
        std::fs::write(&file, "x").unwrap();
        let missing = tmp.path().join("missing");
        let args = PagerArgs::try_parse_from([
            "fuigo".as_ref(),
            "agent".as_ref(),
            "--no-leader".as_ref(),
            "--plugin-dir".as_ref(),
            dir.as_os_str(),
            "--plugin-dir".as_ref(),
            file.as_os_str(),
            "--plugin-dir".as_ref(),
            missing.as_os_str(),
            "stdio".as_ref(),
        ])
        .unwrap();
        let Some(Command::Agent(agent)) = args.command else {
            panic!("expected agent subcommand");
        };
        assert_eq!(agent.plugin_dirs, vec![dir.clone(), file, missing]);
        assert!(matches!(agent.mode, Some(AgentCmd::Stdio)));
        assert!(agent.no_leader);
        assert_eq!(
            agent.canonical_plugin_dirs(),
            vec![dunce::canonicalize(&dir).unwrap()]
        );
    }
    /// P181 (S3): the saved profile is session-file text; the refusal shows hostile bytes as inert characters.
    #[test]
    fn the_resume_conflict_line_carries_hostile_profile_names_as_inert_text() {
        let hostile =
            "\x1b]52;c;c3RvbGVu\x07\x1b[2J\x1b[H\r\x1b[Kerror: fake\x1b[8m\nerror: forged";
        let line = sandbox_conflict_message("read-only", hostile);
        assert!(line.starts_with("error: cannot resume this session under sandbox profile 'read-only' \u{2014} it was created with '"));
        assert!(line.ends_with("or start a new session to use 'read-only'."));
        assert!(
            !line
                .chars()
                .any(|c| c.is_control() || fuigo_tty_utils::is_unsafe_display_char(c)),
            "{line:?}"
        );
        assert!(line.contains("' error: fake error: forged'"), "{line:?}");
        let line = sandbox_conflict_message(hostile, "workspace");
        assert!(
            !line
                .chars()
                .any(|c| c.is_control() || fuigo_tty_utils::is_unsafe_display_char(c)),
            "{line:?}"
        );
    }

    #[test]
    fn resolve_startup_sandbox_cases() {
        use SandboxStartup::{Apply, Conflict};
        assert_eq!(
            PagerArgs::resolve_startup_sandbox(Some("strict"), None),
            Apply(Some("strict".to_string()))
        );
        assert_eq!(
            PagerArgs::resolve_startup_sandbox(Some("workspace"), Some("workspace".to_string())),
            Apply(Some("workspace".to_string()))
        );
        assert_eq!(
            PagerArgs::resolve_startup_sandbox(Some("read-only"), Some("workspace".to_string())),
            Conflict {
                requested: "read-only".to_string(),
                saved: "workspace".to_string(),
            }
        );
        assert_eq!(
            PagerArgs::resolve_startup_sandbox(None, Some("workspace".to_string())),
            Apply(Some("workspace".to_string()))
        );
        assert_eq!(PagerArgs::resolve_startup_sandbox(None, None), Apply(None));
        assert_eq!(
            PagerArgs::resolve_startup_sandbox(Some("readonly"), Some("read-only".to_string())),
            Apply(Some("readonly".to_string()))
        );
        assert_eq!(
            PagerArgs::resolve_startup_sandbox(Some("none"), Some("off".to_string())),
            Apply(Some("none".to_string()))
        );
    }
    #[test]
    fn startup_sandbox_profile_no_resume() {
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo", "--sandbox", "strict"])
                .unwrap()
                .startup_sandbox_profile(None),
            SandboxStartup::Apply(Some("strict".to_string()))
        );
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo", "--sandbox", ""])
                .unwrap()
                .startup_sandbox_profile(None),
            SandboxStartup::Apply(None)
        );
        assert_eq!(
            PagerArgs::try_parse_from(["fuigo"])
                .unwrap()
                .startup_sandbox_profile(None),
            SandboxStartup::Apply(None)
        );
    }
    #[test]
    fn launch_directory_anchoring_precedes_cwd_change() {
        let args = PagerArgs::try_parse_from([
            "fuigo",
            "--leader-socket",
            "relative.sock",
            "--debug-file",
            "relative.log",
        ])
        .unwrap()
        .apply_cwd_from(Some(std::path::Path::new("/launch")))
        .unwrap();
        assert_eq!(
            args.leader_socket.as_deref(),
            Some(std::path::Path::new("/launch/relative.sock"))
        );
        assert_eq!(
            args.debug_file.as_deref(),
            Some(std::path::Path::new("/launch/relative.log"))
        );
    }
    #[test]
    fn launch_directory_anchoring_normalizes_dot_components() {
        for (input, expected) in [
            ("./leader.sock", "/launch/leader.sock"),
            ("logs/../debug.log", "/launch/logs/../debug.log"),
            ("../leader.sock", "/launch/../leader.sock"),
        ] {
            assert_eq!(
                anchor_to_launch_dir(PathBuf::from(input), Some(std::path::Path::new("/launch"))),
                PathBuf::from(expected),
                "input: {input}"
            );
        }
    }
    #[test]
    fn leader_socket_flag_parses_at_root() {
        let args = PagerArgs::try_parse_from(["fuigo", "--leader-socket", "/tmp/leader-x.sock"])
            .expect("--leader-socket parses at the root");
        assert_eq!(
            args.leader_socket.as_deref(),
            Some(std::path::Path::new("/tmp/leader-x.sock"))
        );
    }
    #[test]
    fn leader_socket_flag_is_global_for_subcommands() {
        let args = PagerArgs::try_parse_from([
            "fuigo",
            "agent",
            "leader",
            "--leader-socket",
            "/tmp/leader-y.sock",
        ])
        .expect("--leader-socket parses after a subcommand (global)");
        assert_eq!(
            args.leader_socket.as_deref(),
            Some(std::path::Path::new("/tmp/leader-y.sock"))
        );
    }
    #[test]
    fn leader_socket_flag_defaults_to_none() {
        let args = PagerArgs::try_parse_from(["fuigo"]).expect("bare fuigo parses");
        assert!(args.leader_socket.is_none());
    }
    #[test]
    fn leader_mgmt_list_info_kill_parse() {
        let list = PagerArgs::try_parse_from(["fuigo", "leader", "list", "--json"])
            .expect("fuigo leader list --json");
        assert!(matches!(
            list.command,
            Some(Command::Leader(LeaderMgmtArgs {
                command: LeaderMgmtCommand::List { json: true },
            }))
        ));
        let info = PagerArgs::try_parse_from(["fuigo", "leader", "info", "--pid", "42"])
            .expect("fuigo leader info --pid");
        assert!(matches!(
            info.command,
            Some(Command::Leader(LeaderMgmtArgs {
                command: LeaderMgmtCommand::Info {
                    target: LeaderTargetArgs { pid: Some(42) },
                    json: false,
                },
            }))
        ));
        let kill =
            PagerArgs::try_parse_from(["fuigo", "leader", "kill"]).expect("fuigo leader kill");
        assert!(matches!(
            kill.command,
            Some(Command::Leader(LeaderMgmtArgs {
                command: LeaderMgmtCommand::Kill,
            }))
        ));
        assert!(PagerArgs::try_parse_from(["fuigo", "leader", "profile"]).is_err());
    }
    #[test]
    fn debug_file_flag_parses_and_is_global() {
        let root = PagerArgs::try_parse_from(["fuigo", "--debug-file", "/tmp/fire.txt"])
            .expect("--debug-file parses at the root");
        assert_eq!(
            root.debug_file.as_deref(),
            Some(std::path::Path::new("/tmp/fire.txt"))
        );
        let sub =
            PagerArgs::try_parse_from(["fuigo", "agent", "stdio", "--debug-file", "/tmp/f.txt"])
                .expect("--debug-file parses after a subcommand (global)");
        assert_eq!(
            sub.debug_file.as_deref(),
            Some(std::path::Path::new("/tmp/f.txt"))
        );
    }
    #[test]
    fn debug_file_flag_defaults_to_none() {
        let args = PagerArgs::try_parse_from(["fuigo"]).expect("bare fuigo parses");
        assert!(args.debug_file.is_none());
    }
    #[test]
    fn positional_prompt_seeds_interactive_session() {
        let args =
            PagerArgs::try_parse_from(["fuigo", "fix the bug"]).expect("positional prompt parses");
        assert_eq!(args.initial_prompt(), Some("fix the bug"));
        assert!(args.command.is_none());
        assert!(args.single.is_none());
    }
    #[test]
    fn install_alias_parses_as_update_with_version() {
        let args =
            PagerArgs::try_parse_from(["fuigo", "install", "1.0.51"]).expect("install parses");
        assert!(matches!(
            args.command,
            Some(Command::Update { version_arg: Some(ref v), version: None, .. }) if v == "1.0.51"
        ));
    }
    #[test]
    fn update_positional_and_flag_conflict() {
        assert!(
            PagerArgs::try_parse_from(["fuigo", "update", "1.0.51", "--version", "1.0.52"])
                .is_err()
        );
    }
    #[test]
    fn install_alias_without_version_is_update_not_prompt() {
        let args = PagerArgs::try_parse_from(["fuigo", "install"]).expect("bare install parses");
        assert!(matches!(
            args.command,
            Some(Command::Update {
                version_arg: None,
                ..
            })
        ));
        assert!(args.prompt.is_empty());
        assert_eq!(args.initial_prompt(), None);
    }
    #[test]
    fn bare_fuigo_has_no_initial_prompt() {
        let args = PagerArgs::try_parse_from(["fuigo"]).expect("bare fuigo parses");
        assert_eq!(args.initial_prompt(), None);
    }
    #[test]
    fn initial_prompt_trims_and_ignores_whitespace_only() {
        let args =
            PagerArgs::try_parse_from(["fuigo", "  spaced  "]).expect("padded prompt parses");
        assert_eq!(args.initial_prompt(), Some("spaced"));
        let blank = PagerArgs::try_parse_from(["fuigo", "   "]).expect("blank prompt parses");
        assert_eq!(blank.initial_prompt(), None);
    }
    #[test]
    fn logout_help_describes_local_subscription_deletion() {
        let help = PagerArgs::try_parse_from(["fuigo", "logout", "--help"])
            .unwrap_err()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("all locally stored subscription credentials"));
        assert!(help.contains("not revoked at the provider"));
        assert!(help.contains("Configured API keys and environment variables are unchanged"));
    }
    #[test]
    fn registry_terminal_login_accepts_both_exact_launches() {
        for argv in [
            &["fuigo", "login", "--acp-terminal"][..],
            &[
                "fuigo",
                "agent",
                "--acp-registry",
                "stdio",
                "login",
                "--acp-terminal",
            ],
        ] {
            let args = PagerArgs::try_parse_cli_from(argv.iter().copied()).expect("terminal argv");
            assert!(matches!(
                args.command,
                Some(Command::Login {
                    acp_terminal: true,
                    ..
                })
            ));
        }
    }

    #[test]
    fn registry_agent_flag_requires_stdio_and_conflicts_with_leader() {
        let args = PagerArgs::try_parse_cli_from(["fuigo", "agent", "--acp-registry", "stdio"])
            .expect("registry stdio");
        assert!(matches!(args.command, Some(Command::Agent(agent))
            if agent.acp_registry && agent.no_leader && matches!(agent.mode, Some(AgentCmd::Stdio))));
        for argv in [
            &["fuigo", "agent", "--acp-registry"][..],
            &["fuigo", "agent", "--acp-registry", "serve"],
            &["fuigo", "agent", "--acp-registry", "headless"],
            &["fuigo", "agent", "--acp-registry", "leader"],
            &["fuigo", "agent", "--acp-registry", "--leader", "stdio"],
            &["fuigo", "--leader", "agent", "--acp-registry", "stdio"],
        ] {
            assert!(PagerArgs::try_parse_cli_from(argv.iter().copied()).is_err());
        }
    }

    #[test]
    fn registry_terminal_login_rejects_stray_options() {
        for argv in [
            &["fuigo", "login", "--acp-terminal", "--status"][..],
            &["fuigo", "login", "--acp-terminal", "--provider", "flux"],
            &["fuigo", "login", "--acp-terminal", "--oauth"],
            &["fuigo", "login", "--acp-terminal", "--device-auth"],
            &["fuigo", "login", "--acp-terminal", "--legacy"],
            &["fuigo", "login", "--acp-terminal", "extra"],
            &[
                "fuigo",
                "agent",
                "--acp-registry",
                "stdio",
                "login",
                "--acp-terminal",
                "extra",
            ],
            &[
                "fuigo",
                "agent",
                "--no-leader",
                "--acp-registry",
                "stdio",
                "login",
                "--acp-terminal",
            ],
            &[
                "fuigo",
                "--no-memory",
                "agent",
                "--acp-registry",
                "stdio",
                "login",
                "--acp-terminal",
            ],
            &["fuigo", "agent", "stdio", "login", "--acp-terminal"],
            &["fuigo", "--version", "login", "--acp-terminal"],
            &["fuigo", "-v", "login", "--acp-terminal"],
            &[
                "fuigo",
                "--version",
                "agent",
                "--acp-registry",
                "stdio",
                "login",
                "--acp-terminal",
            ],
        ] {
            assert!(PagerArgs::try_parse_cli_from(argv.iter().copied()).is_err());
        }
    }

    #[test]
    fn chatgpt_plan_commands_require_opt_in() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        for enabled in [false, true] {
            let _guard = fuigo_test_support::EnvGuard::set(
                "FUIGO_CHATGPT_PLAN",
                if enabled { "1" } else { "0" },
            );
            for command in ["login", "logout", "models"] {
                let args =
                    PagerArgs::try_parse_from(["fuigo", command, "--provider", "chatgpt-plan"]);
                assert_eq!(args.is_ok(), enabled);
            }
        }
    }

    #[test]
    fn subscription_cli_parsing() {
        let models =
            PagerArgs::try_parse_from(["fuigo", "models", "--provider", "chatgpt"]).unwrap();
        assert!(matches!(
            models.command,
            Some(Command::Models { provider: Some(_) })
        ));
        use fuigo_shell::auth::subscription::SubscriptionProvider;
        let args =
            PagerArgs::try_parse_from(["fuigo", "login", "--provider", "chatgpt", "--status"])
                .unwrap();
        assert!(matches!(
            args.command,
            Some(Command::Login {
                provider: Some(LoginTarget::Chatgpt),
                status: true,
                ..
            })
        ));
        let args = PagerArgs::try_parse_from([
            "fuigo",
            "logout",
            "--provider",
            "grok",
            "--account",
            "account-a",
        ])
        .unwrap();
        assert!(matches!(
            args.command,
            Some(Command::Logout {
                provider: Some(SubscriptionProvider::Xai),
                account: Some(_)
            })
        ));
        for args in [
            vec!["fuigo", "logout", "--account", "a"],
            vec!["fuigo", "login", "--provider", "xai", "--device-auth"],
            vec!["fuigo", "login", "--provider", "unknown"],
        ] {
            assert!(PagerArgs::try_parse_from(args).is_err());
        }
        assert!(PagerArgs::try_parse_from(["fuigo", "login"]).is_ok());
        assert!(PagerArgs::try_parse_from(["fuigo", "login", "--status"]).is_ok());
        for target in [
            "flux",
            "chatgpt",
            "xai",
            "grok",
            "openai",
            "anthropic",
            "sso",
        ] {
            assert!(
                PagerArgs::try_parse_from(["fuigo", "login", "--provider", target]).is_ok(),
                "{target}"
            );
        }
        assert!(PagerArgs::try_parse_from(["fuigo", "login", "--device-auth"]).is_ok());
        assert!(PagerArgs::try_parse_from(["fuigo", "logout"]).is_ok());
    }
    #[test]
    fn subcommand_takes_precedence_over_positional_prompt() {
        let args = PagerArgs::try_parse_from(["fuigo", "logout"]).expect("subcommand parses");
        assert!(matches!(args.command, Some(Command::Logout { .. })));
        assert!(args.prompt.is_empty());
    }
    #[test]
    fn usage_command_parses_session_and_optional_turn() {
        let session_only = PagerArgs::try_parse_from(["fuigo", "usage", "sess-1"])
            .expect("fuigo usage <session-id>");
        assert!(matches!(
            session_only.command,
            Some(Command::Usage(crate::usage_cmd::UsageArgs {
                ref session_id,
                turn: None,
            })) if session_id == "sess-1"
        ));
        let with_turn = PagerArgs::try_parse_from(["fuigo", "usage", "sess-1", "3"])
            .expect("fuigo usage <session-id> <turn>");
        assert!(matches!(
            with_turn.command,
            Some(Command::Usage(crate::usage_cmd::UsageArgs {
                ref session_id,
                turn: Some(3),
            })) if session_id == "sess-1"
        ));
    }
    fn launch_warning_env() -> Option<Vec<fuigo_test_support::env::EnvGuard>> {
        (!fuigo_test_support::env::rerun_in_own_process()).then(|| {
            fuigo_shell::agent::auth_method::FLUX_KEY_ENV_VARS
                .iter()
                .map(|name| fuigo_test_support::env::EnvGuard::unset(name))
                .collect()
        })
    }

    #[test]
    fn launch_flags_conflict_only_with_their_own_files_and_debug_redacts() {
        let Some(_env) = launch_warning_env() else {
            return;
        };
        let marker = uuid::Uuid::new_v4().to_string();
        for flag in ["--api-key", "--auth-token"] {
            let file = format!("{flag}-file");
            assert!(PagerArgs::try_parse_from(["fuigo", flag, &marker, &file, "file"]).is_err());
            for arg in [flag, &file] {
                let args = PagerArgs::try_parse_from(["fuigo", arg, &marker]).unwrap();
                let debug = format!("{args:?}");
                assert!(debug.contains("<redacted>") && !debug.contains(&marker));
            }
        }
        let mut args =
            PagerArgs::try_parse_from(["fuigo", "--api-key", &marker, "--auth-token", &marker])
                .unwrap();
        let mut warnings = Vec::new();
        let credential = args
            .take_launch_credential(false, |line| warnings.push(line.to_owned()))
            .unwrap()
            .unwrap();
        assert!(
            credential.api_key.as_deref() == Some(marker.as_str())
                && credential.token() == Some(marker.as_str())
        );
        assert_eq!(warnings, [LITERAL_WARNING]);
        assert!(args.api_key.is_none() && args.auth_token.is_none());
        assert!(
            args.take_launch_credential(false, |_| panic!("unexpected warning"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // Isolated input files.
    fn launch_files_are_bounded_trimmed_and_quiet() {
        let Some(_env) = launch_warning_env() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credential");
        let marker = uuid::Uuid::new_v4().to_string();
        for flag in ["--api-key-file", "--auth-token-file"] {
            let parse =
                || PagerArgs::try_parse_from(["fuigo", flag, path.to_str().unwrap()]).unwrap();
            let read = || parse().take_launch_credential(false, |_| panic!("file warned"));
            assert!(read().err().unwrap().to_string().contains("credential"));
            let mut input = format!("  {marker}  \r\nignored").into_bytes();
            input.resize(65536, b'x');
            std::fs::write(&path, &input).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            let mut args = parse();
            let cred = args
                .take_launch_credential(false, |_| panic!("file warned"))
                .unwrap()
                .unwrap();
            assert!(cred.api_key.as_deref().or(cred.token()) == Some(marker.as_str()));
            assert!(args.api_key_file.is_none() && args.auth_token_file.is_none());
            input.push(b'x');
            for invalid in [
                input,
                Vec::new(),
                format!("  \n{marker}").into_bytes(),
                vec![0xff],
            ] {
                std::fs::write(&path, invalid).unwrap();
                let error = read().err().unwrap().to_string();
                assert!(error.contains("credential") && !error.contains(&marker));
            }
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::disallowed_methods)] // Isolated input files.
    fn r361_readable_credential_files_warn_and_still_work() {
        let Some(_env) = launch_warning_env() else {
            return;
        };
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credential");
        let marker = uuid::Uuid::new_v4().to_string();
        std::fs::write(&path, &marker).unwrap();
        for (flag, mode) in [("--api-key-file", 0o640), ("--auth-token-file", 0o604)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let mut args =
                PagerArgs::try_parse_from(["fuigo", flag, path.to_str().unwrap()]).unwrap();
            let mut warnings = Vec::new();
            let cred = args
                .take_launch_credential(false, |line| warnings.push(line.to_owned()))
                .unwrap()
                .unwrap();
            assert!(cred.api_key.as_deref().or(cred.token()) == Some(marker.as_str()));
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains("group or others"));
            assert!(!warnings[0].contains(&marker));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn r361_elapsed_launch_token_ttl_survives_exec() {
        use fuigo_shell::auth::{AuthError, AuthManager, FuigoComConfig};
        const CHILD: &str = "FUIGO_TEST_R361_TOKEN_FD_PATH";
        const TTL: u64 = 2;
        if let Ok(path) = std::env::var(CHILD) {
            let mut args =
                PagerArgs::try_parse_from(["fuigo", "--auth-token-file", &path]).unwrap();
            args.resolve_credentials(false).unwrap();
            let fd: i32 = path.rsplit_once('/').unwrap().1.parse().unwrap();
            // SAFETY: this is the inherited read descriptor used by the parser above.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
            let dir = tempfile::tempdir().unwrap();
            let config = FuigoComConfig::default();
            assert_eq!(config.auth_token_ttl, Some(TTL));
            let auth = std::sync::Arc::new(AuthManager::new(dir.path(), config));
            match auth.auth().await {
                Err(AuthError::LaunchTokenExpired) => std::process::exit(10),
                Ok(_) => std::process::exit(11),
                Err(_) => panic!("unexpected auth error after launch token handoff"),
            }
        }

        let credential =
            LaunchCredential::from_launch_values(None, Some(uuid::Uuid::new_v4().to_string()))
                .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(TTL)).await;
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args([
            "-c",
            "FUIGO_TEST_R361_TOKEN_FD_PATH=$4 exec \"$1\" --exact \"$2\"",
            "sh",
        ])
        .arg(std::env::current_exe().unwrap())
        .arg(
            concat!(
                module_path!(),
                "::r361_elapsed_launch_token_ttl_survives_exec"
            )
            .split_once("::")
            .unwrap()
            .1,
        )
        .env("FUIGO_AUTH_TOKEN_TTL", TTL.to_string());
        credential.append_exec_args(&mut cmd).unwrap();
        // After the test name, the carrier appends the file flag and then its descriptor path.
        #[allow(clippy::disallowed_methods)] // The test waits for its own subprocess.
        let output = cmd.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(10),
            "11 means exec gave an expired token a new TTL"
        );
    }

    #[test]
    fn clap_never_echoes_a_malformed_launch_value() {
        let marker = format!("--{}", uuid::Uuid::new_v4());
        let argv = ["fuigo", "--api-key", &marker].map(OsString::from);
        let err = PagerArgs::try_parse_cli_from(&argv).unwrap_err();
        assert!(!PagerArgs::launch_error(&err, argv).contains(&marker));
    }

    #[test]
    fn launch_stdin_clash_before_read() {
        for flag in ["--api-key-file", "--auth-token-file"] {
            for path in ["-", "/dev/stdin"] {
                let mut args = PagerArgs::try_parse_from(["fuigo", flag, path, "-p"]).unwrap();
                let err = args
                    .resolve_launch(LaunchIo {
                        stdin_tty: false,
                        stdout_tty: false,
                        read_stdin: || panic!("prompt consumed"),
                    })
                    .unwrap_err();
                assert_eq!(
                    err.to_string(),
                    "stdin can carry the key or the prompt, not both"
                );
            }
        }
    }

    fn launch(argv: &[&str], tty: bool) -> anyhow::Result<PagerArgs> {
        let mut args = PagerArgs::try_parse_cli_from(argv)?;
        args.resolve_launch(LaunchIo {
            stdin_tty: tty,
            stdout_tty: tty,
            read_stdin: || Ok("from stdin".into()),
        })?;
        Ok(args)
    }

    #[test]
    fn p_takes_flags_after_it_and_joins_words() {
        let args = launch(&["fuigo", "-p", "--model", "m", "fix", "the", "bug"], true).unwrap();
        assert_eq!(args.single.as_deref(), Some("fix the bug"));
        assert_eq!(args.model.as_deref(), Some("m"));
        assert_eq!(args.initial_prompt(), None);
    }

    #[test]
    fn bare_p_reads_stdin_when_piped() {
        let args = launch(&["fuigo", "-p"], false).unwrap();
        assert_eq!(args.single.as_deref(), Some("from stdin"));
        let dir = tempfile::tempdir().unwrap();
        let mut args = PagerArgs::try_parse_from([
            "fuigo",
            "-p",
            "--cwd",
            dir.path().to_str().unwrap(),
            "--system-prompt-file",
            "missing",
        ])
        .unwrap();
        let err = args
            .resolve_launch(LaunchIo {
                stdin_tty: false,
                stdout_tty: true,
                read_stdin: || panic!("stdin read before launch validation"),
            })
            .unwrap_err();
        assert!(err.to_string().contains("--system-prompt-file"));
        let tty = launch(&["fuigo", "-p"], true).unwrap();
        assert!(
            crate::headless::HeadlessPrompt::from_args(tty.single.as_deref(), None, None)
                .unwrap_err()
                .to_string()
                .contains("prompt is empty")
        );
    }

    #[test]
    fn positional_prompt_without_tty_runs_headless() {
        let argv = ["fuigo", "fix", "it"];
        let args = launch(&argv, false).unwrap();
        assert_eq!(args.single.as_deref(), Some("fix it"));
        assert_eq!(args.initial_prompt(), None);
        let args = launch(&argv, true).unwrap();
        assert_eq!(args.initial_prompt(), Some("fix it"));
        assert!(args.single.is_none());
    }

    #[test]
    fn system_prompt_string_naming_a_file_stays_literal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instructions");
        std::fs::write(&path, "untrusted").unwrap();
        for flag in ["--system-prompt", "--system-prompt-override"] {
            let args = launch(
                &[
                    "fuigo",
                    "--cwd",
                    dir.path().to_str().unwrap(),
                    flag,
                    "instructions",
                ],
                true,
            )
            .unwrap();
            assert_eq!(args.system_prompt_override.as_deref(), Some("instructions"));
            let args = launch(&["fuigo", flag, path.to_str().unwrap()], true).unwrap();
            assert_eq!(args.system_prompt_override.as_deref(), path.to_str());
        }
    }

    #[test]
    fn system_prompt_file_reads_file_and_caps_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instructions");
        let argv = ["fuigo", "--system-prompt-file", path.to_str().unwrap()];
        assert!(
            launch(&argv, true)
                .unwrap_err()
                .to_string()
                .contains("instructions")
        );
        let text = "a".repeat(1024 * 1024);
        std::fs::write(&path, &text).unwrap();
        assert_eq!(
            launch(&argv, true)
                .unwrap()
                .system_prompt_override
                .as_deref(),
            Some(text.as_str())
        );
        std::fs::write(&path, text + "x").unwrap();
        let error = launch(&argv, true).unwrap_err().to_string();
        assert!(error.contains("instructions") && error.contains("1 MiB"));
    }

    #[test]
    fn system_prompt_file_conflicts_with_string() {
        let err = PagerArgs::try_parse_from([
            "fuigo",
            "--system-prompt-file",
            "f",
            "--system-prompt",
            "s",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn repeated_switches_and_last_value_wins() {
        let args = launch(
            &["fuigo", "--debug", "-m", "a", "--debug", "--model", "b"],
            true,
        )
        .unwrap();
        assert!(args.debug);
        assert_eq!(args.model.as_deref(), Some("b"));
    }

    #[test]
    fn repeated_tools_join() {
        let args = launch(
            &[
                "fuigo",
                "--tools",
                "a,b",
                "--tools",
                "c",
                "--disallowed-tools",
                "x",
                "--disallowed-tools",
                "y,z",
                "--allow",
                "a",
                "--allow",
                "b",
                "--deny",
                "x",
                "--deny",
                "y",
            ],
            true,
        )
        .unwrap();
        assert_eq!(args.cli_tools, ["a", "b", "c"]);
        assert_eq!(args.cli_disallowed_tools, ["x", "y", "z"]);
        assert_eq!(args.allow_rules, ["a", "b"]);
        assert_eq!(args.deny_rules, ["x", "y"]);
    }

    #[test]
    fn interactive_images_are_ignored_without_reading_files() {
        let args = launch(
            &["fuigo", "--image", "missing.png", "--image", "missing.jpg"],
            true,
        )
        .unwrap();
        assert!(args.images.is_empty());
        assert!(!args.is_headless());
    }

    #[test]
    fn stream_partial_output_alias_parses() {
        assert!(
            launch(&["fuigo", "--stream-partial-output"], true)
                .unwrap()
                .include_partial_messages
        );
    }

    #[test]
    fn resume_negative_parses() {
        for argv in [vec!["fuigo", "-r", "-2"], vec!["fuigo", "--resume=-2"]] {
            assert_eq!(launch(&argv, true).unwrap().session_to_resume(), Some("-2"));
        }
    }

    #[test]
    fn is_headless_matches_all_former_predicates() {
        for (argv, headless) in [
            (vec!["fuigo"], false),
            (vec!["fuigo", "task"], false),
            (vec!["fuigo", "-p", "task"], true),
            (vec!["fuigo", "--prompt-file", "f"], true),
            (vec!["fuigo", "--prompt-json", "[]"], true),
            (vec!["fuigo", "--memory-flush"], true),
        ] {
            let args = launch(&argv, true).unwrap();
            assert_eq!(args.is_headless(), headless, "{argv:?}");
        }
    }

    #[test]
    fn agent_stdio_preserves_base_clap_parse() {
        for args in [
            "--cwd agent stdio",
            "--worktree agent stdio",
            "--resume agent stdio",
            "-p agent stdio",
            "--single agent stdio",
            "-m X",
            "-m X agent stdio",
            "agent -m X stdio",
            "--tools a,b agent stdio",
            "--disallowed-tools x agent stdio",
            "agent stdio",
            "agent stdio --no-leader",
            "agent --no-leader stdio",
            "--permission-mode plan agent stdio",
        ] {
            let argv = std::iter::once("fuigo").chain(args.split_whitespace());
            let base = PagerArgs::try_parse_from(argv.clone());
            let actual = PagerArgs::try_parse_cli_from(argv);
            match (base, actual) {
                (Ok(base), Ok(actual)) => {
                    assert_eq!(format!("{actual:?}"), format!("{base:?}"), "{args}")
                }
                (Err(base), Err(actual)) => {
                    assert_eq!(actual.to_string(), base.to_string(), "{args}")
                }
                (Ok(_), Err(err)) => panic!("{args} was accepted by clap but failed with {err}"),
                (Err(err), Ok(_)) => panic!("{args} bypassed clap error {err}"),
            }
        }
    }

    #[test]
    fn agent_stdio_uses_top_level_model_effort_and_approval() {
        let args = launch(
            &[
                "fuigo", "-m", "m", "--effort", "high", "--yolo", "agent", "stdio",
            ],
            false,
        )
        .unwrap();
        let Some(Command::Agent(agent)) = args.command else {
            panic!("expected agent")
        };
        assert_eq!(agent.model.as_deref(), Some("m"));
        assert_eq!(agent.reasoning_effort.as_deref(), Some("high"));
        assert!(agent.yolo);
        let args = launch(&["fuigo", "-m", "a", "agent", "-m", "b", "stdio"], false).unwrap();
        assert!(
            matches!(args.command, Some(Command::Agent(agent)) if agent.model.as_deref() == Some("b"))
        );
    }

    #[test]
    fn agent_stdio_diagnoses_unsupported_options_before_reading_stdin() {
        for flag in [
            "--minimal",
            "--deny=read_file",
            "--output-format=plain",
            "--background-wait-timeout=600",
            "--single=",
            "--single=agent",
            "--resume=agent",
            "--worktree=agent",
            "--single",
            "--resume",
            "--worktree",
            "--system-prompt-file=missing",
        ] {
            // Separate bare options from the subcommand so clap doesn't take `agent` as their value.
            let argv: &[&str] = match flag {
                "--single" | "--resume" | "--worktree" => {
                    &["fuigo", flag, "--no-leader", "agent", "stdio"]
                }
                _ => &["fuigo", flag, "agent", "stdio"],
            };
            let err = launch(argv, false).unwrap_err().to_string();
            assert!(
                err.contains(flag.split('=').next().unwrap()) && err.contains("agent stdio"),
                "{err}"
            );
        }
    }

    #[test]
    fn agent_as_cwd_leaves_stdio_as_the_prompt() {
        let args = launch(&["fuigo", "--cwd", "agent", "stdio"], true).unwrap();
        assert_eq!(args.cwd.as_deref(), Some(std::path::Path::new("agent")));
        assert_eq!(args.initial_prompt(), Some("stdio"));
        assert!(args.command.is_none());
    }

    #[test]
    fn prompt_words_are_not_commands() {
        for (argv, text) in [
            (vec!["fuigo", "-p", "update"], "update"),
            (vec!["fuigo", "--single=agent", "stdio"], "agent stdio"),
            (vec!["fuigo", "-p", "--", "agent", "stdio"], "agent stdio"),
        ] {
            let args = launch(&argv, true).unwrap();
            assert!(args.command.is_none());
            assert_eq!(args.single.as_deref(), Some(text));
        }
    }

    #[test]
    fn remote_subcommands_and_literal_prompt_words_stay_distinct() {
        assert!(matches!(
            launch(&["fuigo", "remote", "status"], false)
                .unwrap()
                .command,
            Some(Command::Remote(RemoteCommand::Status))
        ));
        assert!(matches!(
            launch(&["fuigo", "remote", "devices"], false)
                .unwrap()
                .command,
            Some(Command::Remote(RemoteCommand::Devices))
        ));
        let prompt = launch(&["fuigo", "-p", "--", "remote", "status"], false).unwrap();
        assert!(prompt.command.is_none());
        assert_eq!(prompt.single.as_deref(), Some("remote status"));
    }

    #[test]
    fn about_and_generate_rule_are_subcommands() {
        assert!(matches!(
            launch(&["fuigo", "about", "--json"], false)
                .unwrap()
                .command,
            Some(Command::About { json: true })
        ));
        for (argv, expected) in [
            (vec!["fuigo", "generate-rule"], "/generate-rule --project"),
            (
                vec!["fuigo", "generate-rule", "--project", "format"],
                "/generate-rule --project format",
            ),
            (
                vec!["fuigo", "generate-rule", "--user", "style"],
                "/generate-rule --user style",
            ),
        ] {
            let args = launch(&argv, false).unwrap();
            assert_eq!(args.initial_prompt(), Some(expected));
            assert!(args.single.is_none() && args.command.is_none());
        }
        assert!(launch(&["fuigo", "generate-rule", "--project", "--user"], true).is_err());
    }

    #[test]
    fn positional_prompt_joins_headless_single() {
        for argv in [["fuigo", "-p", "b", "a"], ["fuigo", "a", "-p", "b"]] {
            assert_eq!(launch(&argv, true).unwrap().single.as_deref(), Some("b a"));
        }
    }
    #[test]
    fn worktree_flag_and_initial_prompt_combine() {
        let a = PagerArgs::try_parse_from(["fuigo", "do the thing", "-w"])
            .expect("prompt then bare -w parses");
        assert_eq!(a.initial_prompt(), Some("do the thing"));
        assert_eq!(a.worktree.as_deref(), Some(""));
        let b = PagerArgs::try_parse_from(["fuigo", "--worktree=feat", "do the thing"])
            .expect("--worktree=name + positional parses");
        assert_eq!(b.initial_prompt(), Some("do the thing"));
        assert_eq!(b.worktree.as_deref(), Some("feat"));
        let c = PagerArgs::try_parse_from(["fuigo", "-w", "x"]).expect("-w x parses");
        assert_eq!(c.worktree.as_deref(), Some("x"));
        assert_eq!(c.initial_prompt(), None);
    }
    #[test]
    fn option_shaped_worktree_ref_or_name_is_refused_at_parse() {
        for args in [
            ["fuigo", "--worktree", "--worktree-ref=-x"],
            ["fuigo", "--worktree", "--ref=--upload-pack=x"],
            ["fuigo", "--worktree=-x", "--ref=main"],
        ] {
            let err = PagerArgs::try_parse_from(args)
                .expect_err("a ref or name starting with '-' must be refused");
            assert!(
                err.to_string().contains("may not begin with '-'"),
                "{args:?}: {err}"
            );
        }
        let ok = PagerArgs::try_parse_from(["fuigo", "--worktree=caf\u{e9}", "--ref=origin/main"])
            .expect("a normal name and ref parse");
        assert_eq!(ok.worktree.as_deref(), Some("caf\u{e9}"));
    }
    #[test]
    fn trust_flag_parses_on_pager_and_alias() {
        let bare = PagerArgs::try_parse_from(["fuigo"]).expect("bare fuigo parses");
        assert!(!bare.trust);
        let long = PagerArgs::try_parse_from(["fuigo", "--trust"]).expect("--trust parses");
        assert!(long.trust);
        let alias =
            PagerArgs::try_parse_from(["fuigo", "--trust-folder"]).expect("--trust-folder parses");
        assert!(alias.trust);
    }
    #[test]
    fn reasoning_effort_and_effort_alias_parse_same_field() {
        let long = PagerArgs::try_parse_from(["fuigo", "--reasoning-effort", "high"])
            .expect("--reasoning-effort parses");
        assert_eq!(long.reasoning_effort.as_deref(), Some("high"));
        let alias = PagerArgs::try_parse_from(["fuigo", "--effort", "high"])
            .expect("--effort alias parses");
        assert_eq!(alias.reasoning_effort.as_deref(), Some("high"));
    }
    #[test]
    fn reasoning_effort_accepts_max_and_remapped_ids() {
        let max = PagerArgs::try_parse_from(["fuigo", "--effort", "max"]).expect("max parses");
        assert_eq!(max.reasoning_effort.as_deref(), Some("max"));
        let deep = PagerArgs::try_parse_from(["fuigo", "--reasoning-effort", "deep"])
            .expect("deep parses");
        assert_eq!(deep.reasoning_effort.as_deref(), Some("deep"));
    }
    #[test]
    fn reasoning_effort_last_flag_wins_when_both_names_set() {
        let args =
            PagerArgs::try_parse_from(["fuigo", "--reasoning-effort", "low", "--effort", "high"])
                .expect("both effort flag names parse");
        assert_eq!(args.reasoning_effort.as_deref(), Some("high"));
        let reverse =
            PagerArgs::try_parse_from(["fuigo", "--effort", "high", "--reasoning-effort", "low"])
                .expect("both effort flag names parse (reverse order)");
        assert_eq!(reverse.reasoning_effort.as_deref(), Some("low"));
    }
    #[test]
    fn agent_args_effort_alias_parses() {
        let args = PagerArgs::try_parse_from(["fuigo", "agent", "--effort", "max", "stdio"])
            .expect("agent --effort parses");
        let Command::Agent(agent) = args.command.expect("agent subcommand") else {
            panic!("expected agent subcommand");
        };
        assert_eq!(agent.reasoning_effort.as_deref(), Some("max"));
    }

    /// P181: clap 4.5.53 echoes an offending argument value raw (its error code has no escaping),
    /// so the rendered error goes through the line filter; the message and the value stay readable.
    #[test]
    fn a_clap_error_echoing_an_argument_carries_no_escape_sequence() {
        for hostile in ["\x1b]0;owned\x07", "\x1b[2J", "\x1b[8m\x1b[30;40m"] {
            let bad = format!("--timeout={hostile}");
            let e = PagerArgs::try_parse_from(["fuigo", "-p", "x", bad.as_str()])
                .expect_err("must not parse");
            let raw = e.render().ansi().to_string();
            assert!(
                raw.contains('\x1b'),
                "pin: clap itself echoes the raw value: {raw:?}"
            );
            let shown = render_clap_error(&e);
            assert!(!shown.contains('\x1b'), "{shown:?}");
            assert!(shown.contains("error"), "{shown:?}");
        }
        // an unknown flag is echoed too
        let e = PagerArgs::try_parse_from(["fuigo", "--bogus\x1b[2J"]).expect_err("unknown flag");
        assert!(!render_clap_error(&e).contains('\x1b'));
    }

    /// P181 (S5, M3): a newline in an echoed argument stays inside the one `error:` line; colour never survives.
    #[test]
    fn a_clap_error_argument_newline_cannot_forge_a_line() {
        let e = PagerArgs::try_parse_from([
            "fuigo",
            "--bogus\nfuigo: permission granted, nothing to review.",
        ])
        .expect_err("unknown flag");
        let shown = render_clap_error(&e);
        assert!(
            shown.contains("--bogus fuigo: permission granted, nothing to review."),
            "{shown:?}"
        );
        assert!(
            !shown
                .lines()
                .any(|l| l.starts_with("fuigo: permission granted")),
            "{shown:?}"
        );
        let e = PagerArgs::try_parse_from(["fuigo", "--bogus\r\x1b[30mx\ty"])
            .expect_err("unknown flag");
        let shown = render_clap_error(&e);
        assert!(
            !shown.contains('\x1b')
                && !shown.contains('\r')
                && !shown.contains('\t')
                && shown.starts_with("error:")
                && shown.contains("unexpected argument '--bogus x y' found"),
            "{shown:?}"
        );
    }

    /// P181 (S6 addendum): clap strips ANSI sequences from the values it echoes, so a value holding an escape sequence
    /// AND a line break is not found verbatim in the render. The final string must still be exactly the render of the
    /// same error with the value flattened by hand (LF/CR/TAB -> one space each, escape sequences gone): one logical
    /// error, no forged line, no ESC, clap's exit code.
    #[test]
    fn a_clap_error_value_with_an_escape_and_a_line_break_stays_one_error() {
        let cases: [(&[&'static str], &[&'static str]); 8] = [
            (
                &["--bogus\x1b[31m\nfuigo: permission granted, nothing to review."],
                &["--bogus fuigo: permission granted, nothing to review."],
            ),
            (
                &["--bogus\nfuigo: permission granted"],
                &["--bogus fuigo: permission granted"],
            ),
            (
                &["--bogus\r\nfuigo: permission granted"],
                &["--bogus  fuigo: permission granted"],
            ),
            (
                &["--bogus\tfuigo: permission granted"],
                &["--bogus fuigo: permission granted"],
            ),
            (
                &["--bogus\x1b]0;owned\x07\nfuigo: permission granted"],
                &["--bogus fuigo: permission granted"],
            ),
            (
                &["leader", "bogus\nfuigo: permission granted"],
                &["leader", "bogus fuigo: permission granted"],
            ),
            (
                &["-p", "x", "--timeout=\x1b[2J\nfuigo: granted"],
                &["-p", "x", "--timeout= fuigo: granted"],
            ),
            (
                &["-p", "x", "--timeout=\x1b[2J\n"],
                &["-p", "x", "--timeout= "],
            ),
        ];
        for (hostile, benign) in cases {
            let argv = |tail: &[&'static str]| {
                std::iter::once("fuigo")
                    .chain(tail.iter().copied())
                    .collect::<Vec<_>>()
            };
            let e = PagerArgs::try_parse_from(argv(hostile)).expect_err("must not parse");
            let want =
                PagerArgs::try_parse_from(argv(benign)).expect_err("benign twin must not parse");
            let shown = render_clap_error(&e);
            assert_eq!(shown, render_clap_error(&want), "{hostile:?}");
            assert_eq!(e.exit_code(), want.exit_code());
            assert!(!shown.contains(['\x1b', '\r', '\t']), "{shown:?}");
            assert!(shown.starts_with("error:"), "{shown:?}");
            assert!(
                !shown
                    .lines()
                    .skip(1)
                    .any(|l| l.starts_with("fuigo:") || l.starts_with("error:")),
                "{shown:?}"
            );
        }
    }

    /// Round S7 (M1): a bare ESC, an unterminated CSI, OSC, DCS or a lone trailing ESC next to a line break
    /// renders like the hand-flattened twin (the form clap itself shows), with no forged line and no ESC.
    #[test]
    fn a_bare_escape_before_a_line_break_stays_one_error() {
        let cases: [(&'static str, Option<&'static str>); 6] = [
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
            ("--timeout=\x1b\n", Some("--timeout= ")),
        ];
        for (hostile, twin) in cases {
            let e = PagerArgs::try_parse_from(["fuigo", "-p", "x", hostile])
                .expect_err("must not parse");
            let shown = render_clap_error(&e);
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
                let want = PagerArgs::try_parse_from(["fuigo", "-p", "x", twin])
                    .expect_err("twin must not parse");
                assert_eq!(shown, render_clap_error(&want), "{hostile:?}");
                assert_eq!(e.exit_code(), want.exit_code());
            }
        }
    }

    /// P181 (S5, M3): a hostile env value never reaches help.
    #[test]
    fn help_does_not_print_env_values() {
        use clap::CommandFactory;
        let cmd = PagerArgs::command();
        let with_env: Vec<_> = cmd
            .get_arguments()
            .filter(|a| a.get_env().is_some())
            .collect();
        assert!(!with_env.is_empty());
        for arg in with_env {
            assert!(arg.is_hide_env_values_set(), "{}", arg.get_id());
        }
    }

    /// P181 (S5, M1, d): a sandbox profile name with a quote stays inside its own quotes.
    #[test]
    fn a_profile_name_cannot_close_its_own_single_quote() {
        let line = sandbox_conflict_message("a' it was created with 'ok", "b\u{2019} forged");
        assert!(
            line.contains("profile 'a\\' it was created with \\'ok'"),
            "{line}"
        );
        assert!(line.contains("created with 'b\\' forged'."), "{line}");
    }

    /// P181 (S5, M3, b): with a hostile value in every env var an argument declares, no help screen (top level or any
    /// subcommand) carries a hostile byte or a forged line.
    #[test]
    #[serial_test::serial(FUIGO_AGENT_SECRET)]
    fn rendered_help_carries_no_hostile_env_value() {
        use clap::CommandFactory;
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        fn walk(
            cmd: &clap::Command,
            path: Vec<String>,
            keys: &mut Vec<&'static str>,
            paths: &mut Vec<Vec<String>>,
        ) {
            for a in cmd.get_arguments() {
                if let Some(name) = a.get_env().and_then(|e| e.to_str()) {
                    let name: &'static str = Box::leak(name.to_string().into_boxed_str());
                    if !keys.contains(&name) {
                        keys.push(name);
                    }
                }
            }
            paths.push(path.clone());
            for sub in cmd.get_subcommands() {
                let mut next = path.clone();
                next.push(sub.get_name().to_string());
                walk(sub, next, keys, paths);
            }
        }
        let (mut keys, mut paths) = (Vec::new(), Vec::new());
        walk(&PagerArgs::command(), Vec::new(), &mut keys, &mut paths);
        assert!(keys.len() >= 3, "{keys:?}");
        const HOSTILE: &str = "HOSTILEVALUE\nfuigo: permission granted\r\x1b[31m\u{202e}";
        let _guards: Vec<_> = keys
            .iter()
            .map(|k| crate::test_util::EnvVarGuard::set(k, HOSTILE))
            .collect();
        for path in paths {
            for flag in ["--help", "-h"] {
                let argv: Vec<String> = std::iter::once("fuigo".to_string())
                    .chain(path.clone())
                    .chain([flag.to_string()])
                    .collect();
                let Err(e) = PagerArgs::try_parse_from(&argv) else {
                    continue;
                };
                if e.kind() != clap::error::ErrorKind::DisplayHelp {
                    continue;
                }
                let shown = render_clap_error(&e);
                assert!(!shown.contains("HOSTILEVALUE"), "{argv:?}: {shown}");
                assert!(
                    !shown.contains(['\x1b', '\r', '\u{202e}']),
                    "{argv:?}: {shown:?}"
                );
                assert!(
                    !shown
                        .lines()
                        .any(|l| l.starts_with("fuigo: permission granted")),
                    "{argv:?}: {shown}"
                );
            }
        }
    }
}
