//! MCP snapshot handling for `SessionActor`: refreshing the server snapshot and scheduling the reminder.
//! Also holds the wait for MCP handshakes before the templated user prefix is built, and tool re-registration on a rebuilt bridge.

use super::*;

pub(super) const MCP_INIT_CANCELLED_CONFIG_CHANGED: &str = "config_changed";

impl McpReminderMode {
    pub(super) fn from_env() -> Self {
        match std::env::var("MCP_REMINDER_MODE")
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "full" => Self::Full,
            _ => Self::Delta,
        }
    }
}

pub(super) fn gateway_tool_is_disabled(
    tool: &crate::session::managed_mcp::GatewayTool,
    disabled_gateway_tools: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) -> bool {
    let qualified_name = tool.qualified_name();
    disabled_gateway_tools
        .get(crate::util::config::MANAGED_GATEWAY_DISABLED_CONNECTORS_KEY)
        .is_some_and(|set| set.contains(&tool.connector_id))
        || disabled_gateway_tools
            .get(&tool.connector_id)
            .is_some_and(|set| set.contains(&qualified_name))
}

pub(super) async fn refresh_mcp_snapshot_and_schedule_reminder_with(
    tool_bridge: Arc<crate::tools::bridge::ToolBridge>,
    mcp_state: Arc<TokioMutex<McpState>>,
    managed_mcp_handle: crate::session::managed_mcp::ManagedMcpStateHandle,
    tool_metadata_snapshot: Arc<std::sync::Mutex<crate::session::tool_index::ToolMetadataSnapshot>>,
    mcp_reminder_dirty: Arc<std::sync::atomic::AtomicBool>,
    mcp_initialized: bool,
    disabled_gateway_tools: &std::collections::HashMap<String, std::collections::HashSet<String>>,
    // External harness only: the per-workspace `mcps/` descriptor root
    // `Some` makes this refresh also update the on-disk descriptor mirror so servers that connect late become discoverable
    // `None` for other agent types (no-op)
    mcps_root: Option<std::path::PathBuf>,
) {
    use crate::session::tool_index::{
        ServerMetadata, ToolMetadata, extract_parameter_names, split_qualified_name,
    };

    let all_defs = tool_bridge.tool_definitions().await;
    let mut seen_tools = std::collections::HashSet::new();
    let mut mcp_tools: Vec<ToolMetadata> = all_defs
        .iter()
        .filter(|d| d.function.name.contains("__"))
        .filter(|d| seen_tools.insert(d.function.name.clone()))
        .map(|d| {
            let (server, tool) = split_qualified_name(&d.function.name);
            ToolMetadata {
                qualified_name: d.function.name.clone(),
                server_name: server.to_string(),
                tool_name: tool.to_string(),
                description: d.function.description.clone().unwrap_or_default(),
                parameters: extract_parameter_names(&d.function.parameters),
                input_schema: d.function.parameters.clone(),
            }
        })
        .collect();

    let (gateway_catalog, mut gateway_connectors) = {
        let state = managed_mcp_handle.lock().await;
        let catalog = if state.gateway_tools_active {
            match &state.gateway_tool_cache {
                crate::session::managed_mcp::GatewayToolCatalogCache::Ready(catalog) => {
                    Some(catalog.clone())
                }
                _ => None,
            }
        } else {
            None
        };
        let connectors: Vec<String> = state.gateway_tool_connectors_seen.iter().cloned().collect();
        (catalog, connectors)
    };

    if let Some(catalog) = gateway_catalog.as_ref() {
        gateway_connectors.extend(catalog.tools.iter().map(|tool| tool.connector_id.clone()));
    }
    gateway_connectors.sort_unstable();
    gateway_connectors.dedup();
    let mut gateway_resource_entries = Vec::new();
    if let Some(catalog) = gateway_catalog.as_ref() {
        for tool in &catalog.tools {
            let qualified_name = tool.qualified_name();
            if gateway_tool_is_disabled(tool, disabled_gateway_tools) {
                continue;
            }
            if !seen_tools.insert(qualified_name.clone()) {
                continue;
            }
            gateway_resource_entries.push((
                qualified_name.clone(),
                fuigo_tools::types::resources::ManagedGatewayToolSource {
                    connector_id: tool.connector_id.clone(),
                    connector_name: tool.connector_name.clone(),
                    tool_id: tool.tool_id.clone(),
                    tool_name: tool.tool_name.clone(),
                    call_id: tool.call_id.clone(),
                },
            ));
            // Gateway ids are the contract for the model and search
            // Display labels stay out of ToolMetadata so search_tool and permissions use stable ids
            // connector_id and tool_id go here; connector_name and tool_name appear only in the UI
            mcp_tools.push(ToolMetadata {
                qualified_name,
                server_name: tool.connector_id.clone(),
                tool_name: tool.tool_id.clone(),
                description: tool.description.clone(),
                parameters: extract_parameter_names(&tool.json_schema),
                input_schema: tool.json_schema.clone(),
            });
        }
    }

    let servers_with_tools: std::collections::HashSet<&str> =
        mcp_tools.iter().map(|t| t.server_name.as_str()).collect();

    let server_metadata: Vec<ServerMetadata> = {
        let mcp_state = mcp_state.lock().await;
        let mut metadata = Vec::new();
        // Pooled servers ship instructions too (R-442 (1)); reading them sends nothing.
        for (name, client) in mcp_state.session_clients() {
            if servers_with_tools.contains(name.as_str()) {
                metadata.push(ServerMetadata {
                    description: client.server_instructions().await,
                    name,
                });
            }
        }
        metadata
    };

    // Scope the synchronous snapshot guard so it drops before the `materialize_descriptors` awaits below
    // A std `Mutex` guard must not cross an await point
    {
        let mut snapshot = tool_metadata_snapshot.lock().unwrap();
        snapshot.tools = mcp_tools;
        snapshot.servers = server_metadata;
        snapshot.mcp_initialized = mcp_initialized;
    }

    tool_bridge
        .update_resource(fuigo_tools::types::resources::ManagedGatewayToolCatalog(
            gateway_resource_entries.into_iter().collect(),
        ))
        .await;

    mcp_reminder_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
    tracing::debug!("MCP snapshot updated, reminder marked dirty");

    // External harness: refresh the on-disk descriptor mirror for the current clients
    // This keeps a server discoverable even when it connected after the first-turn prefix was built
    // Snapshot under the lock, then materialize outside
    if let Some(mcps_root) = mcps_root {
        // REVIEW-2 item 5: every server the session reaches, pooled ones included; a pooled one is listed only within a
        // gated, counted call of this session's.
        let (clients, pooled): (Vec<_>, Vec<_>) = {
            let state = mcp_state.lock().await;
            state
                .session_clients()
                .into_iter()
                .partition(|(name, _)| state.get_client(name).is_some())
        };
        let protected_connectors = clients
            .iter()
            .chain(&pooled)
            .map(|(name, _)| name.clone())
            .collect();
        let mut gateway_descriptors = Vec::new();
        if let Some(catalog) = gateway_catalog.as_ref() {
            for tool in &catalog.tools {
                if gateway_tool_is_disabled(tool, disabled_gateway_tools) {
                    continue;
                }
                gateway_descriptors.push(crate::session::mcp_descriptors::GatewayToolDescriptor {
                    connector_id: tool.connector_id.clone(),
                    tool_id: tool.tool_id.clone(),
                    description: tool.description.clone(),
                    json_schema: tool.json_schema.clone(),
                });
            }
        }
        crate::session::mcp_descriptors::materialize_descriptors_for_clients(&mcps_root, clients)
            .await;
        for (name, _) in pooled {
            let Some(Ok((client, call, deadline))) =
                fuigo_mcp::servers::start_gated_pooled_call(&mcp_state, &name, None).await
            else {
                continue;
            };
            let dir = crate::session::mcp_descriptors::server_descriptor_dir(&mcps_root, &name);
            let written = call
                .request(deadline, async {
                    client
                        .materialize_descriptors(&dir)
                        .await
                        .map_err(|e| e.to_string())
                })
                .await;
            if let Err(error) = written {
                tracing::warn!(server = %name, %error, "failed to materialize MCP descriptors");
            }
        }
        crate::session::mcp_descriptors::materialize_descriptors_for_gateway_tools(
            &mcps_root,
            gateway_descriptors,
            gateway_connectors,
            protected_connectors,
        )
        .await;
    }
}

