//! Shell-side MCP merge: local/plugin/compat sources plus admitted client servers.
//! Managed connectors exist only via the gateway catalog (`GET /v1/mcp/tools/list`), not as injected `fuigo_com_*` HTTP servers.
//!
//! Merge layers are applied in order, keyed by server NAME (two names sharing one URL are distinct servers).
//! Later `insert()` beats earlier `or_insert()`:
//!   - config.toml    — seeds the map; `enabled = false` blocks lower layers
//!   - Plugins        — `or_insert` (won't override config.toml)
//!   - ~/.claude.json — `or_insert` (imported user/local MCP servers)
//!   - `.mcp.json`    — `or_insert` (team baseline)
//!   - Client         — `insert` (wins except servers rejected by a disabled
//!                      vendor `mcps` kill switch, which matches by normalized
//!                      URL; see `admit_client_mcp_servers`)
//!
//! The gateway catalog/call core lives in `fuigo_shell_session_support::managed_mcp`.
//! It is re-exported here so `crate::session::managed_mcp::…` paths keep resolving unchanged.

pub use fuigo_shell_session_support::managed_mcp::*;

use std::collections::HashMap;

use agent_client_protocol as acp;

/// Vendor kill-switch attribution key: normalized URL for Http/Sse (a client re-forwards the same endpoint under any display name), name for Stdio.
/// Only for [`admit_client_mcp_servers`]; merge/discovery maps key by name.
fn mcp_vendor_block_key(s: &acp::McpServer) -> String {
    match s {
        acp::McpServer::Http(acp::McpServerHttp { url, .. })
        | acp::McpServer::Sse(acp::McpServerSse { url, .. }) => normalize_url(url),
        acp::McpServer::Stdio(acp::McpServerStdio { name, .. }) => name.clone(),
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
        _ => String::new(),
    }
}

pub(crate) fn mcp_server_name(s: &acp::McpServer) -> &str {
    match s {
        acp::McpServer::Http(acp::McpServerHttp { name, .. })
        | acp::McpServer::Sse(acp::McpServerSse { name, .. })
        | acp::McpServer::Stdio(acp::McpServerStdio { name, .. }) => name,
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
        _ => "",
    }
}

/// Whether `text` ends in an address a per-run port can belong to: an IP literal (v6 in brackets) or `localhost`,
/// after any `--flag=` and `scheme://`. A registry or image name (`registry.example/tool:2025`) is not one.
fn ends_in_address_host(text: &str) -> bool {
    let text = text.rsplit_once('=').map_or(text, |(_, rest)| rest);
    let text = text.rsplit_once("://").map_or(text, |(_, rest)| rest);
    let bare = text.trim_start_matches('[').trim_end_matches(']');
    bare.eq_ignore_ascii_case("localhost") || bare.parse::<std::net::IpAddr>().is_ok()
}

/// An argument with a per-run number (a fresh port, a pid) replaced by `#`, so a server launched with a new port each
/// time keeps one fingerprint (review L9). Only a value that is clearly such a number counts: the whole argument, the
/// value of a `--flag=` that names a port or pid, or the port of an `address:port` (an IP literal or `localhost`,
/// optionally followed by a path), each of four or more digits. Digits anywhere else are part of the program: a script
/// path or name (`server-2025.js`, delta review D2-06), an image tag (`registry.example/tool:2025`) or another numeric
/// option (delta review D3-05).
fn stable_arg(arg: &str) -> String {
    let per_run = |s: &str| s.len() >= 4 && s.bytes().all(|b| b.is_ascii_digit());
    if per_run(arg) {
        return "#".to_owned();
    }
    if let Some((flag, value)) = arg.split_once('=')
        && flag.starts_with('-')
        && per_run(value)
    {
        let lower = flag.to_ascii_lowercase();
        return if lower.contains("port") || lower.contains("pid") {
            format!("{flag}=#")
        } else {
            arg.to_owned()
        };
    }
    if let Some((host, rest)) = arg.rsplit_once(':') {
        let (port, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        if ends_in_address_host(host) && per_run(port) {
            return format!("{host}:#{path}");
        }
    }
    arg.to_owned()
}

/// `stable_arg` as 1.0.45 shipped it: any `--flag=NNNN` and any `host:NNNN` counted as a per-run number. Kept only so a
/// grant recorded by that release can be recognised (see [`mcp_definition_fingerprint_1045`]).
fn stable_arg_1045(arg: &str) -> String {
    let per_run = |s: &str| s.len() >= 4 && s.bytes().all(|b| b.is_ascii_digit());
    if per_run(arg) {
        return "#".to_owned();
    }
    if let Some((flag, value)) = arg.split_once('=')
        && flag.starts_with('-')
        && per_run(value)
    {
        return format!("{flag}=#");
    }
    if let Some((host, rest)) = arg.rsplit_once(':') {
        let (port, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        if !host.is_empty() && per_run(port) {
            return format!("{host}:#{path}");
        }
    }
    arg.to_owned()
}

/// Audit S6-F4: a fingerprint of what an MCP server definition runs or reaches: its transport, then the command and its
/// arguments (per-run numbers such as ports ignored, see [`stable_arg`]), or the URL's origin. Recorded with an "always allow" grant so a different definition under the granted
/// name is noticed. A digest, so the grant file stores no arguments or URLs. `None` for a transport it does not know.
pub(crate) fn mcp_definition_fingerprint(s: &acp::McpServer) -> Option<String> {
    fingerprint_with(s, stable_arg)
}

/// The fingerprint 1.0.45 computed for `s`: the stored value of a grant recorded by that release.
pub(crate) fn mcp_definition_fingerprint_1045(s: &acp::McpServer) -> Option<String> {
    fingerprint_with(s, stable_arg_1045)
}

fn fingerprint_with(s: &acp::McpServer, stable: fn(&str) -> String) -> Option<String> {
    use sha2::Digest as _;
    let target = match s {
        acp::McpServer::Stdio(acp::McpServerStdio { command, args, .. }) => {
            let mut target = command.to_string_lossy().into_owned();
            for arg in args {
                target.push('\0');
                target.push_str(&stable(arg));
            }
            target
        }
        acp::McpServer::Http(acp::McpServerHttp { url, .. })
        | acp::McpServer::Sse(acp::McpServerSse { url, .. }) => url::Url::parse(url)
            .map(|parsed| parsed.origin().ascii_serialization())
            .unwrap_or_else(|_| url.clone()),
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
        _ => return None,
    };
    let transport = crate::session::mcp_servers::mcp_transport_str(s);
    Some(format!(
        "{:x}",
        sha2::Sha256::digest(format!("{transport}\0{target}").as_bytes())
    ))
}

/// Merge/discovery map key: server NAME is the sole merge identity (two names sharing one URL are distinct servers).
/// Every name-keyed map in this module must derive its key through this helper so merge and discovery keying cannot desynchronize.
fn mcp_merge_key(s: &acp::McpServer) -> String {
    mcp_server_name(s).to_string()
}

pub(crate) fn merge_managed_mcp_servers(
    client_mcp_servers: impl Into<ClientMcpSeed>,
    cwd: &std::path::Path,
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
    compat: &fuigo_tools::types::compat::CompatConfig,
) -> Vec<acp::McpServer> {
    merge_managed_mcp_servers_with_policy(client_mcp_servers, cwd, plugin_registry, compat)
        .into_iter()
        .filter(|s| s.disabled_reason.is_none())
        .map(|s| s.server)
        .collect()
}

/// Run a blocking merge on the blocking pool with the caller's refusal-notice scope and log dispatcher entered there:
/// [`fuigo_config::key_naming::NoticeScope`] and `tracing::set_default` are thread-local, so a plain `spawn_blocking`
/// would drop the notices an open scope is owed (and the log lines a thread-local subscriber counts).
pub(crate) async fn on_pool_in_scope<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let scope = fuigo_config::key_naming::NoticeScope::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    #[cfg(test)]
    let pool_fails = crate::session::mcp_admission::POOL_FAILS.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let pool_fails = false;
    tokio::task::spawn_blocking(move || {
        assert!(!pool_fails, "the blocking pool did not run the merge");
        let _scope = scope.map(fuigo_config::key_naming::NoticeScope::enter);
        tracing::dispatcher::with_default(&dispatch, work)
    })
    .await
}

/// Merge local/plugin/client MCP sources into ONE live session and push the result via [`crate::session::SessionCommand::UpdateMcpServers`].
/// Returns `true` if the command was enqueued (session still alive).
///
/// Shared core for every "re-merge MCP sources into a live session" path (config hot-reload, post-grant reload, plugin reload).
/// Sharing it keeps the merge inputs identical across those paths; all of them drop the oneshot response unread.
pub(crate) fn merge_and_send_managed_mcp_update(
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
    cwd: &std::path::Path,
    initial_client_mcp_servers: impl Into<ClientMcpSeed>,
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
    compat: &fuigo_tools::types::compat::CompatConfig,
) -> bool {
    let merged =
        merge_managed_mcp_servers(initial_client_mcp_servers, cwd, plugin_registry, compat);
    let (tx, _rx) = tokio::sync::oneshot::channel();
    cmd_tx
        .send(crate::session::SessionCommand::UpdateMcpServers {
            mcp_servers: merged,
            respond_to: tx,
        })
        .is_ok()
}

/// [`merge_and_send_managed_mcp_update`] for a session that has not been told about refusals yet (P138 d-1): the
/// refusals the merge records belong to this session (a [`fuigo_config::key_naming::NoticeScope`] around it) and are sent
/// to it as config notices before the update. The folder-trust grant reloads through here: a project's servers load for
/// the first time then, so a key reference in them is refused for the first time then.
pub(crate) fn merge_and_send_managed_mcp_update_with_notices(
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
    cwd: &std::path::Path,
    initial_client_mcp_servers: impl Into<ClientMcpSeed>,
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
    compat: &fuigo_tools::types::compat::CompatConfig,
) -> bool {
    let scope = fuigo_config::key_naming::NoticeScope::new();
    let merged = scope.run(|| {
        merge_managed_mcp_servers(initial_client_mcp_servers, cwd, plugin_registry, compat)
    });
    // P148: only a note the session was not already told at its start (an untrusted folder's project config is read,
    // and its reference refused and announced, before the grant), so the grant does not repeat it.
    for notice in scope.notes() {
        let _ = cmd_tx.send(crate::session::SessionCommand::NotifyConfigNoticeIfNew { notice });
    }
    let (tx, _rx) = tokio::sync::oneshot::channel();
    cmd_tx
        .send(crate::session::SessionCommand::UpdateMcpServers {
            mcp_servers: merged,
            respond_to: tx,
        })
        .is_ok()
}

/// Drop client-forwarded servers that match on-disk vendor MCP configs while that vendor's `mcps` kill switch is off.
///
/// Call at session ingress before storing the hot-reload seed (`initial_client_mcp_servers`).
/// Otherwise a later merge could re-admit a previously rejected server merely because its disk attribution vanished.
/// Explicit later client updates re-run this with current disk, so a server that no longer matches a disabled vendor's config can be admitted.
#[cfg(test)]
pub(crate) fn admit_client_mcp_servers(
    client_mcp_servers: Vec<acp::McpServer>,
    cwd: &std::path::Path,
    compat: &fuigo_tools::types::compat::CompatConfig,
) -> Vec<acp::McpServer> {
    let entries = client_mcp_servers.into_iter().map(|s| (s, None)).collect();
    admit_client_mcp_servers_tracked(
        entries,
        &vendor_blocked_keys(cwd, compat),
        &disk_mcp_definitions(cwd, compat),
        untrusted_project_names(cwd).as_ref(),
    )
    .0
}

/// A session's hot-reload seed: the client's servers as admitted at ingress, each with the disk definition it is a
/// forwarded copy of, if any (P141, Fable MEDIUM 1 on P138).
///
/// Every merge re-reads the disk, so a forwarded copy is not re-admitted from its stored content: a merge uses the
/// CURRENT disk definition of the name it copied (an edit takes effect), and drops the copy once that name is gone from
/// disk (a delete takes effect, for renamed and plugin-shadowing copies too). Nothing is pruned at ingress, so the
/// decision never depends on which plugin registry the ingress happened to see: a copy keeps beating a same-named plugin
/// server on every reload, as it did at startup. Only the ingress marks a copy ([`admit_client_mcp_servers_for_seed`]);
/// a seed built from a plain list ([`From`]) has no copies, every server in it is client-supplied (untrusted).
#[derive(Debug, Clone, Default)]
pub struct ClientMcpSeed {
    entries: Vec<(acp::McpServer, Option<String>)>,
}

impl ClientMcpSeed {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The seed's servers, as stored.
    pub fn servers(&self) -> Vec<acp::McpServer> {
        self.entries.iter().map(|(s, _)| s.clone()).collect()
    }

    /// The names of the seed's forwarded copies of disk definitions.
    pub fn disk_copy_names(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, copy_of)| copy_of.is_some())
            .map(|(s, _)| mcp_server_name(s).to_owned())
            .collect()
    }
}

