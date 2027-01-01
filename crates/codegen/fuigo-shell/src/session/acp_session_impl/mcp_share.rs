//! F2-SHARE lane C: a top-level session holds opted-in local stdio servers through the host's pool.
//!
//! Only a server whose admission stamp carries the user's own `share = true` is ever looked at; every other server,
//! every subagent and every session of a host without a pool takes the private path untouched. Any failure on the way
//! (consent, preparation, reservation, start, listing) leaves the server to start privately as it does today. A
//! retired generation (credential or config change, crash, broken pipe) is never rebound: the session drops its lease
//! and reserves again with its own fresh consent, key and preparation, or starts privately.

use super::mcp::drop_server_tools;
use super::*;
use crate::session::mcp_servers::{AdmittedMcpLaunch, McpToolRegistration};
use fuigo_mcp::share_pool::{Reservation, SharePool};
use fuigo_mcp::share_types::{
    MembershipId, SessionIncarnation, ShareAccount, ShareChange, ShareSandbox, ShareStatus,
};

pub(super) type SharedListing = (Vec<fuigo_mcp::tool_cache::Tool>, Vec<McpToolRegistration>);
/// The lease's changes, subscribed before its first listing, and the state that listing reflects: a change announced
/// between the listing and the watch is still seen.
pub(super) type ShareWatch = (
    MembershipId,
    tokio::sync::watch::Receiver<ShareChange>,
    ShareChange,
);
/// How often a listing is taken again because the server announced new tools while it was being listed.
const LIST_AGAIN_LIMIT: u32 = 3;

/// A reservation and the session's live check for every later call through it.
pub(super) struct Reserved {
    reservation: Reservation,
    gate: fuigo_mcp::servers::DeferredStartCheck,
    /// This session's own timeouts and image setting for the server, as its private client would resolve them.
    overrides: fuigo_mcp::servers::McpClientTimeoutOverrides,
    /// What `/mcps` says once the lease is published.
    note: &'static str,
}

/// `/mcps` text for a server reached through the pool of a selected leader, which serves every pager on the host.
pub(crate) const SHARED_ON_HOST: &str = "Shared on this host";
/// `/mcps` text for a server reached through one agent's pool: another pager without a leader starts its own child.
pub(crate) const SHARED_IN_AGENT: &str =
    "Shared within this agent — separate agents start separate servers";
/// `/mcps` text for an opted-in server of a session that has no pool (a subagent's own server, an embedder).
pub(crate) const PRIVATE_NO_POOL: &str = "Private — sharing is not available here";

/// The fixed `/mcps` text for an opted-in server that runs privately.
fn private_note(reason: &str) -> String {
    match reason.starts_with("Private") {
        true => reason.to_owned(),
        false => format!("Private — {reason}"),
    }
}

/// The one line the user sees when a server asked to be shared runs as this session's own process instead.
fn private_notice(name: &str, note: &str) -> String {
    let reason = note.strip_prefix("Private — ").unwrap_or(note);
    format!("MCP server \"{name}\" is set to share but runs privately in this session ({reason}).")
}

/// The least time one shared `tools/list` walk gets.
const LIST_FLOOR_SECS: u64 = 30;

static INCARNATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Revoked trust (for a definition from the folder only), a disabled server or a withdrawn approval refuses every new
/// call from this session. Runs on the blocking pool before each pooled call and listing
/// (`fuigo_mcp::servers::check_share_gate`).
fn share_call_gate(
    cwd: std::path::PathBuf,
    name: &str,
    key: String,
    digest: String,
    project_scoped: bool,
) -> fuigo_mcp::servers::DeferredStartCheck {
    let start = crate::session::mcp_servers::stdio_start_check(
        cwd,
        &[],
        folder_owned(name, project_scoped),
    );
    Arc::new(move |server| {
        if let Some(reason) = start(server) {
            return Some(reason);
        }
        let approvals = crate::util::config::mcp_approvals::load_durable_store_at(
            &crate::util::config::mcp_approvals::store_path(),
        );
        (!approvals
            .digests(&key)
            .is_some_and(|set| set.contains(&digest)))
        .then(|| "its approval was revoked".to_string())
    })
}

