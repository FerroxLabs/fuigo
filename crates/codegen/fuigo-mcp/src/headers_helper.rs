//! `headers_helper` (L-107): an HTTP or SSE MCP server's request headers come from a shell command the definition
//! names. It runs when the transport is built (each connection) and once more after an auth rejection, never per
//! request. The command travels from config to the client under [`META_KEY`], like `bearer_token_file`.
//!
//! The command runs under the stdio-server rules: `sh -c` (`cmd /C` on Windows), detached, the shell environment
//! policy (credential names denied), the sandbox's child-network restriction, plus `FUIGO_MCP_SERVER_NAME` and
//! `FUIGO_MCP_SERVER_URL`. Limits: [`TIMEOUT`] (the process group is killed on expiry) and [`MAX_OUTPUT_BYTES`] of
//! stdout, which must be one JSON object of string to string. The caller records each value it sends as a sent credential (a
//! descriptive header's value is not one), so an echo is scrubbed. Errors name the reason class only, never the output.

use std::process::Stdio;
use std::time::Duration;

use agent_client_protocol as acp;
use tokio::io::AsyncReadExt as _;

/// The `_meta` key that carries the configured command from config to the MCP client.
pub const META_KEY: &str = "fuigo/mcp/headersHelper";
/// How long the helper may run.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// The most stdout the helper may print.
pub const MAX_OUTPUT_BYTES: usize = 16 * 1024;

/// Why the helper produced no headers. The text never holds the helper's output.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeadersHelperError {
    #[error("`_meta[\"{META_KEY}\"]` must be a string")]
    NotAString,
    #[error("headers_helper could not be started")]
    Spawn,
    #[error("headers_helper timed out after {0} s")]
    Timeout(u64),
    #[error("headers_helper failed")]
    Failed,
    #[error("headers_helper exited with code {0}")]
    Exit(i32),
    #[error("headers_helper printed more than 16 KiB")]
    TooLarge,
    #[error("headers_helper output is not one JSON object")]
    NotJson,
    #[error("headers_helper output must map header names to string values")]
    NotStrings,
}

/// The `_meta` that carries `command` to the MCP client.
pub fn headers_helper_meta(command: &str) -> acp::Meta {
    acp::Meta::from_iter([(
        META_KEY.to_owned(),
        serde_json::Value::String(command.to_owned()),
    )])
}

/// The command a server's `_meta` names, if any.
pub fn configured_from_meta(
    meta: Option<&acp::Meta>,
) -> Result<Option<String>, HeadersHelperError> {
    let Some(value) = meta.and_then(|meta| meta.get(META_KEY)) else {
        return Ok(None);
    };
    value
        .as_str()
        .map(|s| Some(s.to_owned()))
        .ok_or(HeadersHelperError::NotAString)
}

/// Remove a `headers_helper` from a launch that has no held-definition digest (a plugin, managed or client-supplied
/// server), with a visible note. Returns whether one was removed. Such a launch may not run a command of its choosing.
pub fn strip_from_server(server: &mut acp::McpServer, origin: &str) -> bool {
    let (name, meta) = match server {
        acp::McpServer::Http(h) => (h.name.clone(), &mut h.meta),
        acp::McpServer::Sse(s) => (s.name.clone(), &mut s.meta),
        _ => return false,
    };
    let Some(map) = meta.as_mut() else {
        return false;
    };
    if map.remove(META_KEY).is_none() {
        return false;
    }
    if map.is_empty() {
        *meta = None;
    }
    fuigo_config::mcp_bearer_file::record_note(format!(
        "MCP server `{name}`: headers_helper ignored: it is not honoured in a {origin} definition"
    ));
    true
}

/// Run `command` for server `server_name` at `url` and return the headers it printed.
pub async fn run(
    command: &str,
    server_name: &str,
    url: &str,
) -> Result<Vec<(String, String)>, HeadersHelperError> {
    run_with_timeout(command, server_name, url, TIMEOUT).await
}