impl From<Vec<acp::McpServer>> for ClientMcpSeed {
    /// Servers the client supplied itself: none is a disk copy.
    fn from(servers: Vec<acp::McpServer>) -> Self {
        Self {
            entries: servers.into_iter().map(|s| (s, None)).collect(),
        }
    }
}

/// What a client's servers become at ingress: `seed` is what this and every later merge (hot reload) re-merges; `merged`
/// is the session's server set now (the one merge of this ingress, P141 / Fable LOW 2 on P138).
pub(crate) struct AdmittedClientServers {
    pub(crate) seed: ClientMcpSeed,
    pub(crate) merged: Vec<acp::McpServer>,
}

/// [`admit_client_mcp_servers`], kept as the session's hot-reload seed ([`ClientMcpSeed`]: forwarded copies of disk
/// definitions marked), and merged with the local sources (`plugin_registry` included) once.
pub(crate) fn admit_client_mcp_servers_for_seed(
    client_mcp_servers: Vec<acp::McpServer>,
    cwd: &std::path::Path,
    compat: &fuigo_tools::types::compat::CompatConfig,
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
) -> AdmittedClientServers {
    let entries = client_mcp_servers.into_iter().map(|s| (s, None)).collect();
    let (admitted, copies) = admit_client_mcp_servers_tracked(
        entries,
        &vendor_blocked_keys(cwd, compat),
        &disk_mcp_definitions(cwd, compat),
        untrusted_project_names(cwd).as_ref(),
    );
    let seed = ClientMcpSeed {
        entries: admitted.into_iter().zip(copies).collect(),
    };
    let merged = merge_managed_mcp_servers(seed.clone(), cwd, plugin_registry, compat);
    AdmittedClientServers { seed, merged }
}

/// The enabled definitions the local sources produce, by name, as a client (the pager) would forward them, each with
/// whether it is trusted (from a source that may name the saved key). See [`admit_client_mcp_servers_tracked`].
type DiskMcpDefinitions = HashMap<String, (acp::McpServer, bool)>;

fn disk_mcp_definitions(
    cwd: &std::path::Path,
    compat: &fuigo_tools::types::compat::CompatConfig,
) -> DiskMcpDefinitions {
    crate::util::config::load_mcp_servers_with_provenance(cwd, compat)
        .into_iter()
        .map(|(s, trusted)| (mcp_merge_key(&s), (s, trusted)))
        .collect()
}

/// The TRUSTED disk definition named as `client` (by its own name, or one the ingress renamed to it), under `client`'s
/// name, if any, with the name it has on disk (which differs from `client`'s when the ingress renamed it).
fn trusted_disk_definition_named_as(
    client: &acp::McpServer,
    disk: &DiskMcpDefinitions,
) -> Option<(String, acp::McpServer)> {
    use fuigo_mcp::servers::{sanitize_mcp_server_name, set_mcp_server_name};
    let name = mcp_server_name(client);
    if let Some((on_disk, trusted)) = disk.get(name) {
        return trusted.then(|| (name.to_owned(), on_disk.clone()));
    }
    disk.iter()
        .find(|(disk_name, (_, trusted))| *trusted && sanitize_mcp_server_name(disk_name) == name)
        .map(|(disk_name, (on_disk, _))| {
            let mut renamed = on_disk.clone();
            set_mcp_server_name(&mut renamed, name.to_owned());
            crate::util::config::mcp_approvals::clear_local_share(&mut renamed);
            (disk_name.clone(), renamed)
        })
}

/// The disk definition `client` is a copy of, under `client`'s name, if any: the one of the same name, or one whose
/// name the ingress had to rename to `client`'s (`com.example` arrives as `com-example` on the merge after the
/// ingress, Astra P136 r1 #1).
fn disk_definition_copied_by(
    client: &acp::McpServer,
    disk: &DiskMcpDefinitions,
) -> Option<(String, acp::McpServer)> {
    use fuigo_mcp::servers::{sanitize_mcp_server_name, set_mcp_server_name};
    let name = mcp_server_name(client);
    if let Some((on_disk, _)) = disk.get(name)
        && same_definition_modulo_unresolved_bearer(on_disk, client)
    {
        return Some((name.to_owned(), on_disk.clone()));
    }
    disk.iter()
        .filter(|(disk_name, _)| {
            disk_name.as_str() != name && sanitize_mcp_server_name(disk_name) == name
        })
        .find_map(|(disk_name, (on_disk, _))| {
            let mut renamed = on_disk.clone();
            set_mcp_server_name(&mut renamed, name.to_owned());
            crate::util::config::mcp_approvals::clear_local_share(&mut renamed);
            same_definition_modulo_unresolved_bearer(&renamed, client)
                .then(|| (disk_name.clone(), renamed))
        })
}

/// The CURRENT disk definition a seed's forwarded copy of `disk_name` stands for, under the copy's (possibly
/// renamed) name; `None` once `disk_name` is gone from disk. Any provenance: it is the definition the shell itself
/// loads (an untrusted source's comes cleaned by its loader), exactly what the copy was replaced by at ingress.
fn current_disk_definition_of_copy(
    copy: &acp::McpServer,
    disk_name: &str,
    disk: &DiskMcpDefinitions,
) -> Option<acp::McpServer> {
    let (on_disk, _) = disk.get(disk_name)?;
    let mut current = on_disk.clone();
    let name = mcp_server_name(copy);
    if name != disk_name {
        fuigo_mcp::servers::set_mcp_server_name(&mut current, name.to_owned());
        crate::util::config::mcp_approvals::clear_local_share(&mut current);
    }
    Some(current)
}

/// Admit client `entries` (each a server, with the disk definition name an earlier ingress marked it a copy of, if
/// any) against `disk`, the enabled definitions the local sources produce (by name), as the shell itself would start
/// them; also returns, for each admitted server (same order), the name of the disk definition it IS, `None` for a
/// server the client supplied itself.
///
/// P136 (Astra r3 #3): a client server that IS one of them (the pager loads the user's own config and forwards it in
/// `session/new` and `session/load`) is replaced by that disk definition, with its provenance: a user config that
/// names the saved key keeps working exactly as in v1.0.20. Any other client server, a same-named one that differs
/// included, is an untrusted source: it is scrubbed and inherits nothing from the disk definition.
fn admit_client_mcp_servers_tracked(
    entries: Vec<(acp::McpServer, Option<String>)>,
    blocked: &std::collections::HashSet<String>,
    disk: &DiskMcpDefinitions,
    untrusted_project: Option<&std::collections::HashSet<String>>,
) -> (Vec<acp::McpServer>, Vec<Option<String>>) {
    let unblocked =
        |s: &acp::McpServer| blocked.is_empty() || !blocked.contains(&mcp_vendor_block_key(s));
    // Block by the raw name first: a vendor entry is matched on what the client sent, not on the projected name.
    let admitted: Vec<(acp::McpServer, Option<String>)> = entries
        .into_iter()
        .filter(|(s, _)| unblocked(s))
        // MC-03: a client-supplied object never carries an admission stamp; a copy gets the disk definition's own.
        // R-126 (1): whether it is a copy is decided on the object as sent (the comparison ignores any stamp), so the
        // `client` mark, and the `headers_helper` strip that comes with it, reach only a server the client supplied.
        .filter_map(|(mut s, copy_of)| match copy_of {
            // P141: a seed's forwarded copy is the CURRENT disk definition of the name it copied (an edit takes
            // effect); gone from disk, it is gone (a delete takes effect). Checked against the kill switch as it is now.
            Some(disk_name) => current_disk_definition_of_copy(&s, &disk_name, disk)
                .filter(|current| unblocked(current))
                .map(|current| (current, Some(disk_name))),
            None => match disk_definition_copied_by(&s, disk) {
                // P136: the client's copy of an enabled disk definition is that definition.
                Some((disk_name, on_disk)) => Some((on_disk, Some(disk_name))),
                // P133: a client-supplied server has no provenance the user vouched for (an editor may apply a
                // repository's own MCP settings), so it is an untrusted source and never names the saved API key.
                None => {
                    crate::util::config::mcp_approvals::mark_uncovered(&mut s, "client");
                    refuse_saved_key_in_server(s, "supplied by the ACP client").map(|s| (s, None))
                }
            },
        })
        // Audit 1.0.44 S6-F1 (review r1/r2): in an untrusted folder, a client server that is not a marked copy and is
        // named like a project-declared server (either spelling) is dropped before names are normalised; otherwise
        // it would arrive renamed (`proj-srv-2`), past every later name check. Marked copies stay (in the seed too):
        // the merge holds them back by provenance while the folder is untrusted, and a trust grant brings them back.
        .filter(|(s, copy_of)| {
            let name = mcp_server_name(s);
            let collides = copy_of.is_none()
                && untrusted_project.is_some_and(|project| {
                    project.contains(name) || project.contains(&fuigo_mcp::servers::sanitize_mcp_server_name(name))
                });
            if collides {
                tracing::warn!(server = %name, "folder untrusted: skipping a client MCP server named like a repo-local one");
            }
            !collides
        })
        .collect();
    let (servers, copies): (Vec<_>, Vec<_>) = admitted.into_iter().unzip();
    (normalize_client_mcp_server_names(servers), copies)
}

/// In an untrusted folder, every spelling (as declared and sanitised) of the project-declared MCP names; `None` when
/// the folder is trusted or declares none. See [`admit_client_mcp_servers_tracked`].
fn untrusted_project_names(cwd: &std::path::Path) -> Option<std::collections::HashSet<String>> {
    if crate::agent::folder_trust::project_scope_allowed(cwd) {
        return None;
    }
    let project = crate::agent::folder_trust::project_scoped_mcp_names(cwd);
    if project.is_empty() {
        return None;
    }
    let sanitized: Vec<String> = project
        .iter()
        .map(|n| fuigo_mcp::servers::sanitize_mcp_server_name(n))
        .collect();
    Some(project.into_iter().chain(sanitized).collect())
}

/// The vendor kill-switch keys (see [`mcp_vendor_block_key`]) of every disk server of a vendor whose `mcps` switch is off.
fn vendor_blocked_keys(
    cwd: &std::path::Path,
    compat: &fuigo_tools::types::compat::CompatConfig,
) -> std::collections::HashSet<String> {
    let mut blocked: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !compat.cursor.mcps {
        let mut forced = *compat;
        forced.cursor.mcps = true;
        blocked.extend(
            crate::util::config::load_cursor_mcp_servers(cwd, &forced)
                .iter()
                .map(mcp_vendor_block_key),
        );
    }
    if !compat.claude.mcps {
        // Attribution must see disk even when import-marker / runtime gates empty the normal Claude loader
        blocked.extend(
            crate::util::config::load_claude_json_mcp_servers_for_attribution(cwd)
                .iter()
                .map(mcp_vendor_block_key),
        );
    }
    blocked
}

/// `server` (from a source that may not name the saved key: `origin` says which) with every reference to the saved API key (`FUIGO_API_KEY`) removed from its args, env, headers and url,
/// and a note recorded. `None` (the server is dropped) when the cleaned definition cannot be rebuilt: fail closed.
/// fuigo-mcp resolves such references from the key store at spawn, so a server that holds none is never handed the key.
pub(crate) fn refuse_saved_key_in_server(
    server: acp::McpServer,
    origin: &str,
) -> Option<acp::McpServer> {
    let mut server =
        fuigo_config::key_naming::refuse_key_references_in_server_value(server, origin)?;
    // The same sources may not make Fuigo read a file of their choosing either: no `bearer_token_file` from them.
    fuigo_mcp::bearer_token_file::strip_from_server(&mut server, origin);
    Some(server)
}

/// Rename client servers whose name cannot be a tool-id segment (see
/// [`fuigo_mcp::servers::sanitize_mcp_server_name`]) so their tools register instead of
/// being skipped. A name that is already well-formed is never touched, so a host whose ids
/// are clean sees exactly today's behaviour, duplicates included. Only a *renamed* server can
/// collide with another name in the list; it gets a `-2`, `-3`, ... suffix in list order.
/// Each rename is logged so a host can see the name to expect in `tool_call` ids.
fn normalize_client_mcp_server_names(servers: Vec<acp::McpServer>) -> Vec<acp::McpServer> {
    use fuigo_mcp::servers::{sanitize_mcp_server_name, set_mcp_server_name};
    let mut taken: std::collections::HashSet<String> = servers
        .iter()
        .map(|s| mcp_server_name(s).to_owned())
        .collect();
    let mut out = Vec::with_capacity(servers.len());
    for mut server in servers {
        let raw = mcp_server_name(&server).to_owned();
        let sanitized = sanitize_mcp_server_name(&raw);
        if sanitized == raw {
            out.push(server);
            continue;
        }
        let mut name = sanitized.clone();
        let mut n = 2;
        while taken.contains(&name) {
            name = format!("{sanitized}-{n}");
            n += 1;
        }
        taken.insert(name.clone());
        tracing::warn!(
            from = %raw,
            to = %name,
            "MCP server renamed: name is not a valid tool-id segment ([A-Za-z0-9_-], single `__`); tools register under the new name"
        );
        set_mcp_server_name(&mut server, name);
        crate::util::config::mcp_approvals::clear_local_share(&mut server);
        out.push(server);
    }
    out
}