/// The names whose start and calls depend on the folder's trust: only a definition the folder itself contributed.
/// `/untrust` leaves the user's own server running, shared or private alike.
/// The `project_scoped` branch is unreachable today (`share_consent` admits only `user\0` keys); it is kept for R-440.
fn folder_owned(name: &str, project_scoped: bool) -> std::collections::HashSet<String> {
    match project_scoped {
        true => std::iter::once(name.to_string()).collect(),
        false => std::collections::HashSet::new(),
    }
}

/// `[features] mcp_auto_restart` as this session's private servers resolve it. Reads the config files: call it off the
/// session thread.
pub(super) fn auto_restart() -> bool {
    let user = crate::config::load_effective_config().ok();
    let requirements = crate::agent::config::read_requirements_toml();
    crate::util::config::resolve_mcp_auto_restart(requirements.as_ref(), user.as_ref(), None)
}

/// The user's own opt-in, read from the admission stamp without I/O.
pub(super) fn opted_in(launch: &AdmittedMcpLaunch) -> bool {
    matches!(launch.server(), acp::McpServer::Stdio(_))
        && crate::util::config::mcp_approvals::read_stamp(launch.server())
            .is_some_and(|stamp| stamp.local_share == Some(true))
}

impl SessionActor {
    /// The host's pool, for a top-level session only.
    pub(super) fn share_pool(&self) -> Option<SharePool> {
        if self.startup_hints.is_subagent {
            return None;
        }
        self.tool_context
            .share_pool
            .clone()
            .filter(|pool| !pool.is_closed())
    }

    /// Unknown or placeholder identity yields `None` (the pool refuses it as well): such a session runs privately.
    fn share_account(&self) -> Option<ShareAccount> {
        let auth = self.auth_manager.as_ref()?.current_or_expired()?;
        Some(ShareAccount {
            id: auth.user_id,
            endpoint: format!("{:?}", auth.auth_mode),
            tenant: auth.team_id,
        })
    }

    /// Reserve every opted-in server of `launches` in the pool and remove the reserved ones. A server whose sharing
    /// fails for any reason stays in `launches` and starts privately.
    pub(super) async fn reserve_shared(
        &self,
        launches: &mut Vec<AdmittedMcpLaunch>,
        server_ids: &std::collections::HashMap<String, u64>,
        renew: bool,
    ) -> Vec<(String, Reserved)> {
        let candidates: Vec<AdmittedMcpLaunch> =
            launches.iter().filter(|l| opted_in(l)).cloned().collect();
        if candidates.is_empty() {
            return Vec::new();
        }
        let Some(pool) = self.share_pool() else {
            let mut st = self.mcp_state.lock().await;
            for launch in &candidates {
                if st.server_id(launch.name()) != server_ids.get(launch.name()).copied() {
                    continue;
                }
                st.set_share_note(launch.name(), PRIVATE_NO_POOL.to_string());
                // A subagent never shares: its parent already said so.
                if !self.startup_hints.is_subagent {
                    self.tell_config_notice(private_notice(launch.name(), PRIVATE_NO_POOL));
                }
            }
            return Vec::new();
        };
        let outcomes: Vec<(String, Result<Reserved, String>)> =
            futures::future::join_all(candidates.into_iter().map(|launch| {
                let pool = pool.clone();
                async move {
                    let name = launch.name().to_string();
                    (name, self.reserve_one(&pool, launch, renew).await)
                }
            }))
            .await;
        let mut reserved = Vec::new();
        let mut private = Vec::new();
        for (name, outcome) in outcomes {
            match outcome {
                Ok(reservation) => reserved.push((name, reservation)),
                Err(reason) => {
                    tracing::info!(server = %name, %reason, "MCP server runs privately");
                    private.push((name, private_note(&reason)));
                }
            }
        }
        if !private.is_empty() {
            let mut st = self.mcp_state.lock().await;
            for (name, note) in private {
                if st.server_id(&name) != server_ids.get(&name).copied() {
                    continue;
                }
                self.tell_config_notice(private_notice(&name, &note));
                st.set_share_note(&name, note);
            }
        }
        launches.retain(|l| !reserved.iter().any(|(name, _)| name == l.name()));
        reserved
    }