#[cfg(test)]
pub(crate) async fn refresh_mcp_snapshot_for_test(
    tool_bridge: Arc<crate::tools::bridge::ToolBridge>,
    mcp_state: Arc<TokioMutex<McpState>>,
    managed_mcp_handle: crate::session::managed_mcp::ManagedMcpStateHandle,
    tool_metadata_snapshot: Arc<std::sync::Mutex<crate::session::tool_index::ToolMetadataSnapshot>>,
) {
    refresh_mcp_snapshot_for_test_with_disabled(
        tool_bridge,
        mcp_state,
        managed_mcp_handle,
        tool_metadata_snapshot,
        &Default::default(),
    )
    .await;
}

#[cfg(test)]
pub(crate) async fn refresh_mcp_snapshot_for_test_with_disabled(
    tool_bridge: Arc<crate::tools::bridge::ToolBridge>,
    mcp_state: Arc<TokioMutex<McpState>>,
    managed_mcp_handle: crate::session::managed_mcp::ManagedMcpStateHandle,
    tool_metadata_snapshot: Arc<std::sync::Mutex<crate::session::tool_index::ToolMetadataSnapshot>>,
    disabled_gateway_tools: &std::collections::HashMap<String, std::collections::HashSet<String>>,
) {
    refresh_mcp_snapshot_and_schedule_reminder_with(
        tool_bridge,
        mcp_state,
        managed_mcp_handle,
        tool_metadata_snapshot,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        false,
        disabled_gateway_tools,
        None,
    )
    .await;
}

