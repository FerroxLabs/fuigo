//! MCP server re-exports and shell-side wrappers for timeout override resolution.

pub use fuigo_mcp::servers::{
    AcpServerEntry, AdmittedMcpServers, HttpConfig, MCP_TOOL_NAME_DELIMITER, McpClient,
    McpClientTimeoutOverrides, McpConfigDiff, McpError, McpInitStrategy, McpMetaConfigMap,
    McpOauthDiscovery, McpServerMetaConfig, McpServerName, McpService, McpSpawnCtx, McpState,
    McpTool, McpToolRegistration, OauthInteractivity, SharedMcpPool, mcp_server_name,
    mcp_target_str, mcp_transport_str, parse_mcp_meta_config, parse_mcp_tool_name,
    sanitize_descriptor_segment, validate_tool_name,
};

use std::collections::HashMap;
use std::path::Path;

use agent_client_protocol as acp;
use fuigo_mcp::oauth_config::{McpOAuthConfig, McpOAuthConfigMap};
use fuigo_mcp::servers as inner;

pub(crate) use crate::session::mcp_admission::AdmittedMcpLaunch;

/// Capture project provenance at admission, then read the live verdict at spawn.
pub(crate) fn stdio_start_check(
    cwd: std::path::PathBuf,
    launches: &[AdmittedMcpLaunch],
    mut owned: std::collections::HashSet<String>,
) -> inner::DeferredStartCheck {
    for launch in launches {
        if crate::util::config::mcp_approvals::is_from_folder(launch.server()) {
            owned.insert(launch.name().to_owned());
        }
    }
    std::sync::Arc::new(move |server| {
        if owned.contains(server) && !crate::agent::folder_trust::project_scope_allowed(&cwd) {
            return Some("the folder that defines it is no longer trusted".to_string());
        }
        crate::util::config::disabled_mcp_server_names(&cwd)
            .contains(server)
            .then(|| "the server is disabled".to_string())
    })
}

pub(crate) fn resolve_overrides(
    server_name: &str,
    cwd: Option<&Path>,
) -> Option<inner::McpClientTimeoutOverrides> {
    let config = match cwd {
        Some(cwd) => crate::util::config::get_mcp_server_config_with_project(server_name, cwd),
        None => crate::util::config::get_mcp_server_config(server_name),
    };
    // Fall back to the globally-resolved startup timeout
    // Servers without a per-server `startup_timeout_sec` (e.g. `~/.claude.json` imports) still get it.
    let global_startup = crate::util::config::resolved_mcp_startup_timeout_secs();
    Some(inner::McpClientTimeoutOverrides {
        startup_timeout_sec: config
            .as_ref()
            .and_then(|c| c.startup_timeout_sec)
            .or(Some(global_startup)),
        tool_timeout_sec: config.as_ref().and_then(|c| c.tool_timeout_sec),
        tool_timeouts: config.as_ref().and_then(|c| c.tool_timeouts.clone()),
        expose_image_base64: config.as_ref().and_then(|c| c.expose_image_base64),
        // The ordinary config path has no outer deadline to fit: each handshake phase carries
        // its own timeout and nothing is waiting to cancel the whole thing. Only the bind path
        // (`fuigo_workspace::mcp::drive_server_starts`) sets this.
        handshake_deadline_sec: None,
    })
}

pub(crate) fn build_config_resolved_event(
    configs: &[acp::McpServer],
    cwd: &Path,
) -> fuigo_session_events::Event {
    let disabled: Vec<String> = crate::util::config::disabled_mcp_server_names(cwd)
        .into_iter()
        .collect();
    let servers = configs
        .iter()
        .map(|c| fuigo_session_events::McpConfigServer {
            name: inner::mcp_server_name(c).to_string(),
            transport: inner::mcp_transport_str(c).to_string(),
            source:
                match crate::session::mcp_dispatcher::classify_source(inner::mcp_server_name(c)) {
                    crate::extensions::mcp::McpServerSource::Managed => "managed",
                    crate::extensions::mcp::McpServerSource::Local => "local",
                }
                .to_string(),
        })
        .collect();
    fuigo_session_events::Event::McpConfigResolved { servers, disabled }
}