    /// Fresh consent, preparation and reservation for one server. Store and disk reads run off the session thread.
    async fn reserve_one(
        &self,
        pool: &SharePool,
        launch: AdmittedMcpLaunch,
        renew: bool,
    ) -> Result<Reserved, String> {
        let cwd = self.session_info.cwd_path();
        let stamp = crate::util::config::mcp_approvals::read_stamp(launch.server())
            .ok_or_else(|| "Private".to_string())?;
        // Judged as the private start check judges it (a folder's config file or plugin), not by the stamp alone.
        let project_scoped = crate::util::config::mcp_approvals::is_from_folder(launch.server());
        let consent_cwd = cwd.clone();
        let (digest, server, startup, overrides, restart) =
            tokio::task::spawn_blocking(move || {
                let (digest, server) = launch.share_consent(&consent_cwd)?;
                let startup = crate::util::config::get_mcp_server_config(&server.name)
                    .and_then(|config| config.startup_timeout_sec)
                    .unwrap_or_else(crate::util::config::resolved_mcp_startup_timeout_secs);
                // The tool timeouts and image setting a private client of this server gets, and the restart rule.
                let overrides = crate::session::mcp_servers::resolve_overrides(
                    &server.name,
                    Some(&consent_cwd),
                )
                .unwrap_or_default();
                Ok::<_, &'static str>((
                    digest,
                    server,
                    std::time::Duration::from_secs(startup),
                    overrides,
                    auto_restart(),
                ))
            })
            .await
            .map_err(|_| "Private".to_string())?
            .map_err(str::to_string)?;
        let name = server.name.clone();
        // A disabled server, or revoked trust for a definition from the folder, stops the spawn like a private one.
        let check = crate::session::mcp_servers::stdio_start_check(
            cwd.clone(),
            &[],
            folder_owned(&name, project_scoped),
        );
        let launch = fuigo_mcp::servers::ShareLaunch {
            server,
            named_definition_digest: digest,
            source: format!("user\0{name}"),
            revision: fuigo_mcp::share_types::SourceRevision(0),
            trusted_cwd: cwd,
            account: self.share_account(),
            sandbox: ShareSandbox {
                profile: "mcp-stdio".into(),
                read_roots: Vec::new(),
                write_roots: Vec::new(),
                network_limits: Vec::new(),
            },
            environment_stable: true,
            // Hosts that log whole MCP frames keep their servers private.
            wire_diagnostics: tracing::enabled!(target: "rmcp", tracing::Level::DEBUG),
            startup,
            client: overrides.clone(),
            start_check: check,
        };
        let prepared = pool
            .prepare_current(launch)
            .await
            .map_err(|reason| format!("Private — {reason}"))?;
        let endpoint = self.mcp_state.lock().await.share_endpoint();
        let incarnation =
            SessionIncarnation(INCARNATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
        let gate = share_call_gate(
            self.session_info.cwd_path(),
            &name,
            stamp.key,
            stamp.digest,
            project_scoped,
        );
        let reservation = pool
            .reserve(prepared, incarnation, endpoint, startup, restart, renew)
            .await
            .map_err(|reason| format!("Private — {reason}"))?;
        let note = match self.tool_context.share_host_wide {
            true => SHARED_ON_HOST,
            false => SHARED_IN_AGENT,
        };
        Ok(Reserved {
            reservation,
            gate,
            overrides,
            note,
        })
    }
}

/// Wait for the reserved generation, publish the lease in this session's map and list its tools through a counted
/// call. `Err` means nothing is published for `name` and the caller starts it privately.
pub(super) async fn publish_reserved(
    me: &std::sync::Weak<SessionActor>,
    mcp_state: &Arc<tokio::sync::Mutex<crate::session::mcp_servers::McpState>>,
    id: u64,
    name: &str,
    reserved: Reserved,
) -> Result<(SharedListing, ShareWatch), String> {
    let published = publish_and_list(mcp_state, id, name, reserved).await;
    if let Err(reason) = &published {
        let mut st = mcp_state.lock().await;
        // An outdated init says nothing: the current config's init owns the server's text.
        if st.server_id(name) == Some(id) {
            let note = private_note(reason);
            if let Some(actor) = me.upgrade() {
                actor.tell_config_notice(private_notice(name, &note));
            }
            st.set_share_note(name, note);
        }
    }
    published
}

