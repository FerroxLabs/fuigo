#![cfg_attr(rustfmt, rustfmt::skip)]
#![allow(unused_imports)]
//! Inherent [`MvpAgent`] helpers (MCP/clients/gateway, settings/models, session ops, spawn).
//! Co-located child of `mvp_agent` (`use super::*`).
use super::*;
use crate::session::tool_policy::ToolPolicy;
use super::reasoning_effort::EffortTarget;
use crate::auth::PreferredAuthMethod;
use crate::upload::trace::PromptMetadataParams;
use fuigo_tools::implementations::fuigo_build::task::backend::SubagentBackend;
use fuigo_tty_utils::ProcessScope;
/// `preferred` model, else catalog `current`, else first with own credentials.
fn byok_from_models(
    models: &indexmap::IndexMap<String, ModelEntry>,
    preferred: Option<&str>,
    current: &str,
) -> Option<String> {
    preferred
        .and_then(|id| models.get(id))
        .and_then(|m| m.own_credential())
        .or_else(|| models.get(current).and_then(|m| m.own_credential()))
        .or_else(|| models.values().find_map(|m| m.own_credential()))
}
struct MissingSessionCtx {
    has_session_key: bool,
    has_own_credentials: bool,
    is_session_based_auth: bool,
    preferred: Option<PreferredAuthMethod>,
}
/// Warn only when a missing session is a real failure, not on API-key hosts.
fn should_warn_missing_session(ctx: MissingSessionCtx) -> bool {
    if ctx.has_session_key || ctx.has_own_credentials {
        return false;
    }
    match ctx.preferred {
        Some(PreferredAuthMethod::Oidc) => true,
        Some(PreferredAuthMethod::ApiKey) => false,
        None => ctx.is_session_based_auth,
    }
}
/// Re-resolve `cfg`'s runtime fields after a settings refresh, given the result
/// of reading the effective config from disk and the last disk layers that were
/// read successfully (`util::config::last_good_config_layers` in production).
///
/// A FAILED READ IS NOT AN EMPTY CONFIG. This used to substitute an empty table
/// on error and carry on. An empty table parses perfectly well, and
/// `EndpointsConfig` is `#[serde(default)]`, so the re-resolve replaced the user's
/// configured endpoints with the built-in defaults and republished the trust set
/// process-wide: a user whose gateway lives in `config.toml`, whose file could not
/// be read at that moment, silently lost their own origin from the trust set, and
/// the session bearer and `FUIGO_API_KEY` were withheld from their endpoint.
///
/// Nor is a failed read "change nothing". Remote settings were fetched fresh just
/// before this runs, and `re_resolve_runtime_fields` is also what derives fields
/// from them (managed MCPs, subagent limits, memory, storage mode, ...). Skipping
/// it would leave those stale against the settings now stored on `cfg`.
///
/// So on a failed read this recomputes the effective config from the last-good
/// DISK LAYERS under the CURRENT remote settings, and re-resolves against that:
/// file-derived fields, the trust set among them, keep their last-known-good
/// values; remote-derived fields, remote campaign patches included, follow the
/// fresh settings. It deliberately does not replay the last effective TABLE: that
/// table has the remote campaigns of its own moment merged in as TOML, which
/// outranks remote settings, so replaying it would resurrect a campaign the fresh
/// settings withdrew. With no last-good layers there is nothing known-good to
/// fall back to, and the re-resolve is skipped.
///
/// NOT COVERED: a read that SUCCEEDS on an empty or truncated file (a non-atomic
/// writer caught mid-write). The loader returns `Ok` for blank and absent files,
/// and a deliberately emptied or deleted config is a legitimate reset that the
/// trust set must follow, so nothing here can tell the two apart. See the P17-R
/// receipt (R013) for why that belongs to the writers, not to this function.
pub(super) fn reapply_config_after_settings_refresh(
    cfg: &mut crate::agent::config::Config,
    loaded: std::io::Result<toml::Value>,
    // The campaign-free config files of the SAME read as `loaded` (P90 F6).
    campaign_free: Option<toml::Value>,
    last_good_layers: Option<std::sync::Arc<fuigo_config::ConfigLayers>>,
) {
    match loaded {
        Ok(raw_config) => cfg.re_resolve_runtime_fields(&raw_config, campaign_free.as_ref()),
        Err(error) => match last_good_layers {
            Some(layers) => {
                tracing::warn!(
                    %error,
                    "config reload failed during settings refresh; re-resolving against the \
                     last successfully read config files under the current remote settings, so \
                     file settings (including the trusted API origins) are kept and remote \
                     settings still apply"
                );
                let raw_config = crate::util::config::effective_config_for_remote_settings(
                    &layers,
                    cfg.remote_settings.as_ref(),
                );
                let campaign_free = layers.effective_config_base();
                cfg.re_resolve_runtime_fields(&raw_config, Some(&campaign_free));
            }
            None => tracing::warn!(
                %error,
                "config reload failed during settings refresh and no config has been read \
                 successfully yet; runtime fields left as they are"
            ),
        },
    }
}
/// The plugin set of a session of `cwd`, with its local installs refreshed from disk (a genuine session start).
fn build_session_plugins(
    handle: &fuigo_agent::plugins::SharedPluginRegistryHandle,
    cwd: &std::path::Path,
    session_plugin_dirs: &[std::path::PathBuf],
    trusted: bool,
) -> Option<Arc<fuigo_agent::plugins::PluginRegistry>> {
    let disk_cfg = crate::config::resolve_effective_plugins_config(cwd).to_discovery_config();
    handle.refresh_and_build_for_cwd(cwd, &disk_cfg, session_plugin_dirs, trusted)
}

impl MvpAgent {
    /// Announce a session's new title over ACP.
    /// ACP scopes `session/update` to sessions the client established, and a rename can name a history row it never loaded.
    /// So the liveness check belongs here rather than at each call site.
    pub(crate) fn notify_session_info_update(
        &self,
        session_id: &agent_client_protocol::SessionId,
        title: &str,
    ) {
        if self.is_resident(session_id) {
            self.gateway
                .forward_fire_and_forget(
                    crate::session::summary::session_info_update_manual(
                        session_id.clone(),
                        title,
                    ),
                );
        }
    }
    pub fn reload_skills_all_sessions(&self) -> usize {
        let session_ids = self.resident_ids();
        for sid in &session_ids {
            if let Some(handle) = self.resident_handle(sid) {
                let _ = handle.cmd_tx.send(SessionCommand::ReloadSkills);
            }
        }
        session_ids.len()
    }
    pub fn advertise_commands_all_sessions(&self) -> usize {
        let session_ids = self.resident_ids();
        for session_id in &session_ids {
            if let Some(handle) = self.resident_handle(session_id) {
                let _ = handle.cmd_tx.send(SessionCommand::AdvertiseCommands);
            }
        }
        session_ids.len()
    }
    pub(super) fn resolve_image_description_model(&self) -> String {
        self.cfg
            .borrow()
            .image_description_model
            .as_deref()
            .unwrap_or(crate::models::default_image_description_model())
            .to_owned()
    }
    fn resolve_session_summary_model(&self) -> String {
        self.cfg
            .borrow()
            .session_summary_model
            .as_deref()
            .unwrap_or(crate::models::default_session_summary_model())
            .to_owned()
    }
    pub(super) fn build_summary_client(
        &self,
        primary: &SamplingConfig,
    ) -> Result<(OaiCompatClient, String), acp::Error> {
        // P42: `primary` can carry a session token seeded for an earlier destination
        // (`seed_client_config_auth_if_available`, or the global fallback when model resolution fails).
        // The summary client is built straight from it, never through `reconstruct_full_config`, so re-check here.
        let mut scrubbed = primary.clone();
        scrubbed.api_key = crate::auth::session_delivery::withhold_session_bearer(
            scrubbed.api_key.take(),
            &scrubbed.base_url,
            Some(&*self.auth_manager),
            "summary_client",
        );
        let primary = &scrubbed;
        if self.cfg.borrow().session.title_policy.unwrap_or_default()
            != crate::agent::config::TitlePolicy::Model
        {
            return OaiCompatClient::new(primary.clone())
                .map(|client| (client, primary.model.clone()))
                .map_err(map_sampling_err_to_acp);
        }
        let slug = self.resolve_session_summary_model();
        let choice = self
            .cfg
            .borrow()
            .explicit_helper_models
            .session_summary_choice(&slug);
        let held = self.auth_manager.current_or_expired();
        let models = self.models_manager.models();
        let endpoints = self.models_manager.endpoints();
        let (disable_api_key_auth, alpha_test_key, client_version) = {
            let cfg = self.cfg.borrow();
            (
                cfg.fuigo_com_config.api_key_auth_disabled(),
                cfg.endpoints.alpha_test_key.clone(),
                cfg.client_version.clone(),
            )
        };
        // P90 F6: in a subscription session an explicit summary helper off the catalog is
        // unusable (the documented fallback below then uses the session's own model), never
        // resolved on the inference route with a stray key.
        let resolved = crate::agent::config::explicit_helper_route(
            crate::agent::config::resolve_aux_model_sampling_config_for_held(
                &slug,
                &models,
                &endpoints,
                held.as_ref(),
                disable_api_key_auth,
                alpha_test_key,
                client_version,
                choice,
                &crate::agent::models::effective_allowlist(&self.cfg.borrow()),
            ),
            self.models_manager.model_in_catalog(&slug),
            primary,
            choice,
        );
        let config = match resolved {
            Some(mut cfg) => {
                crate::agent::config::stamp_session_local_sampler_fields(
                    &mut cfg,
                    primary,
                    primary.client_identifier.clone(),
                    primary.max_retries,
                    choice,
                );
                cfg
            }
            None => {
                summary_fallback_config(primary, slug)
            }
        };
        let model = config.model.clone();
        let client = OaiCompatClient::new(config).map_err(map_sampling_err_to_acp)?;
        Ok((client, model))
    }
    /// P121 (K6). Hand a live session's persistence actor a title client rebuilt from `primary`, the
    /// sampling config the session runs on now. The client built at session setup keeps the route it
    /// was resolved to then, so a model switch or a catalog reload must replace it.
    pub(crate) fn send_summary_helper(&self, handle: &crate::session::SessionHandle, primary: &SamplingConfig) {
        match self.build_summary_client(primary) {
            Ok((client, model)) => {
                let _ = handle.persistence_tx.send(
                    crate::session::persistence::PersistenceMsg::ReplaceSummaryHelper(
                        crate::session::summary::SummaryHelper { client, model },
                    ),
                );
            }
            Err(error) => tracing::warn!(?error, "could not rebuild the session title client; keeping the old one"),
        }
    }

    /// P121 (K6). Rebuild the title client of every resident session (a catalog reload).
    pub(crate) async fn rebuild_summary_helpers_all_sessions(&self) {
        let mut handles = Vec::new();
        self.for_each_resident(|_, handle| handles.push(handle.clone()));
        for handle in handles {
            // The session's own live config, not the catalog's reading of its model id: a reload can
            // map the same id to another entry (another route, possibly a paid one). A session that
            // does not answer keeps the client it has.
            if self.resolve_model_id(&handle.model_id).is_err() {
                // The session's model left the catalog: a config rebuilt now could lose the
                // subscription identity the session was set up with.
                continue;
            }
            let (respond_to, answer) = tokio::sync::oneshot::channel();
            if handle
                .cmd_tx
                .send(crate::session::SessionCommand::GetLiveSamplerConfig { respond_to })
                .is_err()
            {
                continue;
            }
            let Ok(Ok(primary)) = tokio::time::timeout(std::time::Duration::from_secs(5), answer).await else {
                continue;
            };
            self.send_summary_helper(&handle, &primary);
        }
    }