/// Start one admitted server (MC-03: only the gate makes an [`AdmittedMcpLaunch`]). A covered server connects with
/// the OAuth settings admitted with it; `byo_config` applies only to an uncovered one (plugin OAuth).
pub(crate) async fn start_mcp_server(
    admitted: AdmittedMcpLaunch,
    cwd: Option<&Path>,
    meta_config: Option<&inner::McpServerMetaConfig>,
    byo_config: Option<&McpOAuthConfig>,
    ctx: &inner::McpSpawnCtx<'_>,
) -> Result<inner::McpClient, inner::McpError> {
    let overrides = resolve_overrides(admitted.name(), cwd);
    let oauth = admitted.oauth(byo_config).cloned();
    let digest = launch_digest(&admitted);
    let client = inner::start_mcp_server(
        admitted.into_server(),
        overrides.as_ref(),
        meta_config,
        oauth.as_ref(),
        ctx,
    )
    .await?;
    if let Some(digest) = digest {
        client.set_launch_digest(digest);
    }
    Ok(client)
}

/// The admission-stamp digest an admitted launch carries; it travels with the client built from it.
fn launch_digest(admitted: &AdmittedMcpLaunch) -> Option<String> {
    crate::util::config::mcp_approvals::read_stamp(admitted.server()).map(|stamp| stamp.digest)
}

/// Build all pending MCP clients for one init pass as a single merged list.
/// Config-declared servers (HTTP/stdio) are spawned lock-free via [`start_mcp_servers`].
/// SDK in-process servers are built under a brief lock via `McpState::build_pending_acp_clients`.
/// SDK clients never fail to build, so they enter as `Ok`.
pub(crate) async fn build_pending_clients(
    mcp_state: &tokio::sync::Mutex<inner::McpState>,
    configs_to_start: Vec<AdmittedMcpLaunch>,
    acp_pending_names: &[String],
    cwd: Option<&Path>,
    meta_config_map: &inner::McpMetaConfigMap,
    oauth_config_map: &McpOAuthConfigMap,
    ctx: &inner::McpSpawnCtx<'_>,
) -> Vec<Result<inner::McpClient, inner::McpError>> {
    let mut results = start_mcp_servers(
        configs_to_start,
        cwd,
        meta_config_map,
        oauth_config_map,
        ctx,
    )
    .await;
    // Re-resolve SDK (ACP) config.toml overrides for THIS init, matching HTTP/stdio, so a mid-session config change applies on the next init
    // The overrides are resolved outside the lock (resolution reads config.toml), then handed to the pure, under-lock builder
    let acp_overrides: HashMap<String, inner::McpClientTimeoutOverrides> = acp_pending_names
        .iter()
        .filter_map(|name| resolve_overrides(name, cwd).map(|o| (name.clone(), o)))
        .collect();
    let acp_clients = mcp_state
        .lock()
        .await
        .build_pending_acp_clients(&acp_overrides);
    results.extend(
        acp_clients
            .into_iter()
            .filter(|client| {
                acp_pending_names
                    .iter()
                    .any(|name| name == client.server_name())
            })
            .map(Ok),
    );
    results
}

/// Start admitted servers (MC-03). Covered servers connect with the OAuth settings admitted with them, never the
/// caller's map, which applies only to uncovered servers (plugin OAuth).
pub(crate) async fn start_mcp_servers(
    mcp_servers: Vec<AdmittedMcpLaunch>,
    cwd: Option<&Path>,
    meta_config_map: &inner::McpMetaConfigMap,
    oauth_config_map: &McpOAuthConfigMap,
    ctx: &inner::McpSpawnCtx<'_>,
) -> Vec<Result<inner::McpClient, inner::McpError>> {
    let overrides_map: HashMap<String, inner::McpClientTimeoutOverrides> = mcp_servers
        .iter()
        .filter_map(|s| {
            let name = s.name();
            resolve_overrides(name, cwd).map(|o| (name.to_string(), o))
        })
        .collect();
    let mut oauth_map = oauth_config_map.clone();
    for s in &mcp_servers {
        let name = s.name().to_owned();
        match s.oauth(oauth_config_map.get(&name)).cloned() {
            Some(oauth) => {
                oauth_map.insert(name, oauth);
            }
            None => {
                oauth_map.remove(&name);
            }
        }
    }
    let digests: HashMap<String, String> = mcp_servers
        .iter()
        .filter_map(|s| Some((s.name().to_string(), launch_digest(s)?)))
        .collect();
    let results = inner::start_mcp_servers(
        mcp_servers
            .into_iter()
            .map(AdmittedMcpLaunch::into_server)
            .collect(),
        &overrides_map,
        meta_config_map,
        &oauth_map,
        ctx,
    )
    .await;
    for client in results.iter().flatten() {
        if let Some(digest) = digests.get(client.server_name()) {
            client.set_launch_digest(digest.clone());
        }
    }
    results
}