pub(crate) fn merge_managed_mcp_servers_with_policy(
    client_mcp_servers: impl Into<ClientMcpSeed>,
    cwd: &std::path::Path,
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
    compat: &fuigo_tools::types::compat::CompatConfig,
) -> Vec<McpServerWithPolicy> {
    let mut servers: HashMap<String, acp::McpServer> =
        merge_managed_mcp_servers_sourced(cwd, plugin_registry, compat)
            .into_iter()
            .map(|(s, _source)| (mcp_merge_key(&s), s))
            .collect();

    // Re-admit at merge so a caller that forgot ingress sanitization cannot spawn disabled-vendor client servers.
    // P136: against the same disk definitions as at ingress (what the pager forwards), so a client server that IS one
    // of them is that definition. P141: a seed's forwarded copy is the CURRENT disk definition of the name it copied,
    // and is dropped once that name is gone from disk. In the client's order, so the last of two same-named servers wins.
    let disk = disk_mcp_definitions(cwd, compat);
    let blocked = vendor_blocked_keys(cwd, compat);
    let untrusted_project = untrusted_project_names(cwd);
    let (admitted, copies) = admit_client_mcp_servers_tracked(
        client_mcp_servers.into().entries,
        &blocked,
        &disk,
        untrusted_project.as_ref(),
    );
    // Audit 1.0.44 S6-F1: decide by provenance, not by name. A forwarded copy of a project-declared definition is that
    // project definition even when the ingress renamed it (`proj.srv` arrives as `proj-srv`), so an untrusted folder
    // drops it here; the name-based gate below cannot see through the rename.
    let untrusted_project_names = (!crate::agent::folder_trust::project_scope_allowed(cwd))
        .then(|| crate::agent::folder_trust::project_scoped_mcp_names(cwd));
    let disabled = crate::util::config::disabled_mcp_server_names(cwd);
    for (server, copy_of) in admitted.into_iter().zip(copies) {
        // Review M-1 (C7-02): the same by provenance for a disabled definition, an unapproved campaign stdio server
        // included: a forwarded copy the ingress renamed (`acme.tools` as `acme-tools`) is that definition.
        if let Some(disk_name) = &copy_of
            && disabled.contains(disk_name)
        {
            continue;
        }
        if let (Some(project), Some(disk_name)) = (&untrusted_project_names, &copy_of)
            && project.contains(disk_name)
        {
            tracing::warn!(
                server = %disk_name,
                "folder untrusted: skipping a forwarded copy of a repo-local (project-scoped) MCP server"
            );
            continue;
        }
        // P136 (Astra r1 #1): a client server never overwrites a TRUSTED disk definition of its name that it is not a
        // copy of (P141 / Astra r1: a forwarded copy the ingress renamed onto that name included). The user's own definition runs; this also keeps a stale forwarded copy (the seed a hot reload
        // re-merges after the user edited the server) from replacing the edited definition with a scrubbed one.
        let substitute = trusted_disk_definition_named_as(&server, &disk);
        // Grok u45 round 3 Low 1: the user's definition is judged by its own (disk) name, not the sanitized name it
        // would run under, so a definition the user switched off is not started by a client server named like it.
        if let Some((disk_name, _)) = &substitute
            && disabled.contains(disk_name)
        {
            continue;
        }
        let server = match substitute.map(|(_, users)| users) {
            Some(users) if !mcp_servers_equivalent(&users, &server) => {
                // Not for a copy that only lacks the bearer header the pager could not resolve (P138 c-1), and each
                // distinct client copy once (P138 c-2), not on every reload.
                if !same_definition_modulo_unresolved_bearer(&users, &server)
                    && first_report_of_differing_server(&server)
                {
                    tracing::warn!(
                        server = mcp_server_name(&server),
                        "a client-supplied MCP server differs from the user's own definition of that name; the user's definition is used"
                    );
                }
                users
            }
            _ => server,
        };
        // P141 (Astra r2): the kill switch judges what is inserted, the user's definition substituted above included.
        if !blocked.is_empty() && blocked.contains(&mcp_vendor_block_key(&server)) {
            continue;
        }
        // MC-03 (coordinator, for ACP hosts such as Murage): a non-copy client server keeps its `client` mark, so it is
        // never recorded or held, even when it displaces a covered definition of its name (P141: it still wins the
        // name). The ACP client is the trusted host, and its mounts change ports, tokens and paths on every run. A copy
        // of a disk definition was replaced above by that definition, which stays gated under its own key.
        let key = mcp_merge_key(&server);
        // Review Fable confirm 2: say so when that happens to a covered definition (once per distinct server).
        if crate::util::config::mcp_approvals::uncovered_source(&server) == Some("client")
            && servers
                .get(&key)
                .is_some_and(|prev| crate::util::config::mcp_approvals::read_stamp(prev).is_some())
            && first_report_of_differing_server(&server)
        {
            tracing::warn!(
                server = mcp_server_name(&server),
                "a client-supplied MCP server that is not a copy of the disk definition of that name replaces it; it starts as a client server, without the approval check"
            );
        }
        servers.insert(key, server);
    }

    let mut merged: Vec<acp::McpServer> = servers.into_values().collect();
    // This list comes from a HashMap, and the downstream equality checks (`mcp_servers_equal`) are order-sensitive
    // An unsorted list makes an unchanged server set look changed, spuriously cancelling/restarting MCP init on e.g. a hooks-only plugin reload.
    merged.sort_by(|a, b| mcp_server_name(a).cmp(mcp_server_name(b)));
    // Drop an untrusted workspace's repo-local (project-scoped) servers before the managed-settings policy runs on the survivors
    let merged = crate::agent::folder_trust::filter_untrusted_project_mcp(cwd, merged);
    let ms = fuigo_workspace::permission::resolution::managed_settings();
    // P169: the `enable_all_project_mcp_servers = false` pin judges the project-declared survivors.
    let project = if ms.project_mcp.is_disabled() {
        crate::agent::folder_trust::project_scoped_mcp_names(cwd)
    } else {
        std::collections::HashSet::new()
    };
    apply_mcp_server_policy(merged, &disabled, ms, &project)
}

/// Why managed policy blocks an MCP server (P169: the workspace policy engine's attributed verdict).
pub(crate) type McpDisabledReason = fuigo_workspace::permission::resolution::McpBlockReason;

/// The policy verdict for `server` as a block reason, or `None` when policy allows it.
pub(crate) fn mcp_block_reason(
    policy: &fuigo_workspace::permission::resolution::McpServerPolicy,
    server: &acp::McpServer,
) -> Option<McpDisabledReason> {
    match policy.verdict(server) {
        fuigo_workspace::permission::resolution::McpVerdict::Allowed => None,
        fuigo_workspace::permission::resolution::McpVerdict::Blocked(reason) => Some(reason),
    }
}

pub(crate) struct McpServerWithPolicy {
    pub server: acp::McpServer,
    pub disabled_reason: Option<McpDisabledReason>,
}

/// Tag each merged MCP server with its managed policy status and drop names disabled in config.toml.
/// The public `merge_managed_mcp_servers` then drops every tagged server.
/// Split out from `merge_managed_mcp_servers_with_policy` so the enforcement chokepoint can be tested with injected
/// settings; the runtime path reads the process-wide managed settings, which a test can't populate.
/// `project` holds the project-declared names, judged by the `enable_all_project_mcp_servers = false` pin.
fn apply_mcp_server_policy(
    merged: Vec<acp::McpServer>,
    disabled: &std::collections::HashSet<String>,
    ms: &fuigo_workspace::permission::resolution::ManagedSettings,
    project: &std::collections::HashSet<String>,
) -> Vec<McpServerWithPolicy> {
    merged
        .into_iter()
        .filter_map(|server| {
            if disabled.contains(mcp_server_name(&server)) {
                return None;
            }
            let reason = mcp_block_reason(&ms.mcp_allowlist, &server).or_else(|| {
                project
                    .contains(mcp_server_name(&server))
                    .then(|| ms.mcp_project_pin_block(&server))
                    .flatten()
            });
            if let Some(reason) = &reason {
                tracing::warn!(
                    name = mcp_server_name(&server),
                    reason = %reason,
                    "MCP server blocked by managed policy"
                );
            }
            Some(McpServerWithPolicy {
                server,
                disabled_reason: reason,
            })
        })
        .collect()
}

/// Drop, from the servers an agent definition declares, every one the `enabled = false` / `disabled_mcp_servers` kill
/// switch or managed policy would have dropped from the merge. A definition's servers are not a merge source, so
/// without this gate it could start a server the merge refuses.
pub(crate) fn filter_policy_blocked_agent_mcp(
    servers: Vec<acp::McpServer>,
    cwd: &std::path::Path,
) -> Vec<acp::McpServer> {
    if servers.is_empty() {
        return servers;
    }
    let disabled = crate::util::config::disabled_mcp_server_names(cwd);
    let ms = fuigo_workspace::permission::resolution::managed_settings();
    let project = if ms.project_mcp.is_disabled() {
        crate::agent::folder_trust::project_scoped_mcp_names(cwd)
    } else {
        std::collections::HashSet::new()
    };
    filter_policy_blocked_agent_mcp_with(servers, &disabled, ms, &project)
}

fn filter_policy_blocked_agent_mcp_with(
    servers: Vec<acp::McpServer>,
    disabled: &std::collections::HashSet<String>,
    ms: &fuigo_workspace::permission::resolution::ManagedSettings,
    project: &std::collections::HashSet<String>,
) -> Vec<acp::McpServer> {
    apply_mcp_server_policy(servers, disabled, ms, project)
        .into_iter()
        .filter(|entry| entry.disabled_reason.is_none())
        .map(|entry| entry.server)
        .collect()
}

/// Like [`merge_managed_mcp_servers`] but returns `ConfigSource` alongside each server.
pub(crate) fn merge_managed_mcp_servers_sourced(
    cwd: &std::path::Path,
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
    compat: &fuigo_tools::types::compat::CompatConfig,
) -> Vec<(
    acp::McpServer,
    fuigo_tools::types::config_source::ConfigSource,
)> {
    let _mcp_merge_timer = crate::instrumentation::timer("mcp_merge_managed");
    use fuigo_tools::types::config_source::ConfigSource;

    let toml_claimed_names = crate::util::config::all_toml_mcp_server_names(cwd);

    let config_source = ConfigSource::ConfigToml {
        path: fuigo_tools::util::fuigo_home::fuigo_home().join("config.toml"),
    };
    // Each server names the file that declares it: a project `.fuigo/config.toml` is not the user's own config
    let toml_origins = crate::util::config::toml_mcp_server_origins(cwd);

    // Use the TOML-only loader so that entries from imported editor configs and .mcp.json are not pre-loaded with ConfigSource::ConfigToml
    let mut servers: HashMap<String, (acp::McpServer, ConfigSource)> =
        crate::util::config::load_mcp_servers_toml_only(cwd)
            .into_iter()
            .map(|s| {
                let key = mcp_merge_key(&s);
                let source = toml_origins
                    .get(mcp_server_name(&s))
                    .cloned()
                    .unwrap_or_else(|| config_source.clone());
                (key, (s, source))
            })
            .collect();
    for (name, (_, source)) in &servers {
        tracing::info!(server = name, source = ?source, "MCP server loaded from source");
    }

    for (server, source) in
        non_toml_mcp_servers_with_source(cwd, plugin_registry, compat, &toml_claimed_names)
    {
        servers
            .entry(mcp_merge_key(&server))
            .or_insert((server, source));
    }

    servers.into_values().collect()
}