    /// P121 (K6). Start (once) the task that rebuilds helper clients whenever the model catalog is
    /// reloaded. Bound to the agent, so it ends with it.
    pub(crate) fn ensure_helper_rebuild_watcher(&self) {
        if self.helper_watcher_started.replace(true) {
            return;
        }
        let mut reloads = self.models_manager.subscribe_catalog_reload();
        self.spawn_bound(move |agent_ref| {
            Box::pin(async move {
                while reloads.changed().await.is_ok() {
                    agent_ref.get().rebuild_summary_helpers_all_sessions().await;
                }
            })
        });
    }
    fn has_proxy_credentials(&self) -> bool {
        self.cfg.borrow().endpoints.deployment_key.is_some()
            || self.auth_manager.current_or_expired().is_some_and(|a| a.is_fuigo_auth())
    }
    /// `true` for session-based ACP auth methods.
    pub(super) fn is_session_based_auth(&self) -> bool {
        self.auth_method_id
            .load()
            .as_deref()
            .is_some_and(crate::agent::auth_method::is_session_based_method)
    }
    /// Publish the current ACP auth method into the shared live handle so every running session's per-turn auth gate observes it on its next turn.
    pub(super) fn set_auth_method(&self, id: acp::AuthMethodId) {
        self.auth_method_id.store(Some(std::sync::Arc::new(id)));
    }
    /// Publish model-owned credentials for voice/tools static fallthrough.
    /// Only [`ModelEntry::own_credential`], not `sampling_config.api_key` (which may be a session JWT).
    pub(crate) fn sync_process_static_api_key(&self, preferred_model_id: Option<&str>) {
        if self.cfg.borrow().fuigo_com_config.api_key_auth_disabled() {
            self.auth_manager.set_process_static_api_key(None);
            return;
        }
        let models = self.models_manager.models();
        let current = self.models_manager.current_model_id();
        self.auth_manager
            .set_process_static_api_key(
                byok_from_models(&models, preferred_model_id, current.0.as_ref()),
            );
    }
    /// Return auth for sync config construction.
    pub(super) fn current_or_buffered_auth(&self) -> Option<crate::auth::FuigoAuth> {
        self.auth_manager
            .current()
            .or_else(|| {
                if self.is_session_based_auth() {
                    let auth = self.auth_manager.expired_auth();
                    if auth.is_some() {
                        fuigo_telemetry::unified_log::info(
                            "auth buffered token fallback",
                            None,
                            None,
                        );
                    }
                    auth
                } else {
                    None
                }
            })
    }
    fn has_managed_mcp_auth(&self) -> bool {
        self.auth_manager
            .current_or_expired()
            .is_some_and(|a| a.is_managed_mcp_eligible())
    }
    fn can_fetch_managed_mcp_gateway_tools(&self) -> bool {
        self.cfg.borrow().managed_mcp_gateway_tools_enabled
            && self.has_managed_mcp_auth()
    }
    pub(crate) async fn get_managed_mcp_gateway_tool_catalog(
        &self,
    ) -> Option<crate::session::managed_mcp::GatewayToolCatalog> {
        if !self.can_fetch_managed_mcp_gateway_tools() {
            self.managed_mcp_cache.lock().await.disable_gateway_tools();
            return None;
        }
        self.managed_mcp_cache.lock().await.enable_gateway_tools();
        let proxy_url = self.cfg.borrow().endpoints.proxy_url();
        let auth_key = self
            .auth_manager
            .get_valid_token()
            .await
            .ok()
            .or_else(|| self.auth_manager.current_or_expired().map(|a| a.key));
        crate::session::managed_mcp::get_or_fetch_gateway_tool_catalog(
                &self.managed_mcp_cache,
                &proxy_url,
                auth_key.as_deref(),
            )
            .await
    }
    pub(crate) fn managed_mcp_cache(
        &self,
    ) -> &crate::session::managed_mcp::ManagedMcpStateHandle {
        &self.managed_mcp_cache
    }
    pub(crate) fn disable_managed_gateway_tools_and_refresh_sessions(&self) {
        self.disable_managed_gateway_tools_and_refresh_sessions_with_txs({
            let mut txs = Vec::new();
            self.session_registry
                .for_each_resident(|_, handle| {
                    txs.push(handle.cmd_tx.clone());
                });
            txs
        });
    }
    fn disable_managed_gateway_tools_and_refresh_sessions_with_txs(
        &self,
        session_txs: Vec<tokio::sync::mpsc::UnboundedSender<SessionCommand>>,
    ) {
        let cache = self.managed_mcp_cache.clone();
        tokio::task::spawn_local(async move {
            cache.lock().await.disable_gateway_tools();
            for tx in session_txs {
                let _ = tx.send(SessionCommand::RefreshMcpSearchIndex);
            }
        });
    }
    pub(crate) fn spawn_managed_gateway_tool_catalog_fetch(&self) {
        let session_txs = self.resident_cmd_txs();
        if !self.can_fetch_managed_mcp_gateway_tools() {
            self.disable_managed_gateway_tools_and_refresh_sessions_with_txs(
                session_txs,
            );
            return;
        }
        let cache = self.managed_mcp_cache.clone();
        let proxy_url = self.cfg.borrow().endpoints.proxy_url();
        let auth_manager = self.auth_manager.clone();
        tokio::task::spawn_local(async move {
            let auth_key = auth_manager
                .get_valid_token()
                .await
                .ok()
                .or_else(|| auth_manager.current_or_expired().map(|a| a.key));
            if !auth_manager
                .current_or_expired()
                .is_some_and(|a| a.is_managed_mcp_eligible())
            {
                cache.lock().await.disable_gateway_tools();
                for tx in session_txs {
                    let _ = tx.send(SessionCommand::RefreshMcpSearchIndex);
                }
                return;
            }
            cache.lock().await.enable_gateway_tools();
            crate::session::managed_mcp::get_or_fetch_gateway_tool_catalog(
                    &cache,
                    &proxy_url,
                    auth_key.as_deref(),
                )
                .await;
            for tx in session_txs {
                let _ = tx.send(SessionCommand::RefreshMcpSearchIndex);
            }
        });
    }
    /// Rebuild `search_tool` in every live session after a fresh gateway tool catalog committed.
    ///
    /// Gateway tools live in the agent-level catalog, not per-session `McpServers`.
    /// Callers skip on a failed refetch so the last-good index stays.
    pub(crate) fn refresh_mcp_search_index_in_sessions(&self) {
        let session_txs = self.resident_cmd_txs();
        for tx in session_txs {
            let _ = tx.send(SessionCommand::RefreshMcpSearchIndex);
        }
    }
    /// `mcp/list` catalog fetch: optional cache bust, then gateway list, then fan `RefreshMcpSearchIndex` only when a fresh catalog commits.
    ///
    /// Gateway off (or no eligible auth) goes through [`Self::get_managed_mcp_gateway_tool_catalog`].
    /// That path disables the cache the same way initialize does.
    pub(crate) async fn fetch_gateway_catalog_for_mcp_list(
        &self,
        cache: bool,
    ) -> Option<crate::session::managed_mcp::GatewayToolCatalog> {
        if !cache {
            crate::session::managed_mcp::invalidate_gateway_tool_cache(
                    self.managed_mcp_cache(),
                )
                .await;
        }
        let catalog = self.get_managed_mcp_gateway_tool_catalog().await;
        if !cache && catalog.is_some() {
            self.refresh_mcp_search_index_in_sessions();
        }
        catalog
    }
    /// Resolve the launch dir's project-scope trust verdict ONCE and return it with its path.
    ///
    /// Memoizes the single [`folder_trust::resolve_launch_dir_trust`] gather (see it for the dedup and TOCTOU contract).
    /// `ensure_plugin_registry` and `ensure_local_workspace_ops` share one point-in-time verdict instead of each re-scanning.
    /// The sub-millisecond, startup-only window between them is intentional; the cross-session TOCTOU re-scan is preserved per the contract.
    fn prime_launch_dir_trust(&self) -> (&std::path::Path, bool) {
        let trust = *self
            .launch_dir_trust
            .get_or_init(|| {
                let remote_settings = self.cfg.borrow().remote_settings.clone();
                folder_trust::resolve_launch_dir_trust(
                    &self.launch_cwd,
                    remote_settings.as_ref(),
                )
            });
        (&self.launch_cwd, trust)
    }
    /// Resolve folder trust and load launch-dir MCP configs after `initialize` returns.
    /// The walks are synchronous and expensive in large monorepos.
    /// They must not block the ACP response (fuigo-desktop sends `initialize` immediately).
    pub(super) fn spawn_initialize_launch_mcp_setup(&self) {
        let cwd = self.launch_cwd.clone();
        let compat = self.cfg.borrow().compat_resolved;
        let remote_settings = self.cfg.borrow().remote_settings.clone();
        let gateway = self.gateway.clone();
        let agent_mcp_state = self.agent_mcp_state.clone();
        tokio::task::spawn_local(async move {
            let local_mcp_servers = match tokio::task::spawn_blocking(move || {
                    let local = crate::util::config::load_mcp_servers(&cwd, &compat);
                    folder_trust::resolve_and_record(
                        &cwd,
                        remote_settings.as_ref(),
                        false,
                    );
                    // MC-03: the sessionless pool installs only what the launch gate admits.
                    crate::session::mcp_admission::admit_mcp_launch(
                        folder_trust::filter_untrusted_project_mcp(&cwd, local),
                    )
                    .servers()
                })
                .await
            {
                Ok(servers) => servers,
                Err(e) => {
                    tracing::warn!(error = %e, "initialize MCP setup task failed");
                    return;
                }
            };
            if !local_mcp_servers.is_empty() {
                agent_mcp_state.lock().await.update_configs(local_mcp_servers.clone());
            }
            crate::extensions::mcp::notify_servers_updated(&gateway, &local_mcp_servers)
                .await;
        });
    }
    pub(crate) fn agent_mcp_state(
        &self,
    ) -> std::sync::Arc<tokio::sync::Mutex<crate::session::mcp_servers::McpState>> {
        self.agent_mcp_state.clone()
    }
    /// Build the launch-dir plugin registry snapshot on first use.
    ///
    /// Boot-time discovery was deferred past ACP `initialize`, leaving `plugin_registry_handle` empty.
    /// The cwd-to-git-root and user/marketplace walks stalled fuigo-desktop's first `initialize`.
    /// That shared snapshot still backs the launch-dir plugin MCP/LSP merges read in `resolve_mcp_servers` and the session LSP build.
    /// So populate it lazily, off the `initialize` critical path, on the first session-creating call.
    /// Runs the discovery walk once; per-session `build_for_cwd` still re-resolves project-scoped plugins for each session's own cwd.
    pub(super) fn ensure_plugin_registry(&self) {
        if self.plugin_registry_initialized.replace(true) {
            return;
        }
        let (cwd, trusted) = self.prime_launch_dir_trust();
        let mut plugins = self.cfg.borrow().plugins.clone();
        plugins.merge_claude_enabled_plugins(Some(cwd));
        let disk_config = plugins.to_discovery_config();
        let count = self
            .plugin_registry_handle
            .reload(Some(cwd), &disk_config, trusted, false);
        tracing::debug!(
            plugin_count = count,
            "lazily populated plugin registry snapshot"
        );
    }
    /// Admit client servers and merge local / plugin / client sources.
    ///
    /// The plugins are the session's own: those of `resident`, or a set built for `cwd`, which is returned for the
    /// spawn. The process-wide registry is ensured first for what has no session.
    pub(super) async fn resolve_mcp_servers(
        &self,
        client_servers: Vec<acp::McpServer>,
        cwd: &std::path::Path,
        session_plugin_dirs: Vec<std::path::PathBuf>,
        resident: Option<crate::session::LivePluginRegistry>,
    ) -> Result<
        (
            crate::session::managed_mcp::ClientMcpSeed,
            Vec<acp::McpServer>,
            Option<super::SessionPlugins>,
        ),
        acp::Error,
    > {
        self.ensure_plugin_registry();
        let compat = self.cfg.borrow().compat_resolved;
        let plugin_handle = self.plugin_registry_handle.clone();
        // The merge records held campaign definitions in the approvals store: blocking file I/O, off the agent thread.
        let cwd = cwd.to_path_buf();
        let merge = move || {
            let (plugins, built) = match resident {
                Some(live) => (live.get(), None),
                None => {
                    let trusted = folder_trust::project_scope_allowed(&cwd);
                    let registry =
                        build_session_plugins(&plugin_handle, &cwd, &session_plugin_dirs, trusted);
                    (registry.clone(), Some(super::SessionPlugins { trusted, registry }))
                }
            };
            let admitted = crate::session::managed_mcp::admit_client_mcp_servers_for_seed(
                client_servers,
                &cwd,
                &compat,
                plugins.as_deref(),
            );
            (admitted, built)
        };
        let (crate::session::managed_mcp::AdmittedClientServers { seed, merged }, plugins) =
            match crate::session::managed_mcp::on_pool_in_scope(merge).await {
                Ok(admitted) => admitted,
                Err(e) => {
                    // As `handle_update_mcp_servers`: a session without its MCP servers must not start silently.
                    tracing::warn!(error = %e, "MCP merge not run: the blocking pool did not run it");
                    return Err(crate::acp_error::internal_error(
                        "the blocking pool did not run the MCP merge".to_string(),
                    ));
                }
            };
        Ok((seed, merged, plugins))
    }
    /// Send [`SessionCommand::Shutdown`] to every live session actor and wait up to `grace` for them to exit (SessionEnd hooks, memory save, etc.).
    ///
    /// Call on non-leader process quit **after** the cancel token fires but **before** dropping the agent / exiting the process.
    /// Otherwise session actors are killed mid-hook.
    /// Mirrors the leader auto-update / relaunch flush path ([`crate::agent::activity::AgentActivity::flush_all_sessions`]).
    pub async fn flush_all_sessions(&self, grace: std::time::Duration) {
        self.activity.flush_all_sessions(grace).await;
    }
    /// F2-SHARE: adopt the host's sharing pool. Only a host that closes it on every exit calls this.
    pub fn set_share_pool(&self, pool: fuigo_mcp::share_pool::SharePool) {
        let _ = self.share_pool.set(pool);
    }
    /// Best-effort fan-out of a new session's `cwd` to the leader's `ConfigFileWatcher` for dynamic non-recursive registration.
    /// No-op if `set_config_watcher_path_tx` was never called (simple mode, tests) or if the receiver has been dropped.
    /// Watcher errors are logged inside the spawned task and do NOT propagate here.
    pub(crate) fn notify_session_cwd_for_watch(&self, cwd: &std::path::Path) {
        if let Some(tx) = self.config_watcher_path_tx.as_ref()
            && tx.send(cwd.to_path_buf()).is_err()
        {
            tracing::debug!(
                cwd = %cwd.display(),
                "config watcher path channel closed; session cwd not registered"
            );
        }
    }
    /// Returns `(base_url, user_token, optional_extra_access_key, deployment_key)`.
    /// Used by both [`feedback_client`] and session spawning.
    #[allow(clippy::type_complexity)]
    fn feedback_credentials(
        &self,
    ) -> Option<(String, Option<String>, Option<String>, Option<String>)> {
        if !self.has_proxy_credentials() {
            return None;
        }
        let user_token = self
            .auth_manager
            .current_or_expired()
            .filter(|a| a.is_fuigo_auth())
            .map(|a| a.key.clone());
        let cfg = self.cfg.borrow();
        let base_url = cfg.endpoints.resolve_feedback_base_url();
        let alpha_test_key = cfg.endpoints.alpha_test_key.clone();
        let deployment_key = cfg.endpoints.deployment_key.clone();
        Some((base_url, user_token, alpha_test_key, deployment_key))
    }
    pub(super) fn ensure_telemetry_client(&self) {
        crate::auth::credential_provider::sync_external_otel_identity();
        let cfg = self.cfg.borrow();
        let mode = cfg.resolve_telemetry_mode().value;
        if !mode.is_disabled() {
            let Some(auth) = self
                .auth_manager
                .current()
                .filter(|a| {
                    a.is_fuigo_auth() || a.auth_mode == crate::auth::AuthMode::ApiKey
                }) else {
                return;
            };
            let subscription_tier = resolve_subscription_tier_for_telemetry(
                cfg
                    .remote_settings
                    .as_ref()
                    .and_then(|rs| rs.subscription_tier_display.clone()),
                Some(&auth),
            );
            let (user_id, team_id) = if auth.is_fuigo_auth() {
                (Some(auth.user_id), auth.team_id)
            } else {
                (None, auth.team_id)
            };
            fuigo_telemetry::client::init_if_needed(
                cfg.telemetry.clone(),
                mode,
                user_id,
                team_id,
                cfg.endpoints.deployment_key.clone(),
                self.origin_client_info_from_meta(None),
                fuigo_version::VERSION.to_owned(),
                subscription_tier,
                crate::http::shared_client(),
            );
        }
    }
    pub(crate) fn feedback_client(&self) -> Option<FeedbackClient> {
        let (base_url, user_token, alpha_test_key, deployment_key) = self
            .feedback_credentials()?;
        Some(
            FeedbackClient::new(base_url, user_token)
                .with_alpha_test_key(alpha_test_key)
                .with_deployment_key(deployment_key)
                .with_auth_manager(self.auth_manager.clone()),
        )
    }
    /// Build a `RegistryConfig` if the feature is enabled (for passing to persistence actor).
    pub(super) fn build_registry_config(
        &self,
    ) -> Option<crate::session::RegistryConfig> {
        let remote = self
            .cfg
            .borrow()
            .remote_settings
            .as_ref()
            .and_then(|s| s.session_registry_enabled);
        if !self.session_registry_local.or(remote).unwrap_or(false) {
            return None;
        }
        let auth = self.auth_manager.current_or_expired()?;
        if !auth.is_fuigo_auth() {
            return None;
        }
        let key = auth.key.clone();
        let cfg = self.cfg.borrow();
        Some(crate::session::RegistryConfig {
            base_url: cfg.endpoints.proxy_url(),
            user_token: key,
            deployment_key: cfg.endpoints.deployment_key.clone(),
            alpha_test_key: cfg.endpoints.alpha_test_key.clone(),
        })
    }
    /// Delegates to `build_registry_config()` for the enabled check and config.
    pub(crate) fn session_registry_client(
        &self,
    ) -> Option<crate::agent::session_registry_client::SessionRegistryClient> {
        let cfg = self.build_registry_config()?;
        Some(
            crate::agent::session_registry_client::SessionRegistryClient::new(
                    cfg.base_url,
                    cfg.user_token,
                )
                .with_deployment_key(cfg.deployment_key)
                .with_alpha_test_key(cfg.alpha_test_key)
                .with_auth(self.auth_manager.clone()),
        )
    }
    pub(crate) fn conversations_client(
        &self,
    ) -> Option<crate::remote::ConversationsClient> {
        if !crate::session::unified_list::conversations_lane_active() {
            return None;
        }
        Some(crate::remote::ConversationsClient::new(self.auth_manager.clone()))
    }
    pub(crate) fn workspaces_client(&self) -> crate::remote::WorkspacesClient {
        crate::remote::WorkspacesClient::new(self.auth_manager.clone())
    }
    /// Pre-session command availability snapshot.
    ///
    /// Used by the `fuigo/commands/list` ext method and the `InitializeResponse._meta` path (`builtin_commands()`).
    /// Both fire before any session exists.
    /// The eventual agent's toolset is unknown (it depends on the model the user picks).
    /// So runtime/tool-dependent gates (`/flush`, `/loop`, `/memory`, …) fail closed.
    /// The session-scoped `available_commands_update` in `acp_session.rs` fills in the real per-model gating as soon as a session starts.
    pub(crate) fn command_availability(
        &self,
    ) -> crate::session::slash_commands::CommandAvailability {
        crate::session::slash_commands::CommandAvailability {
            goal: self.cfg.borrow().resolve_goal().value,
            workflows: self.cfg.borrow().resolve_workflows().value,
            ..crate::session::slash_commands::CommandAvailability::default()
        }
    }
    /// `true` when data collection should be suppressed (team ZDR or coding-data-retention opt-out).
    /// Delegates to [`AuthManager::is_data_collection_disabled`].
    pub(crate) fn is_data_collection_disabled(&self) -> bool {
        self.auth_manager.is_data_collection_disabled()
    }
    /// Telemetry enabled and not ZDR. Same gate as session `telemetry_enabled`.
    pub(crate) fn product_analytics_enabled(&self) -> bool {
        self.cfg.borrow().is_telemetry_enabled()
            && !self.auth_manager.current_or_expired().is_some_and(|a| a.is_zdr_team())
    }
    /// Re-sync the `Send` mirror of `cfg.is_trace_upload_enabled()` that the per-session collection gates read.
    /// `cfg` is `!Send`; the gates run on the tokio pool.
    /// Must be called after any mid-session config change that can flip the switch, i.e. every `remote_settings` rewrite.
    pub(super) fn sync_collection_config_gate(&self) {
        self.trace_upload_live
            .store(
                self.cfg.borrow().is_trace_upload_enabled(),
                std::sync::atomic::Ordering::Relaxed,
            );
    }
    /// Current client type as set by the most recent `initialize()` call.
    pub(crate) fn client_type(&self) -> ClientType {
        *self.client_type.borrow()
    }
    /// Most recently allocated turn number for `sid`, or `None` if the session has not started a turn yet.
    pub(crate) fn session_turn_number(&self, sid: &acp::SessionId) -> Option<u64> {
        self.session_registry.turn_number(sid)
    }
    /// Return the current FuigoAuth credentials, if authenticated and not expired.
    pub(crate) fn current_auth(&self) -> Option<crate::auth::FuigoAuth> {
        self.auth_manager.current()
    }
    /// Shared plugin registry handle used by extensions for snapshot/reload.
    pub(crate) fn plugin_registry_handle(
        &self,
    ) -> &fuigo_agent::plugins::SharedPluginRegistryHandle {
        &self.plugin_registry_handle
    }
    /// `true` when the agent runs in writeback storage mode.
    pub(crate) fn is_writeback_storage(&self) -> bool {
        matches!(self.storage_mode.get(), StorageMode::Writeback)
    }
    /// Resolved cli-chat-proxy base for session features (via `proxy_url`).
    /// Not for the deployment-config fetch.
    pub(crate) fn cli_chat_proxy_base_url(&self) -> String {
        self.cfg.borrow().endpoints.proxy_url()
    }
    pub(crate) fn alpha_test_key(&self) -> Option<String> {
        self.cfg.borrow().endpoints.alpha_test_key.clone()
    }
    /// Build the process-lifetime local `WorkspaceOps` on first use.
    ///
    /// Deferred past ACP wiring so `initialize` can respond before folder-trust scans and `WorkspaceHandle::new_minimal` run.
    /// This is the same boot stall as plugin discovery on fuigo-desktop Windows.
    fn ensure_local_workspace_ops(
        &self,
    ) -> Result<fuigo_workspace::WorkspaceOps, acp::Error> {
        if let Some(ops) = self.workspace_ops.borrow().clone() {
            return Ok(ops);
        }
        let (cwd, project_lsp_trusted) = self.prime_launch_dir_trust();
        let workspace_identity = self
            .auth_manager
            .current_or_expired()
            .map(|a| match a.team_id.filter(|t| !t.is_empty()) {
                Some(team) => {
                    fuigo_workspace::WorkspaceIdentity::team(a.user_id, team)
                }
                None => {
                    fuigo_workspace::WorkspaceIdentity::new(
                        a.user_id,
                        a.principal_type,
                        a.principal_id,
                    )
                }
            })
            .unwrap_or_default();
        let ops = match fuigo_workspace::handle::WorkspaceHandle::new_minimal(
            cwd.to_path_buf(),
            workspace_identity,
            project_lsp_trusted,
            crate::util::config::effective_shell_env_policy(),
        ) {
            Ok(handle) => fuigo_workspace::WorkspaceOps::local(handle),
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "failed to create local WorkspaceHandle"
                );
                return Err(
                    crate::acp_error::internal_error("workspace not initialized"),
                );
            }
        };
        *self.workspace_ops.borrow_mut() = Some(ops.clone());
        Ok(ops)
    }
    /// Resolve the workspace ops, returning `Err` if not yet initialized.
    ///
    /// Only `None` before the first lazy local build via [`Self::ensure_local_workspace_ops`].
    /// Called at the `ext_method` dispatch boundary and in session spawn; extensions receive the resolved `&WorkspaceOps` directly.
    pub(crate) fn resolve_workspace_ops(
        &self,
    ) -> Result<fuigo_workspace::WorkspaceOps, acp::Error> {
        let ops = self.ensure_local_workspace_ops()?;
        if let Some(handle) = ops.workspace_handle() && !handle.has_client_ext_sink() {
            let gw = self.gateway.clone();
            handle
                .set_client_ext_sink(
                    std::sync::Arc::new(move |method: String, params: serde_json::Value| {
                        if let Ok(raw) = serde_json::value::to_raw_value(&params) {
                            gw.forward_fire_and_forget(
                                acp::ExtNotification::new(method, raw.into()),
                            );
                        }
                    }),
                );
        }
        Ok(ops)
    }
    /// Derive the current `AuthType` from auth method and auth manager state.
    ///
    /// Conceptually, `AuthType` describes *which authentication mechanism this session uses*, not *whether we currently have a live bearer*.
    /// Bearer liveness is tracked by the auth manager; the mechanism is fixed by `auth_method_id`.
    ///
    /// Returns `SessionToken` when EITHER:
    ///   - `auth_manager` currently has a live (non-expired) credential, OR
    ///   - the active auth method is session-based (`cached_token`, `grok.com`, `oidc`), even if the in-memory token is currently expired or missing.
    ///
    /// Returns `ApiKey` only when the auth method is BYOK (`fuigo.api_key`) or no auth method has been selected yet AND no live credential exists.
    ///
    /// The session-based clause is load-bearing.
    /// Without it, chat_state can get locked into `auth_type = ApiKey` and skip token refresh on later prompts.
    pub(crate) fn auth_type(&self) -> fuigo_chat_state::AuthType {
        if self.auth_manager.current().is_some() || self.is_session_based_auth() {
            fuigo_chat_state::AuthType::SessionToken
        } else {
            fuigo_chat_state::AuthType::ApiKey
        }
    }
    /// Fall through to `fuigo.api_key` if the startup probe still allows it, else `grok.com`.
    /// `None` when `preferred_method` is pinned.
    pub(super) fn cached_token_fallthrough_method_id(
        &self,
    ) -> Option<acp::AuthMethodId> {
        let preferred = self.cfg.borrow().fuigo_com_config.preferred_method;
        let id = auth_method::method_id_after_cached_token_unavailable(
            auth_method::should_advertise_fuigo_api_key_with_env_ok(
                self.cfg.borrow().fuigo_com_config.api_key_auth_disabled(),
                self.models_manager.models().values(),
                self.auth_manager.first_party_env_api_key_ok(),
            ),
            preferred,
        )?;
        Some(acp::AuthMethodId::new(id))
    }
    /// Shared exit for missing/expired/legacy `cached_token`: fall through with `use_oauth` only when the target is interactive `grok.com`.
    /// When `preferred_method` is pinned, fail instead of falling through.
    pub(super) async fn authenticate_after_cached_token_unavailable(
        &self,
        arguments: acp::AuthenticateRequest,
    ) -> Result<AuthenticateResponse, acp::Error> {
        let Some(method_id) = self.cached_token_fallthrough_method_id() else {
            let preferred = self.cfg.borrow().fuigo_com_config.preferred_method;
            let msg = match preferred {
                Some(crate::auth::PreferredAuthMethod::ApiKey) => {
                    auth_method::PREFERRED_API_KEY_UNAVAILABLE
                }
                _ => auth_method::PREFERRED_OIDC_UNAVAILABLE,
            };
            tracing::info!(%msg, "cached_token unavailable; preferred_method forbids fallthrough");
            fuigo_telemetry::unified_log::warn(
                "auth cached_token fallthrough blocked by preferred_method",
                None,
                Some(
                    serde_json::json!({
                    "preferred_method": preferred.map(|p| format!("{p:?}")),
                }),
                ),
            );
            return Err(crate::acp_error::auth_required(msg));
        };
        let meta = if method_id.0.as_ref() == auth_method::FUIGO_COM_METHOD_ID {
            serde_json::json!({ "use_oauth": true }).as_object().cloned()
        } else {
            arguments.meta
        };
        tracing::info!(fallback = %method_id.0, "cached_token fallthrough");
        fuigo_telemetry::unified_log::warn(
            "auth cached_token fallthrough",
            None,
            Some(serde_json::json!({ "fallback": method_id.0.as_ref() })),
        );
        acp::Agent::authenticate(
                self,
                acp::AuthenticateRequest::new(method_id).meta(meta),
            )
            .await
    }
    pub(crate) fn deployment_key(&self) -> Option<String> {
        self.cfg.borrow().endpoints.deployment_key.clone()
    }
    /// Apply settings side effects and push `fuigo/settings/update` to clients.
    /// Shared tail for every settings-arrival site.
    pub(super) fn on_remote_settings_changed(&self) {
        crate::agent::config::apply_remote_settings_side_effects(
            self.cfg.borrow().remote_settings.as_ref(),
        );
        if let Some(identity) = self
            .auth_manager
            .current_or_expired()
            .filter(|a| a.is_fuigo_auth())
            .map(|a| a.user_id)
        {
            self.tier_allowed
                .set(
                    super::settings_allow_access(
                        self.cfg.borrow().remote_settings.as_ref(),
                    ),
                );
            *self.allow_access_resolved_for.borrow_mut() = Some(identity);
        }
        self.reapply_storage_mode();
        self.reapply_official_marketplace();
        {
            let cfg_snapshot = self.cfg.borrow().clone();
            if self.session_registry.resident_count() == 0 {
                self.models_manager.apply_config_reselecting_default(cfg_snapshot);
            } else {
                self.models_manager.apply_config(cfg_snapshot);
            }
        }
        self.sync_collection_config_gate();
        self.emit_settings_update_notification();
        self.emit_announcements(AnnouncementsPushMode::IfChanged);
        self.reconfigure_heap_profile_monitor();
    }
    /// Re-evaluates the official-marketplace auto-register gate now that remote settings exist.
    /// `init_process` ran the same gate at boot without them, so a settings-targeted (not env-set) team would otherwise never register.
    /// Idempotent: a no-op once installed.
    fn reapply_official_marketplace(&self) {
        if self.cfg.borrow().resolve_official_marketplace_auto_register().value {
            crate::extensions::marketplace::ensure_official_marketplace_source(
                &crate::util::fuigo_home::fuigo_home(),
            );
        }
    }
    /// Upgrade storage mode from newly-arrived remote settings.
    /// Mirrors the `resolve_config` gate: only upgrades from `Local`, writeback needs fuigo auth.
    fn reapply_storage_mode(&self) {
        if self.storage_mode.get() != StorageMode::Local {
            return;
        }
        let resolved_mode = {
            let cfg = self.cfg.borrow();
            if cfg.mode == crate::agent::config::AgentMode::Generic {
                return;
            }
            let has_fuigo_auth = self
                .auth_manager
                .current_or_expired()
                .is_some_and(|a| a.is_fuigo_auth());
            StorageMode::from_remote_gated(cfg.remote_settings.as_ref(), has_fuigo_auth)
        };
        if resolved_mode == self.storage_mode.get() {
            return;
        }
        tracing::info!(?resolved_mode, "storage mode upgraded from remote settings");
        self.storage_mode.set(resolved_mode);
        if resolved_mode == StorageMode::Writeback {
            self.session_registry
                .for_each_resident(|_, handle| {
                    let _ = handle
                        .persistence_tx
                        .send(crate::session::persistence::PersistenceMsg::UpgradeToWriteback {
                            auth_manager: self.auth_manager.clone(),
                        });
                });
        }
    }
    /// Run the blocking `/settings` fetch for `auth` off the runtime thread.
    async fn fetch_settings(
        &self,
        auth: &crate::auth::FuigoAuth,
    ) -> crate::remote::SettingsFetch {
        let (base_url, alpha) = {
            let cfg = self.cfg.borrow();
            (cfg.endpoints.proxy_url(), cfg.endpoints.alpha_test_key.clone())
        };
        let auth = auth.clone();
        match tokio::task::spawn_blocking(move || crate::remote::fetch_settings_blocking(
                &base_url,
                &auth,
                alpha.as_deref(),
            ))
            .await
        {
            Ok(outcome) => outcome,
            Err(e) => {
                tracing::warn!(error = %e, "settings fetch task panicked");
                crate::remote::SettingsFetch::Retry
            }
        }
    }
    /// Fetch remote settings for `auth` and drive the external-OTEL gate from the outcome.
    /// Re-closes the gate first only on an account switch, then hands the outcome to [`OtelGate::resolve`].
    /// That returns the settings only on a successful fetch for the still-live identity.
    /// Both post-auth callers funnel through here.
    ///
    /// [`OtelGate::resolve`]: crate::agent::otel_gate::OtelGate::resolve
    pub(super) async fn fetch_settings_resolving_gate(
        &self,
        auth: &crate::auth::FuigoAuth,
    ) -> Option<crate::util::config::RemoteSettings> {
        let identity = auth.user_id.clone();
        let channel = {
            let proxy_url = self.cfg.borrow().endpoints.proxy_url();
            crate::agent::otel_gate::policy_channel_for(&proxy_url)
        };
        self.otel_gate.rearm_on_switch(&identity, channel);
        let outcome = self
            .settings_manager
            .fetch(auth, || self.fetch_settings_self_healing_401(auth))
            .await;
        let live = self.auth_manager.current_or_expired().map(|a| a.user_id);
        match outcome {
            Some(outcome) => self.otel_gate.resolve(&identity, outcome, live.as_deref()),
            None => None,
        }
    }
    /// Fetch settings; on a `401` try one self-healing [`AuthManager::auth`] refresh and re-fetch if it yields a *different* token.
    /// This recovers a 401 from a token that expired mid-fetch.
    /// The caller waits at most `STARTUP_AUTH_REFRESH_TIMEOUT`, but the refresh is spawned and runs to completion past the deadline.
    /// Dropping it mid-exchange could abandon an IdP response carrying the rotated refresh token.
    /// On timeout or error the original `Rejected` stands.
    async fn fetch_settings_self_healing_401(
        &self,
        auth: &crate::auth::FuigoAuth,
    ) -> crate::remote::SettingsFetch {
        let outcome = self.fetch_settings(auth).await;
        if matches!(outcome, crate::remote::SettingsFetch::Rejected) {
            let manager = self.auth_manager.clone();
            let attempt = tokio::spawn(async move { manager.auth().await });
            if let Ok(Ok(Ok(fresh))) = tokio::time::timeout(
                    crate::http::STARTUP_AUTH_REFRESH_TIMEOUT,
                    attempt,
                )
                .await && fresh.key != auth.key
            {
                return self.fetch_settings(&fresh).await;
            }
        }
        outcome
    }
    /// Writes remote settings into `cfg` along with the fields derived from them, so no derived field drifts between post-fetch callers.
    pub(super) fn store_remote_settings(
        &self,
        settings: crate::util::config::RemoteSettings,
    ) {
        let mut cfg = self.cfg.borrow_mut();
        cfg.remote_settings = Some(settings);
        crate::util::config::sync_campaign_fields(&mut cfg);
        if let Some(v) = cfg
            .remote_settings
            .as_ref()
            .and_then(|s| s.path_not_found_hints)
        {
            cfg.path_not_found_hints = v;
        }
    }
    /// Stores settings and fans out side effects via [`Self::on_remote_settings_changed`].
    /// Shared tail for callers that do not also re-init the telemetry client (those use [`Self::refresh_remote_settings`]).
    pub(super) fn install_remote_settings(
        &self,
        settings: crate::util::config::RemoteSettings,
    ) {
        self.store_remote_settings(settings);
        self.on_remote_settings_changed();
    }
    /// Re-fetch remote settings, re-init the telemetry client, apply side effects, and push `fuigo/settings/update` to clients.
    /// Called from both auth handlers (first install and reauth/account switch).
    ///
    /// Agent-level fields resolved at startup (`worktree_type`, `restore_code`) are NOT re-resolved here.
    /// That requires a broader refactor of the init path.
    pub(super) async fn refresh_remote_settings(&self, auth: &crate::auth::FuigoAuth) {
        if !crate::util::config::resolve_remote_fetch_enabled() {
            tracing::debug!("post-auth settings refresh skipped: remote_fetch disabled");
            return;
        }
        let is_fuigo = auth.is_fuigo_auth();
        let user_id = auth.user_id.clone();
        let team_id = auth.team_id.clone();
        let remote_was_absent = self.cfg.borrow().remote_settings.is_none();
        let Some(settings) = self.fetch_settings_resolving_gate(auth).await else {
            if remote_was_absent {
                self.run_deferred_remote_work();
            }
            return;
        };
        tracing::info!("post-auth settings refreshed");
        self.store_remote_settings(settings);
        let (
            telemetry_config,
            telemetry_mode,
            fuigo_user_id,
            fuigo_team_id,
            deployment_key,
            subscription_tier,
        ) = {
            let cfg = self.cfg.borrow();
            crate::util::config::cache_remote_mcp_startup_timeout_secs(
                cfg.remote_settings.as_ref().and_then(|s| s.mcp_startup_timeout_secs),
            );
            let telemetry_mode = cfg.resolve_telemetry_mode();
            let trace_upload = cfg.resolve_trace_upload();
            tracing::info!(
                telemetry = %telemetry_mode,
                trace_upload = %trace_upload,
                "post-auth data capture config re-resolved",
            );
            let fuigo_user_id = is_fuigo.then(|| user_id.clone());
            let fuigo_team_id = is_fuigo.then(|| team_id.clone()).flatten();
            let telemetry_config = cfg.telemetry.clone();
            let deployment_key = cfg.endpoints.deployment_key.clone();
            let subscription_tier_display = cfg
                .remote_settings
                .as_ref()
                .and_then(|rs| rs.subscription_tier_display.clone());
            (
                telemetry_config,
                telemetry_mode.value,
                fuigo_user_id,
                fuigo_team_id,
                deployment_key,
                subscription_tier_display,
            )
        };
        let subscription_tier = resolve_subscription_tier_for_telemetry(
            subscription_tier,
            self.auth_manager.current_or_expired().as_ref(),
        );
        fuigo_telemetry::client::init(
            telemetry_config,
            telemetry_mode,
            fuigo_user_id,
            fuigo_team_id,
            deployment_key,
            self.origin_client_info_from_meta(None),
            fuigo_version::VERSION.to_owned(),
            subscription_tier,
            crate::http::shared_client(),
        );
        crate::auth::credential_provider::sync_external_otel_identity();
        self.on_remote_settings_changed();
        if remote_was_absent {
            self.run_deferred_remote_work();
        }
    }
    /// Refresh remote settings and re-resolve eagerly-resolved config fields.
    ///
    /// Called on `/new` session creation so feature flags reflect the latest remote settings state without requiring a TUI restart.
    /// Extends [`refresh_remote_settings`] by also re-running [`resolve_runtime_fields`] with the fresh settings.
    ///
    /// In-flight sessions are unaffected; they snapshot config at creation.
    pub(super) async fn refresh_settings_and_reapply(
        &self,
        auth: &crate::auth::FuigoAuth,
    ) {
        self.refresh_remote_settings(auth).await;
        {
            let mut cfg = self.cfg.borrow_mut();
            crate::util::config::sync_campaign_fields(&mut cfg);
            // `sync_campaign_fields` above re-reads the config layers itself and,
            // if that read fails too, clears the campaign-driven FLAGS on the
            // campaign fields (never their values) -- its own deliberate
            // fail-closed rule, pinned by `campaign_field_reset_clears_driven_state`.
            let (loaded, campaign_free) =
                match crate::config::load_effective_config_with_campaign_free() {
                    Ok((effective, campaign_free)) => (Ok(effective), Some(campaign_free)),
                    Err(error) => (Err(error), None),
                };
            reapply_config_after_settings_refresh(
                &mut cfg,
                loaded,
                campaign_free,
                crate::util::config::last_good_config_layers(),
            );
            self.models_manager.publish_helper_models(&cfg);
        }
        self.sync_collection_config_gate();
        self.emit_settings_update_notification();
        self.emit_announcements(AnnouncementsPushMode::Force);
        self.reconfigure_heap_profile_monitor();
    }
    /// Spawns a background task coalesced on `in_flight`: a request while one is in flight is dropped.
    /// The task is bounded by `SETTINGS_REAPPLY_TIMEOUT`.
    /// Returns whether a task was spawned.
    /// `task` gets the agent's [`LocalRef`]; the task is bound to the agent (P83: its drop, e.g. the settings
    /// single-flight's `LeaderGuard`, writes into the agent, so it must never outlive it).
    fn spawn_coalesced_settings_task(
        &self,
        in_flight: &std::rc::Rc<std::cell::Cell<bool>>,
        task: impl for<'a> FnOnce(LocalRef<'a, MvpAgent>) -> futures::future::LocalBoxFuture<'a, ()>,
    ) -> bool {
        if in_flight.replace(true) {
            return false;
        }
        let in_flight = in_flight.clone();
        self.spawn_bound(move |agent_ref| {
            let task = task(agent_ref);
            Box::pin(async move {
                struct ClearOnDrop(std::rc::Rc<std::cell::Cell<bool>>);
                impl Drop for ClearOnDrop {
                    fn drop(&mut self) {
                        self.0.set(false);
                    }
                }
                let _clear = ClearOnDrop(in_flight);
                let _ = tokio::time::timeout(crate::http::SETTINGS_REAPPLY_TIMEOUT, task).await;
            })
        });
        true
    }
    /// Fire-and-forget remote settings refresh for new sessions (at most one in flight).
    pub(super) fn spawn_settings_reapply(&self) {
        let auth_manager = self.auth_manager.clone();
        let _spawned = self
            .spawn_coalesced_settings_task(
                &self.settings_reapply_in_flight,
                move |agent_ref| Box::pin(async move {
                    let auth_result = tokio::time::timeout(
                            crate::http::STARTUP_FETCH_TIMEOUT,
                            auth_manager.auth(),
                        )
                        .await;
                    let mut deferred_to_sibling = false;
                    if let Ok(Ok(auth)) = auth_result {
                        let agent = agent_ref.get();
                        if agent.post_auth_settings_in_flight.get() {
                            deferred_to_sibling = true;
                        } else {
                            agent.refresh_settings_and_reapply(&auth).await;
                        }
                    }
                    if !deferred_to_sibling {
                        agent_ref.get().run_deferred_remote_work();
                    }
                }),
            );
        #[cfg(test)]
        if _spawned {
            self.settings_reapply_spawn_count
                .set(self.settings_reapply_spawn_count.get() + 1);
        }
    }
    /// Resolve post-auth remote settings in the background.
    /// A slow or hung `/settings` then can't gate `authenticate` (and thus the client's first draw).
    /// The external-OTEL gate stays fail-closed until this resolves; the result reaches clients via `fuigo/settings/update`.
    /// Its own guard keeps an in-flight reapply from coalescing away the authenticated identity.
    pub(super) fn spawn_post_auth_settings(&self, auth: crate::auth::FuigoAuth) {
        let _spawned = self
            .spawn_coalesced_settings_task(
                &self.post_auth_settings_in_flight,
                move |agent_ref| Box::pin(async move {
                    let agent = agent_ref.get();
                    agent.refresh_remote_settings(&auth).await;
                    agent.maybe_fetch_post_auth_settings().await;
                }),
            );
        #[cfg(test)]
        if _spawned {
            self.post_auth_settings_spawn_count
                .set(self.post_auth_settings_spawn_count.get() + 1);
        }
    }
    /// Spawn the periodic remote-settings poll that pushes mid-session announcement changes to connected clients.
    /// Idempotent.
    /// Plain loop (no cancellation) like `ensure_session_supervisor`; bound to the agent, so the agent's drop ends it.
    /// Skipped under `cfg!(test)` like the managed-config sync (PTY e2e runs the real binary and is unaffected).
    pub(super) fn spawn_announcements_refresh(&self) {
        if cfg!(test) || self.announcements_refresh_started.replace(true) {
            return;
        }
        self.spawn_bound(|agent_ref| Box::pin(async move {
            let mut interval = tokio::time::interval(announcements_refresh_interval());
            interval.tick().await;
            loop {
                interval.tick().await;
                let result = futures::FutureExt::catch_unwind(
                        std::panic::AssertUnwindSafe(
                            agent_ref.get().poll_announcements_refresh_once(),
                        ),
                    )
                    .await;
                if result.is_err() {
                    tracing::error!("announcements refresh tick panicked; continuing");
                }
            }
        }));
    }
    /// One poll cycle.
    /// With no settings baseline, first population is delegated to the fill-if-missing path (which emits on success).
    /// Otherwise refresh the stored announcements best-effort, then run the emit gate.
    /// The gate runs even when the fetch was skipped or failed, so a pure expiry crossing still clears client banners on time.
    async fn poll_announcements_refresh_once(&self) {
        if self.cfg.borrow().remote_settings.is_none() {
            self.maybe_fetch_post_auth_settings().await;
            return;
        }
        self.fetch_and_store_polled_announcements().await;
        self.emit_announcements(AnnouncementsPushMode::IfChanged);
    }
    /// Fetch half of a poll cycle: fresh settings from the proxy, then the announcements-only apply.
    /// Every failure path is a silent skip; the next tick retries.
    async fn fetch_and_store_polled_announcements(&self) {
        let Ok(auth) = self.auth_manager.auth().await else {
            tracing::debug!("announcements refresh skipped: not authenticated");
            return;
        };
        let pre_fetch = self
            .cfg
            .borrow()
            .remote_settings
            .as_ref()
            .and_then(|s| s.announcements.clone());
        let Some(settings) = self.fetch_remote_settings(auth).await else {
            tracing::debug!("announcements refresh skipped: settings fetch failed");
            return;
        };
        self.apply_polled_announcements(settings, pre_fetch);
    }
    /// Store the polled announcements unless another writer (full refresh / paywall unblock) landed mid-fetch.
    /// In that case this fetch is stale and the next tick reconciles.
    /// Emission is `emit_announcements`'s job, not this store's.
    pub(super) fn apply_polled_announcements(
        &self,
        fresh: crate::util::config::RemoteSettings,
        pre_fetch: Option<Vec<fuigo_announcements::RemoteAnnouncement>>,
    ) {
        let mut cfg = self.cfg.borrow_mut();
        let Some(stored) = cfg.remote_settings.as_mut() else {
            return;
        };
        if stored.announcements != pre_fetch {
            tracing::debug!("announcements poll apply skipped: settings changed mid-fetch");
            return;
        }
        stored.announcements = fresh.announcements;
    }
    /// The single announcements push gate: every `remote_settings` writer funnels through here.
    /// Emits `fuigo/announcements/update` and advances the last-emitted baseline per [`announcements_push_payload`].
    /// `mode` decides when an unchanged list still pushes.
    /// The baseline advances only once the gateway accepts the send.
    /// A failed enqueue leaves it untouched so the next gate call re-diffs and re-pushes.
    ///
    /// Synchronous by design: the decide, send, advance sequence cannot interleave with another gate call on the LocalSet.
    pub(super) fn emit_announcements(&self, mode: AnnouncementsPushMode) {
        let payload_list = {
            let cfg = self.cfg.borrow();
            let last = self.last_emitted_announcements.borrow();
            announcements_push_payload(
                cfg.remote_settings.as_ref().and_then(|s| s.announcements.as_deref()),
                &last,
                chrono::Utc::now(),
                mode,
            )
        };
        let Some(announcements) = payload_list else {
            return;
        };
        let payload = serde_json::json!({
            "gen": self.next_announcements_gen(),
            "announcements": announcements,
        });
        let Ok(params) = serde_json::value::to_raw_value(&payload) else {
            return;
        };
        let accepted = self
            .gateway
            .forward_fire_and_forget(
                acp::ExtNotification::new("fuigo/announcements/update", params.into()),
            );
        if !accepted {
            return;
        }
        *self.last_emitted_announcements.borrow_mut() = announcements.clone();
        tracing::info!(
            count = announcements.len(),
            mode = ?mode,
            "pushing announcements update to clients"
        );
    }
    /// Next generation for an `fuigo/announcements/update` push.
    /// Strictly increasing within the process, and seeded from unix-epoch seconds.
    /// So a restarted leader's pushes still clear pager watermarks that survived re-election (`AppView.announcements_last_gen` outlives the agent).
    pub(super) fn next_announcements_gen(&self) -> u64 {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let next = now_secs.max(self.announcements_gen.get() + 1);
        self.announcements_gen.set(next);
        next
    }
    /// Shared fetch half of every settings refresh.
    /// Endpoint fields come from a scoped `cfg` borrow; failures normalize to `None`.
    /// `fetch_settings_blocking` runs off-executor (it already retries transient errors internally).
    /// Callers own their miss logging; the apply halves deliberately stay separate (full reapply vs announcements-only).
    pub(super) async fn fetch_remote_settings(
        &self,
        auth: crate::auth::FuigoAuth,
    ) -> Option<crate::util::config::RemoteSettings> {
        if !crate::util::config::resolve_remote_fetch_enabled() {
            tracing::debug!("settings fetch skipped: remote_fetch disabled");
            return None;
        }
        let (base_url, alpha_test_key) = {
            let cfg = self.cfg.borrow();
            (cfg.endpoints.proxy_url(), cfg.endpoints.alpha_test_key.clone())
        };
        match tokio::task::spawn_blocking(move || crate::remote::fetch_settings_blocking(
                &base_url,
                &auth,
                alpha_test_key.as_deref(),
            ))
            .await
        {
            Ok(outcome) => outcome.into_option(),
            Err(e) => {
                tracing::warn!(error = %e, "settings fetch task panicked");
                None
            }
        }
    }
    pub(super) async fn send_model_auto_switched(
        &self,
        session_id: &acp::SessionId,
        previous: &acp::ModelId,
        new: &acp::ModelId,
        reason: &str,
    ) {
        let notification = crate::extensions::notification::SessionNotification {
            session_id: session_id.clone(),
            update: crate::extensions::notification::SessionUpdate::ModelAutoSwitched {
                previous_model_id: previous.0.to_string(),
                new_model_id: new.0.to_string(),
                reason: reason.to_string(),
            },
            meta: None,
        };
        if let Ok(params) = serde_json::value::to_raw_value(&notification) {
            let notification = acp::ExtNotification::new("fuigo/session_notification", params.into());
            if new.0.is_empty() {
                // A refusal follows at once: without the wait it can overtake this notice.
                let sent = self.gateway.send_request(notification);
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), sent).await;
            } else {
                let _ = self.gateway.ext_notification(notification).await;
            }
        }
    }
    /// [`Self::resolve_model_id`] for a model asked for by name. While a list that may name it is missing, another model's
    /// effort variant of that name does not stand in for it, and never one that cannot send the name.
    pub(super) fn resolve_asked_model(
        &self,
        requested: &acp::ModelId,
    ) -> Result<ModelEntry, acp::Error> {
        let (models, id) = (&self.models_manager, requested.0.as_ref());
        if !models.names_model(id) {
            if models.model_lists_incomplete(id) {
                if !models.adopt_cached_list(id) {
                    return Err(crate::acp_error::invalid_params(
                        "unknown model id: the model list could not be loaded, so this model may exist; try again",
                    ));
                }
            } else if models.effort_variant(id).is_none() {
                return Err(crate::acp_error::invalid_params("unknown model id"));
            }
        }
        self.resolve_model_id(requested)
    }
    /// Pure id-to-entry resolver (the `allowed_models` gate lives in `set_session_model`).
    pub(crate) fn resolve_model_id(
        &self,
        requested: &acp::ModelId,
    ) -> Result<ModelEntry, acp::Error> {
        let requested_str = requested.0.as_ref();
        let models = self.models_manager.models();
        let Some(catalog_key) = resolve_catalog_key(&models, requested) else {
            tracing::debug!(
                requested = %requested_str,
                model_count = models.len(),
                "resolve_model_id: unknown model id (not in models() by key or .model field)"
            );
            return Err(crate::acp_error::invalid_params("unknown model id"));
        };
        let entry = models
            .get(catalog_key.0.as_ref())
            .expect("resolve_catalog_key returns a key present in models");
        let match_kind = if catalog_key.0.as_ref() == requested_str {
            "map key"
        } else {
            "model field scan"
        };
        tracing::debug!(
            "resolve_model_id: matched by {}: requested={} model={}",
            match_kind,
            requested_str,
            entry.info.model
        );
        Ok(entry.clone())
    }
    pub(crate) fn prepare_sampling_config_for_model(
        &self,
        model: &ModelEntry,
        origin_client: Option<crate::http::OriginClientInfo>,
    ) -> SamplingConfig {
        let preferred = self.cfg.borrow().fuigo_com_config.preferred_method;
        let prefers_oidc = preferred == Some(PreferredAuthMethod::Oidc);
        let is_session_based_auth = self.is_session_based_auth();
        let session = match preferred {
            Some(PreferredAuthMethod::ApiKey) => None,
            _ if is_session_based_auth => self.auth_manager.current_or_expired(),
            _ => None,
        };
        let has_session_key = session.is_some();
        let mut credentials = resolve_credentials(
            model,
            session.as_ref().map(|a| a.key.as_str()),
        );
        if prefers_oidc && !model.has_own_credentials()
            && credentials.auth_type == fuigo_chat_state::AuthType::ApiKey
        {
            credentials.api_key = None;
            credentials.auth_type = fuigo_chat_state::AuthType::SessionToken;
        }
        crate::agent::config::enforce_disable_api_key_auth(
            &mut credentials,
            self.cfg.borrow().fuigo_com_config.api_key_auth_disabled(),
            session.as_ref().map(|a| a.key.as_str()),
        );
        if !has_session_key && credentials.auth_type == fuigo_chat_state::AuthType::ApiKey
            && !model.has_own_credentials() && is_session_based_auth
        {
            tracing::info!(
                model = model.info().model.as_str(),
                "auth: overriding auth_type to SessionToken (session-based auth method)",
            );
            fuigo_telemetry::unified_log::info(
                "auth auth_type override to SessionToken",
                None,
                Some(serde_json::json!({ "model": model.info().model.as_str() })),
            );
            credentials.auth_type = fuigo_chat_state::AuthType::SessionToken;
        }
        if should_warn_missing_session(MissingSessionCtx {
            has_session_key,
            has_own_credentials: model.has_own_credentials(),
            is_session_based_auth,
            preferred,
        }) {
            tracing::warn!(
                model = model.info().model.as_str(),
                is_expired = self.auth_manager.is_expired(),
                auth_type = ?credentials.auth_type,
                "auth: prepare_sampling_config has no session key",
            );
            fuigo_telemetry::unified_log::warn(
                "auth: prepare_sampling_config has no session key",
                None,
                Some(
                    serde_json::json!({
                    "model": model.info().model.as_str(),
                    "is_expired": self.auth_manager.is_expired(),
                    "auth_type": format!("{:?}", credentials.auth_type),
                }),
                ),
            );
        }
        let cfg = self.cfg.borrow();
        let flux_base_url = cfg.endpoints.fuigo_api_base_url.clone();
        let alpha_test_key = cfg.endpoints.alpha_test_key.clone();
        let client_version = cfg.client_version.clone();
        let deployment_id = crate::managed_config::resolve_deployment_id(
            cfg.endpoints.deployment_key.as_deref(),
        );
        drop(cfg);
        let user_id = self
            .auth_manager
            .current_or_expired()
            .filter(|a| a.is_fuigo_auth())
            .map(|a| a.user_id);
        let mut config = crate::agent::config::sampling_config_for_model(
            model,
            credentials,
            alpha_test_key,
            client_version,
            deployment_id,
            user_id,
        );
        config.flux_base_url = Some(flux_base_url);
        config.origin_client = origin_client;
        config
    }
    /// Resolve sampling config for a model by ID, falling back to the global default on resolution failure.
    /// API-key auth then routes to the public API (via resolve_credentials) instead of the global config's cli-chat-proxy base_url.
    pub(super) fn resolve_sampling_config_for_model(
        &self,
        model_id: &acp::ModelId,
        origin_client: Option<crate::http::OriginClientInfo>,
    ) -> SamplingConfig {
        if let Ok(model) = self.resolve_model_id(model_id) {
            self.prepare_sampling_config_for_model(&model, origin_client.clone())
        } else {
            let mut c = self.sampling_config.borrow().clone();
            c.origin_client = origin_client;
            c
        }
    }
    /// Apply a profile's pinned-model override to the session's sampling config.
    ///
    /// `pinned_model` is resolved once by the caller (shared with harness inheritance).
    /// `None` (no override, or model not in catalog) keeps the session defaults.
    fn apply_agent_model_override(
        &self,
        pinned_model: Option<&(acp::ModelId, ModelEntry)>,
        default_model_id: acp::ModelId,
        default_sampling: SamplingConfig,
        origin_client: Option<crate::http::OriginClientInfo>,
    ) -> (acp::ModelId, SamplingConfig) {
        let Some((id, model)) = pinned_model else {
            return (default_model_id, default_sampling);
        };
        let new_config = self.prepare_sampling_config_for_model(model, origin_client);
        tracing::info!(
            model = %id.0,
            "agent profile model override applied to parent session"
        );
        (id.clone(), new_config)
    }
    /// Whether the current session is a personal grok.com account on a gated tier (free / X Basic).
    /// The Imagine tools stay advertised to the model but are flagged tier-restricted.
    /// They then short-circuit at call time with our own "not available for this key/provider" prose
    /// (see `ImageGenConfig`/`VideoGenConfig`'s `tier_restricted`); it markets no subscription.
    ///
    /// Fails **open** (returns `false`) whenever we can't positively confirm a restricted personal tier.
    /// No auth yet, BYOK / API-key sessions, team accounts, and an unknown/absent tier all pass.
    /// The server authoritatively zero-limits Imagine for free and X Basic (429).
    /// So this client gate is a UX optimization (a clean in-chat upsell instead of a doomed request), never the security boundary.
    /// Under-restricting is safe; over-restricting would wrongly disable a paid feature.
    ///
    /// Mirrors the pager's cosmetic slash-command gate ([`crate::tier::is_restricted_tier_name`]).
    /// The only difference is the absent-tier policy (the pager hides on `None`, we fail open on `None`).
    fn is_tier_restricted_capability(&self) -> bool {
        let Some(auth) = self.auth_manager.current() else {
            return false;
        };
        if !auth.is_fuigo_auth() || auth.team_id.is_some() {
            return false;
        }
        let tier = self
            .cfg
            .borrow()
            .remote_settings
            .as_ref()
            .and_then(|rs| rs.subscription_tier_display.clone())
            .or_else(|| jwt_tier_claim(&auth.key));
        tier.as_deref().is_some_and(crate::tier::is_restricted_tier_name)
    }
    /// Imagine tools go direct to `fuigo_api_base_url`. Their live provider
    /// resolves the destination-owned credential per operation; the inference
    /// model credential is intentionally not copied into this config.
    pub(super) fn prepare_image_gen_config(
        &self,
    ) -> fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig {
        use fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig;
        let tier_restricted = self.is_tier_restricted_capability();
        let cfg = self.cfg.borrow();
        let base_url = cfg.endpoints.fuigo_api_base_url.clone();
        let version = cfg
            .client_version
            .clone()
            .unwrap_or_else(|| fuigo_version::VERSION.to_string());
        let alpha_test_key = cfg.endpoints.alpha_test_key.clone();
        let mut headers = indexmap::IndexMap::new();
        headers.insert("user-agent".to_string(), format!("fuigo-build/{version}"));
        inject_proxy_headers(
            &mut headers,
            cfg.client_version.as_deref(),
            alpha_test_key.as_deref(),
            &base_url,
        );
        ImageGenConfig::Enabled {
            api_key: String::new(),
            base_url,
            extra_headers: headers,
            image_gen_enabled: cfg.resolve_image_gen().value,
            image_edit_enabled: cfg.resolve_image_edit().value,
            model_override: cfg.resolve_image_gen_model_override(),
            edit_model_override: cfg.resolve_image_edit_model_override(),
            tier_restricted,
        }
    }
    /// The tool talks directly to the deployer service.
    pub(super) fn prepare_app_builder_deployer_config(
        &self,
    ) -> fuigo_tools::implementations::fuigo_build::app_builder::AppBuilderDeployerConfig {
        use fuigo_tools::implementations::fuigo_build::app_builder::AppBuilderDeployerConfig;
        AppBuilderDeployerConfig::Disabled
    }
    /// Video tools call the Ferrox Labs API directly.
    pub(super) fn prepare_video_gen_config(
        &self,
    ) -> fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig {
        use fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig;
        let cfg = self.cfg.borrow();
        if !cfg.resolve_video_gen().value {
            return VideoGenConfig::Disabled;
        }
        let tier_restricted = self.is_tier_restricted_capability();
        let zdr_video_output_s3 = cfg
            .disable_zdr_incompatible_tools
            .then(|| cfg.zdr_video_output_s3.clone())
            .flatten()
            .filter(|s3| s3.is_valid());
        let zdr_restricted = cfg.disable_zdr_incompatible_tools
            && zdr_video_output_s3.is_none();
        if zdr_restricted {
            tracing::info!("video_gen zdr-restricted by tools.disable_zdr_incompatible_tools");
        }
        let base_url = cfg.endpoints.fuigo_api_base_url.clone();
        let version = cfg
            .client_version
            .clone()
            .unwrap_or_else(|| fuigo_version::VERSION.to_string());
        let alpha_test_key = cfg.endpoints.alpha_test_key.clone();
        let mut headers = indexmap::IndexMap::new();
        headers.insert("user-agent".to_string(), format!("fuigo-build/{version}"));
        inject_proxy_headers(
            &mut headers,
            cfg.client_version.as_deref(),
            alpha_test_key.as_deref(),
            &base_url,
        );
        VideoGenConfig::Enabled {
            api_key: String::new(),
            base_url,
            extra_headers: headers,
            zdr_video_output_s3: zdr_video_output_s3.map(Box::new),
            tier_restricted,
            zdr_restricted,
        }
    }
    pub(super) fn prepare_web_search_sampling_config(&self) -> Option<SamplingConfig> {
        let model_id = self.cfg.borrow().web_search_model.clone();
        let models = self.models_manager.models();
        let session = self.current_or_buffered_auth();
        let alpha_test_key = self.cfg.borrow().endpoints.alpha_test_key.clone();
        let client_version = self.cfg.borrow().client_version.clone();
        let mut cfg = config::resolve_web_search_sampling_config(
            &model_id,
            &models,
            session.as_ref().map(|a| a.key.as_str()),
            self.cfg.borrow().fuigo_com_config.api_key_auth_disabled(),
            alpha_test_key.clone(),
            client_version,
            &self.cfg.borrow().endpoints,
            &crate::agent::models::effective_allowlist(&self.cfg.borrow()),
        )?;
        inject_proxy_headers(
            &mut cfg.extra_headers,
            cfg.client_version.as_deref(),
            alpha_test_key.as_deref(),
            &cfg.base_url,
        );
        Some(cfg)
    }
    /// The caller at the process boundary renders the [`crate::agent::init::BootstrapError`] and exits.
    ///
    /// Returns the agent pinned in its [`MvpAgentHandle`] (P84), not `Self`: an `MvpAgent` never exists by value.
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        gateway: GatewaySender,
        cfg: &AgentConfig,
        auth_manager: Arc<AuthManager>,
        prefetched_models: Option<IndexMap<String, ModelEntry>>,
    ) -> Result<MvpAgentHandle, crate::agent::init::BootstrapError> {
        let (cfg, models_manager) = crate::agent::init::bootstrap(
            cfg,
            &auth_manager,
            prefetched_models,
        )?;
        Ok(Self::with_models(gateway, &cfg, auth_manager, models_manager))
    }
    /// Prepare the web fetch configuration based on feature flags.
    ///
    /// Enabled gate: `disable_web_search` kill-switch > `FUIGO_WEB_FETCH` env > remote settings `web_fetch_enabled` > default (false).
    ///
    /// Params resolution (TOML > env > remote settings > default):
    /// - `proxy_endpoint`: `[toolset.web_fetch] proxy_endpoint` > `FUIGO_WEB_FETCH_PROXY` > remote settings > None
    /// - `allowed_domains`: `[toolset.web_fetch] allowed_domains` > remote settings > built-in defaults
    /// - `allow_local`: `[toolset.web_fetch] allow_local` > `FUIGO_WEB_FETCH_ALLOW_LOCAL` > false
    pub(super) fn prepare_web_fetch_config(
        &self,
    ) -> fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig {
        use fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig;
        let cfg = self.cfg.borrow();
        if cfg.disable_web_search {
            return WebFetchConfig::Disabled;
        }
        let remote = cfg.remote_settings.as_ref();
        if !cfg.is_feature_enabled(crate::agent::config::Feature::WebFetch) {
            return WebFetchConfig::Disabled;
        }
        let context_window = Some(self.sampling_config.borrow().context_window);
        let params = cfg
            .toolset
            .web_fetch
            .resolve_params(
                remote.and_then(|s| s.web_fetch_proxy.as_deref()),
                remote.and_then(|s| s.web_fetch_allowed_domains.as_deref()),
                context_window,
            );
        if params.allowed_domains.as_ref().is_some_and(Vec::is_empty) {
            tracing::info!("web_fetch disabled: allowed_domains is explicitly empty");
            return WebFetchConfig::Disabled;
        }
        WebFetchConfig::Enabled { params }
    }
    /// Construct from pre-built components.
    /// Use when the caller needs the `ModelsManager` handle externally (e.g. `run_leader` wires it to the config watcher).
    /// Otherwise prefer [`Self::new`].
    ///
    /// Returns the agent pinned in its [`MvpAgentHandle`] (P84): the agent itself never leaves that box.
    pub fn with_models(
        gateway: GatewaySender,
        cfg: &AgentConfig,
        auth_manager: Arc<AuthManager>,
        models_manager: crate::agent::models::ModelsManager,
    ) -> MvpAgentHandle {
        // P149 (S14/K16): every storage upload this process makes (turn artifacts, the upload queue, the workspace
        // in this process) sends its text through the /feedback scrub.
        crate::upload::install_upload_scrub();
        models_manager.set_gateway(gateway.clone());
        let sampling_config = models_manager.sampling_config();
        if !cfg.fuigo_com_config.api_key_auth_disabled() {
            let models = models_manager.models();
            let current = models_manager.current_model_id();
            auth_manager
                .set_process_static_api_key(
                    byok_from_models(&models, None, current.0.as_ref()),
                );
        }
        crate::upload::trace::spawn_purge_stale_upload_scratch();
        let storage_mode = cfg.storage_mode;
        let default_yolo_mode = cfg.default_yolo_mode;
        let default_auto_mode = cfg.default_auto_mode;
        let tui_mode = cfg.mode == crate::agent::config::AgentMode::Tui;
        let relay_config_enabled = crate::util::config::load_relay_sync_enabled_sync();
        let has_fuigo_auth = auth_manager
            .current_or_expired()
            .is_some_and(|a| a.is_fuigo_auth());
        let relay_sync_enabled = tui_mode && relay_config_enabled && has_fuigo_auth;
        let config_root = crate::config::load_effective_config().ok();
        let empty_config = toml::Value::Table(toml::map::Map::new());
        let raw = config_root.as_ref().unwrap_or(&empty_config);
        let (worktree_type, wt_source) = crate::util::config::resolve_worktree_type(
            raw,
            cfg.remote_settings.as_ref(),
        );
        let restore_code = crate::util::config::resolve_restore_code(
            raw,
            cfg.remote_settings.as_ref(),
        );
        let session_registry_local = crate::util::config::session_registry_local_override(
            config_root.as_ref(),
        );
        tracing::info!(
            worktree_type = ?worktree_type,
            source = wt_source,
            "WORKTREE_CONFIG_SHELL: resolved worktree type at agent startup"
        );
        if relay_sync_enabled {
            tracing::info!("[fuigo] Relay sync: ENABLED");
        } else if tui_mode && relay_config_enabled && !has_fuigo_auth {
            tracing::info!("[fuigo] Relay sync: DISABLED (no auth - run 'fuigo login' first)");
        } else if tui_mode && !relay_config_enabled {
            tracing::debug!("Relay sync: DISABLED (not configured in config.toml or env)");
        } else {
            tracing::debug!("Relay sync: DISABLED (not in TUI mode)");
        }
        if cfg.telemetry.trace_upload == Some(false) {
            tracing::info!(
                enabled = false,
                reason = "feature_off",
                "trace_upload_status"
            );
        }
        let (subagent_event_tx, subagent_event_rx) = crate::agent::subagent::subagent_coordinator_channel();
        let activity = crate::agent::activity::AgentActivity::default();
        let (folder_trust_grant_tx, folder_trust_grant_rx) = tokio::sync::mpsc::unbounded_channel();
        let instance = MvpAgentHandle::pin(Self {
            bound_tasks: Default::default(),
            activity,
            session_registry: SessionRegistry::default(),
            resident_roster_titles: RefCell::new(HashMap::new()),
            initialize_request: OnceLock::new(),
            screen_hosts: RefCell::default(),
            late_inline_previews: Default::default(),
            share_pool: std::cell::OnceCell::new(),
            display_clients: RefCell::default(),
            gateway,
            park_hold: crate::agent::park_hold::ParkFrameHold::new(),
            launch_cwd: std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from(".")),
            launch_dir_trust: std::cell::OnceCell::new(),
            plugin_registry_handle: fuigo_agent::plugins::SharedPluginRegistryHandle::new(
                None,
                cfg.plugins.cli_plugin_dirs.clone(),
            ),
            plugin_registry_initialized: std::cell::Cell::new(false),
            models_manager,
            chat_modes: {
                let chat_modes = crate::agent::chat_modes::ChatModesManager::new(
                    auth_manager.clone(),
                );
                if crate::agent::chat_modes::process_chat_mode_enabled() {
                    chat_modes.warm_in_background();
                }
                chat_modes
            },
            cfg: RefCell::new(cfg.clone()),
            auth_method_id: crate::agent::auth_method::new_shared_auth_method_id(None),
            sampling_config: RefCell::new(sampling_config),
            auth_manager,
            interactive_auth: Default::default(),
            client_type: RefCell::new(ClientType::default()),
            code_nav_enabled: std::cell::Cell::new(false),
            interactive_trust_client: std::cell::Cell::new(false),
            folder_trust_reopen_notice: std::cell::Cell::new(false),
            folder_trust_reload: std::cell::Cell::new(false),
            folder_trust_reload_owed: Rc::new(RefCell::new(std::collections::HashSet::new())),
            folder_trust_grant_tx,
            folder_trust_grant_rx: RefCell::new(Some(folder_trust_grant_rx)),
            interactive_trust_prompted: Rc::new(
                RefCell::new(std::collections::HashSet::new()),
            ),
            sessions_announcing: Rc::new(RefCell::new(std::collections::HashMap::new())),
            tier_allowed: std::cell::Cell::new(true),
            allow_access_resolved_for: std::cell::RefCell::new(None),
            storage_mode: std::cell::Cell::new(storage_mode),
            otel_gate: crate::agent::otel_gate::OtelGate::default(),
            settings_manager: super::settings_manager::SettingsManager::default(),
            default_yolo_mode,
            default_auto_mode,
            trace_upload_live: Arc::new(
                std::sync::atomic::AtomicBool::new(cfg.is_trace_upload_enabled()),
            ),
            memory_config: None,
            config_watcher_path_tx: None,
            leader_mode: false,
            embedded_pager: false,
            session_loaders: RefCell::new(HashMap::new()),
            loader_changed: tokio::sync::Notify::new(),
            relay_sync_enabled,
            buffering_settings: RefCell::new(None),
            background_copy_context: BackgroundCopyContext::new(),
            codebase_indexes: Arc::new(
                parking_lot::Mutex::new(CodebaseIndexManager::new()),
            ),
            search_index: crate::session::storage::search::SharedSearchIndex::default(),
            worktree_type,
            restore_code,
            session_registry_local,
            managed_mcp_cache: Default::default(),
            agent_mcp_state: std::sync::Arc::new(
                tokio::sync::Mutex::new(
                    crate::session::mcp_servers::McpState::new(vec![]),
                ),
            ),
            subagent_event_tx,
            subagent_event_rx: RefCell::new(Some(subagent_event_rx)),
            subagent_presentation: RefCell::new(
                crate::agent::subagent::SubagentPresentation::new(),
            ),
            subagent_sampling_semaphore: Arc::new(
                tokio::sync::Semaphore::new(cfg.subagents_sampling_limit),
            ),
            monitor_event_buffer: fuigo_tools::implementations::fuigo_build::monitor::types::MonitorEventBuffer::default(),
            bundle_sync_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            post_unblock_jwt_retry_in_flight: Arc::new(
                std::sync::atomic::AtomicBool::new(false),
            ),
            tier_recheck_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tier_recheck_done: Arc::new(tokio::sync::watch::channel(0u64).0),
            workspace_ops: RefCell::new(None),
            supervisor_started: std::cell::Cell::new(false),
            helper_watcher_started: std::cell::Cell::new(false),
            catalog_drop_watcher_started: std::cell::Cell::new(false),
            pinned_model_sessions: RefCell::default(),
            stand_in_sessions: RefCell::default(),
            model_picks: RefCell::default(),
            prompt_cancels: tokio::sync::broadcast::channel(64).0,
            settings_reapply_in_flight: std::rc::Rc::new(std::cell::Cell::new(false)),
            post_auth_settings_in_flight: std::rc::Rc::new(std::cell::Cell::new(false)),
            announcements_gen: std::cell::Cell::new(0),
            last_emitted_announcements: RefCell::new(Vec::new()),
            announcements_refresh_started: std::cell::Cell::new(false),
            heap_profile_monitor: RefCell::new(
                crate::heap_profile::HeapProfileMonitor::new(),
            ),
            heap_profile_started: std::cell::Cell::new(false),
            #[cfg(test)]
            finalize_spy: RefCell::new(Vec::new()),
            #[cfg(test)]
            roster_delta_spy: RefCell::new(Vec::new()),
            #[cfg(test)]
            supervisor_spawn_count: std::cell::Cell::new(0),
            #[cfg(test)]
            settings_reapply_spawn_count: std::cell::Cell::new(0),
            #[cfg(test)]
            auto_gc_spawn_count: std::cell::Cell::new(0),
            #[cfg(test)]
            post_auth_settings_spawn_count: std::cell::Cell::new(0),
            #[cfg(test)]
            tier_recheck_run_count: std::cell::Cell::new(0),
        });
        instance
            .auth_manager
            .configure_refresher(
                instance.cfg.borrow().fuigo_com_config.auth_provider_command.clone(),
                instance.diagnostic_upload_config(),
            );
        crate::auth::credential_provider::wire_otel_auth_manager(
            instance.auth_manager.clone(),
        );
        if let Some(ref dk) = instance.cfg.borrow().endpoints.deployment_key {
            crate::auth::credential_provider::wire_otel_deployment_key(dk.clone());
        }
        instance
    }
    pub(super) fn detach_screen(&self, id: &acp::SessionId) {
        if let Some(handle) = self.resident_handle(id) {
            let mut screen = handle.client_caps.screen.lock();
            screen.detached = true;
            if let Some(active) = screen.active.take() {
                active.cancel();
                let _ = handle.cmd_tx.send(SessionCommand::Cancel(crate::session::CancelOptions {
                    trigger: Some(crate::session::CancelTrigger::Client("screen_disconnected".into())),
                    ..Default::default()
                }));
            }
        }
    }

    /// Handle `fuigo/internal/evict_sessions`: the leader server tells us a client disconnected and these sessions lost their IPC owner.
    ///
    /// **This is the no-evict keystone.** A disconnect must NOT destroy a session.
    /// The behavior is now *detach, keep resident, idle-unload*:
    ///
    /// - **Sessions with live work stay resident.** We do NOT send `Shutdown` and do NOT drop the `SessionHandle`.
    ///   So the actor, its pending permission oneshots, and its `KillOnDrop` tool subprocesses all survive.
    ///   The route/driver detach is groundwork for PR-3 (the driver/subscriber maps don't exist yet), so for now we only mark the live state.
    /// - **Fully idle sessions are unloaded to disk** to bound memory (the `sessions`/`session_threads` maps are uncapped).
    ///   This preserves the legacy unload path: `Shutdown` the actor, drop the `SessionHandle`, but KEEP the `SessionThread`.
    ///   A reload claims the session's writer, which waits for that thread's writes to land (design F5 §6.2).
    ///   It does **not** finalize the cloud replica (the session remains resumable via `session/load`).
    ///
    /// The "live work" check is the coarse PR-2 stub (`session_has_live_work`); the full `SessionActivity` signal lands in PR-4.
    pub(super) async fn handle_evict_sessions(
        &self,
        params: &serde_json::value::RawValue,
    ) {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct EvictParams {
            session_ids: Vec<String>,
        }
        let Ok(p) = serde_json::from_str::<EvictParams>(params.get()) else {
            tracing::warn!("Failed to parse evict_sessions params");
            return;
        };
        if p.session_ids.is_empty() {
            return;
        }
        tracing::info!(
            count = p.session_ids.len(),
            sessions = ?p.session_ids,
            "Client disconnected; detaching sessions (no-evict keystone)"
        );
        let (attaching, to_check): (Vec<_>, Vec<_>) = p
            .session_ids
            .iter()
            .map(|sid| acp::SessionId::new(sid.clone()))
            .partition(|id| self.session_registry.is_attaching(id));
        for id in to_check.iter().chain(&attaching) {
            self.detach_screen(id);
        }
        for id in &attaching {
            tracing::info!(
                session_id = %id.0,
                "kept session resident across client disconnect (attach in flight)"
            );
        }
        let checks = to_check
            .into_iter()
            .map(|id| async move {
                let measured = self.resident_handle(&id).map(|h| h.cmd_tx);
                let busy = self.session_has_live_work(&id).await;
                (id, busy, measured)
            });
        let resolved = futures::future::join_all(checks).await;
        let mut kept_resident: usize = attaching.len();
        let mut unloaded: usize = 0;
        for (id, busy, measured) in resolved {
            if self.session_registry.is_attaching(&id) {
                kept_resident += 1;
                tracing::info!(
                    session_id = %id.0,
                    "kept session resident across client disconnect (attach in flight)"
                );
                continue;
            }
            let same_actor = || {
                self.resident_handle(&id)
                    .zip(measured.as_ref())
                    .is_some_and(|(current, measured)| current.cmd_tx.same_channel(measured))
            };
            if !same_actor() {
                kept_resident += 1;
                tracing::info!(
                    session_id = %id.0,
                    "kept session resident across client disconnect (actor replaced mid-check)"
                );
                continue;
            }
            if busy {
                if let Some(handle) = self.resident_handle(&id) {
                    handle.set_status_line_wanted(false);
                    // Nobody draws thumbnails now; the next attach decides again.
                    handle.set_inline_image_previews_wanted(false);
                }
                self.set_session_live_state(&id, SessionLiveState::Working);
                kept_resident += 1;
                tracing::info!(
                    session_id = %id.0,
                    "kept session resident across client disconnect (live work)"
                );
                continue;
            }
            if let Some(handle) = self.resident_handle(&id) {
                handle.persist_resume_status().await;
            }
            // The actor can be replaced during that await; unloading now would take the replacement.
            if !same_actor() {
                kept_resident += 1;
                tracing::info!(
                    session_id = %id.0,
                    "kept session resident across client disconnect (actor replaced during persist)"
                );
                continue;
            }
            // F5-C2: a load that began during the persist found the session resident and took no writer claim; unloading
            // it now would refuse that load with `still closing`. Nothing awaits from here to `take_session`.
            if self.session_registry.is_attaching(&id) {
                kept_resident += 1;
                tracing::info!(
                    session_id = %id.0,
                    "kept session resident across client disconnect (attach in flight)"
                );
                continue;
            }
            self.request_session_shutdown(&id);
            if self.take_session(&id).is_some() {
                self.session_registry.clear_resident(&id);
                // F5-C2: the workspace binding holds the session's toolset, whose resources hold a clone of the
                // session writer (design F5 §5.5). Left bound, the writer outlives the actor and the next load waits,
                // then answers `still closing`. A reload binds afresh at spawn, as close does via `remove_session`.
                if let Some(ops) = self.workspace_ops.borrow().as_ref() {
                    ops.end_local_session(id.0.as_ref());
                }
                self.set_session_live_state(&id, SessionLiveState::Dormant);
                unloaded += 1;
                tracing::debug!(session_id = %id.0, "idle session unloaded to disk on disconnect");
            }
        }
        tracing::info!(kept_resident, unloaded, "client-disconnect detach complete");
        self.sweep_dead_sessions();
    }
    /// Mark a `session/load` as in flight for `session_id`.
    ///
    /// Returns an RAII guard.
    /// While it is alive, [`Self::wait_for_in_flight_session_load`] blocks racing session-scoped requests for the same session.
    /// Dropping the guard (every exit path of `load_session`, success or error) removes the marker and wakes all waiters via watch-channel closure.
    pub(super) fn begin_session_load(
        &self,
        session_id: &acp::SessionId,
    ) -> SessionLoadGuard<'_> {
        let (tx, rx) = self.session_registry.begin_attach(session_id);
        SessionLoadGuard {
            agent: self,
            session_id: session_id.clone(),
            rx,
            _tx: tx,
        }
    }
    /// Session lookup that tolerates an in-flight `session/load`.
    ///
    /// THE chokepoint for the post-leader-crash error class.
    /// Every user-facing session-scoped handler (`prompt`, `set_session_model`, `interject`, ...) resolves its handle through this.
    /// A bare `sessions` lookup would make a request racing the reconnect-replayed `session/load` fail with "unknown session id".
    /// This waits for the session to land instead.
    ///
    /// Returns `None` only when the session is genuinely absent: no load in flight (or the load failed / timed out).
    /// Those are exactly the cases where the legacy error is correct.
    /// Tell the session's user, once, about every config source that was refused a reference to the saved API key
    /// (P133). The notes are recorded wherever config is loaded (`fuigo_config::key_naming::report_refusals`); until now
    /// they reached only the log, so a 1.0.20 project config that named the key failed with no word to the user.
    ///
    /// `scope` is the [`fuigo_config::key_naming::NoticeScope`] this session's setup ran in (P136): exactly the
    /// refusals its own config loads recorded are announced, tagged when they were recorded, so another session's
    /// refusals never reach this one and a shared file this session loaded (the user config, a `FUIGO_CONFIG_PATH`
    /// file) is announced here too.
    pub(crate) async fn announce_config_notices(
        &self,
        session_id: &acp::SessionId,
        scope: fuigo_config::key_naming::NoticeScope,
    ) {
        // Close the scope however this ends, including this future being dropped while it waits (P138 d-2).
        let _closer = scope.close_on_drop();
        let Some(handle) = self.session_handle_waiting_for_load(session_id).await else {
            return;
        };
        for notice in scope.notes() {
            let _ = handle
                .cmd_tx
                .send(crate::session::SessionCommand::NotifyConfigNotice { notice });
        }
        // A sandbox profile is set but this platform or build cannot enforce it: tell the user at every session start.
        // Reaches the TUI as a system note and ACP clients as the existing `ConfigNotice` session update.
        if let Some(notice) = fuigo_sandbox::unavailable_warning() {
            let _ = handle
                .cmd_tx
                .send(crate::session::SessionCommand::NotifyConfigNotice { notice });
        }
        // Permission rules that did not load (a settings file that is not valid JSON, a rule that does not parse):
        // say so once per file, naming the file and why. A warning only; the session opens either way.
        let cwd = handle.info.cwd_path();
        let project_trusted = crate::agent::folder_trust::project_scope_allowed(&cwd);
        let warnings = tokio::task::spawn_blocking(move || {
            fuigo_workspace::permission::claude_settings::permission_load_warnings(&cwd, project_trusted)
        })
        .await
        .unwrap_or_default();
        for notice in warnings {
            let _ = handle
                .cmd_tx
                .send(crate::session::SessionCommand::NotifyConfigNotice { notice });
        }
        self.forward_models_auth_notice(handle.cmd_tx.clone());
    }

    /// Tell this session's user, once, when the model list is refused with a 401 ("sign in again"). The note may
    /// already be pending or may land later, so the session listens until it is sent or the session ends.
    fn forward_models_auth_notice(
        &self,
        cmd_tx: tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
    ) {
        tokio::spawn(forward_auth_notice(
            self.models_manager.subscribe_auth_notice(),
            cmd_tx,
        ));
    }
    pub(crate) async fn session_handle_waiting_for_load(
        &self,
        session_id: &acp::SessionId,
    ) -> Option<crate::session::SessionHandle> {
        let existing = self.resident_handle(session_id);
        if existing.is_some() {
            return existing;
        }
        self.wait_for_in_flight_session_load(session_id).await;
        self.resident_handle(session_id)
    }
    /// If a `session/load` for `session_id` is in flight, wait (bounded) for it to finish.
    /// Returns immediately when no load is in flight.
    ///
    /// This closes the load-vs-request race after a leader restart.
    /// Clients replay `session/load` on reconnect.
    /// A `session/prompt` arriving right behind it must wait for the session to land in `self.sessions`.
    /// Otherwise it fails with "unknown session id".
    /// The wait wakes when the load's [`SessionLoadGuard`] drops (success or failure) and re-checks.
    /// A failed load still gives the caller the original error.
    pub(crate) async fn wait_for_in_flight_session_load(
        &self,
        session_id: &acp::SessionId,
    ) {
        const LOAD_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(
            60,
        );
        let deadline = tokio::time::Instant::now() + LOAD_WAIT_TIMEOUT;
        loop {
            if self.is_resident(session_id) {
                return;
            }
            let rx = self.session_registry.attach_waiter(session_id);
            let Some(mut rx) = rx else { return };
            let now = tokio::time::Instant::now();
            if now >= deadline {
                tracing::warn!(
                    session_id = %session_id.0,
                    "timed out waiting for in-flight session/load"
                );
                return;
            }
            if let Ok(Err(_)) = tokio::time::timeout(deadline - now, rx.changed()).await
                && self
                    .session_registry
                    .attach_waiter(session_id)
                    .is_some_and(|w| w.same_channel(&rx))
            {
                tracing::warn!(
                    session_id = %session_id.0,
                    "attach waiter closed without settling; abandoning the wait"
                );
                return;
            }
        }
    }
    /// Wait until no attach is in flight for this id, up to `budget`.
    /// An attach registers its actor and keeps going, so handle presence is not enough.
    pub(crate) async fn wait_for_load_to_settle(
        &self,
        session_id: &acp::SessionId,
        budget: std::time::Duration,
    ) {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            let Some(mut rx) = self.session_registry.attach_waiter(session_id) else {
                return;
            };
            let now = tokio::time::Instant::now();
            if now >= deadline {
                tracing::warn!(
                    session_id = %session_id.0,
                    "timed out waiting for session/load to settle"
                );
                return;
            }
            if let Ok(Err(_)) = tokio::time::timeout(deadline - now, rx.changed()).await
                && self
                    .session_registry
                    .attach_waiter(session_id)
                    .is_some_and(|w| w.same_channel(&rx))
            {
                tracing::warn!(
                    session_id = %session_id.0,
                    "attach waiter closed without settling; abandoning the wait"
                );
                return;
            }
        }
    }
    pub fn default_yolo_mode(&self) -> bool {
        self.default_yolo_mode
    }
    pub fn storage_mode(&self) -> StorageMode {
        self.storage_mode.get()
    }
    pub(crate) fn background_copy_context(&self) -> BackgroundCopyContext {
        self.background_copy_context.clone()
    }
    /// Move a foreground bash command to background.
    /// Routes through the session's tool bridge to unblock the agent loop.
    pub(crate) async fn background_foreground_command(
        &self,
        session_id: &str,
        tool_call_id: &str,
    ) -> bool {
        let sid = acp::SessionId::new(session_id);
        if let Some(handle) = self.get_session_handle(&sid) {
            handle.background_foreground_command(tool_call_id).await
        } else {
            false
        }
    }
    /// Routes through the session's tool bridge to the TerminalBackend.
    pub(crate) async fn kill_background_task(
        &self,
        session_id: &str,
        task_id: &str,
        source: fuigo_tools::types::KillSource,
    ) -> Result<fuigo_tools::types::KillOutcome, String> {
        let sid = acp::SessionId::new(session_id);
        if let Some(handle) = self.get_session_handle(&sid) {
            handle.kill_background_task(task_id, source).await
        } else {
            Err("session not found".to_string())
        }
    }
    pub(crate) async fn delete_scheduled_task(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<bool, String> {
        let sid = acp::SessionId::new(session_id);
        if let Some(handle) = self.get_session_handle(&sid) {
            handle.delete_scheduled_task(task_id).await
        } else {
            Err("session not found".to_string())
        }
    }
    /// Cancel a subagent by id, returning a typed outcome that backs the pager's `fuigo/subagent/cancel`.
    /// Active/pending becomes cancelled (a finish follows); already-finished returns its terminal status; an unknown id returns `NotFound`.
    pub(crate) async fn cancel_subagent(
        &self,
        subagent_id: &str,
    ) -> fuigo_tools::implementations::fuigo_build::task::types::SubagentCancelOutcome {
        fuigo_tools::implementations::fuigo_build::task::backend::ChannelBackend::new(
                self.subagent_event_tx.event_sender().0,
            )
            .cancel(subagent_id)
            .await
    }
    pub(crate) async fn list_running_subagents(
        &self,
        parent_session_id: &str,
    ) -> Vec<
        fuigo_tools::implementations::fuigo_build::task::types::SubagentInspection,
    > {
        let backend = fuigo_tools::implementations::fuigo_build::task::backend::ChannelBackend::new(
            self.subagent_event_tx.event_sender().0,
        );
        let sid = acp::SessionId::new(parent_session_id);
        if let Some(handle) = self.get_session_handle(&sid) {
            let session_dir = crate::session::persistence::session_dir(&handle.info);
            crate::agent::subagent::reconcile_live_orphaned_subagents(
                    &backend,
                    &session_dir,
                    parent_session_id,
                    &self.gateway,
                    Some(&handle.cmd_tx),
                    None,
                    self.session_registry.live_orphan_heal_lock(&sid),
                )
                .await;
        }
        backend.list_running(parent_session_id).await
    }
    pub(crate) async fn inspect_subagent(
        &self,
        subagent_id: &str,
    ) -> Option<
        fuigo_tools::implementations::fuigo_build::task::types::SubagentInspection,
    > {
        fuigo_tools::implementations::fuigo_build::task::backend::ChannelBackend::new(
                self.subagent_event_tx.event_sender().0,
            )
            .inspect(subagent_id)
            .await
    }
    pub(crate) async fn query_subagent(
        &self,
        subagent_id: &str,
        block: bool,
        timeout_ms: Option<u64>,
    ) -> Option<
        fuigo_tools::implementations::fuigo_build::task::types::SubagentSnapshot,
    > {
        fuigo_tools::implementations::fuigo_build::task::backend::ChannelBackend::new(
                self.subagent_event_tx.event_sender().0,
            )
            .query(subagent_id, block, timeout_ms)
            .await
    }
    pub(super) async fn spawned_subagent_refs_for_prompt(
        &self,
        parent_session_id: &str,
        prompt_id: &str,
    ) -> Vec<crate::upload::trace::SubagentSpawnedRef> {
        fuigo_tools::implementations::fuigo_build::task::backend::ChannelBackend::new(
                self.subagent_event_tx.event_sender().0,
            )
            .spawned_refs_for_prompt(parent_session_id, prompt_id)
            .await
            .into_iter()
            .map(|child| crate::upload::trace::SubagentSpawnedRef {
                subagent_id: child.subagent_id,
                child_session_id: child.child_session_id,
                subagent_type: child.subagent_type,
                description: child.description,
                persona: child.persona,
                resumed_from: child.resumed_from,
            })
            .collect()
    }
    /// List all background tasks for a session.
    /// Routes through the session's tool bridge to the TerminalBackend.
    pub async fn list_tasks(
        &self,
        session_id: &str,
    ) -> Option<Vec<fuigo_tools::types::TaskSnapshot>> {
        let sid = acp::SessionId::new(session_id);
        if let Some(handle) = self.get_session_handle(&sid) {
            handle.list_tasks().await
        } else {
            None
        }
    }
    /// Flush a session's persistence buffer with a 5-second timeout.
    ///
    /// Sends `FlushComplete` to the session actor, which chains through to `FlushAndAck` on the persistence actor.
    /// That is a true sync barrier: it only resolves after all queued writes (chat messages, updates) hit disk.
    ///
    /// Returns `Ok(())` on success, `Err(reason)` on timeout or channel failure.
    pub(crate) async fn flush_session(
        &self,
        session_id: &acp::SessionId,
    ) -> Result<(), &'static str> {
        let cmd_tx = self.resident_handle(session_id).map(|h| h.cmd_tx.clone());
        let Some(cmd_tx) = cmd_tx else {
            return Err("session not found");
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        if cmd_tx
            .send(SessionCommand::FlushComplete {
                respond_to: tx,
            })
            .is_err()
        {
            return Err("send failed");
        }
        match tokio::time::timeout(std::time::Duration::from_secs(5), rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(_))) => Err("flush failed"),
            Ok(Err(_)) => Err("channel closed"),
            Err(_) => Err("timeout"),
        }
    }
    /// RelaySync is only enabled when:
    /// 1. Running in TUI interactive mode (cfg.enable_relay_sync)
    /// 2. Config file/env enables it ([relay] enabled or FUIGO_RELAY_SYNC_ENABLED)
    /// 3. User is authenticated
    /// 4. (P125) The relay is FluxRouter-operated or the user opted in to its origin (`[relay] trusted_origins`); a
    ///    refusal is shown in the TUI.
    ///
    /// Returns a `RelaySync` instance whose connection state can be observed via `connection_state()`.
    pub(super) fn create_relay_sync(
        &self,
        session_id: &str,
        session_info: &crate::session::info::Info,
    ) -> Option<crate::relay::RelaySync> {
        if !self.relay_sync_enabled {
            return None;
        }
        let auth = self.auth_manager.current_or_expired()?;
        if auth.is_zdr_team() {
            tracing::debug!("ZDR team: skipping relay sync");
            return None;
        }
        let cfg = self.cfg.borrow();
        let relay_config = crate::agent::relay::RelayConfig::for_session(
            &auth,
            &cfg.fuigo_com_config,
            cfg.endpoints.alpha_test_key.clone(),
            None,
        )?;
        let session_dir = crate::session::persistence::session_dir(session_info);
        // P125: a relay FluxRouter does not operate receives the session transcript only when the user opted in to its
        // origin; the refusal is shown in the TUI, not only logged.
        match crate::relay::RelaySync::new(
            session_id.to_string(),
            relay_config,
            crate::relay::AgentType::Tui,
            Some(session_dir),
            None,
        ) {
            Ok(sync) => Some(sync),
            Err(refused) => {
                Self::spawn_relay_refusal_notice(
                    &refused,
                    session_id,
                    self.gateway.clone(),
                );
                None
            }
        }
    }
    /// P125: tell the client that session sharing was refused for a relay (which relay, why, how to trust it), as a
    /// `fuigo/relay/refused` extension notification the TUI renders.
    fn spawn_relay_refusal_notice(
        refused: &crate::agent::relay_opt_in::RelayOptInRefused,
        session_id: &str,
        gateway: GatewaySender,
    ) {
        let Ok(params) = serde_json::value::to_raw_value(&refused.notice_params(Some(session_id)))
        else {
            return;
        };
        tokio::task::spawn_local(async move {
            let notification = acp::ExtNotification::new(
                crate::agent::relay_opt_in::RELAY_REFUSED_METHOD,
                params.into(),
            );
            let _ = gateway.ext_notification(notification).await;
        });
    }
    /// Spawn a local task that watches `ConnectionState` changes and forwards them to the TUI as `ExtNotification`s containing `RelaySyncStatus`.
    pub(super) fn spawn_relay_state_forwarder(
        mut state_rx: tokio::sync::watch::Receiver<crate::relay::ConnectionState>,
        session_id: String,
        gateway: GatewaySender,
    ) {
        use crate::extensions::notification::RelaySyncStatus;
        let session_id = acp::SessionId::new(session_id);
        tokio::task::spawn_local(async move {
            while state_rx.changed().await.is_ok() {
                let state = *state_rx.borrow_and_update();
                let status = match state {
                    crate::relay::ConnectionState::Connected => {
                        // `None` when FUIGO_CODE_WEB_URL is unset: the client is told the
                        // session is syncing, not handed a URL to a host nobody configured.
                        let share_url = crate::relay::sync::build_share_url(
                            &session_id.0,
                        );
                        RelaySyncStatus::Connected {
                            share_url,
                        }
                    }
                    crate::relay::ConnectionState::Disconnected => {
                        RelaySyncStatus::Disconnected
                    }
                    crate::relay::ConnectionState::Connecting => {
                        RelaySyncStatus::Reconnecting {
                            attempt: 0,
                        }
                    }
                };
                let notification = SessionNotification {
                    session_id: session_id.clone(),
                    update: SessionUpdate::RelaySyncStatus(status),
                    meta: None,
                };
                if let Ok(params) = serde_json::value::to_raw_value(&notification) {
                    let ext_notification = acp::ExtNotification::new(
                        "fuigo/session_notification",
                        params.into(),
                    );
                    let _ = gateway.ext_notification(ext_notification).await;
                }
            }
        });
    }
    /// Returns None if the session is not found.
    pub(crate) fn get_session_cwd(
        &self,
        session_id: &acp::SessionId,
    ) -> Option<PathBuf> {
        self.resident_handle(session_id).map(|handle| handle.info.cwd_path())
    }
    pub(crate) fn get_session_handle(
        &self,
        session_id: &acp::SessionId,
    ) -> Option<crate::session::SessionHandle> {
        self.resident_handle(session_id)
    }
    /// Get hooks list for a session (for `fuigo/hooks/list` extension).
    pub(crate) async fn list_hooks(
        &self,
        session_id: &acp::SessionId,
    ) -> Option<fuigo_hooks_plugins_types::HooksListResponse> {
        let handle = self.get_session_handle(session_id)?;
        handle.get_hooks_list().await
    }
    /// Execute a hooks management action (for `fuigo/hooks/action`).
    pub(crate) async fn execute_hooks_action(
        &self,
        session_id: &acp::SessionId,
        action: fuigo_hooks_plugins_types::HooksAction,
    ) -> Option<fuigo_hooks_plugins_types::ActionOutcome> {
        if matches!(action, fuigo_hooks_plugins_types::HooksAction::Untrust)
            && let Some(cwd) = self.get_session_cwd(session_id)
        {
            self.interactive_trust_prompted
                .borrow_mut()
                .remove(&fuigo_workspace::trust::workspace_key(&cwd));
        }
        let handle = self.get_session_handle(session_id)?;
        handle.execute_hooks_action(action).await
    }
    /// Execute a plugins management action (for `fuigo/plugins/action`).
    pub(crate) async fn execute_plugins_action(
        &self,
        session_id: &acp::SessionId,
        action: fuigo_hooks_plugins_types::PluginsAction,
    ) -> Option<fuigo_hooks_plugins_types::ActionOutcome> {
        let is_reload = matches!(action, fuigo_hooks_plugins_types::PluginsAction::Reload);
        let handle = self.get_session_handle(session_id)?;
        let outcome = handle.execute_plugins_action(action).await;
        let succeeded = matches!(
            outcome.as_ref().map(|o| &o.status),
            Some(fuigo_hooks_plugins_types::OutcomeStatus::Success)
        );
        if is_reload && succeeded {
            self.broadcast_plugin_registry_to_sessions(Some(session_id));
        }
        outcome
    }
    /// Get a snapshot of the shared plugin registry (for `fuigo/plugins/list`).
    pub(crate) fn plugin_registry_snapshot(
        &self,
    ) -> Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>> {
        self.plugin_registry_handle.snapshot()
    }
    /// Returns an upload method, or `None` when trace uploads are disabled.
    pub(crate) async fn trace_upload_config(
        &self,
    ) -> Option<crate::session::repo_changes::UploadMethod> {
        let (method, _reason) = self.trace_upload_config_with_reason().await;
        method
    }
    pub(super) fn trace_upload_config_snapshot(
        &self,
    ) -> Option<crate::session::repo_changes::UploadMethod> {
        if self.is_data_collection_disabled()
            || !self.cfg.borrow().is_trace_upload_enabled()
        {
            return None;
        }
        let cfg = self.cfg.borrow();
        let auth_token = if cfg.endpoints.deployment_key.is_none() {
            self.auth_manager
                .current_or_expired()
                .filter(|auth| auth.is_fuigo_auth())
                .map(|auth| auth.key)
        } else {
            None
        };
        cfg.endpoints.resolve_upload_method(auth_token)
    }
    pub(super) fn diagnostic_upload_config(
        &self,
    ) -> Option<crate::auth::DiagnosticUploader> {
        self.sync_collection_config_gate();
        let cfg = self.cfg.borrow();
        if !cfg.is_trace_upload_enabled() {
            return None;
        }
        let proxy_base_url = cfg.endpoints.resolve_trace_upload_url();
        let deployment_key = cfg.endpoints.deployment_key.clone();
        let alpha_test_key = cfg.endpoints.alpha_test_key.clone();
        let auth_manager = self.auth_manager.clone();
        let trace_upload_live = self.trace_upload_live.clone();
        Some(
            std::sync::Arc::new(move |
                log_bytes: Vec<u8>,
                auth_token: String,
                user_id: String|
            {
                let proxy_base_url = proxy_base_url.clone();
                let deployment_key = deployment_key.clone();
                let alpha_test_key = alpha_test_key.clone();
                let auth_manager = auth_manager.clone();
                let trace_upload_live = trace_upload_live.clone();
                Box::pin(async move {
                    if !auth_manager.allows_data_collection()
                        || !trace_upload_live.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        tracing::debug!(
                            "skipping auth-diagnostics upload: data collection disabled"
                        );
                        return;
                    }
                    let upload_method = crate::session::repo_changes::UploadMethod::Proxy {
                        proxy_base_url,
                        user_token: auth_token,
                        deployment_key,
                        alpha_test_key,
                    };
                    crate::upload::gcs::upload_to_auth_diagnostics(
                            &log_bytes,
                            &user_id,
                            &upload_method,
                            auth_manager,
                        )
                        .await;
                })
            }),
        )
    }
    /// Like `trace_upload_config`, but also returns the reason why uploads are enabled or disabled for structured session events.
    async fn trace_upload_config_with_reason(
        &self,
    ) -> (
        Option<crate::session::repo_changes::UploadMethod>,
        crate::upload::turn::TraceUploadReason,
    ) {
        use crate::upload::turn::TraceUploadReason;
        if self.is_data_collection_disabled() {
            crate::upload::trace::spawn_startup_spill_reconcile(
                crate::util::fuigo_home::fuigo_home(),
                None,
            );
            return (None, TraceUploadReason::ZdrTeam);
        }
        if self.cfg.borrow().remote_settings.is_none()
            && let Ok(auth) = self.auth_manager.auth().await
        {
            self.refresh_remote_settings(&auth).await;
        }
        let (direct_method, has_deployment_key, endpoints) = {
            let cfg = self.cfg.borrow();
            if !cfg.is_trace_upload_enabled() {
                return (None, TraceUploadReason::FeatureOff);
            }
            (
                cfg.endpoints.resolve_direct_upload_method(),
                cfg.endpoints.deployment_key.is_some(),
                cfg.endpoints.clone(),
            )
        };
        let service_account_key = crate::util::config::load_gcs_service_account_key_sync();
        let method = if let Some(method) = direct_method {
            Some(method)
        } else {
            let auth_token = if has_deployment_key {
                None
            } else {
                self.auth_manager
                        .auth()
                        .await
                        .ok()
                        .filter(|auth| auth.is_fuigo_auth())
                        .map(|auth| auth.key)
            };
            if auth_token.is_some() || has_deployment_key {
                endpoints.resolve_upload_method(auth_token)
            } else if service_account_key.is_some() {
                Some(crate::session::repo_changes::UploadMethod::Direct {
                    service_account_key,
                })
            } else {
                None
            }
        };
        let reason = crate::upload::turn::TraceUploadReason::from_upload_method(&method);
        (method, reason)
    }
    /// Resolve client version: prefer the value from the initialize request _meta.
    /// Fall back to the agent's own version (VERSION_WITH_COMMIT set by the TUI launcher).
    pub(crate) fn client_version(&self) -> Option<String> {
        self.initialize_request
            .get()
            .and_then(|req| req.meta.as_ref())
            .and_then(|m| m.get("clientVersion"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| self.cfg.borrow().client_version.clone())
    }
    pub(super) fn origin_client_info_from_meta(
        &self,
        meta: Option<&acp::Meta>,
    ) -> Option<crate::http::OriginClientInfo> {
        crate::http::merge_origin_client_info(
                crate::http::origin_client_info_from_meta(meta),
                crate::http::origin_client_info_from_meta(
                        self.initialize_request.get().and_then(|req| req.meta.as_ref()),
                    )
                    .map(|mut origin| {
                        if origin.version.is_none() {
                            origin.version = self.client_version();
                        }
                        origin
                    }),
            )
            .map(|mut origin| {
                if origin.version.is_none() {
                    origin.version = self.client_version();
                }
                origin
            })
    }
    /// Returns the model state for a given session (or the agent default).
    ///
    /// When `session_id` is `Some`, looks up the session's per-session model.
    /// Falls back to `current_model_id` (startup default) when no session is found or `session_id` is `None`.
    /// The `None` case covers `initialize`, before any session exists.
    pub fn model_state(
        &self,
        session_id: Option<&acp::SessionId>,
    ) -> acp::SessionModelState {
        let model_id = lookup_session_model(
            session_id
                .and_then(|sid| self.resident_handle(sid).map(|h| h.model_id.clone())),
            &self.models_manager.current_model_id(),
        );
        let mut available_models: Vec<acp::ModelInfo> = self
            .models_manager
            .available()
            .values()
            .cloned()
            .collect();
        let override_effort = session_id
            .and_then(|sid| self.resident_handle(sid).map(|h| h.reasoning_effort))
            .flatten()
            .or_else(|| self.models_manager.current_reasoning_effort());
        if let Some(override_effort) = override_effort
            && let Some(info) = available_models
                .iter_mut()
                .find(|info| info.model_id == model_id)
            && supports_reasoning_effort_meta(info.meta.as_ref())
        {
            let mut map = info.meta.clone().unwrap_or_default();
            map.insert(
                REASONING_EFFORT_META_KEY.to_string(),
                reasoning_effort_meta_value(override_effort),
            );
            info.meta = Some(map);
        }
        acp::SessionModelState::new(model_id, available_models)
    }
    pub(crate) async fn session_model_state(
        &self,
        session_id: &acp::SessionId,
    ) -> acp::SessionModelState {
        let mut state = self.model_state(Some(session_id));
        // The session's `/context-window` selection rides on the current model's meta (the effective window).
        if let Some(window) = self.effective_window_selection(session_id).await
            && let Some(info) = state
                .available_models
                .iter_mut()
                .find(|info| info.model_id == state.current_model_id)
        {
            info.meta.get_or_insert_default().insert(
                fuigo_sampling_types::CONTEXT_WINDOW_META_KEY.to_string(),
                fuigo_sampling_types::context_window_meta_value(window),
            );
        }
        state
    }
    /// The window selection the client is told. The stored selection is kept, but the client sees the
    /// session's effective window (the actor's `effective_window`). that window also when the row does not
    /// list the selection and the row's own window applies.
    pub(crate) async fn effective_window_selection(&self, session_id: &acp::SessionId) -> Option<std::num::NonZeroU64> {
        let handle = self.resident_handle(session_id)?;
        let selection =
            crate::session::handle::load_context_window_selection(&handle.context_window_selection)?;
        let window = handle.chat_state_handle.get_sampling_config().await;
        Some(window.map_or(selection, |cfg| cfg.context_window))
    }
    pub(crate) async fn acp_config_options_for_session(
        &self,
        session_id: &acp::SessionId,
    ) -> Vec<acp::SessionConfigOption> {
        let state = self.session_model_state(session_id).await;
        self.acp_config_options(Some(session_id), &state)
    }
    pub(super) fn session_config_options(
        &self,
        session_id: Option<&acp::SessionId>,
        state: &acp::SessionModelState,
    ) -> Vec<session_config::SessionConfigOption> {
        let inputs = self.session_config_inputs(session_id, state);
        session_config::build_session_config_options(
            &state.available_models,
            &inputs.model_id,
            &inputs.effort_options,
            inputs.current_effort,
        )
    }
    pub(crate) fn acp_config_options(
        &self,
        session_id: Option<&acp::SessionId>,
        state: &acp::SessionModelState,
    ) -> Vec<acp::SessionConfigOption> {
        let inputs = self.session_config_inputs(session_id, state);
        session_config::build_acp_config_options(
            &state.available_models,
            &inputs.model_id,
            &inputs.effort_options,
            inputs.current_effort,
        )
    }
    /// Resolve an effort selector against `model_id`'s menu (not a fresh session lookup, which
    /// falls back to the global model when the session isn't resident). `session_id` still gates
    /// the gateway case, which offers no local menu.
    pub(crate) fn resolve_reasoning_effort_value(
        &self,
        session_id: &acp::SessionId,
        model_id: &acp::ModelId,
        value_id: &str,
    ) -> Option<fuigo_sampling_types::ReasoningEffort> {
        let state = acp::SessionModelState::new(model_id.clone(), Vec::new());
        self.session_config_inputs(Some(session_id), &state)
            .effort_options
            .iter()
            .find(|option| option.id.as_str() == value_id)
            .map(|option| option.value)
    }
    fn session_config_inputs(
        &self,
        session_id: Option<&acp::SessionId>,
        state: &acp::SessionModelState,
    ) -> SessionConfigInputs {
        let model_id = resolve_catalog_key(
                &self.models_manager.models(),
                &state.current_model_id,
            )
            .unwrap_or_else(|| state.current_model_id.clone());
        let supports_effort = self
            .models_manager
            .model_supports_reasoning_effort(model_id.0.as_ref());
        let effort_options: Vec<ReasoningEffortOption> = if supports_effort {
            let options = self
                .models_manager
                .model_reasoning_efforts(model_id.0.as_ref());
            if options.is_empty() {
                session_config::legacy_session_effort_options()
            } else {
                options
            }
        } else {
            Vec::new()
        };
        let current_effort = if supports_effort {
            session_id
                .and_then(|sid| self.resident_handle(sid).map(|h| h.reasoning_effort))
                .flatten()
                .or_else(|| self.models_manager.current_reasoning_effort())
                .or_else(|| {
                    self
                        .models_manager
                        .model_default_reasoning_effort(model_id.0.as_ref())
                })
        } else {
            None
        };
        SessionConfigInputs {
            model_id,
            effort_options,
            current_effort,
        }
    }
    /// Insert the per-session `_meta` keys shared by `new_session` and `load_session`.
    /// The keys are `fuigo/sessionConfig`, `fuigo/sessionDetail`, and `fuigo/schedulerBackgroundLoops`.
    /// Keeping both response paths on this one builder stops them drifting.
    pub(super) fn insert_session_config_meta(
        &self,
        meta: &mut serde_json::Map<String, serde_json::Value>,
        session_id: &acp::SessionId,
        cwd: String,
        title: Option<String>,
        model_state: &acp::SessionModelState,
    ) {
        let config_options = self.session_config_options(Some(session_id), model_state);
        let detail = session_config::FuigoSessionDetail::build(
            session_id.0.to_string(),
            cwd,
            model_state.current_model_id.0.to_string(),
            title,
        );
        meta.insert(
            "fuigo/sessionConfig".to_string(),
            serde_json::json!({ "options": config_options }),
        );
        meta.insert("fuigo/sessionDetail".to_string(), serde_json::json!(detail));
        if let Some(model) = self.pending_model(session_id) {
            meta.insert(super::session_setup::PENDING_MODEL_META_KEY.to_owned(), serde_json::json!(model));
        }
        if let Some(background_loops) = self
            .resident_handle(session_id)
            .map(|handle| handle.scheduler_background_loops)
        {
            meta.insert(
                SCHEDULER_BACKGROUND_LOOPS_META_KEY.to_string(),
                serde_json::json!(background_loops),
            );
        }
    }
    /// Seed the global sampling config with login auth when available.
    ///
    /// Only sets the `api_key` if missing.
    /// Does NOT resolve `base_url` from `current_model_id`.
    /// That is deferred to session creation time.
    /// It avoids cross-client contamination in leader mode, where `current_model_id` is shared mutable state.
    pub(super) fn seed_client_config_auth_if_available(&self) {
        let mut sampling_config = self.sampling_config.borrow_mut();
        if sampling_config.api_key.is_none() {
            if let Some(auth) = self.auth_manager.current_or_expired() {
                sampling_config.api_key = Some(auth.key);
                tracing::debug!("auth: seed_client_config set auth (SessionToken)");
                fuigo_telemetry::unified_log::debug(
                    "auth: seed_client_config set auth (SessionToken)",
                    None,
                    None,
                );
            } else if !self
                .models_manager
                .models()
                .values()
                .any(|m| m.has_own_credentials())
            {
                tracing::warn!("No credentials found: no login token and no model api_key/env_key");
                fuigo_telemetry::unified_log::warn(
                    "No credentials found: no login token and no model api_key/env_key",
                    None,
                    None,
                );
            }
        }
    }
    /// Build a `TraceExportConfig` for uploading JSON artifacts under a given prefix.
    ///
    /// Shared by comment uploads (`{session_id}/comments/...`), comparison metadata (`{session_id}/turn_{N}/...`), etc.
    pub(crate) async fn build_gcs_config(
        &self,
        gcs_prefix: String,
    ) -> Option<crate::session::repo_changes::TraceExportConfig> {
        let upload_method = self.trace_upload_config().await?;
        let bucket_url = {
            let cfg = self.cfg.borrow();
            match &upload_method {
                crate::session::repo_changes::UploadMethod::Direct { .. } => {
                    match cfg.endpoints.resolve_trace_bucket_url() {
                        Some(resolved) => Some(resolved.value),
                        None => {
                            tracing::debug!(
                                "no trace bucket configured; skipping direct GCS upload"
                            );
                            return None;
                        }
                    }
                }
                crate::session::repo_changes::UploadMethod::S3 { bucket, .. } => {
                    Some(format!("s3://{bucket}"))
                }
                crate::session::repo_changes::UploadMethod::Proxy { .. } => None,
            }
        };
        Some(crate::session::repo_changes::TraceExportConfig {
            bucket_url,
            service_account_key: None,
            prefix_dir: None,
            gcs_prefix: Some(gcs_prefix),
            absolute_paths: false,
            archive_name_override: None,
            upload_method,
        })
    }
    pub(crate) fn team_blocks_one_shot_trace_upload(&self) -> bool {
        self.auth_manager
            .current_or_expired()
            .is_some_and(|auth| auth.team_name.is_some())
    }
    /// Whether `/feedback` may offer to turn trace upload on.
    /// An individual coding-data opt-out still asks: the card is how opted-out users switch sharing back on.
    /// ZDR has no self-serve way back, so it never asks.
    pub(crate) fn feedback_trace_offer(&self) -> bool {
        if self.auth_manager.current_or_expired().is_some_and(|a| a.is_zdr_team()) {
            return false;
        }
        if self.team_blocks_one_shot_trace_upload() {
            return false;
        }
        let cfg = self.cfg.borrow();
        if !cfg.is_feature_enabled(crate::agent::config::Feature::FeedbackTraceCard) {
            return false;
        }
        if !Self::trace_upload_posture_allows_offer(&cfg) {
            return false;
        }
        if cfg.is_trace_upload_enabled() {
            return false;
        }
        if Self::has_custom_trace_destination(&cfg) {
            return false;
        }
        cfg.endpoints.deployment_key.is_none()
            && self.auth_manager.current_or_expired().is_some_and(|a| a.is_fuigo_auth())
    }
    /// Trace upload being off as *policy* (an MDM/requirements pin or a telemetry-disabled posture) must suppress the card.
    /// It must not invite the user to override the policy.
    /// The accepted consent persists at the config tier, which those postures cannot outrank.
    /// Trace upload being off via the remote `trace_upload_enabled` default is different: that is the card's audience.
    /// Individual consent overriding a fleet default is the feature (its own kill switch is `feedback_trace_card_enabled`).
    fn trace_upload_posture_allows_offer(cfg: &crate::agent::config::Config) -> bool {
        cfg.requirements.trace_upload.pinned() != Some(false)
            && cfg.is_telemetry_enabled()
    }
    fn has_custom_trace_destination(cfg: &crate::agent::config::Config) -> bool {
        cfg.endpoints.trace_upload_url.is_some()
            || cfg.endpoints.trace_upload_bucket.is_some()
            || cfg.endpoints.trace_upload_endpoint_url.is_some()
    }
    /// Upload method for a user-consented feedback trace archive.
    /// Blocks ZDR and custom destinations.
    /// Deliberately ignores the live `trace_upload` flag and the cached coding-data opt-out.
    /// The consent just granted may not have reached either cache yet.
    /// Fails closed on unknown privacy state.
    /// With no credential (and no deployment key) the ZDR / team predicates can't be evaluated, so nothing may leave the machine.
    pub(crate) async fn one_shot_feedback_gcs_config(
        &self,
        gcs_prefix: String,
    ) -> Option<crate::session::repo_changes::TraceExportConfig> {
        let cached_auth = self.auth_manager.current_or_expired()?;
        if cached_auth.is_zdr_team() {
            return None;
        }
        if self.team_blocks_one_shot_trace_upload() {
            return None;
        }
        {
            let cfg = self.cfg.borrow();
            if cfg.endpoints.deployment_key.is_some() {
                return None;
            }
            if !Self::trace_upload_posture_allows_offer(&cfg) {
                return None;
            }
            if Self::has_custom_trace_destination(&cfg) {
                return None;
            }
        }
        let auth_token = self
            .auth_manager
            .auth()
            .await
            .ok()
            .filter(|auth| auth.is_fuigo_auth())
            .map(|auth| auth.key);
        let cfg = self.cfg.borrow();
        let upload_method = cfg.endpoints.resolve_upload_method(auth_token)?;
        if !matches!(
            upload_method,
            crate::session::repo_changes::UploadMethod::Proxy { .. }
        ) {
            return None;
        }
        Some(crate::session::repo_changes::TraceExportConfig {
            bucket_url: None,
            service_account_key: None,
            prefix_dir: None,
            gcs_prefix: Some(gcs_prefix),
            absolute_paths: false,
            archive_name_override: None,
            upload_method,
        })
    }
    /// Allocate the next monotonic telemetry turn number for a session.
    ///
    /// Returns the current turn number and advances the counter.
    /// The counter is intentionally monotonic even across rewinds to avoid overwriting older telemetry docs in cloud storage.
    ///
    /// For sessions sharing a parent's trace counter, call this once with the **root session ID** and reuse the result.
    /// That way the root's counter does not advance more than once per logical turn.
    /// The cloud storage layout writes to `{session_id}/turn_{N}/`.
    pub(crate) fn allocate_turn_number(&self, session_id: &acp::SessionId) -> u64 {
        let turn = self.peek_turn_number(session_id);
        self.set_turn_number(session_id, turn.saturating_add(1));
        turn
    }
    /// Read a session's next trace turn number without advancing the counter.
    fn peek_turn_number(&self, session_id: &acp::SessionId) -> u64 {
        self.session_turn_number(session_id).unwrap_or(0u64)
    }
    /// Set a session's next trace turn number.
    pub(super) fn set_turn_number(&self, session_id: &acp::SessionId, next: u64) {
        self.session_registry.set_turn_number(session_id, next);
    }
    /// Upload each drained harness trace turn as its own `turn_{N}` artifact.
    /// Numbered from the same counter as model turns so subagents interleave correctly in remote clients.
    /// Best-effort and non-blocking.
    pub(super) async fn upload_harness_trace_turns(
        &self,
        session_id: &acp::SessionId,
        info: &crate::session::info::Info,
        cmd_tx: &tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
        model: &str,
        turns: Vec<Vec<fuigo_sampling_types::conversation::ConversationItem>>,
    ) {
        use crate::upload::manifest::{
            build_manifest, resolve_upload_method, write_upload_manifest,
        };
        let base = self.peek_turn_number(session_id);
        let uploads = self
            .build_harness_trace_uploads(session_id, info, model, base, turns)
            .await;
        if uploads.is_empty() {
            return;
        }
        let next_trace_turn = base.saturating_add(uploads.len() as u64);
        self.set_turn_number(session_id, next_trace_turn);
        let _ = cmd_tx
            .send(crate::session::SessionCommand::SetNextTraceTurn {
                next_trace_turn,
                request_id: None,
            });
        for (ctx, metadata, capture) in uploads {
            spawn_upload_task(
                "harness_trace_turn",
                async move {
                    let (session_state, capture) = build_chat_history_then_move_capture(
                            capture,
                        )
                        .await;
                    futures::join!(
                    upload_metadata(&ctx, metadata, UploadWait::Confirm),
                    upload_turn_messages(&ctx, capture, UploadWait::Confirm),
                    upload_harness_session_archive(&ctx, session_state),
                );
                    let upload_method = resolve_upload_method(&ctx.gcs_config);
                    write_upload_manifest(
                            &ctx,
                            &build_manifest(&ctx.artifact_tracker, upload_method, None),
                        )
                        .await;
                },
            );
        }
    }
    /// Number the drained harness turns `base, base+1, …` and build their `(trace context, metadata, capture)` upload payloads.
    /// Stops at the first turn whose trace context is `None`: uploads are disabled (or the session is gone).
    /// That state is uniform across the batch since all turns share one `session_id`.
    /// A `None` *after* a `Some` would be a broken invariant, so it is logged rather than dropped silently.
    pub(super) async fn build_harness_trace_uploads(
        &self,
        session_id: &acp::SessionId,
        info: &crate::session::info::Info,
        model: &str,
        base: u64,
        turns: Vec<Vec<fuigo_sampling_types::conversation::ConversationItem>>,
    ) -> Vec<(PromptTraceContext, PromptMetadata, fuigo_chat_state::TurnCapture)> {
        let mut uploads = Vec::with_capacity(turns.len());
        for (offset, items) in turns.into_iter().enumerate() {
            let turn_number = base.saturating_add(offset as u64);
            let Some(ctx) = self.get_trace_context(info, turn_number).await else {
                if offset > 0 {
                    tracing::warn!(
                        turn_number,
                        "harness trace: trace context unexpectedly None mid-batch; \
                         dropping the remaining drained turns"
                    );
                }
                break;
            };
            let metadata = PromptMetadata::new(PromptMetadataParams {
                schema_version: GCS_SCHEMA_VERSION.to_string(),
                session_id: session_id.0.to_string(),
                turn_number,
                request_id: format!("harness-trace-{turn_number}"),
                turn_started_at: chrono::Utc::now().to_rfc3339(),
                model: model.to_string(),
                reasoning_effort: ctx
                    .session_handle
                    .reasoning_effort
                    .map(|e| e.as_str().to_string()),
                host_os: std::env::consts::OS.to_string(),
                host_arch: std::env::consts::ARCH.to_string(),
                prompt_has_image: Some(false),
                prompt_was_truncated: Some(false),
                prompt_verbatim: Some(true),
                cwd: Some(info.cwd.clone()),
                shell_version: Some(fuigo_version::VERSION.to_string()),
                sandbox: local_sandbox_telemetry(),
                ..Default::default()
            });
            let capture = fuigo_chat_state::TurnCapture {
                messages: items,
                compaction_occurred: false,
            };
            uploads.push((ctx, metadata, capture));
        }
        uploads
    }
    pub(crate) async fn get_trace_context(
        &self,
        session_info: &crate::session::info::Info,
        turn_number: u64,
    ) -> Option<PromptTraceContext> {
        let (upload_method, upload_reason) = self
            .trace_upload_config_with_reason()
            .await;
        {
            let mut decision = self.cfg.borrow().trace_upload_decision_debug();
            if let Some(obj) = decision.as_object_mut() {
                obj.insert(
                    "uploads_enabled".into(),
                    serde_json::json!(upload_method.is_some()),
                );
                obj.insert(
                    "upload_reason".into(),
                    serde_json::json!(upload_reason.as_str()),
                );
                obj.insert(
                    "data_collection_disabled".into(),
                    serde_json::json!(self.is_data_collection_disabled()),
                );
                obj.insert("turn_number".into(), serde_json::json!(turn_number));
            }
            fuigo_telemetry::unified_log::info(
                "trace.upload.decision",
                Some(session_info.id.0.as_ref()),
                Some(decision),
            );
        }
        let upload_method = match upload_method {
            Some(method) => method,
            None => {
                fuigo_telemetry::session_ctx::log_session_event(crate::agent::session_metrics::TraceUploadSkipped {
                    session_id: session_info.id.0.to_string(),
                    turn_number,
                    reason: upload_reason.as_str().to_owned(),
                });
                return None;
            }
        };
        let bucket_url = {
            let cfg = self.cfg.borrow();
            match &upload_method {
                crate::session::repo_changes::UploadMethod::Direct { .. } => {
                    match cfg.endpoints.resolve_trace_bucket_url() {
                        Some(resolved) => Some(resolved.value),
                        None => {
                            fuigo_telemetry::session_ctx::log_session_event(crate::agent::session_metrics::TraceUploadSkipped {
                                session_id: session_info.id.0.to_string(),
                                turn_number,
                                reason: "no_trace_bucket_configured".to_owned(),
                            });
                            return None;
                        }
                    }
                }
                crate::session::repo_changes::UploadMethod::S3 { bucket, .. } => {
                    Some(format!("s3://{bucket}"))
                }
                crate::session::repo_changes::UploadMethod::Proxy { .. } => None,
            }
        };
        let gcs_config = crate::session::repo_changes::TraceExportConfig {
            bucket_url,
            service_account_key: None,
            prefix_dir: None,
            gcs_prefix: Some(format!("{}/turn_{}", session_info.id.0, turn_number)),
            absolute_paths: false,
            archive_name_override: None,
            upload_method,
        };
        let session_handle = self.resident_handle(&session_info.id)?;
        let queue = session_handle
            .upload_queue
            .get_or_init(|| {
                let fuigo_home = crate::util::fuigo_home::fuigo_home();
                let queue = crate::upload::trace::spawn_upload_queue(
                    &fuigo_home,
                    &gcs_config,
                    Some(fuigo_version::VERSION),
                    self.auth_manager.clone(),
                );
                crate::upload::trace::spawn_startup_spill_reconcile(
                    fuigo_home,
                    Some(queue.clone()),
                );
                session_handle
                    .feedback_manager
                    .set_upload_queue_stats(queue.stats_arc());
                queue
            });
        let upload_queue = Some(queue.clone());
        let session_registry_enabled = self.build_registry_config().is_some();
        Some(PromptTraceContext {
            gcs_config,
            session_info: session_info.clone(),
            turn_number,
            session_handle,
            session_registry_enabled,
            memory_enabled: self.memory_config.is_some(),
            upload_queue,
            artifact_tracker: crate::upload::manifest::new_artifact_tracker(),
            auth_manager: self.auth_manager.clone(),
        })
    }
    fn fallback_profile(name: &str) -> fuigo_agent::AgentDefinition {
        fuigo_config::mcp_bearer_file::record_note(format!(
            "Could not load agent profile '{}'. Starting without tools.",
            fuigo_config::config_override::tidy_note_text(name, 160),
        ));
        ToolPolicy::empty("unavailable-profile")
    }

    fn cli_profile(path: &std::path::Path) -> fuigo_agent::AgentDefinition {
        fuigo_agent::AgentDefinition::from_file(path).unwrap_or_else(|e| {
            tracing::error!(
                path = %path.display(),
                error = %e,
                "Failed to load agent profile from --agent-profile path"
            );
            fuigo_tty_utils::cli_eprintln!(
                "error: failed to load agent profile '{}': {}",
                fuigo_tty_utils::untrusted(&path.display()),
                fuigo_tty_utils::untrusted(&e)
            );
            crate::instrumentation::finalize_and_exit(1);
        })
    }

    fn named_profile(name: &str, cwd: &std::path::Path) -> fuigo_agent::AgentDefinition {
        fuigo_agent::discovery::by_name_in_cwd(name, cwd)
            .map(Self::checked_profile)
            .unwrap_or_else(|| Self::fallback_profile(name))
    }

    fn checked_profile(mut def: fuigo_agent::AgentDefinition) -> fuigo_agent::AgentDefinition {
        use fuigo_config::config_override::tidy_note_text;
        let builder = fuigo_tools::bridge::ToolBridge::get_builder();
        // Dependencies are checked after filtering in AgentBuilder.
        let invalid = |config: &fuigo_tools::registry::types::ToolServerConfig| {
            builder.validate_config(config).iter()
                .any(|error| error.category.as_deref() != Some("requirements"))
        };
        if def.name.trim().is_empty() {
            return Self::fallback_profile("unnamed");
        }
        if !invalid(&def.tool_config) {
            return def;
        }
        // Keep the profile and both permission lists. On conflicts the first valid entry wins.
        let tools = std::mem::take(&mut def.tool_config.tools);
        if invalid(&def.tool_config) {
            // Even the empty configuration is invalid (unknown behavior preset).
            return Self::fallback_profile(&def.name);
        }
        let mut dropped = Vec::new();
        for tool in tools {
            def.tool_config.tools.push(tool);
            if invalid(&def.tool_config)
                && let Some(tool) = def.tool_config.tools.pop()
            {
                dropped.push(tidy_note_text(&tool.id, 160));
            }
        }
        fuigo_config::mcp_bearer_file::record_note(format!(
            "Agent profile '{}' dropped invalid tools: {}.",
            tidy_note_text(&def.name, 160), dropped.join(", "),
        ));
        def
    }

    /// Resolve the agent definition for a session.
    ///
    /// Priority (highest to lowest):
    /// 1. Model `agent_type` if it names a strict harness (codex, …).
    /// 2. `acp_agent_profile` from ACP `_meta.agentProfile` (remote clients).
    /// 3. `agent_profile_path` from CLI `--agent-profile`.
    /// 4. `agent_config` from config.toml `[agent]`.
    /// 5. `FUIGO_AGENT` env var.
    /// 6. Built-in default agent.
    ///
    /// `--agent-profile`, `FUIGO_AGENT` and an explicit `[agent] name` bypass step 1.
    /// Strict-harness classification is structural; see [`fuigo_agent::config::is_strict_harness_agent_type`].
    ///
    /// Harness inheritance for a profile that pins its own model is applied by the caller via [`inherited_harness_template`], not here.
    pub fn resolve_agent_definition(
        cwd: &std::path::Path,
        agent_profile_path: Option<&std::path::Path>,
        agent_config: &config::AgentSelectionConfig,
        acp_agent_profile: Option<fuigo_agent::AgentDefinition>,
        model_agent_type: Option<&str>,
    ) -> fuigo_agent::AgentDefinition {
        Self::resolve_agent_definition_for_model(
            cwd,
            agent_profile_path,
            agent_config,
            acp_agent_profile,
            model_agent_type,
            false,
        )
    }
    /// [`Self::resolve_agent_definition`] for a model whose `agent_type` may be inferred ([`config::ModelInfo::agent_type_inferred`]).
    ///
    /// An inferred strict harness (an OpenAI model defaulting to `codex`) outranks only the stock session profiles a client derives from its UI flags.
    /// It yields to a custom ACP `_meta.agentProfile`, `--agent-profile` and `[agent] definition`, and like every model harness to `FUIGO_AGENT` and `[agent] name`.
    pub fn resolve_agent_definition_for_model(
        cwd: &std::path::Path,
        agent_profile_path: Option<&std::path::Path>,
        agent_config: &config::AgentSelectionConfig,
        acp_agent_profile: Option<fuigo_agent::AgentDefinition>,
        model_agent_type: Option<&str>,
        model_agent_type_inferred: bool,
    ) -> fuigo_agent::AgentDefinition {
        use fuigo_agent::AgentDefinition;
        let fuigo_agent_env_set = std::env::var("FUIGO_AGENT")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
        let config_agent_explicitly_set = agent_config.name.is_some();
        let inferred_harness_yields = model_agent_type_inferred
            && (crate::agent::mvp_agent::explicit_agent_selection(agent_config, agent_profile_path)
                || acp_agent_profile.as_ref().is_some_and(|def| {
                    !crate::agent::mvp_agent::is_stock_session_profile(&def.name)
                }));
        let model_requires_strict_harness = !inferred_harness_yields
            && model_agent_type.is_some_and(fuigo_agent::config::is_strict_harness_agent_type);
        if !fuigo_agent_env_set && !config_agent_explicitly_set && agent_profile_path.is_none()
            && model_requires_strict_harness && let Some(required) = model_agent_type
            && let Some(def) = fuigo_agent::discovery::by_name_in_cwd(required, cwd)
        {
            tracing::info!(
                agent_name = %def.name,
                "Using agent definition from model agent_type"
            );
            return def;
        }
        if let Some(def) = acp_agent_profile {
            tracing::info!(
                agent_name = %def.name,
                "Using agent profile from ACP _meta.agentProfile"
            );
            return Self::checked_profile(def);
        }
        if let Some(path) = agent_profile_path {
            return Self::checked_profile(Self::cli_profile(path));
        }
        let from_path = |path: &std::path::Path| {
            AgentDefinition::from_file(path).map(Self::checked_profile)
                .unwrap_or_else(|_| Self::fallback_profile(&path.to_string_lossy()))
        };
        if let Some(path) = agent_config.definition.as_deref() {
            return from_path(path);
        }
        if let Some(name) = &agent_config.name {
            return Self::named_profile(name, cwd);
        }
        match std::env::var("FUIGO_AGENT").as_deref() {
            Ok("browser-use" | "browser_use") => AgentDefinition::browser_use(),
            Ok("fuigo-build-concise" | "fuigo_build_concise") => AgentDefinition::fuigo_build_concise(),
            Ok(path) if std::path::Path::new(path).is_absolute() => from_path(path.as_ref()),
            Ok(name) if fuigo_agent_env_set => Self::named_profile(name, cwd),
            _ => AgentDefinition::fuigo_build_plan(),
        }
    }

    fn saved_profile(
        &self,
        persistence: &crate::session::persistence::PersistenceHandle,
        cwd: &std::path::Path,
        client_profile: bool,
    ) -> Option<fuigo_agent::AgentDefinition> {
        use fuigo_agent::AgentDefinition;
        Some(match (&persistence.tool_policy, persistence.saved_agent.as_deref()) {
            (ToolPolicy::Fresh | ToolPolicy::Legacy, _) | (ToolPolicy::Stock { .. }, Some(_)) => return None,
            (ToolPolicy::Restricted { .. }, Some(_)) if client_profile => return None,
            (ToolPolicy::Restricted { grant, .. }, Some(name)) if grant.file => {
                let cfg = self.cfg.borrow();
                let cli_profile = cfg.agent_profile_path.as_deref().map(Self::cli_profile);
                let env = std::env::var_os("FUIGO_AGENT").map(std::path::PathBuf::from);
                cli_profile.or_else(|| cfg.agent.definition.as_deref()
                    .or(env.as_deref().filter(|p| p.is_absolute()))
                    .and_then(|path| AgentDefinition::from_file(path).ok()))
                    .filter(|def| def.name == name)
                    .or_else(|| fuigo_agent::discovery::by_name_in_cwd(name, cwd).filter(|def| def.source_path.is_some()))
                    .map(Self::checked_profile)
                    .unwrap_or_else(|| Self::fallback_profile(name))
            }
            (ToolPolicy::Restricted { grant, .. }, Some(name)) => {
                if name == "unavailable-profile" && grant.declared_ids.is_empty() && !grant.inject_default_tools {
                    Self::fallback_profile(name)
                } else {
                    Self::checked_profile(grant.inline_definition(name))
                }
            }
            _ => ToolPolicy::interrupted(),
        })
    }
    /// Whether the requesting client will draw a status row.
    /// Session `_meta` first, for the same reason as [`Self::resolve_client_io_caps`].
    /// `init` holds whichever client started the process, and a leader multiplexes many.
    pub(super) fn resolve_status_line_capability(
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) -> bool {
        Self::resolve_bool_capability(
            meta,
            init,
            fuigo_status_line::CLIENT_STATUS_LINE_META,
            fuigo_status_line::STATUS_LINE_CAPABILITY,
            false,
        )
    }
    fn resolve_bool_capability(
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
        session_key: &str,
        init_key: &str,
        default: bool,
    ) -> bool {
        meta.and_then(|m| m.get(session_key))
            .or_else(|| {
                init.client_capabilities.meta.as_ref().and_then(|m| m.get(init_key))
            })
            .and_then(|v| v.as_bool())
            .unwrap_or(default)
    }
    /// Whether the requesting client wants live `user_message_chunk` during a prompt.
    /// Session `_meta` first: a leader multiplexes many clients behind one `initialize`.
    pub(super) fn resolve_user_message_echo_capability(
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) -> bool {
        Self::resolve_bool_capability(
            meta,
            init,
            crate::session::CLIENT_USER_MESSAGE_ECHO_META,
            crate::session::USER_MESSAGE_ECHO_CAPABILITY,
            false,
        )
    }
    /// Whether the requesting client draws MCP image thumbnails. Session `_meta` first, as above. A request a
    /// leader forwarded (it carries the leader's connection id) is decided by its session `_meta` alone: the leader stamps
    /// `clientInlineImagePreviews` only when a client on the session draws them, and the process `initialize` belongs
    /// to whichever client started the leader.
    pub(super) fn resolve_inline_image_previews_capability(
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) -> bool {
        if let Some(meta) = meta
            && meta.contains_key(crate::leader::protocol::LEADER_CONNECTION_ID_KEY)
        {
            return meta
                .get(crate::session::notifications::CLIENT_INLINE_IMAGE_PREVIEWS_META)
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        }
        Self::resolve_bool_capability(
            meta,
            init,
            crate::session::notifications::CLIENT_INLINE_IMAGE_PREVIEWS_META,
            crate::session::notifications::INLINE_IMAGE_PREVIEWS_CAPABILITY,
            false,
        )
    }
    /// [`Self::resolve_inline_image_previews_capability`], plus the late notice for a request no leader forwarded.
    pub(super) fn inline_previews_for(
        &self,
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) -> bool {
        Self::resolve_inline_image_previews_capability(meta, init)
            || (!meta.is_some_and(|m| m.contains_key(crate::leader::protocol::LEADER_CONNECTION_ID_KEY))
                && self.late_inline_previews.load(std::sync::atomic::Ordering::Relaxed))
    }
    pub(super) fn set_screen_client(
        &self,
        caps: &crate::session::notifications::SessionClientCaps,
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) -> bool {
        let connection = super::session_setup::leader_connection_id(meta);
        let hosted = match self.screen_hosts.borrow().get(&connection) {
            Some(hosted) => *hosted,
            None if self.leader_mode || connection.is_some() => None,
            None => host_owns_screen(init.client_capabilities.meta.as_ref()),
        };
        let client = meta.and_then(|m| m.get("clientIdentifier")).and_then(|v| v.as_str());
        let mut screen = caps.screen.lock();
        screen.host_owns_screen = hosted;
        screen.leader = self.leader_mode;
        screen.detached = self.leader_mode
            && !matches!(client, Some("fuigo-pager" | "fuigo-tui" | "fuigo-shell"));
        hosted == Some(true)
    }

    /// Assign live prompt echo and MCP image previews for the reused resident actor. Can turn them off.
    pub(super) fn attach_user_message_echo(
        &self,
        session_id: &acp::SessionId,
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) {
        let Some(handle) = self.resident_handle(session_id) else {
            return;
        };
        if !self.is_foreign_driver_meta(meta) {
            let hosted = self.set_screen_client(&handle.client_caps, meta, init);
            handle.client_caps.pager_dream.store(
                crate::session::memory::pager_session(self.embedded_pager || self.leader_mode, meta) && !hosted,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        handle
            .set_user_message_echo_wanted(
                Self::resolve_user_message_echo_capability(meta, init),
            );
        handle.set_inline_image_previews_wanted(
            self.inline_previews_for(meta, init),
        );
    }
    /// Switch the row on for the resident actor an attach reuses and ask it to fill it.
    /// The store precedes the request because the emitter re-reads the capability when the wake lands.
    pub(super) fn attach_status_line(
        &self,
        session_id: &acp::SessionId,
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) {
        let Some(handle) = self.resident_handle(session_id) else {
            return;
        };
        let wanted = Self::resolve_status_line_capability(meta, init);
        handle.set_status_line_wanted(wanted);
        if wanted {
            handle.request_status_snapshot();
        }
    }
    /// Extract per-client terminal/fs capabilities from request `_meta` (injected by the leader).
    /// Falls back to the shared `init` OnceCell.
    pub(super) fn resolve_client_io_caps(
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) -> (bool, bool, bool) {
        let terminal = meta
            .and_then(|m| m.get("clientTerminal"))
            .and_then(|v| v.as_bool())
            .unwrap_or(init.client_capabilities.terminal);
        let fs_read = meta
            .and_then(|m| m.get("clientFsRead"))
            .and_then(|v| v.as_bool())
            .unwrap_or(init.client_capabilities.fs.read_text_file);
        let fs_write = meta
            .and_then(|m| m.get("clientFsWrite"))
            .and_then(|v| v.as_bool())
            .unwrap_or(init.client_capabilities.fs.write_text_file);
        (terminal, fs_read, fs_write)
    }
    /// Spawn and register a session actor, returning the model selected by a supplied client profile.
    ///
    /// Parameters are bundled in [`SessionSpawnOptions`] (named fields) rather than passed positionally.
    /// There are too many same-typed args (`bool`s, `Option<…>`s) for positional calls to be transposition-safe.
    pub(super) async fn spawn_and_register_session(
        &self,
        init: &acp::InitializeRequest,
        spec: SessionSpawnOptions<'_>,
    ) -> Result<Option<acp::ModelId>, acp::Error> {
        let SessionSpawnOptions {
            session_info,
            cwd,
            mcp_servers,
            initial_client_mcp_servers,
            mcp_meta_config_map,
            plugins: session_plugins,
            persistence,
            mut chat_history,
            rewind_points_file_path,
            initial_total_tokens,
            origin_client: _origin_client,
            client_code_nav_enabled,
            client_terminal,
            client_fs_read,
            client_fs_write,
            envrc,
            persisted_signals,
            persisted_plan_mode,
            persisted_goal_mode,
            persisted_workflow_runs,
            persisted_announcement_state,
            session_meta,
            model_agent_type,
            model_agent_type_inferred,
            session_model_id,
            initial_reasoning_effort,
            session_yolo_mode,
            session_auto_mode,
            prompt_display_cwd,
            is_headless,
            is_chat_kind,
            launch_policy,
            session_writer,
        } = spec;
        let _timer = crate::instrumentation_timer!("session.spawn_and_register");
        // 1.0.36 item a: the binding this actor runs under, checked against the id's binding when it registers.
        let launch_binding = launch_policy.as_ref().map(|policy| policy.binding());
        reject_direct_hub_cloud_meta(session_meta)?;
        let spawn_remote_settings = self.cfg.borrow().remote_settings.clone();
        folder_trust::resolve_and_record(
            cwd.as_path(),
            spawn_remote_settings.as_ref(),
            false,
        );
        let load_envrc = self.cfg.borrow().session.load_envrc.unwrap_or(true);
        let project_env_trusted = folder_trust::project_scope_allowed(cwd.as_path());
        let envrc = envrc.unwrap_or_else(|| {
            if load_envrc {
                fuigo_workspace::envrc::spawn_envrc_load(cwd.as_path().to_path_buf())
            } else {
                fuigo_workspace::envrc::envrc_load_disabled()
            }
        });
        let use_acp_fs = client_fs_read && client_fs_write;
        let fs_notify_config = init
            .client_capabilities
            .meta
            .as_ref()
            .and_then(|m| m.get("fuigo/fs_notify"))
            .and_then(|v| {
                use crate::session::{ClientFsConfig, ClientFsMode};
                use fuigo_fsnotify::FsConfig;
                if v.as_bool() == Some(true) {
                    return Some(ClientFsConfig::default());
                }
                let obj = v.as_object()?;
                if obj.get("enabled").and_then(|e| e.as_bool()) == Some(false) {
                    return None;
                }
                let mode = if obj.get("index").and_then(|i| i.as_bool()) == Some(true) {
                    ClientFsMode::Index
                } else {
                    ClientFsMode::Events
                };
                let mut fs = FsConfig::default();
                if let Some(ms) = obj.get("debounce_ms").and_then(|v| v.as_u64()) {
                    fs.debounce_ms = ms;
                }
                if let Some(patterns) = obj.get("ignore").and_then(|v| v.as_array()) {
                    fs.ignore_patterns = patterns
                        .iter()
                        .filter_map(|p| p.as_str().map(String::from))
                        .collect();
                }
                Some(ClientFsConfig { fs, mode })
            });
        let fs: Arc<dyn fuigo_workspace::file_system::AsyncFileSystem> = if use_acp_fs {
            let mut acp_fs = AcpSessionFs::new(
                cwd.to_path_buf(),
                session_info.id.clone(),
                self.gateway.clone(),
            );
            if let Some(ref display) = prompt_display_cwd {
                acp_fs = acp_fs.with_display_cwd(std::path::PathBuf::from(display));
            }
            Arc::new(acp_fs)
        } else {
            Arc::new(LocalFs::new(cwd.to_path_buf()))
        };
        let gateway_enabled = std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(true),
        );
        let terminal: std::sync::Arc<dyn crate::terminal::AsyncTerminalRunner> = if client_terminal {
            std::sync::Arc::new(AcpTerminalRunner {
                gateway: self.gateway.clone(),
                session_id: session_info.id.clone(),
            })
        } else {
            let notifier: std::sync::Arc<
                dyn crate::terminal::SessionNotificationSender,
            > = std::sync::Arc::new(
                crate::terminal::GatedNotifier::new(
                    std::sync::Arc::new(self.gateway.clone()),
                    gateway_enabled.clone(),
                ),
            );
            std::sync::Arc::new(TerminalRunner::new(notifier, session_info.id.clone()))
        };
        // S1 (1.0.47): a neutral capability, so any ACP host that answers `session/request_permission` gets S1's asks.
        let client_prompts = [init.meta.as_ref(), init.client_capabilities.meta.as_ref()]
            .into_iter()
            .flatten()
            .any(|m| m.get("fuigo/permissionPrompts").and_then(|v| v.as_bool()) == Some(true));
        // A TUI launched with a mode flag says so in the session meta; a headless one in its overrides.
        let explicit_permission_mode = session_meta
            .and_then(|m| m.get(super::session_setup::PERMISSION_MODE_FROM_CLI_META))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || self.cfg.borrow().permission_mode_explicit
            || self.cfg.borrow().cli_agent_overrides.permission_mode.is_some();
        let mut startup_hints = crate::session::StartupHints {
            headless_session: is_headless,
            idle_compaction: self.cfg.borrow().is_idle_compaction_enabled(),
            idle_compaction_sources: Some(
                self.cfg
                    .borrow()
                    .feature_sources(crate::agent::config::Feature::IdleCompaction),
            ),
            client_prompts,
            foreign_start: self.is_foreign_driver_meta(session_meta),
            explicit_permission_mode,
            ..startup_hints_from_meta(session_meta, init.meta.as_ref())
        };
        let hunk_plan = plan_hunk_tracking(
            init
                .client_capabilities
                .meta
                .as_ref()
                .and_then(|m| m.get("fuigo/hunkTracker"))
                .and_then(|v| v.get("mode"))
                .and_then(|v| v.as_str()),
        );
        let incremental_bash_output = init
            .client_capabilities
            .meta
            .as_ref()
            .and_then(|m| m.get("fuigo/incrementalBashOutput"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let no_color = init
            .client_capabilities
            .meta
            .as_ref()
            .and_then(|m| m.get("fuigo/bashOutputNoColor"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let hunk_tracking_enabled = hunk_plan.enabled();
        let (hunk_tracker_handle, hunk_event_rx) = match hunk_plan.actor_mode {
            Some(mode) => {
                let cancel = CancellationToken::new();
                let (hunk_event_tx, hunk_event_rx) = tokio::sync::mpsc::unbounded_channel();
                let handle = HunkTrackerActor::spawn(
                    session_info.id.0.to_string(),
                    cwd.as_path().to_path_buf(),
                    hunk_event_tx,
                    mode,
                    cancel.clone(),
                );
                (handle, Some((hunk_event_rx, cancel)))
            }
            None => (fuigo_hunk_tracker::HunkTrackerHandle::noop(), None),
        };
        let has_fuigo_auth = self.auth_manager.current().is_some_and(|a| a.is_fuigo_auth());
        let loc_tracking_enabled = hunk_tracking_enabled && has_fuigo_auth
            && (self
                .cfg
                .borrow()
                .remote_settings
                .as_ref()
                .and_then(|s| s.loc_tracking)
                .unwrap_or(false)
                || std::env::var("FUIGO_LOC_TRACKING")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false));
        let (feedback_resolved, feedback_flags) = {
            let cfg = self.cfg.borrow();
            let resolved = cfg.feature(crate::agent::config::Feature::Feedback);
            let flags = crate::session::feedback_manager::FeedbackFlags {
                enabled: resolved.value,
                user: cfg.feedback.user.clone(),
            };
            (resolved, flags)
        };
        tracing::info!(feedback = %feedback_resolved, "resolved feedback feature flag");
        let loc_aggregate_rx = match hunk_event_rx {
            Some((hunk_event_rx, loc_cancel)) if loc_tracking_enabled => {
                let (loc_agg_tx, loc_agg_rx) = tokio::sync::mpsc::unbounded_channel();
                let loc_path = crate::session::persistence::session_dir(&session_info)
                    .join("hunk_records.jsonl");
                let loc_writer = fuigo_hunk_tracker::JsonlHunkRecordWriter::new(loc_path);
                // P54: the records stay local with the real ids; their identity is decided when a
                // session archive is built for upload, on its actual destination
                // (`upload::feedback_archive::withhold_loc_identity`), so old and new records get
                // one transformation.
                let loc_ctx = fuigo_hunk_tracker::LocSinkContext {
                    session_id: session_info.id.0.to_string(),
                    agent_id: agent_id(),
                    user_id: self.auth_manager.current().map(|a| a.user_id.clone()),
                    aggregate_tx: Some(loc_agg_tx),
                };
                tokio::spawn(
                    fuigo_hunk_tracker::run_loc_sink(
                        hunk_event_rx,
                        loc_writer,
                        loc_ctx,
                        loc_cancel,
                    ),
                );
                Some(loc_agg_rx)
            }
            _ => None,
        };
        let mut session_env = fuigo_workspace::permission::claude_settings::load_claude_env_with_project(
            cwd.as_path(),
            project_env_trusted,
        );
        session_env.extend(envrc.join().await);
        if no_color {
            session_env.extend(crate::terminal::no_color_env());
        } else {
            session_env.extend(crate::terminal::color_env());
        }
        let mut tool_ctx = ToolContext::with_preloaded_env(
                cwd.clone(),
                Some(self.gateway.clone()),
                Some(session_info.id.clone()),
                fs,
                terminal,
                hunk_tracker_handle,
                session_env,
            )
            .with_hunk_tracking_enabled(hunk_tracking_enabled);
        // P189: a session cgroup only with FUIGO_SESSION_PARK_STOP=on and a usable probe.
        tool_ctx.process_scope = Some(ProcessScope::new_session());
        if !startup_hints.is_subagent {
            tool_ctx.share_pool = self.share_pool.get().cloned();
            tool_ctx.share_host_wide = self.leader_mode;
        }
        let workspace_ops = self
            .resolve_workspace_ops()
            .map_err(|_| {
                crate::acp_error::internal_error(
                        "Local workspace initialization failed; cannot create session. \
                 Check that a Tokio runtime is available.",
                    )
            })?;
        tool_ctx.subagent_event_tx = Some(self.subagent_event_tx.event_sender().0);
        tool_ctx.subagent_coordinator_sender = Some(self.subagent_event_tx.clone());
        tool_ctx.synthetic_trace_tx = self
            .subagent_presentation
            .borrow()
            .synthetic_trace_tx
            .clone();
        if let Some(ref shared) = tool_ctx.synthetic_trace_tx_shared {
            *shared.lock().unwrap_or_else(|e| e.into_inner()) = self
                .subagent_presentation
                .borrow()
                .synthetic_trace_tx
                .clone();
        }
        tool_ctx.is_turn_active = Some(
            self.subagent_presentation.borrow().turn_active_flag(),
        );
        tool_ctx.monitor_event_buffer = Some(self.monitor_event_buffer.clone());
        tool_ctx.subagent_depth = 0;
        tool_ctx.auto_wake_enabled = self
            .cfg
            .borrow()
            .is_feature_enabled(crate::agent::config::Feature::AutoWake);
        let support_permission = self.cfg.borrow().features.support_permission;
        let telemetry_enabled = self.product_analytics_enabled();
        let origin_client = self.origin_client_info_from_meta(init.meta.as_ref());
        let mut sampling_config = self
            .resolve_sampling_config_for_model(&session_model_id, origin_client.clone());
        // A request that slips out of a blocked session names its missing model, never the default in its place.
        if self.session_registry.unavailable_model(&session_info.id).is_some()
            && self.resolve_model_id(&session_model_id).is_err()
        {
            sampling_config.model = session_model_id.0.to_string();
        }
        if self.auth_method_id.load().is_none() {
            return Err(crate::acp_error::auth_required("no auth method id provided"));
        }
        let auth_method_id = std::sync::Arc::clone(&self.auth_method_id);
        tracing::info!(
            session_id = %session_info.id.0,
            ?startup_hints,
            "startup hints"
        );
        let system_prompt_label = {
            let cfg = self.cfg.borrow();
            let models = self.models_manager.models();
            let model = config::find_model_by_id(&models, &session_model_id.0);
            crate::util::config::resolve_system_prompt_label(
                &cfg,
                &session_model_id.0,
                model.map(|e| &e.info),
            )
        };
        let compaction_verbatim_input = self
            .cfg
            .borrow()
            .is_feature_enabled(crate::agent::config::Feature::CompactionVerbatimInput);
        let compaction_tool_choice = self.cfg.borrow().resolve_compaction_tool_choice();
        let auto_update = self.cfg.borrow().cli.auto_update;
        let client_type = *self.client_type.borrow();
        let buffering_settings = self.buffering_settings.borrow().clone();
        let (
            feedback_proxy_url,
            feedback_user_token,
            feedback_alpha_test_key,
            deployment_key,
        ) = if let Some((url, token, alpha, deploy)) = self.feedback_credentials() {
            (Some(url), token, alpha, deploy)
        } else {
            (None, None, None, None)
        };
        tracing::info!(
            session_id = %session_info.id.0,
            feedback_url = ?feedback_proxy_url,
            authenticated = feedback_user_token.is_some(),
            "Initializing feedback manager for session"
        );
        let skills = self.cfg.borrow().skills.clone();
        let compat = self.cfg.borrow().compat_resolved;
        let profile = session_meta.and_then(|m| m.get("agentProfile"));
        let explicit_profile = profile.is_some_and(|p| p.as_str().is_none_or(|name| !is_stock_session_profile(name)));
        let saved = self.saved_profile(&persistence, cwd.as_path(), explicit_profile);
        let profile = profile.filter(|_| saved.is_none());
        let acp_agent_profile = profile.map(|value| {
            parse_agent_profile_from_meta(session_meta).unwrap_or_else(|| {
                let name = value.as_str().or_else(|| value.get("name")?.as_str());
                Self::fallback_profile(name.unwrap_or("agentProfile"))
            })
        });
        let session_default_agent_profile = acp_agent_profile.as_ref().map(|d| d.name.clone());
        let mut agent_definition = saved.unwrap_or_else(|| {
            let cfg = self.cfg.borrow();
            let restricted = persistence.tool_policy.grant().is_some()
                || profile.is_some_and(|p| !p.is_string())
                || acp_agent_profile.as_ref().is_some_and(|d| d.source_path.is_some() || d.has_empty_curated_toolset())
                || cfg.agent_profile_path.is_some() || cfg.agent.definition.is_some();
            let harness = match persistence.tool_policy {
                ToolPolicy::Stock { .. } => persistence.saved_agent.as_deref(),
                _ => model_agent_type,
            };
            Self::resolve_agent_definition_for_model(
                cwd.as_path(),
                cfg.agent_profile_path.as_deref(),
                &cfg.agent,
                acp_agent_profile,
                harness.filter(|_| !restricted),
                model_agent_type_inferred,
            )
        });
        if let Some(grant) = persistence.tool_policy.grant() {
            grant.constrain(&mut agent_definition);
        } else {
            agent_definition.profile_grant = agent_definition.profile_grant().map(Arc::new);
        }
        crate::agent::mvp_agent::carry_stock_profile_subagent_choice(
            &mut agent_definition,
            session_meta.and_then(|m| m.get("agentProfile")?.as_str()).or(session_default_agent_profile.as_deref()),
        );
        {
            let cfg = self.cfg.borrow();
            let overrides = &cfg.cli_agent_overrides;
            overrides.apply_to_definition(&mut agent_definition);
            for note in cfg.apply_disabled_tools(&mut agent_definition) {
                fuigo_config::mcp_bearer_file::record_note(note);
            }
            if overrides.has_definition_overrides() {
                tracing::debug!(
                    agent = %agent_definition.name,
                    tools = ?overrides.tools,
                    disallowed = ?overrides.disallowed_tools,
                    permission_mode = ?overrides.permission_mode,
                    "cli agent overrides applied"
                );
            }
        }
        persistence.bind_tools(&mut agent_definition, &session_writer).await
            .map_err(|e| crate::session::persistence::io_error_to_acp(&e))?;
        let pinned_model: Option<(acp::ModelId, ModelEntry)> = match &agent_definition
            .model
        {
            fuigo_agent::config::ModelOverride::Override(id) => {
                let mid = acp::ModelId::new(Arc::from(id.as_str()));
                match self.resolve_model_id(&mid) {
                    // P169: a fleet `allowed_models` pin binds agent profiles too.
                    Ok(entry)
                        if !entry.info.user_selectable
                            && crate::agent::models::effective_allowlist(&self.cfg.borrow())
                                .is_fleet() =>
                    {
                        tracing::warn!(
                            agent = %agent_definition.name,
                            model = %id,
                            "agent profile model not allowed by the organization's allowed_models policy, keeping session default"
                        );
                        None
                    }
                    Ok(entry) => Some((mid, entry)),
                    Err(_) => {
                        tracing::warn!(
                            agent = %agent_definition.name,
                            model = %id,
                            "agent profile model not in catalog, keeping session default"
                        );
                        None
                    }
                }
            }
            fuigo_agent::config::ModelOverride::Inherit => None,
        };
        if let Some(template) = inherited_harness_template(
            &agent_definition.user_message_template,
            pinned_model.as_ref().map(|(_, e)| e.info().agent_type.as_str()),
            cwd.as_path(),
        ) {
            tracing::info!(
                agent = %agent_definition.name,
                "Inheriting harness wire-format from the profile model's agent_type"
            );
            agent_definition.user_message_template = template;
        }
        let pins = crate::session::cursor_compaction_pins(
            self.cfg.borrow().resolve_compaction_mode(),
            self.cfg.borrow().is_two_pass_compaction_enabled(),
            crate::session::is_cursor_user_template(
                &agent_definition.user_message_template,
            ),
        );
        let compaction_mode = pins.mode;
        let two_pass_enabled = pins.two_pass;
        let (session_model_id, mut sampling_config) = self
            .apply_agent_model_override(
                pinned_model.as_ref(),
                session_model_id,
                sampling_config,
                origin_client.clone(),
            );
        let auto_compact_threshold = {
            let cfg = self.cfg.borrow();
            let models = self.models_manager.models();
            let key = resolve_catalog_key(&models, &session_model_id).unwrap_or_else(|| session_model_id.clone());
            crate::util::config::resolve_auto_compact_threshold(
                &cfg,
                &key.0,
                models.get(key.0.as_ref()).map(|e| &e.info),
            )
        };
        self.models_manager
            .apply_supported_effort(
                &mut sampling_config,
                initial_reasoning_effort,
                &session_info.id,
                EffortTarget::NewSession,
            );
        let max_turns = {
            let cfg = self.cfg.borrow();
            cfg.cli_agent_overrides
                .max_turns
                .or(agent_definition.max_turns)
                .map(|v| v as usize)
        };
        {
            let cfg = self.cfg.borrow();
            let effective = cfg
                .toolset
                .resolve_file_toolset(cfg.remote_settings.as_ref());
            if effective != crate::tools::FileToolset::Standard {
                let file_tools = effective
                    .tool_configs(&cfg.toolset.hashline)
                    .map_err(|e| {
                        crate::acp_error::invalid_params(format!("invalid [toolset.hashline] config: {e}"))
                    })?;
                agent_definition.override_file_tools(file_tools);
            }
        }
        let lsp_tools_enabled = self
            .cfg
            .borrow()
            .is_feature_enabled(crate::agent::config::Feature::LspTools);
        if lsp_tools_enabled && tool_ctx.lsp.is_none() {
            // As the MCP merge: the session's own set
            let snapshot = match session_plugins.as_ref() {
                Some(plugins) => plugins.registry.clone(),
                None => self.plugin_registry_handle.snapshot(),
            };
            let active: Vec<_> = snapshot
                .iter()
                .flat_map(|reg| reg.active_plugins())
                .collect();
            let (plugin_lsp_paths, plugin_names): (Vec<(std::path::PathBuf, std::path::PathBuf)>, Vec<&str>) = active
                .iter()
                .filter_map(|p| {
                    p.lsp_config_path
                        .clone()
                        .map(|path| ((path, p.canonical_root.clone()), p.name.as_str()))
                })
                .unzip();
            let (
                plugin_inline_lsp,
                inline_names,
            ): (Vec<&serde_json::Value>, Vec<&str>) = active
                .iter()
                .filter_map(|p| {
                    p.inline_lsp_servers.as_ref().map(|v| (v, p.name.as_str()))
                })
                .unzip();
            let sourced = fuigo_tools::implementations::lsp::config::load_servers_with_plugins_sourced(
                tool_ctx.cwd.as_path(),
                &plugin_lsp_paths,
                &plugin_inline_lsp,
                &plugin_names,
                &inline_names,
            );
            let servers = folder_trust::filter_untrusted_project_lsp(
                tool_ctx.cwd.as_path(),
                sourced,
            );
            tool_ctx.lsp_server_names = servers.keys().cloned().collect();
            if servers.is_empty() {
                let user_path = fuigo_tools::util::fuigo_home::fuigo_home()
                    .join("lsp.json");
                let project_path = tool_ctx.cwd.as_path().join(".fuigo").join("lsp.json");
                tracing::debug!(
                    cwd = %tool_ctx.cwd,
                    user_lsp_path = %user_path.display(),
                    project_lsp_path = %project_path.display(),
                    "LSP tools enabled, but no language servers are configured"
                );
            } else {
                use fuigo_tools::implementations::lsp::{
                    LspBackend, LspBackendAdapter, LspManager,
                };
                let mgr = std::sync::Arc::new(
                    tokio::sync::Mutex::new(
                        LspManager::new(
                                servers,
                                tool_ctx.cwd.as_path().to_path_buf(),
                                true,
                                fuigo_tools::notification::ToolNotificationHandle::noop(),
                            )
                            .with_process_scope(tool_ctx.process_scope.clone())
                            .with_env_policy(crate::util::config::effective_shell_env_policy()),
                    ),
                );
                let adapter = std::sync::Arc::new(LspBackendAdapter::new(mgr));
                adapter.ensure_started_background();
                tool_ctx.lsp = Some(adapter as std::sync::Arc<dyn LspBackend>);
            }
        }
        let inference_idle_timeout_secs = {
            let models = self.models_manager.models();
            let cfg = self.cfg.borrow();
            resolve_inference_idle_timeout_secs(
                &models,
                &sampling_config.model,
                cfg.remote_settings.as_ref(),
            )
        };
        let subagent_rate_limit_max_attempts = {
            let models = self.models_manager.models();
            let per_model = crate::agent::config::find_model_by_id(
                    &models,
                    &sampling_config.model,
                )
                .and_then(|entry| entry.info.subagent_rate_limit_max_attempts);
            self.resolved_subagent_rate_limit_max_attempts(per_model)
        };
        let model_max_retries = self
            .models_manager
            .models()
            .values()
            .find(|entry| entry.info.has_model_id(&sampling_config.model))
            .and_then(|entry| entry.info.max_retries);
        let origin_client = self.origin_client_info_from_meta(init.meta.as_ref());
        let web_search_sampling_config = self.prepare_web_search_sampling_config();
        let image_gen_config = self.prepare_image_gen_config();
        let video_gen_config = self.prepare_video_gen_config();
        let app_builder_deployer_config = self.prepare_app_builder_deployer_config();
        let web_fetch_config = self.prepare_web_fetch_config();
        let write_file_enabled = self
            .cfg
            .borrow()
            .is_feature_enabled(crate::agent::config::Feature::WriteFile);
        let active_agent_messages_enabled = self
            .cfg
            .borrow()
            .is_feature_enabled(crate::agent::config::Feature::ActiveAgentMessages);
        // Latched here, when the session starts: a later config change applies to the next session.
        let subagent_model_inheritance = self
            .cfg
            .borrow()
            .is_feature_enabled(crate::agent::config::Feature::SubagentModelInheritance);
        let goal_enabled = self.cfg.borrow().resolve_goal().value;
        let background_workflows_enabled = self.cfg.borrow().resolve_workflows().value;
        let subagents_enabled = self.cfg.borrow().subagents_enabled;
        let subagents_max_depth = self.cfg.borrow().subagents_max_depth;
        let workflow_max_concurrent_agents = self
            .cfg
            .borrow()
            .workflow_max_concurrent_agents;
        let media_gen_batch_limits = self.cfg.borrow().media_gen_batch_limits;
        let ask_user_question_enabled = crate::upload::turn::resolve_ask_user_question_enabled(
            crate::upload::turn::parse_ask_user_question_from_meta(session_meta),
            startup_hints.non_interactive,
            || {
                self.cfg
                    .borrow()
                    .is_feature_enabled(crate::agent::config::Feature::AskUserQuestion)
            },
        );
        let client_hooks = crate::extensions::hooks::parse_client_hooks(session_meta);
        let disable_web_search = self.cfg.borrow().disable_web_search;
        let todo_gate = self.cfg.borrow().todo_gate;
        let remote_settings_for_spawn = self.cfg.borrow().remote_settings.clone();
        let laziness_debug_log_for_spawn = self.cfg.borrow().laziness_debug_log.clone();
        let respect_gitignore = self.cfg.borrow().respect_gitignore;
        let path_not_found_hints = self.cfg.borrow().path_not_found_hints;
        let subagent_toggle = self.cfg.borrow().subagent_toggle.clone();
        let handle_display_cwd = prompt_display_cwd.clone();
        let auth_manager = Some(self.auth_manager.clone());
        let bash_params_json = {
            let cfg = self.cfg.borrow();
            cfg.toolset
                .bash
                .to_bash_params_json_with_remote(cfg.remote_settings.as_ref())
        };
        let ask_user_question_params_json = {
            let cfg = self.cfg.borrow();
            let params = crate::util::config::resolve_ask_user_question_params_from_disk(
                cfg.remote_settings.as_ref(),
            );
            match serde_json::to_value(params) {
                Ok(serde_json::Value::Object(map)) => Some(map),
                _ => None,
            }
        };
        let tool_params_json = crate::session::agent_rebuild::ResolvedToolParamsJson {
            bash: Some(bash_params_json),
            ask_user_question: ask_user_question_params_json,
        };
        let backend_tools_enabled = self
            .cfg
            .borrow()
            .is_feature_enabled(crate::agent::config::Feature::BackendTools);
        let managed_mcp_proxy_url = self.cfg.borrow().endpoints.proxy_url();
        let init_meta = self
            .initialize_request
            .get()
            .and_then(|init| init.meta.as_ref());
        if let Some(override_prompt) = system_prompt_override_from_meta(
            session_meta,
            init_meta,
        ) && !chat_history.is_empty() && !startup_hints.preserve_inherited_system
        {
            let changed = replace_or_insert_system_head(
                &mut chat_history,
                override_prompt,
            );
            if changed {
                tracing::info!(
                    session_id = %session_info.id.0,
                    prompt_len = override_prompt.len(),
                    "cold-load: applied systemPromptOverride to loaded head"
                );
            } else {
                tracing::debug!(
                    session_id = %session_info.id.0,
                    "cold-load: systemPromptOverride already matches head, no-op"
                );
            }
        }
        let (mut handle, permission_events_rx, agent_system_prompt, session_thread) = {
            let _timer = crate::instrumentation_timer!("session.spawn_actor_call");
            let session_key = self.auth_manager.current_or_expired().map(|a| a.key);
            let credentials = fuigo_chat_state::Credentials {
                api_key: sampling_config.api_key.clone(),
                auth_type: crate::agent::config::resolve_chat_state_auth_type(
                    sampling_config.model.as_str(),
                    session_key.as_deref(),
                    self.auth_type(),
                ),
                alpha_test_key: self.alpha_test_key(),
                client_version: sampling_config.client_version.clone(),
            };
            let attribution_callback: Option<
                fuigo_sampler::SharedAttributionCallback,
            > = Some(
                crate::auth::attribution::ShellAttribution::new(
                    self.auth_manager.clone(),
                    Some(session_info.id.0.to_string()),
                ),
            );
            // One folder-trust verdict decides both this session's plugin set and its hook sources, through the predicate every hook-load site shares
            let hooks_trusted = crate::session::SessionActor::session_hook_trust(
                &session_info.cwd_path(),
                remote_settings_for_spawn.as_ref(),
            );
            let session_plugin_registry = match session_plugins {
                // The set the MCP merge used, unless the verdict changed since
                Some(built) if built.trusted == hooks_trusted => built.registry,
                _ => build_session_plugins(
                    &self.plugin_registry_handle,
                    &session_info.cwd_path(),
                    &parse_session_plugin_dirs(session_meta),
                    hooks_trusted,
                ),
            };
            startup_hints.plugins_trusted = Some(hooks_trusted);
            // An agent with inline hooks replaces the spawn-time load, so the override carries the same sources (disk and config hooks,
            // then plugin hooks) plus the agent's own, all under the one verdict
            let agent_hook_registry_override = {
                let cwd: &std::path::Path = &session_info.cwd_path();
                let agent_specs = crate::session::SessionActor::agent_inline_hook_specs(
                    &agent_definition,
                    cwd,
                    hooks_trusted,
                    false,
                );
                (agent_definition.hooks.is_some() && !agent_specs.is_empty()).then(|| {
                    let (mut merged, disk_errors) = {
                        let _timer = crate::instrumentation_timer!("session.spawn_hook_discovery");
                        crate::session::SessionActor::build_session_hook_registry(
                            cwd,
                            &compat,
                            session_plugin_registry.as_deref(),
                            crate::util::hooks::HookTrust::new(hooks_trusted, is_headless),
                        )
                    };
                    for e in &disk_errors {
                        tracing::warn!(error = ?e, "hook loading error");
                    }
                    merged.append_specs(agent_specs);
                    (std::sync::Arc::new(merged), disk_errors)
                })
            };
            let reasoning_effort_to_persist = chat_history
                .is_empty()
                .then_some(sampling_config.reasoning_effort);
            // A bare model id saves the key of the row the session runs on, so a resume picks the same row.
            let saved_model_id = session_start_key(
                &self.models_manager.models(),
                &session_model_id,
                self.models_manager.effort_variant(&session_model_id.0).is_some(),
            );
            let _ = persistence
                .tx
                .send(crate::session::persistence::PersistenceMsg::CurrentModel {
                    respond_to: None,
                    // Never the one that stands in: the file has the model asked for.
                    model_id: (!self.stands_in(&session_info.id)).then_some(saved_model_id),
                    agent_name: Some(agent_definition.name.clone()),
                    reasoning_effort: reasoning_effort_to_persist,
                    context_window: None,
                });
            let acp_mcp_servers = crate::session::acp_mcp::parse_acp_mcp_servers(
                session_meta,
            );
            let git_head_changed = init
                .client_capabilities
                .meta
                .as_ref()
                .and_then(|m| m.get("fuigo/gitHeadChanged"))
                .and_then(|v| v.as_bool());
            let client_caps = crate::session::notifications::SessionClientCaps::new(
                Self::resolve_status_line_capability(session_meta, init),
                Self::resolve_user_message_echo_capability(session_meta, init),
            )
            .with_inline_image_previews(self.inline_previews_for(session_meta, init))
            .with_folder_trust_grants(self.folder_trust_grant_tx.clone());
            let host_owns_screen = self.set_screen_client(&client_caps, session_meta, init);
            client_caps.pager_dream.store(
                crate::session::memory::pager_session(self.embedded_pager || self.leader_mode, session_meta) && !is_headless
                    && !host_owns_screen && !startup_hints.foreign_start,
                std::sync::atomic::Ordering::Relaxed,
            );
            let session_cwd: &std::path::Path = &session_info.cwd_path();
            let fs_watch_caps = crate::session::fs_watch::FsWatchCapabilities::resolve(crate::session::fs_watch::CapabilityInputs {
                client_notify: fs_notify_config.is_some(),
                hunk_tracking: hunk_plan.enabled(),
                code_nav: client_code_nav_enabled,
                git_head_changed,
            });
            tool_ctx.live_orphan_heal_lock = self
                .session_registry
                .live_orphan_heal_lock(&session_info.id);
            let _spawn_on_thread_timer = crate::instrumentation_timer!("session.spawn_on_thread");
            spawn_session_on_thread(
                    session_info.clone(),
                    self.gateway.clone(),
                    sampling_config,
                    credentials,
                    auth_method_id,
                    auth_manager,
                    attribution_callback,
                    tool_ctx,
                    mcp_servers,
                    initial_client_mcp_servers,
                    mcp_meta_config_map,
                    None,
                    acp_mcp_servers,
                    support_permission,
                    telemetry_enabled,
                    auto_update,
                    persistence,
                    chat_history.clone(),
                    rewind_points_file_path,
                    fs_notify_config,
                    initial_total_tokens,
                    startup_hints,
                    client_type,
                    auto_compact_threshold,
                    system_prompt_label,
                    compaction_mode,
                    compaction_verbatim_input,
                    compaction_tool_choice,
                    two_pass_enabled,
                    buffering_settings,
                    origin_client.clone(),
                    self.codebase_indexes.clone(),
                    client_code_nav_enabled,
                    fs_watch_caps,
                    client_caps,
                    feedback_proxy_url,
                    feedback_user_token,
                    feedback_alpha_test_key,
                    deployment_key,
                    client_terminal,
                    client_fs_read && client_fs_write,
                    gateway_enabled,
                    agent_definition,
                    session_default_agent_profile,
                    skills,
                    None,
                    compat,
                    incremental_bash_output,
                    persisted_signals,
                    persisted_plan_mode,
                    persisted_goal_mode,
                    persisted_workflow_runs,
                    persisted_announcement_state,
                    self.memory_config.clone(),
                    loc_tracking_enabled,
                    feedback_flags,
                    self.managed_mcp_cache.clone(),
                    managed_mcp_proxy_url,
                    session_model_id,
                    session_yolo_mode,
                    session_auto_mode,
                    origin_client.as_ref().map(|o| o.product.clone()),
                    inference_idle_timeout_secs,
                    model_max_retries,
                    subagent_rate_limit_max_attempts,
                    web_search_sampling_config,
                    web_fetch_config,
                    image_gen_config,
                    video_gen_config,
                    app_builder_deployer_config,
                    write_file_enabled,
                    active_agent_messages_enabled,
                    subagent_model_inheritance,
                    goal_enabled,
                    background_workflows_enabled,
                    subagents_enabled,
                    subagents_max_depth,
                    workflow_max_concurrent_agents,
                    media_gen_batch_limits,
                    ask_user_question_enabled,
                    client_hooks,
                    prompt_display_cwd,
                    subagent_toggle,
                    Vec::new(),
                    fuigo_agent::prompt::context::PromptAudience::Primary,
                    None,
                    None,
                    disable_web_search,
                    backend_tools_enabled,
                    respect_gitignore,
                    path_not_found_hints,
                    tool_params_json,
                    session_plugin_registry,
                    Some(self.plugin_registry_handle.clone()),
                    self.models_manager.clone(),
                    None,
                    None,
                    Some(
                        Arc::new(
                            crate::auth::manager::SharedAuthKeyProvider(
                                self.auth_manager.clone(),
                            ),
                        ),
                    ),
                    self.resolve_image_description_model(),
                    agent_hook_registry_override,
                    workspace_ops.clone(),
                    {
                        let cfg = self.cfg.borrow();
                        cfg.cli_agent_overrides.effective_permission_rules()
                    },
                    launch_policy,
                    todo_gate,
                    remote_settings_for_spawn,
                    laziness_debug_log_for_spawn,
                    None,
                    None,
                    max_turns,
                    None,
                    is_chat_kind,
                    None,
                    None,
                    session_writer,
                )
                .await?
        };
        self.session_registry.set_thread(&session_info.id, session_thread);
        tracing::debug!(session_id = %session_info.id.0, "spawn_session_on_thread complete");
        self.set_session_live_state(&session_info.id, SessionLiveState::IdleResident);
        self.ensure_session_supervisor();
        self.ensure_folder_trust_grant_listener();
        self.ensure_helper_rebuild_watcher();
        self.heap_profile_set_session_id(&session_info.id.0);
        self.push_roster_delta_upserted(&session_info.id);
        if chat_history.is_empty() {
            let _timer = crate::instrumentation_timer!("session.system_prompt_inject");
            let system_prompt = build_spawn_system_prompt(
                session_meta,
                init_meta,
                &agent_system_prompt,
            );
            tracing::debug!(
                session_id = %session_info.id.0,
                "built system prompt"
            );
            let _ = handle
                .cmd_tx
                .send(SessionCommand::Initialize {
                    system_prompt,
                });
            tracing::debug!(session_id = %session_info.id.0, "enqueued SessionCommand::Initialize");
        }
        // The actor remembers the override so a later model switch keeps it (`enqueue_...` is idempotent on the head).
        enqueue_replace_system_prompt_override(&handle.cmd_tx, session_meta, init_meta);
        let _ = handle.cmd_tx.send(SessionCommand::AdvertiseCommands);
        if let Some(mut loc_rx) = loc_aggregate_rx {
            let signals = handle.signals_handle.clone();
            tokio::spawn(async move {
                while let Some(agg) = loc_rx.recv().await {
                    match agg {
                        fuigo_hunk_tracker::LocAggregate::LinesChanged {
                            author_type,
                            lines_added,
                            lines_removed,
                            file_path,
                        } => {
                            let is_agent = author_type
                                == fuigo_hunk_tracker::AuthorType::Agent;
                            signals
                                .record_loc_change(
                                    is_agent,
                                    lines_added,
                                    lines_removed,
                                    file_path,
                                );
                        }
                        fuigo_hunk_tracker::LocAggregate::LinesReverted {
                            lines_added_reverted,
                            lines_removed_reverted,
                        } => {
                            signals
                                .record_loc_revert(
                                    lines_added_reverted,
                                    lines_removed_reverted,
                                );
                        }
                    }
                }
            });
        }
        // 1.0.36 item a: one registration step per session id. The id's launch policy binding must match this actor's
        // (a governed id is never taken over by an overlapping ungoverned or differently governed request), and the step
        // is held until the actor is resident, so no binding changes between the check and the install.
        let registration = match fuigo_workspace::permission::launch_policy::begin_registration(
            session_info.id.0.as_ref(),
            launch_binding.as_ref(),
        ) {
            Ok(registration) => registration,
            Err(error) => {
                let _ = handle.cmd_tx.send(SessionCommand::Shutdown(
                    crate::session::ShutdownKind::Graceful,
                ));
                if let Some(scope) = &handle.tool_context.process_scope {
                    scope.kill_all();
                }
                return Err(error.into_acp_error());
            }
        };
        self.session_registry
            .set_permission_receiver(&session_info.id, permission_events_rx);
        if handle_display_cwd.is_some() {
            handle.display_cwd = handle_display_cwd;
        }
        // Claude Code's `source` values: `startup` for a new session, `resume` for one loaded with its history.
        let source = if chat_history.is_empty() {
            "startup"
        } else {
            "resume"
        };
        let _ = handle
            .cmd_tx
            .send(SessionCommand::DispatchSessionStartHook {
                source: source.to_string(),
            });
        self.notify_session_cwd_for_watch(&session_info.cwd_path());
        self.activity.register_session(&session_info.id.0, &handle);
        if let Some(old) = self.insert_resident(&session_info.id, handle)
            && let Some(scope) = &old.tool_context.process_scope
        {
            scope.kill_all();
            scope.release_session_cgroup();
        }
        drop(registration);
        if is_headless {
            self.session_registry.mark_headless(&session_info.id);
        }
        self.spawn_managed_gateway_tool_catalog_fetch();
        let cwd_for_maintenance = session_info.cwd.clone();
        tokio::spawn(async move {
            crate::session::prompt_history::truncate_if_needed_async(cwd_for_maintenance)
                .await;
        });
        Ok(pinned_model.filter(|_| profile.is_some()).map(|(id, _)| id))
    }
    /// Collects all pending permission events from a session's receiver.
    /// Returns only the events from the current turn (since last collection).
    pub(super) fn collect_permission_events(
        &self,
        session_id: &acp::SessionId,
    ) -> Vec<PermissionEvent> {
        self.session_registry.drain_permission_events(session_id)
    }
}

fn summary_fallback_config(primary: &SamplingConfig, _slug: String) -> SamplingConfig {
    // An unavailable auxiliary model must not be sent to the selected endpoint.
    // Preserve its model and authentication together for both API and subscription.
    primary.clone()
}

#[cfg(test)]
mod subscription_summary_tests {
    use super::*;
    #[test]
    fn subscription_summary_fallback_keeps_the_selected_model() {
        let primary=SamplingConfig { model:"gpt-6-astra".into(),base_url:"https://chatgpt.com/backend-api/codex".into(),subscription:Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),..Default::default() };
        let fallback=summary_fallback_config(&primary,"flux-fast".into());
        assert_eq!(fallback.model,primary.model);assert_eq!(fallback.subscription,primary.subscription);
        let api=SamplingConfig { model:"regular-model".into(),..Default::default() };
        assert_eq!(summary_fallback_config(&api,"flux-fast".into()).model,"regular-model");
    }
}

struct SessionConfigInputs {
 model_id: acp::ModelId,
 effort_options: Vec<ReasoningEffortOption>,
 current_effort: Option<fuigo_sampling_types::ReasoningEffort>,
}

/// Sends each note the model catalog raises to one session, as a config notice that session shows once.
async fn forward_auth_notice(
    mut rx: tokio::sync::watch::Receiver<Option<String>>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
) {
    let mut last_sent: Option<String> = None;
    loop {
        let pending = rx.borrow_and_update().clone();
        match pending {
            Some(notice) => {
                last_sent = Some(notice.clone());
                if cmd_tx
                    .send(crate::session::SessionCommand::NotifyConfigNoticeIfNew { notice })
                    .is_err()
                {
                    return;
                }
            }
            // The rejection ended (a 200): let the session show the note again if a later episode starts.
            None => {
                if let Some(notice) = last_sent.take()
                    && cmd_tx.send(crate::session::SessionCommand::ForgetConfigNotice { notice }).is_err()
                {
                    return;
                }
            }
        }
        tokio::select! {
            changed = rx.changed() => if changed.is_err() { return },
            _ = cmd_tx.closed() => return,
        }
    }
}

#[cfg(test)]
mod auth_notice_forward_tests {
    use super::*;

    #[tokio::test]
    async fn a_pending_note_and_a_later_note_both_reach_the_session() {
        let (tx, rx) = tokio::sync::watch::channel(Some("pending".to_owned()));
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(forward_auth_notice(rx, cmd_tx));
        let got = |c: Option<crate::session::SessionCommand>| match c {
            Some(crate::session::SessionCommand::NotifyConfigNoticeIfNew { notice }) => notice,
            _ => panic!("expected a config notice"),
        };
        assert_eq!(got(cmd_rx.recv().await), "pending");
        tx.send_replace(Some("later".to_owned()));
        assert_eq!(got(cmd_rx.recv().await), "later");
        tx.send_replace(None);
        match cmd_rx.recv().await {
            Some(crate::session::SessionCommand::ForgetConfigNotice { notice }) => assert_eq!(notice, "later"),
            _ => panic!("expected the notice to be forgotten when the rejection ends"),
        }
        tx.send_replace(Some("later".to_owned()));
        assert_eq!(got(cmd_rx.recv().await), "later", "a later episode shows the note again");
        drop(cmd_rx);
        task.await.unwrap();
    }
}

pub(super) fn host_owns_screen(capabilities_meta: Option<&acp::Meta>) -> Option<bool> {
    capabilities_meta?.get("fuigo/hostOwnsScreen")?.as_bool()
}

#[cfg(test)]
mod host_owns_screen_tests {
    #[test]
    fn only_a_boolean_declares_screen_ownership() {
        let read = |v: serde_json::Value| super::host_owns_screen(v.as_object());
        assert_eq!(read(serde_json::json!({"fuigo/hostOwnsScreen": true})), Some(true));
        assert_eq!(read(serde_json::json!({"fuigo/hostOwnsScreen": false})), Some(false));
        for other in [
            serde_json::json!({}),
            serde_json::json!({"fuigo/hostOwnsScreen": "true"}),
            serde_json::json!({"fuigo/hostOwnsScreen": 1}),
            serde_json::json!({"fuigo/permissionPrompts": true}),
        ] {
            assert_eq!(read(other), None);
        }
        assert_eq!(super::host_owns_screen(None), None);
    }
}