impl SessionActor {
    /// Block the templated user prefix until MCP handshakes have finished populating [`McpState::clients`], or until a timeout elapses.
    ///
    /// [`gather_mcp_servers`](Self::gather_mcp_servers) only sees entries in `clients`.
    /// [`McpState::finish_init`](crate::session::mcp_servers::McpState::finish_init) runs immediately after spawning MCP processes.
    /// Tool registration and `clients` insertion happen in a follow-on background task.
    /// [`McpState::initializing_servers`] stays non-empty until that task completes.
    pub(super) async fn wait_for_mcp_templated_prefix_ready(
        &self,
        template: &fuigo_agent::prompt::user_message::UserMessageTemplate,
    ) {
        use fuigo_agent::prompt::user_message::UserMessageTemplate;
        if matches!(template, UserMessageTemplate::Default) {
            return;
        }

        // Register the notification future *before* checking state
        // Otherwise a signal that fires between releasing the lock and entering the wait is missed
        let notified = self.mcp_handshakes_done.notified();
        tokio::pin!(notified);

        let (configs_empty, already_ready, initializing_count, client_count, finished_init) = {
            let s = self.mcp_state.lock().await;
            (
                s.configs.is_empty(),
                s.is_initialized(),
                s.handshaking_servers_count(),
                s.owned_clients.len() + s.shared_clients.len(),
                s.has_finished_init(),
            )
        };
        if configs_empty {
            tracing::debug!(
                session_id = %self.session_info.id.0,
                "wait_for_mcp_templated_prefix_ready: no MCP configs, skipping"
            );
            return;
        }
        if already_ready {
            tracing::debug!(
                session_id = %self.session_info.id.0,
                client_count,
                "wait_for_mcp_templated_prefix_ready: already ready, skipping"
            );
            return;
        }

        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
        let start = std::time::Instant::now();
        tracing::info!(
            session_id = %self.session_info.id.0,
            initializing_count,
            client_count,
            finished_init,
            timeout_ms = TIMEOUT.as_millis() as u64,
            "wait_for_mcp_templated_prefix_ready: waiting for MCP handshakes"
        );

        // Wait for `mcp_handshakes_done` (signalled after `mark_all_servers_ready()` in the background handshake task) or the timeout
        let outcome = tokio::select! {
            () = &mut notified => "notified",
            () = tokio::time::sleep(TIMEOUT) => "timed_out",
        };

        // Only acquire the post-wait snapshot when INFO tracing is active; in production the extra lock and string cloning is unnecessary
        if tracing::enabled!(tracing::Level::INFO) {
            let s = self.mcp_state.lock().await;
            tracing::info!(
                session_id = %self.session_info.id.0,
                outcome,
                elapsed_ms = start.elapsed().as_millis() as u64,
                final_initializing = s.handshaking_servers_count(),
                final_clients = s.owned_clients.len() + s.shared_clients.len(),
                final_finished_init = s.has_finished_init(),
                final_initializing_names = ?s.handshaking_servers_iter().cloned().collect::<Vec<_>>(),
                final_client_names = ?s.all_clients().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
                "wait_for_mcp_templated_prefix_ready: done"
            );
        }
    }