async fn publish_and_list(
    mcp_state: &Arc<tokio::sync::Mutex<crate::session::mcp_servers::McpState>>,
    id: u64,
    name: &str,
    reserved: Reserved,
) -> Result<(SharedListing, ShareWatch), String> {
    let Reserved {
        reservation,
        gate,
        overrides,
        note,
    } = reserved;
    let view = reservation.ready().await.map_err(|e| e.to_string())?;
    let (mut listed, member, mut watch) = {
        let mut st = mcp_state.lock().await;
        st.publish_shared(id, name.to_string(), reservation, &view, gate)
            .map_err(|e| e.to_string())?;
        st.set_share_note(name, note.to_string());
        let settings = fuigo_mcp::servers::PooledCallSettings::resolve(
            Some(&overrides),
            st.meta_config_map.get(name),
        );
        st.set_share_settings(name, settings);
        let member = st.shared_lease(name).map(|lease| lease.id());
        let watch = st.shared_lease(name).map(|lease| {
            let changes = lease.changes();
            let seen = *changes.borrow();
            (lease.id(), changes, seen)
        });
        (list_through_lease(&st, name), member, watch)
    };
    let mut again = 0;
    let failed = loop {
        let (client, call, deadline) = match listed {
            Ok(listed) => listed,
            Err(e) => break e,
        };
        let tools = call.list_tools(deadline).await;
        drop(call);
        let tools = match tools {
            Ok(tools) => tools,
            Err(e) => break e,
        };
        if let Some((_, changes, seen)) = watch.as_mut() {
            let now = changes.borrow().tools_revision;
            // The server announced new tools while they were being listed: list again.
            if now != seen.tools_revision && again < LIST_AGAIN_LIMIT {
                again += 1;
                seen.tools_revision = now;
                let state = mcp_state.lock().await;
                if state.shared_lease(name).map(|lease| lease.id()) != member {
                    break "Sharing has closed".to_string();
                }
                listed = list_through_lease(&state, name);
                continue;
            }
        }
        let Some(watch) = watch else {
            break "Sharing has closed".to_string();
        };
        let regs = client
            .registrations_from_tools(tools.clone(), Arc::clone(mcp_state))
            .await;
        if mcp_state
            .lock()
            .await
            .shared_lease(name)
            .map(|lease| lease.id())
            != member
        {
            break "Sharing has closed".to_string();
        }
        return Ok(((tools, regs), watch));
    };
    let mut st = mcp_state.lock().await;
    if st.server_id(name) == Some(id)
        && st
            .shared_lease(name)
            .is_some_and(|lease| Some(lease.id()) == member)
    {
        st.release_shared(name);
    }
    Err(failed)
}

/// A counted call for a listing, taken under the session lock; the listing itself runs without it.
fn list_through_lease(
    st: &crate::session::mcp_servers::McpState,
    name: &str,
) -> Result<
    (
        Arc<fuigo_mcp::servers::McpClient>,
        fuigo_mcp::share_pool::ShareCall,
        tokio::time::Instant,
    ),
    String,
> {
    let lease = st.shared_lease(name).ok_or("Sharing has closed")?;
    let client = lease.client().ok_or("Sharing has closed")?;
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(client.startup_timeout_sec().max(LIST_FLOOR_SECS));
    let call = lease.start_call(deadline).map_err(|e| e.to_string())?;
    Ok((client, call, deadline))
}

impl SessionActor {
    /// Follow a published lease: a tools revision relists through the lease; a retired generation drops the lease
    /// and its tools, then reserves again with fresh consent or starts privately. Ends with the session or once this
    /// membership left the session's map; a config change that keeps the server keeps its lease and this watch
    /// .
    pub(super) async fn watch_shared(
        &self,
        name: String,
        (member, mut changes, mut seen): ShareWatch,
    ) {
        let me = self.me.clone();
        tokio::task::spawn_local(async move {
            loop {
                let gone = changes.changed().await.is_err();
                let now = *changes.borrow_and_update();
                let Some(actor) = me.upgrade() else { return };
                let id = {
                    let st = actor.mcp_state.lock().await;
                    if st.shared_lease(&name).map(|lease| lease.id()) != Some(member) {
                        return;
                    }
                    st.server_id(&name)
                };
                let Some(id) = id else { return };
                let retired =
                    gone || now.generation != seen.generation || now.status != ShareStatus::Ready;
                if retired {
                    actor.replace_shared(&name, id, member).await;
                    return;
                }
                if now.tools_revision != seen.tools_revision {
                    actor.relist_shared(&name, id, member).await;
                }
                seen = now;
            }
        });
    }