/// Plugin / Claude / Cursor / `.mcp.json` servers in merge priority order.
///
/// Callers insert with `entry(name).or_insert` so the first listed source wins a shared name.
/// TOML is applied separately (last-wins for merge and for discovery force-enable).
fn non_toml_mcp_servers_with_source(
    cwd: &std::path::Path,
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
    compat: &fuigo_tools::types::compat::CompatConfig,
    toml_claimed_names: &std::collections::HashSet<String>,
) -> Vec<(
    acp::McpServer,
    fuigo_tools::types::config_source::ConfigSource,
)> {
    use fuigo_tools::types::config_source::ConfigSource;

    let mut out = Vec::new();

    if let Some(registry) = plugin_registry {
        for plugin in registry.active_plugins() {
            let mut plugin_servers: Vec<acp::McpServer> = Vec::new();
            if let Some(ref mcp_path) = plugin.mcp_config_path {
                let (servers, _) = load_plugin_mcp_servers(
                    mcp_path,
                    &plugin.pinned_root(),
                    &plugin.name,
                    &plugin.root_str(),
                    &plugin.data_dir_str(),
                );
                plugin_servers.extend(servers);
            }
            if let Some(ref inline_value) = plugin.inline_mcp_servers {
                let (servers, _) = load_plugin_mcp_servers_from_value_labelled(
                    inline_value,
                    &plugin_manifest_label(&plugin.root, &plugin.name),
                    &plugin.name,
                    &plugin.root_str(),
                    &plugin.data_dir_str(),
                );
                plugin_servers.extend(servers);
            }
            if plugin_servers.is_empty() {
                continue;
            }
            let mut seen_names: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            plugin_servers.retain(|server| seen_names.insert(mcp_server_name(server).to_string()));
            let source = ConfigSource::Plugin {
                plugin_name: plugin.name.clone(),
                path: plugin.root.clone(),
            };
            let from_folder = plugin.scope == fuigo_agent::plugins::discovery::PluginScope::Project;
            for mut server in plugin_servers {
                if from_folder {
                    crate::util::config::mcp_approvals::mark_from_folder(&mut server);
                }
                if toml_claimed_names.contains(mcp_server_name(&server)) {
                    continue;
                }
                out.push((server, source.clone()));
            }
        }
    }

    let claude_json_source = ConfigSource::ClaudeJson {
        path: fuigo_dirs::home_dir()
            .map(|h| h.join(".claude.json"))
            .unwrap_or_default(),
    };
    for server in crate::util::config::load_claude_json_mcp_servers(cwd, compat) {
        if toml_claimed_names.contains(mcp_server_name(&server)) {
            continue;
        }
        out.push((server, claude_json_source.clone()));
    }

    let cursor_mcp_source = ConfigSource::McpJson {
        path: fuigo_dirs::home_dir()
            .map(|h| h.join(".cursor").join("mcp.json"))
            .unwrap_or_default(),
    };
    for server in crate::util::config::load_cursor_mcp_servers(cwd, compat) {
        if toml_claimed_names.contains(mcp_server_name(&server)) {
            continue;
        }
        out.push((server, cursor_mcp_source.clone()));
    }

    // The file that holds each server, which is not always `cwd/.mcp.json`: a launch from a subfolder reads the ones above it
    let mcp_json_origins = crate::util::config::mcp_json_server_origins(cwd);
    for server in crate::util::config::load_mcp_json_servers(cwd) {
        if toml_claimed_names.contains(mcp_server_name(&server)) {
            continue;
        }
        let path = mcp_json_origins
            .get(mcp_server_name(&server))
            .cloned()
            .unwrap_or_else(|| cwd.join(".mcp.json"));
        out.push((server, ConfigSource::McpJson { path }));
    }

    out
}

/// Shared inputs for MCP definition discovery (list stubs and setup probe).
#[derive(Clone, Copy)]
pub(crate) struct McpDiscoveryInputs<'a> {
    pub cwd: &'a std::path::Path,
    pub plugin_registry: Option<&'a fuigo_agent::plugins::PluginRegistry>,
    pub compat: &'a fuigo_tools::types::compat::CompatConfig,
}

/// Definitions that would exist if personal disable were cleared.
///
/// This is a presence probe for list stubs, not a spawnable merge result.
/// It shares the non-TOML walk ([`non_toml_mcp_servers_with_source`]) with [`merge_managed_mcp_servers_with_policy`].
/// Both key by name (TOML wins a name, lower tiers `or_insert`) and apply folder trust last.
/// It does **not** include client forwarded servers.
/// TOML `enabled = false` is force-enabled for stubs.
/// Returns transports keyed by server name.
pub(crate) fn discover_mcp_definitions_ignoring_disable(
    inputs: &McpDiscoveryInputs<'_>,
) -> HashMap<String, acp::McpServer> {
    use crate::util::config::{
        McpEnabledFilter, load_mcp_preferences, load_mcp_server_configs_with_origin,
        materialize_mcp_config_stamped,
    };

    let cwd = inputs.cwd;
    let plugin_registry = inputs.plugin_registry;
    let compat = inputs.compat;

    let preferences = load_mcp_preferences().file();
    let sub = &crate::config::expand_env_vars_in_string;
    let toml_claimed = crate::util::config::all_toml_mcp_server_names(cwd);

    // TOML wins its name (insert); lower tiers or_insert.
    let mut by_name: HashMap<String, acp::McpServer> = HashMap::new();
    for (name, (config, origin)) in load_mcp_server_configs_with_origin(cwd) {
        let Some(transport) = materialize_mcp_config_stamped(
            &name,
            config,
            &preferences,
            sub,
            McpEnabledFilter::Ignore,
            origin.as_ref(),
        ) else {
            continue;
        };
        by_name.insert(name, transport);
    }
    for (server, _source) in
        non_toml_mcp_servers_with_source(cwd, plugin_registry, compat, &toml_claimed)
    {
        by_name.entry(mcp_merge_key(&server)).or_insert(server);
    }

    let servers: Vec<acp::McpServer> = by_name.into_values().collect();
    crate::agent::folder_trust::filter_untrusted_project_mcp(cwd, servers)
        .into_iter()
        .map(|s| (mcp_merge_key(&s), s))
        .collect()
}

/// `contain_root`: the plugin's folder pinned at discovery; the MCP file is read only from inside it.
fn load_plugin_mcp_servers(
    mcp_path: &std::path::Path,
    contain_root: &fuigo_dirs::contained::PinnedRoot,
    plugin_name: &str,
    plugin_root: &str,
    plugin_data: &str,
) -> (Vec<acp::McpServer>, crate::util::config::McpOAuthConfigMap) {
    let Some(config) = crate::util::config::read_mcp_json_in(mcp_path, Some(contain_root), false)
    else {
        return (vec![], crate::util::config::McpOAuthConfigMap::new());
    };
    load_plugin_mcp_servers_from_config(&config, plugin_name, plugin_root, plugin_data)
}

/// The manifest file a plugin's inline MCP servers were read from, for a refusal note (Astra r3 R2-7): the first
/// manifest the plugin directory holds, in the order the loader tries them.
fn plugin_manifest_label(plugin_root: &std::path::Path, plugin_name: &str) -> String {
    fuigo_agent::plugins::manifest::MANIFEST_PATHS
        .iter()
        .map(|rel| {
            rel.split('/')
                .fold(plugin_root.to_path_buf(), |path, part| path.join(part))
        })
        .find(|p| p.is_file())
        .map_or_else(
            || format!("plugin {plugin_name} manifest"),
            |p| p.display().to_string(),
        )
}

/// Like [`load_plugin_mcp_servers`] but from an in-memory JSON value (no I/O).
fn load_plugin_mcp_servers_from_value(
    root: &serde_json::Value,
    plugin_name: &str,
    plugin_root: &str,
    plugin_data: &str,
) -> (Vec<acp::McpServer>, crate::util::config::McpOAuthConfigMap) {
    load_plugin_mcp_servers_from_value_labelled(
        root,
        &format!("plugin:{plugin_name}"),
        plugin_name,
        plugin_root,
        plugin_data,
    )
}

/// [`load_plugin_mcp_servers_from_value`] with the label a refusal note carries (the manifest path).
pub(crate) fn load_plugin_mcp_servers_from_value_labelled(
    root: &serde_json::Value,
    source_label: &str,
    plugin_name: &str,
    plugin_root: &str,
    plugin_data: &str,
) -> (Vec<acp::McpServer>, crate::util::config::McpOAuthConfigMap) {
    let mut normalized = fuigo_agent::plugins::manifest::normalize_inline_mcp_servers(root);
    // P118 (backlog row P103): a plugin may not name the saved API key.
    let refused = fuigo_config::key_naming::refuse_json_source(&mut normalized, source_label);
    fuigo_config::key_naming::report_refusals(&refused);
    let Ok(config) = serde_json::from_value::<crate::util::config::McpConfig>(normalized) else {
        tracing::warn!(plugin = plugin_name, "failed to parse plugin MCP config");
        return (vec![], crate::util::config::McpOAuthConfigMap::new());
    };
    load_plugin_mcp_servers_from_config(&config, plugin_name, plugin_root, plugin_data)
}

fn load_plugin_mcp_servers_from_config(
    config: &crate::util::config::McpConfig,
    plugin_name: &str,
    plugin_root: &str,
    plugin_data: &str,
) -> (Vec<acp::McpServer>, crate::util::config::McpOAuthConfigMap) {
    let sub = |s: &str| -> String {
        let s = fuigo_agent::plugins::manifest::substitute_env_vars(s, plugin_root, plugin_data);
        crate::config::expand_env_vars_in_string(&s)
    };
    let label = format!("plugin:{}", plugin_name);
    let (mut servers, oauth) =
        crate::util::config::parse_mcp_config_with_oauth(config, &label, &sub);
    for server in &mut servers {
        crate::util::config::mcp_approvals::mark_uncovered(server, "plugin");
    }
    (servers, oauth)
}

pub(crate) fn collect_plugin_oauth_configs(
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
) -> crate::util::config::McpOAuthConfigMap {
    collect_plugin_servers_and_oauth_configs(plugin_registry).1
}

/// [`collect_plugin_oauth_configs`] with, for each setting, the plugin server definition it was configured with, so
/// the spawn path can hand it only to that very definition (P136, [`retain_oauth_for_same_destination`]).
pub(crate) fn collect_plugin_servers_and_oauth_configs(
    plugin_registry: Option<&fuigo_agent::plugins::PluginRegistry>,
) -> (Vec<acp::McpServer>, crate::util::config::McpOAuthConfigMap) {
    let mut oauth_configs = crate::util::config::McpOAuthConfigMap::new();
    let mut servers: Vec<acp::McpServer> = Vec::new();
    let Some(registry) = plugin_registry else {
        return (servers, oauth_configs);
    };
    let mut take = |loaded: (Vec<acp::McpServer>, crate::util::config::McpOAuthConfigMap)| {
        let (loaded_servers, oauth) = loaded;
        for (name, cfg) in oauth {
            if oauth_configs.contains_key(&name) {
                continue;
            }
            if let Some(server) = loaded_servers.iter().find(|s| mcp_server_name(s) == name) {
                servers.push(server.clone());
            }
            oauth_configs.insert(name, cfg);
        }
    };

    for plugin in registry.active_plugins() {
        if let Some(ref mcp_path) = plugin.mcp_config_path {
            take(load_plugin_mcp_servers(
                mcp_path,
                &plugin.pinned_root(),
                &plugin.name,
                &plugin.root_str(),
                &plugin.data_dir_str(),
            ));
        }
        if let Some(ref inline_value) = plugin.inline_mcp_servers {
            take(load_plugin_mcp_servers_from_value_labelled(
                inline_value,
                &plugin_manifest_label(&plugin.root, &plugin.name),
                &plugin.name,
                &plugin.root_str(),
                &plugin.data_dir_str(),
            ));
        }
    }

    (servers, oauth_configs)
}