    #[tracing::instrument(skip_all)]
    pub(super) async fn wait_for_mcp_handshakes_bounded(&self, timeout: std::time::Duration) {
        let notified = self.mcp_handshakes_done.notified();
        tokio::pin!(notified);

        // L-265 (F2 A1): servers whose tools came from the tool cache do not hold the wait.
        let (configs_empty, already_ready) = {
            let s = self.mcp_state.lock().await;
            (
                s.configs.is_empty(),
                // R-144 (1): only while init runs; outside it an empty handshaking set makes the check vacuous.
                s.is_initialized()
                    || (s.is_initializing() && !s.cached.is_empty() && s.all_handshaking_cached()),
            )
        };
        if configs_empty || already_ready {
            return;
        }

        let start = std::time::Instant::now();
        tracing::info!(
            session_id = %self.session_info.id.0,
            timeout_ms = timeout.as_millis() as u64,
            "wait_for_mcp_handshakes_bounded: waiting"
        );

        let outcome = tokio::select! {
            () = &mut notified => "notified",
            () = tokio::time::sleep(timeout) => "timed_out",
        };

        tracing::info!(
            session_id = %self.session_info.id.0,
            outcome,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "wait_for_mcp_handshakes_bounded: done"
        );
    }

    /// Re-register MCP tools from the existing clients onto a freshly built `ToolBridge` after a zero-turn harness rebuild.
    /// Per-server `list_tools` failures are logged and skipped.
    /// Afterwards the tool metadata snapshot is refreshed so `search_tool` stays accurate.
    pub(super) async fn re_register_mcp_tools_on_rebuilt_bridge(&self) {
        // F2-SHARE (R-442 (1)): pooled servers list again through their leases, onto the new bridge.
        // Boxed: a model switch awaits this inline on the session thread (8 MB stack).
        Box::pin(self.relist_leases()).await;
        // Snapshot server names and client Arcs to avoid holding the lock across async list_tools calls
        let clients: Vec<(
            String,
            std::sync::Arc<crate::session::mcp_servers::McpClient>,
        )> = {
            let st = self.mcp_state.lock().await;
            st.all_clients()
                .map(|(name, client)| (name.clone(), std::sync::Arc::clone(client)))
                .collect()
        };

        if clients.is_empty() {
            self.refresh_mcp_snapshot_and_schedule_reminder().await;
            return;
        }

        tracing::info!(
            session_id = %self.session_info.id.0,
            server_count = clients.len(),
            "re_register_mcp_tools_on_rebuilt_bridge: re-registering MCP tools from existing clients"
        );

        let mcp_state_arc = std::sync::Arc::clone(&self.mcp_state);
        let mut all_ui_tools: std::collections::HashMap<
            String,
            Vec<crate::extensions::mcp::McpToolEntry>,
        > = std::collections::HashMap::new();

        for (server_name, client) in &clients {
            // R-149 (2): a server still `cached` gets its cached list now instead of parking on its handshake, and a
            // re-list is queued for its settle (which re-registers here when the live list differs).
            let cached_tools = {
                let st = self.mcp_state.lock().await;
                st.cached
                    .contains(server_name.as_str())
                    .then(|| st.listed_tools.get(server_name).cloned())
                    .flatten()
            };
            if let Some(tools) = cached_tools {
                let registrations = client
                    .registrations_from_tools(tools, std::sync::Arc::clone(&mcp_state_arc))
                    .await;
                let mut st = self.mcp_state.lock().await;
                if st.cached.contains(server_name.as_str()) {
                    st.relist_after_settle.insert(server_name.clone());
                    for reg in registrations {
                        self.register_mcp_tool(server_name, reg, &mut st, &mut all_ui_tools)
                            .await;
                    }
                    continue;
                }
                // Settled meanwhile: the live list below no longer parks.
            }
            let (tools, registrations) = match client
                .get_tools_and_registrations(std::sync::Arc::clone(&mcp_state_arc))
                .await
            {
                Ok(regs) => regs,
                Err(e) => {
                    tracing::warn!(
                        session_id = %self.session_info.id.0,
                        server = %server_name,
                        error = %e,
                        "re_register_mcp_tools_on_rebuilt_bridge: failed to list tools, skipping server"
                    );
                    continue;
                }
            };

            let tool_count = registrations.len();
            let mcp_state = self.mcp_state.lock().await;
            let ui_tools = self
                .register_live_tools(server_name, client, tools, registrations, mcp_state)
                .await;
            all_ui_tools.extend(ui_tools);

            tracing::info!(
                session_id = %self.session_info.id.0,
                server = %server_name,
                tool_count,
                "re_register_mcp_tools_on_rebuilt_bridge: re-registered tools"
            );
        }

        // Refresh the snapshot so search_tool returns accurate results against the newly-registered tools
        self.refresh_mcp_snapshot_and_schedule_reminder().await;
        self.emit_mcp_tools_changed_notifications(all_ui_tools);
    }
}