    pub(super) async fn relist_leases(&self) {
        let names = {
            let st = self.mcp_state.lock().await;
            st.shared_lease_names()
                .filter_map(|name| {
                    Some((
                        name.to_owned(),
                        st.server_id(name)?,
                        st.shared_lease(name)?.id(),
                    ))
                })
                .collect::<Vec<_>>()
        };
        for (name, id, member) in names {
            self.relist_shared(&name, id, member).await;
        }
        self.register_inherited_leases().await;
    }

    async fn relist_shared(&self, name: &str, id: u64, member: MembershipId) {
        if let Ok((listing, sequence)) = self.list_lease(name, id, member).await {
            self.install_shared_tools(name, id, member, sequence, listing)
                .await;
        }
    }

    async fn list_lease(
        &self,
        name: &str,
        id: u64,
        member: MembershipId,
    ) -> Result<(SharedListing, u64), String> {
        let (gate, sequence) = {
            let mut st = self.mcp_state.lock().await;
            if st.server_id(name) != Some(id)
                || st.shared_lease(name).map(|lease| lease.id()) != Some(member)
            {
                return Err("Sharing has closed".to_string());
            }
            (
                st.share_gate(name).ok_or("Sharing has closed")?,
                st.start_tool_list(name),
            )
        };
        fuigo_mcp::servers::check_share_gate(gate, name).await?;
        let (client, call, deadline) = {
            let st = self.mcp_state.lock().await;
            if st.shared_lease(name).map(|lease| lease.id()) != Some(member) {
                return Err("Sharing has closed".to_string());
            }
            list_through_lease(&st, name)?
        };
        let tools = call.list_tools(deadline).await?;
        drop(call);
        let regs = client
            .registrations_from_tools(tools.clone(), Arc::clone(&self.mcp_state))
            .await;
        Ok(((tools, regs), sequence))
    }

    async fn install_shared_tools(
        &self,
        name: &str,
        id: u64,
        member: MembershipId,
        sequence: u64,
        (tools, regs): SharedListing,
    ) {
        let mut st = self.mcp_state.lock().await;
        if st.server_id(name) != Some(id)
            || st.shared_lease(name).map(|lease| lease.id()) != Some(member)
            || !st.settle_tool_list(name, sequence, true, false)
        {
            return;
        }
        st.clear_init_failed(name);
        if self.has_registered(name, &tools, &regs, &st) {
            return;
        }
        let mut ui_tools = self.replace_server_tools(name, tools, regs, &mut st).await;
        ui_tools.entry(name.to_owned()).or_default();
        self.emit_mcp_tools_changed_notifications(ui_tools);
        drop(st);
        self.refresh_mcp_snapshot_and_schedule_reminder().await;
    }

    /// The generation behind `name` retired. Drop the lease and its tools; reserve again with this session's own
    /// fresh consent and preparation, or start privately. Nothing in flight is sent again.
    async fn replace_shared(&self, name: &str, id: u64, member: MembershipId) {
        let (done, _claim) = {
            let mut st = self.mcp_state.lock().await;
            if st.server_id(name) != Some(id)
                || st.shared_lease(name).map(|lease| lease.id()) != Some(member)
            {
                return;
            }
            let Some(claim) = st.claim_server_restart(name, id) else {
                return;
            };
            st.detach_closed_shared(name);
            drop_server_tools(name, &mut st, &self.tool_bridge_handle());
            st.listed_tools.remove(name);
            (st.start_population_work(name, false), claim)
        };
        let _done = done.clone().drop_guard();
        self.refresh_mcp_snapshot_and_schedule_reminder().await;
        tokio::select! {
            biased;
            _ = done.cancelled() => (),
            _ = self.recover_shared(name, id, false) => (),
        }
    }

