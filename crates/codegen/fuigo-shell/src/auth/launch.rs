//! Immutable launch inputs and private exec handoff.
use std::ffi::OsString;
use std::sync::OnceLock;

use super::FuigoAuth;

static LAUNCH: OnceLock<LaunchCredential> = OnceLock::new();

pub const LAUNCH_TOKEN_HEADER_MAX: usize = 64;

pub struct LaunchCredential {
    pub api_key: Option<String>,
    pub(super) auth_token: Option<FuigoAuth>,
}

impl LaunchCredential {
    pub fn from_launch_values(
        api_key: Option<String>,
        token: Option<String>,
    ) -> anyhow::Result<Self> {
        let auth_token = token
            .map(|token| {
                let (token, created_at) = if let Some(handoff) = token.strip_prefix('\0') {
                    let (time, token) = handoff
                        .split_once('\n')
                        .ok_or_else(|| anyhow::anyhow!("invalid launch token handoff"))?;
                    let time = chrono::DateTime::parse_from_rfc3339(time)
                        .map_err(|_| anyhow::anyhow!("invalid launch token creation time"))?;
                    (token, Some(time.to_utc()))
                } else {
                    (token.as_str(), None)
                };
                let parsed = super::token_output::parse_bare_token(token)?;
                let mut auth = super::external_auth::from_parsed_token(parsed);
                if let Some(created_at) = created_at {
                    auth.create_time = created_at;
                }
                auth.expires_at = super::parse_jwt_expiration(&auth.key);
                Ok::<_, anyhow::Error>(auth)
            })
            .transpose()?;
        Ok(Self {
            api_key,
            auth_token,
        })
    }

    pub fn token(&self) -> Option<&str> {
        self.auth_token.as_ref().map(|auth| auth.key.as_str())
    }

    pub(crate) fn contains(&self, value: &str) -> bool {
        self.api_key.as_deref() == Some(value.trim()) || self.token() == Some(value.trim())
    }
}

pub fn set_launch_credential(credential: LaunchCredential) -> anyhow::Result<()> {
    for value in [credential.api_key.as_deref(), credential.token()]
        .into_iter()
        .flatten()
    {
        fuigo_telemetry::sent_credentials::record(value);
    }
    LAUNCH
        .set(credential)
        .map_err(|_| anyhow::anyhow!("launch credential is already set"))
}

pub fn is_launch_run() -> bool {
    launch_credential().is_some()
}

pub fn launch_credential() -> Option<&'static LaunchCredential> {
    LAUNCH.get()
}

pub fn launch_auth_refusal() -> &'static str {
    "This session uses the credential it was started with. Restart without --api-key or --auth-token to sign in or change accounts."
}

/// Redact for display, or remove for exec (the new process receives fresh file arguments).
pub fn redacted_argv(args: impl IntoIterator<Item = OsString>, strip: bool) -> Vec<OsString> {
    let mut args = args.into_iter();
    let mut out = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--" {
            out.push(arg);
            out.extend(args);
            break;
        }
        let text = arg.to_string_lossy();
        let flag = text.split('=').next().unwrap_or_default();
        if !matches!(
            flag,
            "--api-key" | "--auth-token" | "--api-key-file" | "--auth-token-file"
        ) {
            out.push(arg);
        } else if text.contains('=') {
            if !strip {
                out.push(format!("{flag}=<redacted>").into());
            }
        } else {
            args.next();
            if !strip {
                out.push(arg);
                out.push("<redacted>".into());
            }
        }
    }
    out
}

#[cfg(unix)]
impl LaunchCredential {
    pub fn append_exec_args(&self, cmd: &mut std::process::Command) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        // The NUL prefix distinguishes the handoff from a user-supplied first line.
        let token = self
            .auth_token
            .as_ref()
            .map(|auth| format!("\0{}\n{}", auth.create_time.to_rfc3339(), auth.key));
        let key = self.api_key.as_ref().map(|key| format!("\0{key}"));
        for (flag, value) in [
            ("--api-key-file", key.as_deref()),
            ("--auth-token-file", token.as_deref()),
        ] {
            let Some(value) = value else { continue };
            cmd.arg(flag);
            let (reader, mut writer) = std::io::pipe()?;
            // No reader runs until exec. Never block if the kernel cannot buffer the whole credential.
            // SAFETY: fcntl operates on our live pipe, and only the exec target inherits its read end.
            unsafe {
                let fd = writer.as_raw_fd();
                #[cfg(target_os = "linux")]
                if libc::fcntl(fd, libc::F_GETPIPE_SZ) < value.len() as i32 {
                    libc::fcntl(fd, libc::F_SETPIPE_SZ, value.len() as i32);
                }
                if libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                writer.write_all(value.as_bytes())?;
                cmd.arg(format!("/dev/fd/{}", reader.as_raw_fd()));
                cmd.pre_exec(move || {
                    if libc::fcntl(reader.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn exec_bwrap(plan: std::process::Command) -> std::io::Error {
    use std::os::unix::process::CommandExt;

    let Some(credential) = launch_credential() else {
        return fuigo_sandbox::exec_bwrap(plan);
    };
    // bwrap stays alive as a parent. Keep its mount plan, replace only Fuigo's argv.
    let mut args = plan.get_args();
    let mut clean = std::process::Command::new(plan.get_program());
    for arg in args.by_ref() {
        clean.arg(arg);
        if arg == "--" {
            break;
        }
    }
    let Some(exe) = args.next() else {
        return std::io::Error::other("missing sandbox launch command");
    };
    clean.arg(exe);
    for (name, value) in plan.get_envs() {
        if let Some(value) = value {
            clean.env(name, value);
        } else {
            clean.env_remove(name);
        }
    }
    let mut cmd = fuigo_sandbox::prepare_bwrap(clean);
    if let Err(error) = credential.append_exec_args(&mut cmd) {
        return error;
    }
    cmd.args(redacted_argv(args.map(OsString::from), true))
        .exec()
}