#[cfg(test)]
mod cache_wait_tests {
    use super::super::support::create_test_actor;
    use agent_client_protocol as acp;
    use std::time::{Duration, Instant};

    async fn mark_handshaking(
        state: &tokio::sync::Mutex<crate::session::mcp_servers::McpState>,
        cached: bool,
    ) {
        let mut st = state.lock().await;
        st.configs = vec![acp::McpServer::Stdio(acp::McpServerStdio::new(
            "slow",
            std::path::PathBuf::from("/bin/true"),
        ))];
        assert!(st.try_start_init());
        st.mark_servers_initializing(vec!["slow".to_string()]);
        st.finish_init();
        if cached {
            st.cached.insert("slow".to_string());
        }
    }

    /// L-265: in Blocking mode a cached slow server does not hold the handshake wait.
    #[tokio::test]
    async fn a_cached_slow_server_does_not_hold_the_blocking_wait() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                mark_handshaking(&actor.mcp_state, true).await;
                let start = Instant::now();
                actor
                    .wait_for_mcp_handshakes_bounded(Duration::from_secs(5))
                    .await;
                assert!(
                    start.elapsed() < Duration::from_secs(1),
                    "the wait held for a cached server: {:?}",
                    start.elapsed()
                );
            })
            .await;
    }

    /// An uncached handshaking server still holds the wait (today's behaviour).
    #[tokio::test]
    async fn an_uncached_slow_server_still_holds_the_blocking_wait() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
                mark_handshaking(&actor.mcp_state, false).await;
                let start = Instant::now();
                actor
                    .wait_for_mcp_handshakes_bounded(Duration::from_millis(400))
                    .await;
                assert!(start.elapsed() >= Duration::from_millis(400));
            })
            .await;
    }
}