pub(crate) async fn run_with_timeout(
    command: &str,
    server_name: &str,
    url: &str,
    timeout: Duration,
) -> Result<Vec<(String, String)>, HeadersHelperError> {
    let mut cmd = shell_command(command);
    fuigo_tools::util::apply_shell_environment_policy(&mut cmd, None);
    cmd.env("FUIGO_MCP_SERVER_NAME", server_name)
        .env("FUIGO_MCP_SERVER_URL", url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    fuigo_tools::util::detach_command(&mut cmd);
    fuigo_sandbox::child_net::restrict_child_network(&mut cmd);
    #[allow(clippy::disallowed_methods)]
    // waited for below; on timeout or overflow its whole group is killed and reaped
    let mut child = cmd.spawn().map_err(|_| HeadersHelperError::Spawn)?;
    // The helper's whole tree: its process group on Unix, a job object on Windows (dropping it ends the job).
    // On Windows the job also ends on the success path (when `group` drops), taking any helper leftovers with it.
    let group = fuigo_tools::util::ProcessGroup::new()
        .and_then(|mut group| group.attach(&child).map(|()| group))
        .inspect_err(|e| {
            tracing::warn!("headers_helper: no process group, only the shell is killed: {e}")
        })
        .ok();
    let mut tree = TreeGuard(group);
    // One budget for the read and the wait together.
    let deadline = tokio::time::Instant::now() + timeout;
    let Some(mut stdout) = child.stdout.take() else {
        kill_tree_and_reap(&mut child, &mut tree).await;
        return Err(HeadersHelperError::Spawn);
    };
    let mut buf = Vec::new();
    let mut limited = (&mut stdout).take(MAX_OUTPUT_BYTES as u64 + 1);
    let outcome = tokio::time::timeout_at(deadline, limited.read_to_end(&mut buf)).await;
    match outcome {
        Err(_) => {
            kill_tree_and_reap(&mut child, &mut tree).await;
            return Err(HeadersHelperError::Timeout(timeout.as_secs()));
        }
        Ok(Err(_)) => {
            kill_tree_and_reap(&mut child, &mut tree).await;
            return Err(HeadersHelperError::Failed);
        }
        Ok(Ok(_)) if buf.len() > MAX_OUTPUT_BYTES => {
            kill_tree_and_reap(&mut child, &mut tree).await;
            return Err(HeadersHelperError::TooLarge);
        }
        Ok(Ok(_)) => {}
    }
    // stdout is closed; the shell may still be exiting, within what is left of the budget.
    let status = match tokio::time::timeout_at(deadline, child.wait()).await {
        Ok(Ok(status)) => {
            tree.disarm();
            status
        }
        // Not reaped: the guard kills the tree on return.
        Ok(Err(_)) => return Err(HeadersHelperError::Failed),
        Err(_) => {
            kill_tree_and_reap(&mut child, &mut tree).await;
            return Err(HeadersHelperError::Timeout(timeout.as_secs()));
        }
    };
    if !status.success() {
        return Err(status
            .code()
            .map_or(HeadersHelperError::Failed, HeadersHelperError::Exit));
    }
    parse_headers(&buf)
}

fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        // The hardened resolver, never a bare `cmd` that a hijacked PATH could redirect.
        let inv = fuigo_config::shell::shell_command_argv(command);
        let mut cmd = tokio::process::Command::new(inv.program);
        cmd.args(inv.args).envs(inv.env);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

fn parse_headers(bytes: &[u8]) -> Result<Vec<(String, String)>, HeadersHelperError> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| HeadersHelperError::NotJson)?;
    let serde_json::Value::Object(map) = value else {
        return Err(HeadersHelperError::NotJson);
    };
    map.into_iter()
        .map(|(name, value)| match value {
            serde_json::Value::String(value) => Ok((name, value)),
            _ => Err(HeadersHelperError::NotStrings),
        })
        .collect()
}

/// How long the final reap of a killed helper may take.
const REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// The helper's whole tree (its process group on Unix: `detach_command` runs `setsid`; its job object on Windows),
/// killed when this guard drops while armed, so a run dropped mid-way (its connect cancelled) takes the helper's
/// descendants with it, not only the shell `kill_on_drop` ends. Disarmed once the helper is reaped, so a
/// reused pid is never signalled. `None` when the group could not be attached: then only the shell is killed.
struct TreeGuard(Option<fuigo_tools::util::ProcessGroup>);

impl TreeGuard {
    fn kill(&self) {
        if let Some(group) = &self.0
            && let Err(e) = group.kill()
        {
            tracing::warn!("headers_helper: killing the process group failed: {e}");
        }
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Kill the helper's whole tree and reap it, waiting at most [`REAP_TIMEOUT`]. Called only before the helper was
/// reaped, so its pid cannot have been reused.
async fn kill_tree_and_reap(child: &mut tokio::process::Child, tree: &mut TreeGuard) {
    tree.kill();
    let _ = child.start_kill();
    if let Ok(Ok(_)) = tokio::time::timeout(REAP_TIMEOUT, child.wait()).await {
        tree.disarm();
    }
}

#[cfg(test)]
#[path = "headers_helper_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "headers_helper_windows_tests.rs"]
mod windows_tests;