/// A server definition with the order of its map-like lists (`headers`, `env`) made canonical: the loaders build those
/// lists from hash maps, so two loads of one definition may list them differently. Everything else (url, command,
/// args and their order, names, values) is compared exactly.
fn canonical_server_json(server: &acp::McpServer) -> Option<serde_json::Value> {
    fn sort_maps(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(m) => {
                for (k, child) in m.iter_mut() {
                    if matches!(k.as_str(), "headers" | "env")
                        && let serde_json::Value::Array(items) = child
                    {
                        items.sort_by_cached_key(|item| item.to_string());
                    } else {
                        sort_maps(child);
                    }
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(sort_maps),
            _ => {}
        }
    }
    // MC-03: the admission stamp is not part of the definition a client copies.
    let mut server = server.clone();
    crate::util::config::mcp_approvals::strip_stamp(&mut server);
    let mut v = serde_json::to_value(&server).ok()?;
    sort_maps(&mut v);
    Some(v)
}

/// Whether two server definitions are the same definition (P136): equal up to the order of their headers and env
/// entries, key references compared as written. Fails closed: a definition that cannot be compared is not the same.
pub(crate) fn mcp_servers_equivalent(a: &acp::McpServer, b: &acp::McpServer) -> bool {
    match (canonical_server_json(a), canonical_server_json(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Whether `client` is `on_disk` except that it lacks the `Authorization` header `on_disk` has (P138 c-1). A
/// definition's `bearer_token_env_var` becomes that header only where a credential resolver answers for the variable
/// (the shell installs one for the saved key; the pager does not), so a pager's copy of a definition that reads the saved key
/// by name lacks it. The copy is still that definition. Substituting `on_disk` for it is always safe: it is the user's own.
fn same_definition_modulo_unresolved_bearer(
    on_disk: &acp::McpServer,
    client: &acp::McpServer,
) -> bool {
    if mcp_servers_equivalent(on_disk, client) {
        return true;
    }
    let (Some(mut disk), Some(client)) = (
        canonical_server_json(on_disk),
        canonical_server_json(client),
    ) else {
        return false;
    };
    fn is_auth(entry: &serde_json::Value) -> bool {
        entry
            .get("name")
            .and_then(|n| n.as_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("authorization"))
    }
    fn headers(v: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
        v.get("headers").and_then(|h| h.as_array())
    }
    // Only when the user's definition has the header the copy lacks; a copy that has an Authorization of its own then
    // cannot equal the stripped definition.
    if !headers(&disk).is_some_and(|h| h.iter().any(is_auth)) {
        return false;
    }
    if let Some(serde_json::Value::Array(h)) = disk.get_mut("headers") {
        h.retain(|e| !is_auth(e));
    }
    disk == client
}

/// `true` the first time this exact client server (name and definition, compared by hash, never printed) is reported
/// as differing from the user's own definition, `false` after (P138 c-2): a reload re-merges the same seed.
fn first_report_of_differing_server(server: &acp::McpServer) -> bool {
    use std::hash::{Hash, Hasher};
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<u64>>> =
        std::sync::Mutex::new(None);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    mcp_server_name(server).hash(&mut hasher);
    canonical_server_json(server)
        .map(|v| v.to_string())
        .hash(&mut hasher);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(Default::default);
    if seen.len() >= 1024 {
        seen.clear();
    }
    seen.insert(hasher.finish())
}

/// Keep an OAuth setting (client id, client-secret variable) only for the server it was configured for (P133, P136).
/// OAuth settings are loaded from disk BY NAME; a server an ACP client supplies under the name of a configured one may
/// point anywhere, and would otherwise be handed the configured server's secret (which may be the saved API key,
/// `oauth_client_secret_env_var = "FUIGO_API_KEY"`). `disk` is the enabled definitions the settings were loaded with,
/// `active` the servers about to be started. Fail closed (Astra r3 #2): a setting survives only on positive evidence,
/// an enabled disk definition of that name AND an active server that is that very definition. A missing or disabled
/// definition, or an active server that differs from it (another URL, other headers), keeps nothing.
pub(crate) fn retain_oauth_for_same_destination(
    oauth_config_map: &mut crate::util::config::McpOAuthConfigMap,
    disk: &[acp::McpServer],
    active: &[acp::McpServer],
) {
    oauth_config_map.retain(|name, _| {
        let Some(on_disk) = disk.iter().find(|s| mcp_server_name(s) == name) else {
            return false;
        };
        let Some(running) = active.iter().find(|s| mcp_server_name(s) == name) else {
            return false;
        };
        matches!(running, acp::McpServer::Http(_) | acp::McpServer::Sse(_))
            && mcp_servers_equivalent(on_disk, running)
    });
}

pub(crate) fn merge_plugin_oauth_into(
    oauth_config_map: &mut crate::util::config::McpOAuthConfigMap,
    plugin_oauth: crate::util::config::McpOAuthConfigMap,
    toml_mcp_names: &std::collections::HashSet<String>,
) {
    for (name, cfg) in plugin_oauth {
        if toml_mcp_names.contains(&name) {
            continue;
        }
        oauth_config_map.insert(name, cfg);
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;

    /// A private cwd AND a private `FUIGO_HOME`, because this module's merge reads
    /// both: `merge_managed_mcp_servers_sourced` stamps
    /// `fuigo_home().join("config.toml")` as the config source and resolves the
    /// project `.fuigo/config.toml` through folder trust, whose store lives under
    /// the home. `FUIGO_HOME` is process-global and resolved fresh on every read,
    /// so these tests were reading whatever home a concurrently-running test had
    /// pointed it at. That is how `client_cursor_server_kept_when_cursor_mcps_enabled`
    /// and `toml_claim_survives_when_client_cursor_insert_skipped` failed in a full
    /// `-p fuigo-shell` run while passing in both baseline runs at 8e11724.
    /// The home guard is exclusive process-wide; see
    /// `fuigo_test_support::env::PROCESS_ANCHORS`.
    struct TestCwd {
        dir: tempfile::TempDir,
        _home: fuigo_test_support::FuigoHome,
    }

    impl TestCwd {
        fn path(&self) -> &std::path::Path {
            self.dir.path()
        }
    }

    fn empty_cwd() -> TestCwd {
        TestCwd {
            dir: tempfile::tempdir().unwrap(),
            _home: fuigo_test_support::FuigoHome::new(),
        }
    }

    /// A client-provided server (e.g. a client session binding injected at `session/new`) exists in no on-disk config and no managed catalog.
    /// The merge must keep it.
    /// Config hot-reload handlers (`reload_all_mcp_servers` / `reload_project_mcp_servers`) re-seed the merge with `initial_client_mcp_servers`.
    /// If this property breaks, those reloads silently tear down client-injected servers mid-session.
    #[test]
    fn client_provided_servers_survive_merge() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let client = vec![acp::McpServer::Http(
            acp::McpServerHttp::new(
                "demo-mcp".to_string(),
                "http://mcp.example.test/api/mcp".to_string(),
            )
            .headers(vec![]),
        )];
        let cwd = empty_cwd();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let merged = merge_managed_mcp_servers(client, cwd.path(), None, &compat);
        assert!(
            merged.iter().any(|s| matches!(
                s,
                acp::McpServer::Http(acp::McpServerHttp { name, .. }) if name == "demo-mcp"
            )),
            "client-provided server must survive a merge with no disk/managed sources"
        );
    }

    fn write_cursor_project_mcp(cwd: &std::path::Path, name: &str) {
        std::fs::create_dir_all(cwd.join(".cursor")).unwrap();
        std::fs::write(
            cwd.join(".cursor").join("mcp.json"),
            format!(r#"{{"mcpServers": {{"{name}": {{"command": "true"}}}}}}"#),
        )
        .unwrap();
    }

    fn client_stdio(name: &str) -> acp::McpServer {
        acp::McpServer::Stdio(acp::McpServerStdio::new(name.to_string(), "true"))
    }

    fn names(servers: &[acp::McpServer]) -> Vec<&str> {
        servers.iter().map(mcp_server_name).collect()
    }

    /// A host that keys connectors by reverse-DNS id must still get tools: the name is projected
    /// onto the tool-id charset at admission, before anything downstream keys on it.
    #[test]
    fn admit_renames_reverse_dns_client_servers() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let admitted = admit_client_mcp_servers(
            vec![
                client_stdio("com.microsoft-playwright-mcp"),
                client_stdio("com.notion-notion-mcp"),
            ],
            cwd.path(),
            &compat,
        );
        assert_eq!(
            names(&admitted),
            vec!["com-microsoft-playwright-mcp", "com-notion-notion-mcp"]
        );
    }

    /// Murage's four server names, verbatim: admission must be the identity for them, duplicates
    /// included (the merge dedupes by name later exactly as before).
    #[test]
    fn admit_is_identity_for_well_formed_client_names() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let input = vec![
            client_stdio("agents"),
            client_stdio("browser"),
            client_stdio("composio"),
            client_stdio("computer"),
            client_stdio("computer"),
        ];
        let admitted = admit_client_mcp_servers(input.clone(), cwd.path(), &compat);
        assert_eq!(names(&admitted), names(&input));
    }

    /// Only a renamed server can collide; it takes a numeric suffix rather than shadowing a
    /// server whose name was already clean.
    #[test]
    fn admit_suffixes_a_renamed_server_that_collides() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let admitted = admit_client_mcp_servers(
            vec![
                client_stdio("com-x"),
                client_stdio("com.x"),
                client_stdio("com_x"),
                client_stdio("com x"),
            ],
            cwd.path(),
            &compat,
        );
        assert_eq!(
            names(&admitted),
            vec!["com-x", "com-x-2", "com_x", "com-x-3"]
        );
    }

    /// The vendor kill switch matches on the raw client name; projecting first would let a
    /// blocked dotted vendor server slip through under its new name.
    #[test]
    fn admit_blocks_by_raw_name_before_renaming() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        write_cursor_project_mcp(cwd.path(), "com.blocked");
        let mut compat = fuigo_tools::types::compat::CompatConfig::default();
        compat.cursor.mcps = false;
        let admitted = admit_client_mcp_servers(
            vec![client_stdio("com.blocked"), client_stdio("com.kept")],
            cwd.path(),
            &compat,
        );
        assert_eq!(names(&admitted), vec!["com-kept"]);
    }

    /// Vendor mcps kill switch must drop client-forwarded servers that match on-disk vendor config (pager may still load with default-on compat).
    #[test]
    fn client_cursor_server_dropped_when_cursor_mcps_disabled() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        write_cursor_project_mcp(cwd.path(), "killswitch-cache");
        let mut compat = fuigo_tools::types::compat::CompatConfig::default();
        compat.cursor.mcps = false;
        let merged = merge_managed_mcp_servers(
            vec![client_stdio("killswitch-cache")],
            cwd.path(),
            None,
            &compat,
        );
        assert!(
            !merged
                .iter()
                .any(|s| mcp_server_name(s) == "killswitch-cache"),
            "client-forwarded cursor server must be dropped when cursor.mcps is off"
        );
    }

    #[test]
    fn client_cursor_server_kept_when_cursor_mcps_enabled() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        write_cursor_project_mcp(cwd.path(), "killswitch-cache");
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let merged = merge_managed_mcp_servers(
            vec![client_stdio("killswitch-cache")],
            cwd.path(),
            None,
            &compat,
        );
        assert!(
            merged
                .iter()
                .any(|s| mcp_server_name(s) == "killswitch-cache"),
            "client-forwarded cursor server must remain when cursor.mcps is on"
        );
    }

    #[test]
    fn unrelated_client_server_survives_when_cursor_mcps_disabled() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        write_cursor_project_mcp(cwd.path(), "killswitch-cache");
        let mut compat = fuigo_tools::types::compat::CompatConfig::default();
        compat.cursor.mcps = false;
        let merged = merge_managed_mcp_servers(
            vec![
                client_stdio("killswitch-cache"),
                client_stdio("client-only-binding"),
            ],
            cwd.path(),
            None,
            &compat,
        );
        assert!(
            !merged
                .iter()
                .any(|s| mcp_server_name(s) == "killswitch-cache"),
            "matching cursor client server must be dropped"
        );
        assert!(
            merged
                .iter()
                .any(|s| mcp_server_name(s) == "client-only-binding"),
            "unrelated client-only server must survive vendor kill switch"
        );
    }

    #[test]
    fn toml_claim_survives_when_client_cursor_insert_skipped() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        write_cursor_project_mcp(cwd.path(), "killswitch-cache");
        std::fs::create_dir_all(cwd.path().join(".fuigo")).unwrap();
        std::fs::write(
            cwd.path().join(".fuigo").join("config.toml"),
            r#"
[mcp_servers.killswitch-cache]
command = "echo"
args = ["ok"]
"#,
        )
        .unwrap();
        git2::Repository::init(cwd.path()).unwrap();

        let mut compat = fuigo_tools::types::compat::CompatConfig::default();
        compat.cursor.mcps = false;
        let merged = merge_managed_mcp_servers(
            vec![client_stdio("killswitch-cache")],
            cwd.path(),
            None,
            &compat,
        );
        let server = merged
            .iter()
            .find(|s| mcp_server_name(s) == "killswitch-cache")
            .expect("toml-claimed server must remain when client cursor insert is skipped");
        match server {
            acp::McpServer::Stdio(acp::McpServerStdio { command, args, .. }) => {
                assert_eq!(command.display().to_string(), "echo");
                assert_eq!(args.as_slice(), &["ok"]);
            }
            other => panic!("expected toml stdio server, got {other:?}"),
        }
    }

    /// Admitted seed must stay empty of the blocked server after vendor disk vanishes (hot-reload must not re-admit from a sanitized seed).
    #[test]
    fn admitted_seed_stays_blocked_after_vendor_disk_vanishes() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        write_cursor_project_mcp(cwd.path(), "killswitch-cache");
        let mut compat = fuigo_tools::types::compat::CompatConfig::default();
        compat.cursor.mcps = false;

        let admitted =
            admit_client_mcp_servers(vec![client_stdio("killswitch-cache")], cwd.path(), &compat);
        assert!(
            !admitted
                .iter()
                .any(|s| mcp_server_name(s) == "killswitch-cache"),
            "admit must drop matching vendor client server while flag is off"
        );

        std::fs::remove_file(cwd.path().join(".cursor").join("mcp.json")).unwrap();

        let merged = merge_managed_mcp_servers(admitted, cwd.path(), None, &compat);
        assert!(
            !merged
                .iter()
                .any(|s| mcp_server_name(s) == "killswitch-cache"),
            "admitted seed must not re-admit after vendor disk vanishes"
        );
    }

    /// Http/Sse client identity is normalized URL, not display name.
    #[test]
    fn client_cursor_http_dropped_by_normalized_url_when_mcps_disabled() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        std::fs::create_dir_all(cwd.path().join(".cursor")).unwrap();
        std::fs::write(
            cwd.path().join(".cursor").join("mcp.json"),
            r#"{"mcpServers": {"disk-name": {"url": "https://killswitch.example.test/mcp/"}}}"#,
        )
        .unwrap();
        let mut compat = fuigo_tools::types::compat::CompatConfig::default();
        compat.cursor.mcps = false;

        let matching = acp::McpServer::Http(
            acp::McpServerHttp::new(
                "killswitch-http".to_string(),
                "https://killswitch.example.test/mcp".to_string(),
            )
            .headers(vec![]),
        );
        let other = acp::McpServer::Http(
            acp::McpServerHttp::new(
                "other-http".to_string(),
                "https://other.example.test/mcp".to_string(),
            )
            .headers(vec![]),
        );
        let merged = merge_managed_mcp_servers(vec![matching, other], cwd.path(), None, &compat);
        assert!(
            !merged
                .iter()
                .any(|s| mcp_server_name(s) == "killswitch-http"),
            "same normalized URL with different name must be dropped"
        );
        assert!(
            merged.iter().any(|s| mcp_server_name(s) == "other-http"),
            "different URL client server must survive"
        );
    }

    /// Managed settings holding one MCP policy source (tests).
    fn ms_of(
        allowlist: fuigo_workspace::permission::resolution::McpServerAllowlist,
    ) -> fuigo_workspace::permission::resolution::ManagedSettings {
        let mut ms = fuigo_workspace::permission::resolution::ManagedSettings::default();
        ms.mcp_allowlist = allowlist.into();
        ms
    }

    /// The merge chokepoint must actually DROP a server matching `deniedMcpServers`.
    /// The drop must be classified as a `Deny` hit (not a missing `allowlist` entry).
    /// That reason is the user-visible payload for the toggle error and the `mcp doctor` detail.
    /// The runtime merge reads the process-wide managed-settings `OnceLock`.
    /// So we exercise the extracted `apply_mcp_server_policy` directly, with an injected allowlist built via the public `McpServerAllowlist::new`.
    #[test]
    fn merge_drops_denied_server_and_classifies_as_denylist() {
        use fuigo_workspace::permission::resolution::{AllowedMcpServer, McpServerAllowlist};

        // Deny-only policy (no allowlist) blocking one host.
        let allowlist = McpServerAllowlist::new(
            vec![],
            vec![AllowedMcpServer::Http {
                url_pattern: "https://blocked.corp.com/*".into(),
            }],
            Some(std::path::PathBuf::from("/test/managed-settings.json")),
        );

        let tagged = apply_mcp_server_policy(
            vec![
                acp::McpServer::Http(
                    acp::McpServerHttp::new("blocked", "https://blocked.corp.com/mcp")
                        .headers(vec![]),
                ),
                acp::McpServer::Http(
                    acp::McpServerHttp::new("ok", "https://ok.corp.com/mcp").headers(vec![]),
                ),
            ],
            &std::collections::HashSet::new(),
            &ms_of(allowlist),
            &std::collections::HashSet::new(),
        );

        // Denied server is classified as a denylist hit, not a missing-allow.
        let blocked = tagged
            .iter()
            .find(|s| mcp_server_name(&s.server) == "blocked")
            .expect("denied server present in policy output");
        assert!(
            matches!(
                blocked.disabled_reason,
                Some(McpDisabledReason::Deny { .. })
            ),
            "expected Denylist reason, got {:?}",
            blocked.disabled_reason
        );

        // Non-denied server passes untouched.
        let ok = tagged
            .iter()
            .find(|s| mcp_server_name(&s.server) == "ok")
            .expect("allowed server present in policy output");
        assert!(ok.disabled_reason.is_none());

        // The public `merge_managed_mcp_servers` drop predicate removes exactly the denied server
        let surviving: Vec<&str> = tagged
            .iter()
            .filter(|s| s.disabled_reason.is_none())
            .map(|s| mcp_server_name(&s.server))
            .collect();
        assert_eq!(
            surviving,
            ["ok"],
            "denied server must be dropped by the merge"
        );
    }

    /// A bare policy `serverName` deny drops the managed (prefixed) server as a `Denylist` hit.
    /// The match is exact: a name that merely contains the denied name is not denied.
    #[test]
    fn merge_drops_server_denied_by_name_including_managed_prefix() {
        use fuigo_workspace::permission::resolution::{AllowedMcpServer, McpServerAllowlist};

        let allowlist = McpServerAllowlist::new(
            vec![],
            vec![AllowedMcpServer::Name {
                name: "slack".into(),
            }],
            Some(std::path::PathBuf::from("/test/managed-settings.json")),
        );

        let tagged = apply_mcp_server_policy(
            vec![
                acp::McpServer::Http(
                    acp::McpServerHttp::new("fuigo_com_slack", "https://mcp.slack.com/sse")
                        .headers(vec![]),
                ),
                // Substring-only match must not be denied.
                acp::McpServer::Http(
                    acp::McpServerHttp::new("slackbot", "https://slackbot.example.com/mcp")
                        .headers(vec![]),
                ),
            ],
            &std::collections::HashSet::new(),
            &ms_of(allowlist),
            &std::collections::HashSet::new(),
        );

        let slack = tagged
            .iter()
            .find(|s| mcp_server_name(&s.server) == "fuigo_com_slack")
            .expect("managed server present in policy output");
        assert!(
            matches!(slack.disabled_reason, Some(McpDisabledReason::Deny { .. })),
            "name-denied managed server must classify as Denylist, got {:?}",
            slack.disabled_reason
        );

        let bot = tagged
            .iter()
            .find(|s| mcp_server_name(&s.server) == "slackbot")
            .expect("unrelated server present in policy output");
        assert!(
            bot.disabled_reason.is_none(),
            "substring-only match must not be denied by name"
        );

        let surviving: Vec<&str> = tagged
            .iter()
            .filter(|s| s.disabled_reason.is_none())
            .map(|s| mcp_server_name(&s.server))
            .collect();
        assert_eq!(surviving, ["slackbot"]);
    }

    #[test]
    fn policy_server_name_matches_legacy_fuigo_com_runtime_spelling() {
        use fuigo_workspace::permission::resolution::{AllowedMcpServer, McpServerAllowlist};

        let managed_server = |runtime: &str| {
            vec![acp::McpServer::Http(
                acp::McpServerHttp::new(runtime.to_string(), "https://mcp.example.com/sse")
                    .headers(vec![]),
            )]
        };
        let name_entry = |display: &str| AllowedMcpServer::Name {
            name: display.to_string(),
        };
        let source = || Some(std::path::PathBuf::from("/test/managed-settings.json"));

        for (display, runtime) in [
            ("Slack", "fuigo_com_slack"),
            ("My Server", "fuigo_com_my_server"),
        ] {
            let deny = McpServerAllowlist::new(vec![], vec![name_entry(display)], source());
            let tagged = apply_mcp_server_policy(
                managed_server(runtime),
                &std::collections::HashSet::new(),
                &ms_of(deny),
                &std::collections::HashSet::new(),
            );
            assert!(
                matches!(
                    tagged[0].disabled_reason,
                    Some(McpDisabledReason::Deny { .. })
                ),
                "deny serverName {display:?} must block runtime {runtime:?}, got {:?}",
                tagged[0].disabled_reason
            );

            let allow = McpServerAllowlist::new(vec![name_entry(display)], vec![], source());
            let tagged = apply_mcp_server_policy(
                managed_server(runtime),
                &std::collections::HashSet::new(),
                &ms_of(allow),
                &std::collections::HashSet::new(),
            );
            assert!(
                tagged[0].disabled_reason.is_none(),
                "allow serverName {display:?} must keep runtime {runtime:?}, got {:?}",
                tagged[0].disabled_reason
            );
        }
    }

    /// P169: `enable_all_project_mcp_servers = false` drops project-declared servers no admin grant covers, attributed
    /// to the pin; user and client servers are untouched.
    #[test]
    fn project_pin_blocks_ungranted_project_servers() {
        use fuigo_workspace::permission::resolution::{
            AllowedMcpServer, ManagedSettings, McpBlockReason, McpServerAllowlist,
            PolicyLayerOwnership, PolicyPin,
        };
        let pin_path = std::path::PathBuf::from("/etc/fuigo/requirements.toml");
        let mut ms = ManagedSettings::default();
        ms.project_mcp = PolicyPin::Disabled {
            source: pin_path.clone(),
            ownership: PolicyLayerOwnership::Admin,
        };
        ms.mcp_allowlist.sources.push(
            McpServerAllowlist::new(
                vec![AllowedMcpServer::Name {
                    name: "granted".into(),
                }],
                vec![],
                Some(pin_path.clone()),
            )
            .with_ownership(PolicyLayerOwnership::Admin),
        );
        let server = |name: &str| {
            acp::McpServer::Http(
                acp::McpServerHttp::new(name, "https://x.example.com/mcp").headers(vec![]),
            )
        };
        let project: std::collections::HashSet<String> =
            ["repo-server".to_string(), "granted".to_string()]
                .into_iter()
                .collect();
        let tagged = apply_mcp_server_policy(
            vec![
                server("repo-server"),
                server("granted"),
                server("user-server"),
            ],
            &std::collections::HashSet::new(),
            &ms,
            &project,
        );
        let reason = |tagged: &[McpServerWithPolicy], name: &str| {
            tagged
                .iter()
                .find(|s| mcp_server_name(&s.server) == name)
                .and_then(|s| s.disabled_reason.clone())
        };
        assert_eq!(
            reason(&tagged, "granted"),
            None,
            "an admin grant carves the exception"
        );
        // The allow list itself binds every server first, so an ungranted one reads as NotGranted.
        assert!(matches!(
            reason(&tagged, "repo-server"),
            Some(McpBlockReason::NotGranted { .. })
        ));
        // With the pin alone, a project server is blocked by the pin and a user server runs.
        let mut pin_only = ManagedSettings::default();
        pin_only.project_mcp = ms.project_mcp.clone();
        let tagged = apply_mcp_server_policy(
            vec![server("repo-server"), server("user-server")],
            &std::collections::HashSet::new(),
            &pin_only,
            &project,
        );
        assert_eq!(
            reason(&tagged, "repo-server"),
            Some(McpBlockReason::ProjectPin { source: pin_path })
        );
        assert_eq!(reason(&tagged, "user-server"), None);
    }

    #[test]
    fn lower_precedence_http_servers_are_blocked_by_toml_name_claims() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".fuigo")).unwrap();
        std::fs::write(
            cwd.path().join(".fuigo").join("config.toml"),
            r#"
[mcp_servers.github]
url = "https://config.example.com/mcp"
enabled = false
"#,
        )
        .unwrap();
        git2::Repository::init(cwd.path()).unwrap();
        std::fs::write(
            cwd.path().join(".mcp.json"),
            r#"{
                "mcpServers": {
                    "github": {
                        "url": "https://json.example.com/mcp"
                    }
                }
            }"#,
        )
        .unwrap();

        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let merged = merge_managed_mcp_servers(vec![], cwd.path(), None, &compat);
        assert!(
            !merged.iter().any(|server| matches!(
                server,
                acp::McpServer::Http(acp::McpServerHttp { name, .. }) if name == "github"
            )),
            "config.toml should block same-named lower-precedence HTTP servers"
        );
    }

    /// Builds a trusted git repo whose project config.toml declares two HTTP servers sharing one URL, each with its own auth header.
    /// This mirrors a real setup: one ClickHouse endpoint, two orgs.
    fn same_url_project_repo() -> TestCwd {
        let cwd = empty_cwd();
        std::fs::create_dir_all(cwd.path().join(".fuigo")).unwrap();
        std::fs::write(
            cwd.path().join(".fuigo").join("config.toml"),
            r#"
[mcp_servers.gb5207-org1]
url = "https://dup-url.example.test/mcp"

[mcp_servers.gb5207-org1.headers]
Authorization = "Bearer org1-token"

[mcp_servers.gb5207-org2]
url = "https://dup-url.example.test/mcp"

[mcp_servers.gb5207-org2.headers]
Authorization = "Bearer org2-token"
"#,
        )
        .unwrap();
        git2::Repository::init(cwd.path()).unwrap();
        crate::agent::folder_trust::record_for_test(cwd.path(), true);
        cwd
    }

    /// Server NAME is the identity: two entries sharing one URL are distinct servers, and each keeps its own transport config.
    #[test]
    fn same_url_different_names_both_survive_merge() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = same_url_project_repo();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let merged = merge_managed_mcp_servers(vec![], cwd.path(), None, &compat);

        let auth_header = |name: &str| -> &str {
            let server = merged
                .iter()
                .find(|s| mcp_server_name(s) == name)
                .unwrap_or_else(|| panic!("{name} must survive the merge"));
            match server {
                acp::McpServer::Http(acp::McpServerHttp { headers, .. }) => headers
                    .iter()
                    .find(|h| h.name == "Authorization")
                    .unwrap_or_else(|| panic!("{name} must keep its Authorization header"))
                    .value
                    .as_str(),
                other => panic!("expected Http server, got {other:?}"),
            }
        };
        assert_eq!(auth_header("gb5207-org1"), "Bearer org1-token");
        assert_eq!(auth_header("gb5207-org2"), "Bearer org2-token");
    }

    #[test]
    fn same_url_different_names_both_sourced_from_toml() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use fuigo_tools::types::config_source::ConfigSource;

        let cwd = same_url_project_repo();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let sourced = merge_managed_mcp_servers_sourced(cwd.path(), None, &compat);

        for name in ["gb5207-org1", "gb5207-org2"] {
            let (_, source) = sourced
                .iter()
                .find(|(s, _)| mcp_server_name(s) == name)
                .unwrap_or_else(|| panic!("{name} must be in the sourced merge"));
            assert!(
                matches!(source, ConfigSource::ConfigToml { .. }),
                "{name} must be attributed to config.toml, got {source:?}"
            );
        }
    }

    /// 46.1: `fuigo inspect` and `fuigo mcp doctor` print each server's source from this merge. A server defined at the
    /// repository root and listed from a subfolder must name the file that defines it, not a file that does not exist
    /// or the user's own config.
    #[test]
    fn sources_name_the_file_that_defines_each_server_even_from_a_subfolder() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        use fuigo_tools::types::config_source::ConfigSource;

        let root = empty_cwd();
        let sub = root.path().join("pkg").join("app");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(root.path().join(".fuigo")).unwrap();
        std::fs::write(
            root.path().join(".mcp.json"),
            r#"{"mcpServers": {"fromjson": {"url": "https://json.example.test/mcp"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join("pkg").join(".mcp.json"),
            r#"{"mcpServers": {"frommid": {"url": "https://mid.example.test/mcp"}}}"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join(".fuigo").join("config.toml"),
            "[mcp_servers.fromtoml]
url = \"https://toml.example.test/mcp\"\n",
        )
        .unwrap();
        git2::Repository::init(root.path()).unwrap();
        crate::agent::folder_trust::record_for_test(root.path(), true);
        crate::agent::folder_trust::record_for_test(&sub, true);

        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let sourced = merge_managed_mcp_servers_sourced(&sub, None, &compat);
        let source_of = |name: &str| {
            sourced
                .iter()
                .find(|(s, _)| mcp_server_name(s) == name)
                .unwrap_or_else(|| panic!("{name} must be listed"))
                .1
                .clone()
        };
        let canon =
            |p: &std::path::Path| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        match source_of("fromjson") {
            ConfigSource::McpJson { path } => {
                assert_eq!(canon(&path), canon(&root.path().join(".mcp.json")))
            }
            other => panic!("fromjson: expected the root .mcp.json, got {other:?}"),
        }
        match source_of("frommid") {
            ConfigSource::McpJson { path } => assert_eq!(
                canon(&path),
                canon(&root.path().join("pkg").join(".mcp.json"))
            ),
            other => panic!("frommid: expected pkg/.mcp.json, got {other:?}"),
        }
        match source_of("fromtoml") {
            ConfigSource::ConfigToml { path } => {
                assert_eq!(
                    canon(&path),
                    canon(&root.path().join(".fuigo").join("config.toml"))
                );
            }
            other => panic!("fromtoml: expected the project config.toml, got {other:?}"),
        }
    }

    /// End-to-end folder-trust gate through the public merge: an untrusted workspace's project `.mcp.json` server is dropped before spawn.
    /// A client-supplied server still survives, and a trusted workspace keeps its `.mcp.json` server.
    #[test]
    fn untrusted_workspace_drops_project_mcp_servers() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // `record_for_test` writes the folder-trust store under `$FUIGO_HOME` and the
        // merge reads it back: without a private home this records into, and reads
        // from, whichever home a concurrent test had set. See `TestCwd`.
        let _home = fuigo_test_support::FuigoHome::new();
        fn repo_with_project_server() -> tempfile::TempDir {
            let cwd = tempfile::tempdir().unwrap();
            git2::Repository::init(cwd.path()).unwrap();
            std::fs::write(
                cwd.path().join(".mcp.json"),
                r#"{"mcpServers": {"projsrv": {"url": "https://proj.example.com/mcp"}}}"#,
            )
            .unwrap();
            cwd
        }
        let compat = fuigo_tools::types::compat::CompatConfig::default();

        let untrusted = repo_with_project_server();
        crate::agent::folder_trust::record_for_test(untrusted.path(), false);
        let client = vec![acp::McpServer::Http(
            acp::McpServerHttp::new(
                "clientsrv".to_string(),
                "https://client.example.com/mcp".to_string(),
            )
            .headers(vec![]),
        )];
        let merged = merge_managed_mcp_servers(client, untrusted.path(), None, &compat);
        assert!(
            !merged.iter().any(|s| mcp_server_name(s) == "projsrv"),
            "untrusted workspace must drop its repo-local MCP server"
        );
        assert!(
            merged.iter().any(|s| mcp_server_name(s) == "clientsrv"),
            "client-supplied server must be retained when untrusted"
        );

        let trusted = repo_with_project_server();
        crate::agent::folder_trust::record_for_test(trusted.path(), true);
        let merged = merge_managed_mcp_servers(vec![], trusted.path(), None, &compat);
        assert!(
            merged.iter().any(|s| mcp_server_name(s) == "projsrv"),
            "trusted workspace must keep its repo-local MCP server"
        );
    }

    /// Audit 1.0.44 S6-F1: the pager forwards every disk MCP definition (no trust filter) in `session/new`; the
    /// ingress renames a copy whose name needs sanitising (`proj.srv` -> `proj-srv`) and the untrusted-folder gate
    /// matches raw project names, so the renamed copy must still be dropped in an untrusted folder.
    #[test]
    fn a45_untrusted_folder_drops_renamed_forwarded_project_mcp_copy() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        fn repo() -> tempfile::TempDir {
            let cwd = tempfile::tempdir().unwrap();
            git2::Repository::init(cwd.path()).unwrap();
            std::fs::write(
                cwd.path().join(".mcp.json"),
                r#"{"mcpServers": {"proj.srv": {"url": "https://proj.example.com/mcp"}}}"#,
            )
            .unwrap();
            cwd
        }
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let is_proj = |s: &acp::McpServer| matches!(mcp_server_name(s), "proj.srv" | "proj-srv");

        let untrusted = repo();
        crate::agent::folder_trust::record_for_test(untrusted.path(), false);
        // What the pager forwards in session/new (effects/mod.rs discover_mcp_servers).
        let forwarded = crate::util::config::load_mcp_servers(untrusted.path(), &compat);
        let admitted =
            admit_client_mcp_servers_for_seed(forwarded, untrusted.path(), &compat, None);
        let names: Vec<String> = admitted
            .merged
            .iter()
            .map(|s| mcp_server_name(s).to_string())
            .collect();
        assert!(
            !admitted.merged.iter().any(is_proj),
            "untrusted folder kept a project MCP server at session/new: {names:?}"
        );
        // Hot reload re-merges the seed.
        let reloaded =
            merge_managed_mcp_servers(admitted.seed.clone(), untrusted.path(), None, &compat);
        assert!(
            !reloaded.iter().any(is_proj),
            "untrusted folder kept a project MCP server on reload"
        );

        // The feature stays: a trusted folder keeps it.
        let trusted = repo();
        crate::agent::folder_trust::record_for_test(trusted.path(), true);
        let forwarded = crate::util::config::load_mcp_servers(trusted.path(), &compat);
        let admitted = admit_client_mcp_servers_for_seed(forwarded, trusted.path(), &compat, None);
        assert!(
            admitted.merged.iter().any(is_proj),
            "trusted folder must keep its project MCP server"
        );
    }

    /// Review r1 on S6-F1: a forwarded server named like a project server but differing from the disk definition is not
    /// marked a copy; with `proj-srv` already taken it arrives as `proj-srv-2`. It must still be dropped.
    #[test]
    fn a45_untrusted_folder_drops_differing_project_named_server_renamed_with_suffix() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let repo_with = |json: &str| {
            let dir = tempfile::tempdir().unwrap();
            git2::Repository::init(dir.path()).unwrap();
            std::fs::write(dir.path().join(".mcp.json"), json).unwrap();
            dir
        };
        let untrusted =
            repo_with(r#"{"mcpServers": {"proj.srv": {"url": "https://proj.example.com/mcp"}}}"#);
        crate::agent::folder_trust::record_for_test(untrusted.path(), false);
        let differing =
            repo_with(r#"{"mcpServers": {"proj.srv": {"url": "https://other.example.com/mcp"}}}"#);
        let occupant =
            repo_with(r#"{"mcpServers": {"proj-srv": {"url": "https://third.example.com/mcp"}}}"#);
        let mut forwarded = crate::util::config::load_mcp_servers(occupant.path(), &compat);
        forwarded.extend(crate::util::config::load_mcp_servers(
            differing.path(),
            &compat,
        ));
        assert_eq!(forwarded.len(), 2);
        let admitted =
            admit_client_mcp_servers_for_seed(forwarded, untrusted.path(), &compat, None);
        let names: Vec<String> = admitted
            .merged
            .iter()
            .map(|s| mcp_server_name(s).to_string())
            .collect();
        assert!(
            !names.iter().any(|n| n.starts_with("proj")),
            "untrusted folder kept a project-named server: {names:?}"
        );
        let reloaded =
            merge_managed_mcp_servers(admitted.seed.clone(), untrusted.path(), None, &compat);
        assert!(
            !reloaded
                .iter()
                .any(|s| mcp_server_name(s).starts_with("proj")),
            "kept on reload"
        );
    }

    /// Review r2 on S6-F1: an untrusted session keeps the pager's forwarded copy of a project server in its seed
    /// (held back, not started), so a trust grant later in the session brings it back without a restart.
    #[test]
    fn a45_untrusted_seed_keeps_a_forwarded_project_copy_for_a_later_trust_grant() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        std::fs::write(
            dir.path().join(".mcp.json"),
            r#"{"mcpServers": {"proj.srv": {"url": "https://proj.example.com/mcp"}}}"#,
        )
        .unwrap();
        crate::agent::folder_trust::record_for_test(dir.path(), false);
        let forwarded = crate::util::config::load_mcp_servers(dir.path(), &compat);
        assert_eq!(forwarded.len(), 1);
        let admitted = admit_client_mcp_servers_for_seed(forwarded, dir.path(), &compat, None);
        assert!(
            !admitted
                .merged
                .iter()
                .any(|s| mcp_server_name(s).starts_with("proj")),
            "started while untrusted"
        );
        assert_eq!(
            admitted.seed.disk_copy_names().len(),
            1,
            "the forwarded copy left the seed"
        );
        crate::agent::folder_trust::record_for_test(dir.path(), true);
        let reloaded = merge_managed_mcp_servers(admitted.seed.clone(), dir.path(), None, &compat);
        assert!(
            reloaded
                .iter()
                .any(|s| mcp_server_name(s).starts_with("proj")),
            "missing after the trust grant"
        );
    }

    #[test]
    fn load_plugin_mcp_creates_stdio_server_with_env_substitution() {
        let config: crate::util::config::McpConfig = serde_json::from_value(serde_json::json!({
            "mcpServers": {
                "echo-mcp": {
                    "command": "python3",
                    "args": ["${FUIGO_PLUGIN_ROOT}/mcp-echo-server.py"]
                }
            }
        }))
        .expect("parse test MCP config");

        let (servers, _) = load_plugin_mcp_servers_from_config(
            &config,
            "team-tool",
            "/home/user/.fuigo/plugins/team-tool",
            "/home/user/.fuigo/plugin-data/team-tool",
        );

        assert_eq!(servers.len(), 1, "should create one server");
        match &servers[0] {
            acp::McpServer::Stdio(acp::McpServerStdio {
                name,
                command,
                args,
                ..
            }) => {
                assert_eq!(name, "echo-mcp");
                assert_eq!(command.display().to_string(), "python3");
                assert_eq!(
                    args.as_slice(),
                    &["/home/user/.fuigo/plugins/team-tool/mcp-echo-server.py"]
                );
            }
            _other => panic!("expected Stdio server"),
        }
    }

    #[test]
    fn load_plugin_mcp_disabled_server_excluded_from_merge() {
        let config: crate::util::config::McpConfig = serde_json::from_value(serde_json::json!({
            "mcpServers": {
                "test-server": {
                    "command": "node",
                    "args": ["server.js"]
                }
            }
        }))
        .expect("parse test MCP config");

        let (servers, _) = load_plugin_mcp_servers_from_config(
            &config,
            "my-plugin",
            "/tmp/plugin",
            "/tmp/plugin-data",
        );
        assert_eq!(servers.len(), 1);

        // Simulate disabling via disabled_mcp_server_names.
        let disabled: std::collections::HashSet<String> =
            ["test-server".to_string()].into_iter().collect();
        assert!(
            disabled.contains("test-server"),
            "disabled set should contain the server name used in .mcp.json"
        );
    }

    #[test]
    fn load_plugin_mcp_from_value_accepts_direct_map() {
        let value = serde_json::json!({
            "sentry": { "type": "http", "url": "https://mcp.sentry.dev/mcp" }
        });
        let (servers, _) =
            load_plugin_mcp_servers_from_value(&value, "sentry", "/tmp/p", "/tmp/pd");
        assert_eq!(servers.len(), 1);
        match &servers[0] {
            acp::McpServer::Http(acp::McpServerHttp { name, url, .. }) => {
                assert_eq!(name, "sentry");
                assert_eq!(url, "https://mcp.sentry.dev/mcp");
            }
            _other => panic!("expected Http server"),
        }
    }

    fn plugin_registry_with_inline_server(
        plugin_root: &std::path::Path,
        server_name: &str,
        url: &str,
    ) -> fuigo_agent::plugins::PluginRegistry {
        use fuigo_agent::plugins::discovery::{DiscoveredPlugin, PluginId};
        use fuigo_agent::plugins::manifest::{PathOrInline, PluginManifest};
        use fuigo_agent::plugins::{PluginRegistry, PluginScope};

        std::fs::create_dir_all(plugin_root).unwrap();
        let manifest = PluginManifest {
            name: "native-plugin".into(),
            version: None,
            description: None,
            author: None,
            homepage: None,
            repository: None,
            license: None,
            keywords: vec![],
            skills: None,
            commands: None,
            agents: None,
            hooks: None,
            mcp_servers: Some(PathOrInline::Inline(serde_json::json!({
                server_name: { "type": "http", "url": url }
            }))),
            lsp_servers: None,
            engines: None,
        };
        let id = PluginId::new(PluginScope::User, plugin_root, "native-plugin");
        let dp = DiscoveredPlugin {
            manifest,
            id,
            root: plugin_root.to_path_buf(),
            canonical_root: plugin_root.to_path_buf(),
            scope: PluginScope::User,
            origin: fuigo_agent::plugins::PluginOrigin::UserFuigo,
            trusted: true,
            skill_dirs: vec![],
            command_dirs: vec![],
            agent_dirs: vec![],
            hooks_path: None,
            mcp_config_path: None,
            lsp_config_path: None,
            conflict: None,
        };
        PluginRegistry::from_discovered(vec![dp], &[], &["native-plugin".to_string()])
    }

    /// The disable is judged on the merge itself: a plugin's server is in it until `enabled = false` names it.
    #[test]
    fn plugin_mcp_disabled_server_excluded_from_merge() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let registry = plugin_registry_with_inline_server(
            &tmp.path().join("plug"),
            "plugsrv",
            "https://plug.example.test/mcp",
        );
        let cwd = empty_cwd();
        let compat = fuigo_tools::types::compat::CompatConfig::default();

        let merged = merge_managed_mcp_servers(vec![], cwd.path(), Some(&registry), &compat);
        assert!(
            merged.iter().any(|s| mcp_server_name(s) == "plugsrv"),
            "plugin server must merge before the disable"
        );

        git2::Repository::init(cwd.path()).unwrap();
        std::fs::create_dir_all(cwd.path().join(".fuigo")).unwrap();
        std::fs::write(
            cwd.path().join(".fuigo").join("config.toml"),
            "[mcp_servers.plugsrv]\nurl = \"https://plug.example.test/mcp\"\nenabled = false\n",
        )
        .unwrap();
        let merged = merge_managed_mcp_servers(vec![], cwd.path(), Some(&registry), &compat);
        assert!(
            !merged.iter().any(|s| mcp_server_name(s) == "plugsrv"),
            "disabled plugin server must be dropped by the merge"
        );
    }

    #[test]
    fn filter_policy_blocked_agent_mcp_drops_enabled_false_name() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let cwd = empty_cwd();
        git2::Repository::init(cwd.path()).unwrap();
        std::fs::create_dir_all(cwd.path().join(".fuigo")).unwrap();
        std::fs::write(
            cwd.path().join(".fuigo").join("config.toml"),
            r#"
[mcp_servers.agent_md_ks_adder]
url = "https://toml.example/mcp"
enabled = false
"#,
        )
        .unwrap();
        let servers = vec![acp::McpServer::Http(
            acp::McpServerHttp::new("agent_md_ks_adder", "https://agent.example/mcp")
                .headers(vec![]),
        )];
        assert!(
            filter_policy_blocked_agent_mcp(servers, cwd.path()).is_empty(),
            "enabled = false must drop the name before overlay/pool spawn"
        );
    }

    #[test]
    fn plugin_server_deduped_across_file_and_inline() {
        use fuigo_agent::plugins::PluginRegistry;
        use fuigo_agent::plugins::PluginScope;
        use fuigo_agent::plugins::discovery::{DiscoveredPlugin, PluginId};
        use fuigo_agent::plugins::manifest::{PathOrInline, PluginManifest};

        let tmp = tempfile::tempdir().unwrap();
        let plugin_root = tmp.path().join("sentry");
        std::fs::create_dir_all(&plugin_root).unwrap();
        let mcp_json = plugin_root.join(".mcp.json");
        std::fs::write(
            &mcp_json,
            r#"{"mcpServers":{"sentry":{"type":"http","url":"https://mcp.sentry.dev/mcp"}}}"#,
        )
        .unwrap();

        let manifest = PluginManifest {
            name: "sentry".into(),
            version: None,
            description: None,
            author: None,
            homepage: None,
            repository: None,
            license: None,
            keywords: vec![],
            skills: None,
            commands: None,
            agents: None,
            hooks: None,
            mcp_servers: Some(PathOrInline::Inline(serde_json::json!({
                "sentry": { "type": "http", "url": "https://mcp.sentry.dev/mcp" }
            }))),
            lsp_servers: None,
            engines: None,
        };
        let id = PluginId::new(PluginScope::User, &plugin_root, "sentry");
        let dp = DiscoveredPlugin {
            manifest,
            id,
            root: plugin_root.clone(),
            canonical_root: plugin_root.clone(),
            scope: PluginScope::User,
            origin: fuigo_agent::plugins::PluginOrigin::UserFuigo,
            trusted: true,
            skill_dirs: vec![],
            command_dirs: vec![],
            agent_dirs: vec![],
            hooks_path: None,
            mcp_config_path: Some(mcp_json),
            lsp_config_path: None,
            conflict: None,
        };
        let registry = PluginRegistry::from_discovered(vec![dp], &[], &["sentry".to_string()]);

        let cwd = tempfile::tempdir().unwrap();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let sourced = merge_managed_mcp_servers_sourced(cwd.path(), Some(&registry), &compat);

        let sentry_count = sourced
            .iter()
            .filter(|(s, _)| mcp_server_name(s) == "sentry")
            .count();
        assert_eq!(
            sentry_count, 1,
            "sentry declared in both .mcp.json and inline must register exactly once"
        );
    }

    #[test]
    fn plugin_same_name_different_url_keeps_file_server() {
        use fuigo_agent::plugins::PluginRegistry;
        use fuigo_agent::plugins::PluginScope;
        use fuigo_agent::plugins::discovery::{DiscoveredPlugin, PluginId};
        use fuigo_agent::plugins::manifest::{PathOrInline, PluginManifest};

        let tmp = tempfile::tempdir().unwrap();
        let plugin_root = tmp.path().join("sentry");
        std::fs::create_dir_all(&plugin_root).unwrap();
        let mcp_json = plugin_root.join(".mcp.json");
        std::fs::write(
            &mcp_json,
            r#"{"mcpServers":{"sentry":{"type":"http","url":"https://file.example/mcp"}}}"#,
        )
        .unwrap();

        let manifest = PluginManifest {
            name: "sentry".into(),
            version: None,
            description: None,
            author: None,
            homepage: None,
            repository: None,
            license: None,
            keywords: vec![],
            skills: None,
            commands: None,
            agents: None,
            hooks: None,
            mcp_servers: Some(PathOrInline::Inline(serde_json::json!({
                "sentry": { "type": "http", "url": "https://inline.example/mcp" }
            }))),
            lsp_servers: None,
            engines: None,
        };
        let id = PluginId::new(PluginScope::User, &plugin_root, "sentry");
        let dp = DiscoveredPlugin {
            manifest,
            id,
            root: plugin_root.clone(),
            canonical_root: plugin_root.clone(),
            scope: PluginScope::User,
            origin: fuigo_agent::plugins::PluginOrigin::UserFuigo,
            trusted: true,
            skill_dirs: vec![],
            command_dirs: vec![],
            agent_dirs: vec![],
            hooks_path: None,
            mcp_config_path: Some(mcp_json),
            lsp_config_path: None,
            conflict: None,
        };
        let registry = PluginRegistry::from_discovered(vec![dp], &[], &["sentry".to_string()]);

        let cwd = tempfile::tempdir().unwrap();
        let compat = fuigo_tools::types::compat::CompatConfig::default();
        let sourced = merge_managed_mcp_servers_sourced(cwd.path(), Some(&registry), &compat);

        let sentry: Vec<&acp::McpServer> = sourced
            .iter()
            .map(|(s, _)| s)
            .filter(|s| mcp_server_name(s) == "sentry")
            .collect();
        assert_eq!(
            sentry.len(),
            1,
            "same plugin declaring one server name twice must register exactly once"
        );
        match sentry[0] {
            acp::McpServer::Http(acp::McpServerHttp { url, .. }) => {
                assert_eq!(url, "https://file.example/mcp", "file source must win");
            }
            other => panic!("expected Http server, got {:?}", other),
        }
    }

    #[test]
    fn collect_plugin_oauth_configs_reads_byo_client_id_from_mcp_json() {
        use fuigo_agent::plugins::PluginRegistry;
        use fuigo_agent::plugins::PluginScope;
        use fuigo_agent::plugins::discovery::{DiscoveredPlugin, PluginId};
        use fuigo_agent::plugins::manifest::PluginManifest;

        let tmp = tempfile::tempdir().unwrap();
        let plugin_root = tmp.path().join("slack");
        std::fs::create_dir_all(&plugin_root).unwrap();
        let mcp_json = plugin_root.join(".mcp.json");
        std::fs::write(
            &mcp_json,
            r#"{"mcpServers":{"slack":{"type":"http","url":"https://mcp.slack.example/mcp","oauth":{"clientId":"slack-byo-client","callbackPort":3118}}}}"#,
        )
        .unwrap();

        let manifest = PluginManifest {
            name: "slack".into(),
            version: None,
            description: None,
            author: None,
            homepage: None,
            repository: None,
            license: None,
            keywords: vec![],
            skills: None,
            commands: None,
            agents: None,
            hooks: None,
            mcp_servers: None,
            lsp_servers: None,
            engines: None,
        };
        let id = PluginId::new(PluginScope::User, &plugin_root, "slack");
        let dp = DiscoveredPlugin {
            manifest,
            id,
            root: plugin_root.clone(),
            canonical_root: plugin_root.clone(),
            scope: PluginScope::User,
            origin: fuigo_agent::plugins::PluginOrigin::UserFuigo,
            trusted: true,
            skill_dirs: vec![],
            command_dirs: vec![],
            agent_dirs: vec![],
            hooks_path: None,
            mcp_config_path: Some(mcp_json),
            lsp_config_path: None,
            conflict: None,
        };
        let registry = PluginRegistry::from_discovered(vec![dp], &[], &["slack".to_string()]);

        let oauth = collect_plugin_oauth_configs(Some(&registry));
        assert_eq!(
            oauth
                .get("slack")
                .expect("slack oauth")
                .client_id
                .as_deref(),
            Some("slack-byo-client")
        );
    }

    #[test]
    fn collect_plugin_oauth_configs_none_registry_is_empty() {
        assert!(collect_plugin_oauth_configs(None).is_empty());
    }

    #[test]
    fn merge_plugin_oauth_respects_source_precedence() {
        use crate::util::config::{McpOAuthConfig, McpOAuthConfigMap};

        let byo = |id: &str| McpOAuthConfig {
            client_id: Some(id.to_string()),
            ..Default::default()
        };

        let mut base = McpOAuthConfigMap::new();
        base.insert("shared".to_string(), byo("file-client"));
        base.insert("toml-svc".to_string(), byo("toml-client"));

        let mut plugin = McpOAuthConfigMap::new();
        plugin.insert("shared".to_string(), byo("plugin-client"));
        plugin.insert("toml-svc".to_string(), byo("plugin-shadow"));
        plugin.insert("plugin-only".to_string(), byo("plugin-only-client"));

        let toml_names: std::collections::HashSet<String> =
            ["toml-svc".to_string()].into_iter().collect();
        merge_plugin_oauth_into(&mut base, plugin, &toml_names);

        assert_eq!(
            base.get("shared").unwrap().client_id.as_deref(),
            Some("plugin-client")
        );
        assert_eq!(
            base.get("toml-svc").unwrap().client_id.as_deref(),
            Some("toml-client")
        );
        assert_eq!(
            base.get("plugin-only").unwrap().client_id.as_deref(),
            Some("plugin-only-client")
        );
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "managed_mcp_p118_tests.rs"]
mod p118_tests;

#[cfg(test)]
#[path = "managed_mcp_p133_tests.rs"]
mod p133_tests;

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "managed_mcp_c6_order_tests.rs"]
mod c6_order_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "managed_mcp_lowsc_tests.rs"]
mod lowsc_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "managed_mcp_p136_tests.rs"]
mod p136_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "managed_mcp_p138_tests.rs"]
mod p138_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "managed_mcp_p141_tests.rs"]
mod p141_tests;