    pub(super) async fn recover_shared(&self, name: &str, id: u64, renew: bool) {
        let launch = {
            let st = self.mcp_state.lock().await;
            if st.server_id(name) != Some(id) {
                return;
            }
            st.configs
                .iter()
                .find(|c| crate::session::mcp_servers::mcp_server_name(c) == name)
                .cloned()
        };
        let Some(launch) = launch else { return };
        // Held, denied or no longer admitted: nothing starts.
        let mut launches = crate::session::mcp_admission::admit_installed(&[launch]);
        if launches.is_empty() {
            return;
        }
        let sequence = self.mcp_state.lock().await.start_tool_list(name);
        if let Some((_, reservation)) = self
            .reserve_shared(
                &mut launches,
                &std::collections::HashMap::from([(name.to_owned(), id)]),
                renew,
            )
            .await
            .pop()
        {
            match publish_reserved(&self.me, &self.mcp_state, id, name, reservation).await {
                Ok((listing, watch)) => {
                    self.install_shared_tools(name, id, watch.0, sequence, listing)
                        .await;
                    Box::pin(self.watch_shared(name.to_owned(), watch)).await;
                    return;
                }
                Err(reason) => {
                    tracing::info!(server = %name, %reason, "MCP server runs privately");
                }
            }
        }
        // With auto restart off, a server the pool will not start again stays down.
        if !tokio::task::spawn_blocking(auto_restart)
            .await
            .unwrap_or(true)
        {
            tracing::info!(server = %name, "shared MCP server ended; auto restart is off");
            return;
        }
        if self.recover_private_stdio(name, id, false).await.is_err() {
            self.mcp_state.lock().await.pause_share_retry(name, id);
        }
    }

    /// The private fallback: the server starts exactly as an unshared one would on restart. An outdated init or watch
    /// starts nothing: the config's current init owns the server.
    pub(super) async fn start_shared_privately(
        &self,
        name: &str,
        id: u64,
    ) -> Result<SharedListing, fuigo_mcp::servers::McpError> {
        use fuigo_mcp::servers::McpError;
        let member = {
            let st = self.mcp_state.lock().await;
            if st.server_id(name) != Some(id) {
                return Err(McpError::ClientError(format!(
                    "the MCP config changed before '{name}' started"
                )));
            }
            st.shared_lease(name).map(|lease| lease.id())
        };
        if let Some(member) = member {
            return Box::pin(self.list_lease(name, id, member))
                .await
                .map(|(listing, _)| listing)
                .map_err(McpError::ClientError);
        }
        let client = match self.start_private_stdio(name, id, false).await {
            Ok(client) => client,
            Err(error) => {
                self.mcp_state.lock().await.pause_share_retry(name, id);
                return Err(error);
            }
        };
        client
            .get_tools_and_registrations(Arc::clone(&self.mcp_state))
            .await
    }
}

impl SessionActor {
    pub(super) async fn register_inherited_leases(&self) {
        let names = {
            let st = self.mcp_state.lock().await;
            st.inherited_lease_names()
                .into_iter()
                .filter_map(|name| Some((st.pooled_membership(&name)?, name)))
                .collect::<Vec<_>>()
        };
        if names.is_empty() {
            return;
        }
        for (member, name) in names {
            let gate = self.mcp_state.lock().await.share_gate(&name);
            let Some(gate) = gate else { continue };
            if let Err(reason) = fuigo_mcp::servers::check_share_gate(gate, &name).await {
                tracing::info!(server = %name, %reason, "inherited MCP server not listed");
                let mut st = self.mcp_state.lock().await;
                if st.pooled_membership(&name) == Some(member) {
                    st.inherited_listing_done(&name);
                }
                continue;
            }
            let (started, sequence) = {
                let mut st = self.mcp_state.lock().await;
                if st.pooled_membership(&name) != Some(member) || st.get_client(&name).is_some() {
                    continue;
                }
                (
                    st.start_pooled_call(&name, |client| {
                        client.startup_timeout_sec().max(LIST_FLOOR_SECS)
                    }),
                    st.start_tool_list(&name),
                )
            };
            let listing = if let Some(Ok((client, call, deadline))) = started {
                match call.list_tools(deadline).await {
                    Ok(tools) => {
                        let regs = client
                            .registrations_from_tools(tools.clone(), self.mcp_state.clone())
                            .await;
                        Some((tools, regs))
                    }
                    Err(_) => None,
                }
            } else {
                None
            };
            let mut st = self.mcp_state.lock().await;
            if st.pooled_membership(&name) != Some(member) || st.get_client(&name).is_some() {
                continue;
            }
            st.inherited_listing_done(&name);
            if st.settle_tool_list(&name, sequence, listing.is_some(), false)
                && let Some((tools, regs)) = listing
                && !self.has_registered(&name, &tools, &regs, &st)
            {
                let mut ui_tools = self.replace_server_tools(&name, tools, regs, &mut st).await;
                ui_tools.entry(name).or_default();
                self.emit_mcp_tools_changed_notifications(ui_tools);
            }
        }
        self.refresh_mcp_snapshot_and_schedule_reminder().await;
    }
}
