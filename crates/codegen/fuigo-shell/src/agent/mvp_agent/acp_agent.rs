#![cfg_attr(rustfmt, rustfmt::skip)]
#![allow(unused_imports)]
use super::*;
use crate::agent::credential_scrub::{SWITCH_REQUEST, SwitchControl, stop_model_switch};
use fuigo_telemetry::instrument_task;
use fuigo_telemetry::region;
use fuigo_telemetry::region::Parent;
use crate::auth::SilentRefresh;
use crate::upload::trace::PromptMetadataParams;
use crate::leader::protocol::InternalMethod;
/// Which `x_search` sub-tools enforce the date cutoff, sent in `initialize`. `x_user_search` and
/// `x_thread_fetch` are `false`: they don't honor it yet.
#[derive(serde::Serialize)]
struct ToolOverridesCapability {
    x_keyword_search: bool,
    x_semantic_search: bool,
    x_user_search: bool,
    x_thread_fetch: bool,
}
const TOOL_OVERRIDES_CAPABILITY: ToolOverridesCapability = ToolOverridesCapability {
    x_keyword_search: true,
    x_semantic_search: true,
    x_user_search: false,
    x_thread_fetch: false,
};
fn tool_overrides_capability() -> serde_json::Value {
    serde_json::to_value(TOOL_OVERRIDES_CAPABILITY)
        .expect("ToolOverridesCapability is always serializable")
}
/// What a prompt may carry: pictures (the turn adds each one to the request) and embedded resources.
pub(crate) fn prompt_capabilities() -> acp::PromptCapabilities {
    acp::PromptCapabilities::new()
        .image(true)
        .embedded_context(true)
}
/// `agentCapabilities._meta` of the `initialize` answer.
pub(crate) fn agent_capabilities_meta() -> serde_json::Map<String, serde_json::Value> {
    let serde_json::Value::Object(mut obj) = serde_json::json!({
        "fuigo/fs_notify": true,
        // Advertised so SDKs can warn when a registration depends on hook behavior this agent doesn't honor
        "fuigo/hooks": {
            "blockingEvents": crate::extensions::hooks::ADVERTISED_BLOCKING_EVENTS,
            "decisions": crate::extensions::hooks::ADVERTISED_DECISIONS,
            "stopSignals": crate::extensions::hooks::ADVERTISED_STOP_SIGNALS,
        },
        "fuigo/capabilities": fuigo_capabilities(),
    }) else {
        unreachable!("a json! object literal is always an Object")
    };
    // 1.0.48 prompt scope (design 1022-grokwarm A5): only once every agent-to-client route carries the origin-bound pair.
    // A client that sees no key must not reuse this process across prompts.
    if crate::session::prompt_scope::capability_advertised() {
        obj.insert(
            crate::session::prompt_scope::CAPABILITY_KEY.to_owned(),
            serde_json::json!(1),
        );
    }
    obj
}
/// `agentCapabilities._meta["fuigo/capabilities"]`. One entry per capability so later packets (Q5b) add a line.
/// `retryDiscard` (P188) announces the `retry_state` discard signal (`discardEmitted`, `streamStartMs`).
/// `authenticateApiKey` (P08) tells a client, before it authenticates, that `authenticate` accepts a key in
/// `_meta["fuigo/apiKey"]` even when `authMethods` is empty (Contract E.3 keeps the empty list for a credential-less start).
pub(crate) fn fuigo_capabilities() -> serde_json::Value {
    let mut caps = serde_json::json!({
        "toolOverrides": tool_overrides_capability(),
        "authenticateApiKey": auth_method::runtime_api_key_capability(),
        "sessionPark": session_park_capability(),
        // P188: `retry_state` `retrying` carries `discardEmitted` (and `streamStartMs`) when a resend voids output
        // the client already received. A client resets on `discardEmitted` only when this key is present.
        "retryDiscard": { "version": 1 },
    });
    if let Some(launch) = crate::auth::launch_credential() {
        if launch.api_key.is_some() {
            caps["authenticateApiKey"]["persistOptIn"] = false.into();
        } else if let Some(object) = caps.as_object_mut() {
            object.remove("authenticateApiKey");
        }
    }
    // P190: `interject` and `queue` (each `{version, ..}`); P189 adds `sessionPark` in `init_flags`
    caps.as_object_mut()
        .expect("capabilities is an object")
        .extend(crate::agent::init_flags::capability_entries());
    // Packet 13: advertised only with `features.peer_messaging` on; with it off the object is byte-identical to before.
    if crate::session::peer_message::peer_messaging_enabled() {
        caps.as_object_mut()
            .expect("capabilities is an object")
            .insert("peerMessaging".to_owned(), crate::extensions::peer::capability());
    }
    // 1.0.36 item a: advertised only while a process launch policy is in force; unset, the object is unchanged.
    if let Some(policy) = fuigo_workspace::permission::launch_policy::process() {
        caps.as_object_mut()
            .expect("capabilities is an object")
            .insert(
                "permissionPolicy".to_owned(),
                serde_json::json!({ "version": 1, "sha256": policy.sha256 }),
            );
    }
    caps
}
/// P189: `_fuigo/session/park` / `_fuigo/session/unpark` (wire spec in `docs/strike/receipts/R189-p189.md`).
/// Shape shared by every entry of `fuigo/capabilities`: an object with a `version` the client compares, plus the
/// facts it needs before it calls (P190's interject/queue entries follow the same shape).
pub(crate) fn session_park_capability() -> serde_json::Value {
    use crate::extensions::session_park as park;
    serde_json::json!({
        "version": 1,
        "methods": ["_fuigo/session/park", "_fuigo/session/unpark"],
        "modes": crate::session::quiesce::advertised_modes(),
        "defaultMode": "hold",
        "defaultTimeoutMs": park::DEFAULT_PARK_TIMEOUT_MS,
        "maxTimeoutMs": park::MAX_PARK_TIMEOUT_MS,
        "errorCode": park::PARK_ERROR_CODE,
        "promptWhileParked": "implicitUnpark",
        "loadWhileParked": "staysParked",
        "loadReplyMcpReady": true,
        "releasedMetaKey": crate::agent::park_hold::RELEASED_META_KEY,
        "unparkedUpdate": crate::agent::park_hold::UNPARKED_UPDATE,
    })
}
/// The `authenticate` reply for a login that failed or that the user cancelled.
/// Every embedding client calls `authenticate` on connect, and this is the failure path users hit most:
/// bad credentials, a provider error, or a cancelled browser flow. It used to set `message` in place and
/// send no `data` at all, so a client that renders only object-shaped `data` showed the user nothing.
pub(super) fn auth_flow_error(err: &anyhow::Error) -> acp::Error {
    crate::acp_error::auth_required(err.to_string())
}
/// The `fuigo.api_key` failure when no key is available. Same `-32000 "Authentication required"` and typed `data` as
/// [`auth_flow_error`] (Contract E.3 pins the top-level message), plus `data.metaKey`: the `_meta` key a client sends
/// its key in. Never carries a key.
fn api_key_required_error() -> acp::Error {
    acp::Error::auth_required().data(crate::acp_error::error_data_with_fields(
        crate::acp_error::AcpErrorKind::Sampling(fuigo_sampler::SamplingErrorKind::Auth),
        auth_method::API_KEY_REQUIRED_MESSAGE,
        serde_json::json!({ "metaKey": auth_method::RUNTIME_API_KEY_META }),
    ))
}
/// Every extension method (or method family, for a `starts_with` arm, spelled as its prefix) that
/// [`acp::Agent::ext_method`] dispatches: the entry-point matrix of design F5 §9.3 is built from this list plus the
/// hand list of ACP core methods. `ext_method_literals_equal_ext_methods` keeps it equal to the method names written in
/// `ext_method`, so a new arm fails the build's tests until it is listed here and classified in the matrix.
pub(crate) const EXT_METHODS: &[&str] = &[
    "fuigo/auth/",
    "fuigo/auto-topup-rule",
    "fuigo/billing",
    "fuigo/btw",
    "fuigo/btw/cancel",
    "fuigo/btw/history",
    "fuigo/bundle/",
    "fuigo/cloud/env/create",
    "fuigo/cloud/env/delete",
    "fuigo/cloud/env/list",
    "fuigo/cloud/env/update",
    "fuigo/cloud/terminate",
    "fuigo/code/",
    "fuigo/commands/list",
    "fuigo/compact_conversation",
    "fuigo/consent/record",
    "fuigo/debug/",
    "fuigo/feedback",
    "fuigo/feedback/dismiss",
    "fuigo/feedback/upload-trace",
    "fuigo/getApiKey",
    "fuigo/git/",
    "fuigo/git/worktree/",
    "fuigo/hooks/",
    "fuigo/hunk-tracker/",
    "fuigo/interject",
    "fuigo/marketplace/",
    "fuigo/memory/flush",
    "fuigo/memory/rewrite",
    "fuigo/memory/save_note",
    "fuigo/models/list",
    "fuigo/peer/",
    "fuigo/plugins/",
    "fuigo/plugins/reload",
    "fuigo/pr/",
    "fuigo/privacy/setCodingDataRetention",
    "fuigo/prompt_history",
    "fuigo/recap",
    "fuigo/review",
    "fuigo/rewind",
    "fuigo/rollout/survey",
    "fuigo/scheduler/",
    "fuigo/search/",
    "fuigo/session/close",
    "fuigo/session/delete",
    "fuigo/session/fork",
    "fuigo/session/import",
    "fuigo/session/info",
    "fuigo/session/list",
    "fuigo/session/load_history",
    "fuigo/session/park",
    "fuigo/session/recently_blocked",
    "fuigo/session/rehydrate",
    "fuigo/session/rename",
    "fuigo/session/repair",
    "fuigo/session/resolve_local_for_worktree_resume",
    "fuigo/session/search",
    "fuigo/session/state",
    "fuigo/session/unpark",
    "fuigo/session/update_mcp_servers",
    "fuigo/session/updates",
    "fuigo/session/usage",
    "fuigo/session_summaries/",
    "fuigo/sessions/list",
    "fuigo/setApiKey",
    "fuigo/share_session",
    "fuigo/skills/",
    "fuigo/skills/refresh-baseline",
    "fuigo/subagent/",
    "fuigo/suggest",
    "fuigo/suggestPrompt",
    "fuigo/task/",
    "fuigo/terminal/",
    "fuigo/workflows/list",
    "fuigo/workspaces/list",
    crate::leader::protocol::SESSION_OWNER_CHECK_METHOD,
    "fuigo/yolo_mode_changed",
];

impl MvpAgent {
    fn launch_auth_method(
        &self,
        launch: &crate::auth::LaunchCredential,
    ) -> acp::Result<acp::AuthMethod> {
        use crate::auth::PreferredAuthMethod::{ApiKey, Oidc};
        let cfg = self.cfg.borrow();
        let config = &cfg.fuigo_com_config;
        if launch.api_key.is_some() {
            if config.api_key_auth_disabled() {
                return Err(crate::acp_error::internal_error("API-key auth is disabled by your administrator."));
            }
            if config.preferred_method == Some(Oidc) {
                return Err(crate::acp_error::internal_error("preferred_method=oidc; API-key auth is not allowed."));
            }
            Ok(auth_method::fuigo_api_key_auth_method())
        } else {
            if config.preferred_method == Some(ApiKey) {
                return Err(crate::acp_error::internal_error(auth_method::PREFERRED_API_KEY_UNAVAILABLE));
            }
            self.auth_manager.check_launch_token()
                .map_err(|e| crate::acp_error::internal_error(e.to_string()))?;
            Ok(auth_method::cached_token_auth_method())
        }
    }
    fn watch_native_store_notice(&self, session_id: acp::SessionId, connection: Option<u64>) {
        if self.leader_mode && connection != Some(crate::leader::server::RELAY_CONNECTION_ID) {
            return;
        }
        self.spawn_bound(move |agent_ref| Box::pin(async move {
            let timed_out = fuigo_extra_ca::native_store_timed_out().await;
            let agent = agent_ref.get();
            if timed_out && agent.is_resident(&session_id) {
                crate::extensions::notification::notify_native_store_timeout(
                    &agent.gateway,
                    session_id,
                    &crate::extensions::notification::NATIVE_STORE_NOTICE_SENT,
                );
            }
        }));
    }
}

#[async_trait::async_trait(?Send)]
impl acp::Agent for MvpAgent {
    /// The response meta carries `model_state` so the client can display the available models and the default model.
    ///
    /// SINGLE-CALL INVARIANT: this method is the sole writer of `self.auth_method_id` during initialization.
    /// It is called exactly once per agent process by the ACP server before any session-creating requests.
    /// At that point `auth_method_id` is still `None` (initialized at `MvpAgent::new`).
    /// The auth-method block below relies on that invariant when it unconditionally writes the default id from `auth_method::build_auth_methods`.
    /// If you ever need to call `initialize()` more than once, restore an `is_none()` guard around the `auth_method_id` write at the call site.
    /// Without the guard a re-init silently downgrades an api-key user to a session-token user.
    async fn initialize(
        &self,
        arguments: acp::InitializeRequest,
    ) -> Result<acp::InitializeResponse, acp::Error> {
        let launch_method = crate::auth::launch_credential()
            .map(|launch| self.launch_auth_method(launch))
            .transpose()?;
        tracing::debug!(target: "sampling_log", "Received initialize request");
        fuigo_telemetry::unified_log::info("agent initialized", None, None);
        fuigo_telemetry::startup::mark_agent_serving();
        self.start_subagent_coordinator();
        if self.cfg.borrow().remote_settings.is_none() {
            self.spawn_settings_reapply();
        }
        let remote_settled = self.remote_settings_settled();
        let auto_gc_policy = self.cfg.borrow().resolve_worktree_auto_gc();
        if !remote_settled {
            tracing::debug!(
                "auto worktree gc and session search deferred until remote_settings arrive"
            );
        }
        let fuigo_home = fuigo_fast_worktree::resolve_fuigo_home();
        tokio::task::spawn_blocking(move || {
            crate::session::worktree_pool::cleanup_stale_pool_worktrees(None);
            if !remote_settled {
                return;
            }
            Self::reclaim_worktrees(fuigo_home, auto_gc_policy);
        });
        // P172 (D1): the session-folder TTL sweep runs from the first `session/new` or attach instead
        // (`spawn_session_sweep`), where the live session folder is known and has been marked live first.
        if remote_settled {
            self.start_search_index_once();
        }
        const PERMISSION_CLEANUP_TTL_DAYS: u64 = 30;
        static CLEANUP_PERMISSIONS_ONCE: std::sync::Once = std::sync::Once::new();
        CLEANUP_PERMISSIONS_ONCE
            .call_once(|| {
                tokio::task::spawn(
                    fuigo_workspace::permission::cleanup_stale_permission_state(
                        std::time::Duration::from_secs(
                            PERMISSION_CLEANUP_TTL_DAYS * 24 * 60 * 60,
                        ),
                    ),
                );
            });
        fuigo_workspace::trust::migrate_legacy_hook_trust();
        if let Some(auth) = self.auth_manager.current() {
            let user_id = auth.user_id.trim();
            let needs_user_info = user_id.is_empty()
                || user_id.eq_ignore_ascii_case("unknown");
            fuigo_telemetry::unified_log::info(
                "auth init user_info check",
                None,
                Some(
                    serde_json::json!({
                    "user_id": user_id,
                    "needs_user_info": needs_user_info,
                    "key_prefix": fuigo_auth::bearer_fingerprint(&auth.key),
                    "rt_prefix": auth.refresh_token.as_deref().map(fuigo_auth::bearer_fingerprint),
                }),
                ),
            );
            if needs_user_info
                && let Err(e) = self.auth_manager.update_unless_superseded(auth).await
            {
                tracing::warn!(
                    "Failed to refresh user info from proxy during new_session: {}",
                    e
                );
            }
        }
        if !self.tier_allowed.get() {
            self.spawn_tier_recheck();
        }
        self.maybe_sync_bundle_in_background(false);
        let mut client_type = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("clientType"))
            .and_then(|v| serde_json::from_value::<ClientType>(v.clone()).ok())
            .unwrap_or_default();
        let client_identifier = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("clientIdentifier"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if let Some(ref id) = client_identifier {
            tracing::info!("Client identifier set to: {}", id);
        }
        if client_type == ClientType::Generic {
            client_type = ClientType::from_client_identifier(
                client_identifier.as_deref(),
            );
        }
        *self.client_type.borrow_mut() = client_type;
        tracing::info!("Client type set to: {:?}", client_type);
        let code_nav_enabled = Self::parse_code_nav_capability(&arguments);
        self.code_nav_enabled.set(code_nav_enabled);
        tracing::info!(
            code_nav_enabled,
            client_type = ?client_type,
            event = "code_nav_capability_parsed",
            "code-nav capability initialized from initialize request; \
             index will start lazily on first fuigo/code/* request if eligible"
        );
        let interactive_trust_client = Self::parse_interactive_trust_capability(
            &arguments,
        );
        self.interactive_trust_client.set(interactive_trust_client);
        self.folder_trust_reopen_notice
            .set(Self::parse_folder_trust_reopen_notice_capability(&arguments));
        self.folder_trust_reload
            .set(Self::parse_folder_trust_reload_capability(&arguments));
        let client_supports_mcp_apps = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("mcpApps"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if client_supports_mcp_apps {
            tracing::info!("Client supports MCP Apps");
        }
        let buffering_settings = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("bufferingSettings"))
            .map(|value| serde_json::from_value::<
                update_chunk_merge::BufferingSettings,
            >(value.clone()))
            .transpose()
            .map_err(|err| {
                tracing::warn!(
                    error = ?err,
                    "Failed to parse buffering settings from init meta"
                );
                err
            })
            .unwrap_or(None);
        tracing::info!(?buffering_settings, "Buffering settings from init");
        *self.buffering_settings.borrow_mut() = buffering_settings;
        // Each of these calls sends the whole conversation, so a client that does not ask for the result does not pay for it.
        let displays_post_turn = [
            arguments.meta.as_ref(),
            arguments.client_capabilities.meta.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|m| {
            m.get(crate::session::POST_TURN_DISPLAY_CAPABILITY)
                .and_then(|v| v.as_bool())
                == Some(true)
        });
        let connection = super::session_setup::leader_connection_id(arguments.meta.as_ref());
        let on_demand = arguments.meta.as_ref()
            .and_then(|m| m.get(crate::session::user_echo::SUMMARY_VIEWS))
            .and_then(|v| v.as_bool()) == Some(true);
        self.display_clients.borrow_mut().initialized(connection, displays_post_turn, on_demand);
        let hosted = super::agent_ops::host_owns_screen(arguments.client_capabilities.meta.as_ref());
        self.screen_hosts.borrow_mut().insert(connection, hosted);
        if hosted != Some(true) && self.cfg.borrow().toolset.screen {
            crate::session::acp_session::screen::check_driver_updates(
                client_type,
                crate::http::origin_client_info_from_meta(arguments.meta.as_ref()).as_ref(),
                |release| {
                    // Only a successful driver launch can confirm the staged version.
                    let _ = release.fetch();
                },
            );
        }
        let supports_terminal_auth = arguments.client_capabilities.auth.terminal;
        if self.initialize_request.set(arguments).is_err() {
            tracing::info!("Initialize called on reconnect (already initialized)");
        }
        let pre = self
            .auth_manager
            .current()
            .map(|a| (
                fuigo_auth::bearer_fingerprint(&a.key),
                a
                    .refresh_token
                    .as_deref()
                    .map(fuigo_auth::bearer_fingerprint),
            ));
        self.auth_manager.force_reload_from_disk();
        let post = self
            .auth_manager
            .current()
            .map(|a| (
                fuigo_auth::bearer_fingerprint(&a.key),
                a
                    .refresh_token
                    .as_deref()
                    .map(fuigo_auth::bearer_fingerprint),
            ));
        fuigo_telemetry::unified_log::info(
            "auth init disk refresh",
            None,
            Some(
                serde_json::json!({
                "pre_key": pre.as_ref().map(|p| &p.0),
                "pre_rt": pre.as_ref().and_then(|p| p.1.as_deref()),
                "post_key": post.as_ref().map(|p| &p.0),
                "post_rt": post.as_ref().and_then(|p| p.1.as_deref()),
                "changed": pre.as_ref().map(|p| &p.0) != post.as_ref().map(|p| &p.0),
            }),
            ),
        );
        fuigo_telemetry::unified_log::info(
            "auth: initialize() refreshed auth state from disk",
            None,
            Some(
                serde_json::json!({
                "has_current": self.auth_manager.current().is_some(),
                "is_expired": self.auth_manager.is_expired(),
                "auth_mode": self.auth_manager.current().map(|a| format!("{:?}", a.auth_mode)),
            }),
            ),
        );
        if auth_method::load_saved_api_key(
            &crate::util::fuigo_home::fuigo_home(),
            self.cfg.borrow().fuigo_com_config.api_key_auth_disabled(),
        ) {
            tracing::info!("auth: loaded API key from auth.json (fuigo::api_key scope)");
            // The key was saved after the catalogue's fetch credential was chosen (at bootstrap): fetch the live
            // catalogue with it now, in the background, so a saved key lists the same models as `FUIGO_API_KEY`.
            let models_manager = self.models_manager.clone();
            tokio::task::spawn_local(async move { models_manager.refresh_if_fetch_credential_changed().await });
            fuigo_telemetry::unified_log::info(
                "auth: loaded API key from auth.json (fuigo::api_key scope)",
                None,
                None,
            );
        }
        let disable_api_key_auth = self
            .cfg
            .borrow()
            .fuigo_com_config
            .api_key_auth_disabled();
        {
            let cfg = self.cfg.borrow();
            let gc = &cfg.fuigo_com_config;
            if disable_api_key_auth || gc.force_login_team_uuid.is_some() {
                fuigo_telemetry::unified_log::info(
                    "auth: enterprise login policy active",
                    None,
                    Some(
                        serde_json::json!({
                        "force_login_team_uuid": gc.force_login_team_uuid.as_ref().map(|t| format!("{t:?}")),
                        "disable_api_key_auth_knob": gc.disable_api_key_auth,
                        "api_key_auth_disabled": disable_api_key_auth,
                    }),
                    ),
                );
            }
        }
        let preferred_method_early = self.cfg.borrow().fuigo_com_config.preferred_method;
        let fuigo_api_base_url = self.cfg.borrow().endpoints.fuigo_api_base_url.clone();
        let has_byok = self
            .models_manager
            .models()
            .values()
            .any(crate::agent::config::ModelEntry::has_own_credentials);
        let first_party_env_ok = if launch_method.is_none() && crate::auth::should_probe_first_party_env_key(
            disable_api_key_auth,
            has_byok,
            auth_method::has_fuigo_api_key_env(),
            preferred_method_early.is_some(),
        ) {
            crate::auth::first_party_env_key_allows_advertise(
                    &fuigo_api_base_url,
                    crate::auth::DEFAULT_PROBE_TIMEOUT,
                )
                .await
        } else {
            true
        };
        self.auth_manager.set_first_party_env_api_key_ok(first_party_env_ok);
        let has_external_api_key = auth_method::should_advertise_fuigo_api_key_with_env_ok(
            disable_api_key_auth,
            self.models_manager.models().values(),
            first_party_env_ok,
        );
        let init_has_current = self.auth_manager.current().is_some();
        let init_is_expired = self.auth_manager.is_expired();
        fuigo_telemetry::unified_log::info(
            "auth init token state",
            None,
            Some(
                serde_json::json!({
                "has_current": init_has_current,
                "is_expired": init_is_expired,
            }),
            ),
        );
        let mut has_cached_token = init_has_current;
        if !init_has_current && init_is_expired {
            has_cached_token = match self.auth_manager.silent_refresh().await {
                SilentRefresh::Renewed(_) => true,
                SilentRefresh::Failed(remedy) => remedy.keeps_session(),
            };
        }
        let (
            login_label,
            has_auth_provider,
            has_enterprise_oidc,
            enterprise_oidc_issuer,
        ) = {
            let cfg = self.cfg.borrow();
            let issuer = cfg.fuigo_com_config.oidc.as_ref().map(|o| o.issuer.clone());
            (
                cfg.fuigo_com_config.auth_provider_label.clone(),
                cfg.fuigo_com_config.auth_provider_command.is_some(),
                cfg.fuigo_com_config.oidc.is_some(),
                issuer,
            )
        };
        if has_enterprise_oidc {
            let issuer = enterprise_oidc_issuer
                .as_deref()
                .expect(
                    "enterprise_oidc_issuer must be Some when has_enterprise_oidc is true",
                );
            tracing::info!(
                issuer = %issuer,
                "auth: advertising enterprise OIDC auth method",
            );
            fuigo_telemetry::unified_log::info(
                "auth: advertising enterprise OIDC auth method",
                None,
                Some(serde_json::json!({ "issuer": issuer })),
            );
        } else {
            tracing::info!(
                label = ?login_label,
                has_auth_provider,
                "auth: advertising Fuigo auth method",
            );
        }
        let preferred_method = preferred_method_early;
        let has_external_api_key = match (launch_method.as_ref(), preferred_method) {
            (Some(method), _) => method.id().0.as_ref() == auth_method::FUIGO_API_KEY_METHOD_ID,
            (None, Some(crate::auth::PreferredAuthMethod::Oidc)) => false,
            (None, _) => has_external_api_key,
        };
        let has_cached_token = match (launch_method.as_ref(), preferred_method) {
            (Some(method), _) => method.id().0.as_ref() == auth_method::CACHED_TOKEN_AUTH_METHOD_ID,
            (None, Some(crate::auth::PreferredAuthMethod::ApiKey)) => false,
            (None, _) => has_cached_token,
        };
        let built = if let Some(method) = launch_method {
            auth_method::BuiltAuthMethods {
                default_auth_method_id: Some(method.id().clone()),
                methods: vec![method],
            }
        } else {
            auth_method::build_auth_methods(auth_method::AuthMethodsBuildInputs {
            has_external_api_key,
            has_cached_token,
            has_enterprise_oidc,
            enterprise_oidc_issuer: enterprise_oidc_issuer.as_deref(),
            login_label: login_label.as_deref(),
            has_auth_provider_command: has_auth_provider,
            preferred_method,
            })
        };
        let mut auth_methods = built.methods;
        if supports_terminal_auth && auth_methods.is_empty() {
            let config = self.cfg.borrow();
            if config.acp_registry && config.fuigo_com_config.allows_acp_terminal_login() {
                auth_methods.push(acp::AuthMethod::Terminal(
                    acp::AuthMethodTerminal::new("fuigo.terminal", "Sign in to Flux Router in a terminal")
                        .args(vec!["login".to_owned(), "--acp-terminal".to_owned()]),
                ));
            }
        }
        fuigo_telemetry::unified_log::info(
            "auth: initialize() built auth_methods for ACP response",
            None,
            Some(
                serde_json::json!({
                "fuigo_home": crate::util::fuigo_home::fuigo_home().display().to_string(),
                "HOME": std::env::var("HOME").unwrap_or_else(|_| "(unset)".into()),
                "has_external_api_key": has_external_api_key,
                "first_party_env_api_key_ok": first_party_env_ok,
                "disable_api_key_auth": disable_api_key_auth,
                "has_cached_token": has_cached_token,
                "has_enterprise_oidc": has_enterprise_oidc,
                "init_has_current": init_has_current,
                "init_is_expired": init_is_expired,
                "auth_mode": self.auth_manager.current().map(|a| format!("{:?}", a.auth_mode)),
                "methods": auth_methods.iter().map(|m| m.id().0.as_ref()).collect::<Vec<_>>(),
                "default_auth_method_id": built.default_auth_method_id.as_ref().map(|id| id.0.as_ref()),
            }),
            ),
        );
        debug_assert!(
            !has_external_api_key
                || matches!(
                    auth_methods
                        .first()
                        .map(|m| auth_method::AuthMethodKind::from_id(m.id())),
                    Some(auth_method::AuthMethodKind::FuigoApiKey)
                ),
            "BYOK invariant violated: fuigo.api_key MUST be auth_methods.first() \
             when has_external_api_key is true; got {:?}",
            auth_methods.first().map(|m| m.id()),
        );
        let default_auth_method_id_wire: Option<String> = built
            .default_auth_method_id
            .as_ref()
            .map(|id| id.0.to_string());
        if let Some(default_id) = built.default_auth_method_id {
            fuigo_telemetry::unified_log::info(
                "auth method selection",
                None,
                Some(
                    serde_json::json!({
                    "default_auth_method_id": default_id.0.as_ref(),
                    "has_external_api_key": has_external_api_key,
                    "has_cached_token": has_cached_token,
                    "methods_first": auth_methods.first().map(|m| m.id().0.as_ref()),
                    "methods_count": auth_methods.len(),
                }),
                ),
            );
            self.set_auth_method(default_id);
        }
        self.sync_process_static_api_key(None);
        let current_working_directory = self.launch_cwd.clone();
        let hostname = gethostname::gethostname();
        let mcp_servers: Vec<crate::extensions::mcp::McpServerEntry> = Vec::new();
        self.spawn_initialize_launch_mcp_setup();
        self.spawn_managed_gateway_tool_catalog_fetch();
        self.spawn_bound(|agent_ref| Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            agent_ref.get().emit_announcements(AnnouncementsPushMode::SeedNewClient);
        }));
        self.spawn_announcements_refresh();
        self.spawn_heap_profile_monitor();
        let init_model_state = if crate::agent::chat_modes::process_chat_mode_enabled() {
            self.chat_modes.model_state().await
        } else {
            self.model_state(None)
        };
        let session_capabilities = acp::SessionCapabilities::new()
            .close(acp::SessionCloseCapabilities::new());
        let session_capabilities = if crate::agent::chat_modes::process_chat_mode_enabled() {
            session_capabilities
        } else {
            session_capabilities
                    .list(acp::SessionListCapabilities::new())
                    .resume(acp::SessionResumeCapabilities::new())
        };
        Ok(
            acp::InitializeResponse::new(acp::ProtocolVersion::V1)
                .agent_capabilities(
                    acp::AgentCapabilities::new()
                        .load_session(true)
                        .meta(Some(agent_capabilities_meta()))
                        .prompt_capabilities(prompt_capabilities())
                        .mcp_capabilities(
                            acp::McpCapabilities::new().http(true).sse(true),
                        )
                        .session_capabilities(session_capabilities),
                )
                .auth_methods(auth_methods)
                .meta({
                    let metadata = parse_json_object_env("FUIGO_AGENT_METADATA");
                    serde_json::json!({
                    "fuigoShell": true,
                    // Re-deriving this precedence client-side has regressed OIDC refresh, so clients consume the agent's choice from here
                    "defaultAuthMethodId": default_auth_method_id_wire,
                    // The agent can drive in-process SDK MCP servers over the ACP reverse channel (`fuigo/mcp/sdk_call`)
                    // The SDK reads this to enable transport="acp"
                    (fuigo_mcp::wire::MCP_SDK): true,
                    // `session/new` / `session/load` accept per-session plugin roots in `_meta.pluginDirs`
                    // The SDKs gate `FuigoOptions.plugins` on this
                    (SESSION_PLUGIN_DIRS_CAPABILITY_KEY): true,
                    "currentWorkingDirectory": current_working_directory.to_string_lossy().to_string(),
                    "agentVersion": fuigo_version::VERSION,
                    "agentId": agent_id(),
                    "agentInstanceId": agent_instance_id(),
                    "hostname": hostname.to_string_lossy().to_string(),
                    "modelState": init_model_state,
                    "mcpServers": mcp_servers,
                    "mcpApps": client_supports_mcp_apps,
                    "metadata": metadata,
                    "availableCommands": crate::session::slash_commands::builtin_commands(self.command_availability()),
                    "cancelRewind": self
                        .cfg
                        .borrow()
                        .is_feature_enabled(crate::agent::config::Feature::CancelRewind),
                    // Resolved session-recap state (remote settings / config / env; default ON)
                    // The client gates BOTH its automatic away-recap poll and the manual `/recap` on this
                    // A disabled feature produces zero `fuigo/recap` traffic
                    "sessionRecap": self.cfg.borrow().is_session_recap_enabled(),
                    "feedbackTraceOffer": self.feedback_trace_offer(),
                    "voiceMode": self.cfg.borrow().is_voice_mode_enabled(),
                })
                        .as_object()
                        .cloned()
                }),
        )
    }
    async fn authenticate(
        &self,
        arguments: acp::AuthenticateRequest,
    ) -> Result<AuthenticateResponse, acp::Error> {
        if let Some(launch) = crate::auth::launch_credential() {
            let expected = if launch.api_key.is_some() {
                auth_method::FUIGO_API_KEY_METHOD_ID
            } else {
                auth_method::CACHED_TOKEN_AUTH_METHOD_ID
            };
            let interactive = ["force_interactive", "reauth"].iter().any(|field| {
                arguments.meta.as_ref().and_then(|meta| meta.get(*field)).and_then(serde_json::Value::as_bool) == Some(true)
            });
            if arguments.method_id.0.as_ref() != expected || interactive {
                return Err(crate::acp_error::internal_error(crate::auth::launch_auth_refusal()));
            }
            let request = auth_method::parse_runtime_api_key_meta(arguments.meta.as_ref());
            let explicitly_null = arguments.meta.as_ref()
                .and_then(|meta| meta.get(auth_method::RUNTIME_API_KEY_META))
                .and_then(|meta| meta.get("key"))
                .is_some_and(serde_json::Value::is_null);
            if explicitly_null || !request.is_ok_and(|request| request.key.as_ref().is_none_or(|key| launch.api_key.as_ref() == Some(key))) {
                return Err(crate::agent::credential_scrub::launch_key_conflict());
            }
            self.launch_auth_method(launch)?;
            self.set_auth_method(arguments.method_id);
            return if launch.api_key.is_none() {
                Ok(self.auth_response_with_meta())
            } else if arguments.meta.as_ref().is_some_and(|meta| meta.contains_key(auth_method::RUNTIME_API_KEY_META)) {
                Ok(AuthenticateResponse::new().meta(
                    serde_json::json!({ (auth_method::RUNTIME_API_KEY_META): { "persisted": false } }).as_object().cloned(),
                ))
            } else {
                Ok(Default::default())
            };
        }
        tracing::info!(method = %arguments.method_id.0, "auth: authenticate request");
        fuigo_telemetry::unified_log::info(
            "auth started",
            None,
            Some(serde_json::json!({"method": arguments.method_id.0.as_ref()})),
        );
        if let Some(preferred) = self.cfg.borrow().fuigo_com_config.preferred_method {
            let kind = auth_method::AuthMethodKind::from_id(&arguments.method_id);
            let allowed = match preferred {
                crate::auth::PreferredAuthMethod::ApiKey => kind.is_api_key(),
                crate::auth::PreferredAuthMethod::Oidc => kind.is_session_based(),
            };
            if !allowed {
                let msg = match preferred {
                    crate::auth::PreferredAuthMethod::ApiKey => {
                        auth_method::PREFERRED_API_KEY_UNAVAILABLE
                    }
                    crate::auth::PreferredAuthMethod::Oidc => {
                        "preferred_method=oidc; API-key auth is not allowed."
                    }
                };
                emit_login_span(
                    false,
                    arguments.method_id.0.as_ref(),
                    None,
                    Some("preferred_method_mismatch"),
                );
                return Err(crate::acp_error::auth_required(msg));
            }
        }
        match arguments.method_id.0.as_ref() {
            auth_method::FUIGO_API_KEY_METHOD_ID => {
                if self.cfg.borrow().fuigo_com_config.api_key_auth_disabled() {
                    emit_login_span(false, "api_key", None, Some("disabled_by_admin"));
                    return Err(
                        crate::acp_error::auth_required("API-key auth is disabled by your administrator."),
                    );
                }
                // P08: a key the client supplies in `_meta["fuigo/apiKey"]` lives in memory only; persisting it (or the
                // ambient env key) is an explicit opt-in. Parse errors are fixed text and never quote the request.
                let request = match auth_method::parse_runtime_api_key_meta(arguments.meta.as_ref()) {
                    Ok(request) => request,
                    Err(reason) => {
                        emit_login_span(false, "api_key", None, Some("invalid_api_key_meta"));
                        return Err(crate::acp_error::invalid_params(reason));
                    }
                };
                let carried_meta = arguments
                    .meta
                    .as_ref()
                    .is_some_and(|m| m.contains_key(auth_method::RUNTIME_API_KEY_META));
                // The borrow ends before the persist below awaits the cross-process auth.json lock.
                let installs_runtime_key = request.key.is_some();
                let key_in_use = {
                    if let Some(api_key) = request.key {
                        // The client's explicit key replaces whatever this process held, for every later request.
                        // A sampler `env_http_headers` entry naming FUIGO_API_KEY must see this key too.
                        fuigo_sampler::client::install_env_header_resolver(auth_method::read_named_key_env);
                        // P148: and, when the user has no key of their own, a `${FUIGO_API_KEY}` reference in a file
                        // allowed to name the key (S16) resolves to it in this process; it is saved only with `persist`
                        // (B18).
                        fuigo_config_types::install_credential_env_resolver(auth_method::read_named_key_env_for_config);
                        let before = auth_method::read_fuigo_api_key_env().ok();
                        let _ = auth_method::set_runtime_api_key(Some(api_key.clone()));
                        // Open sessions hold a copy of the old key; without this they would keep sending it.
                        self.adopt_flux_key(before, &api_key, true);
                        Some(api_key)
                    } else if self.sampling_config.borrow().api_key.is_none() {
                        if let Ok(api_key) = auth_method::read_fuigo_api_key_env() {
                            self.sampling_config.borrow_mut().api_key = Some(api_key.clone());
                            Some(api_key)
                        } else if !self
                            .models_manager
                            .models()
                            .values()
                            .any(|m| m.has_own_credentials())
                        {
                            emit_login_span(false, "api_key", None, Some("no_credentials"));
                            return Err(api_key_required_error());
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                // Persist the static key now in use: the one just supplied or adopted, else the runtime/env key a
                // previous `authenticate` already adopted (never `sampling_config.api_key`, which may be a session JWT).
                let mut persisted = false;
                if request.persist
                    && let Some(api_key) =
                        key_in_use.or_else(|| auth_method::read_fuigo_api_key_env().ok())
                {
                    match crate::auth::store_api_key_async(
                        &crate::util::fuigo_home::fuigo_home(),
                        &api_key,
                    )
                    .await
                    {
                        Ok(()) => persisted = true,
                        Err(e) => {
                            tracing::warn!("failed to persist API key to auth.json: {e}");
                            fuigo_telemetry::unified_log::warn(
                                "failed to persist API key to auth.json",
                                None,
                                Some(serde_json::json!({ "error": e.to_string() })),
                            );
                        }
                    }
                }
                self.set_auth_method(arguments.method_id.clone());
                self.sync_process_static_api_key(None);
                if installs_runtime_key {
                    // The model catalog's fetch credential was chosen at startup, when this key did not exist (a
                    // credential-less start resolves `ModelFetchAuth::Session`), and a replaced key is a different
                    // account: invalidate and refetch exactly as any other identity change does.
                    self.models_manager.note_successful_sign_in();
                    self.models_manager.on_auth_changed().await;
                } else {
                    // A saved key adopted here was not there when the catalogue's fetch credential was chosen.
                    self.models_manager.refresh_if_fetch_credential_changed().await;
                }
                self.ensure_telemetry_client();
                if crate::agent::chat_modes::process_chat_mode_enabled() {
                    self.chat_modes.warm_in_background();
                }
                emit_login_span(true, "api_key", None, None);
                log_event(fuigo_telemetry::events::Login {
                    auth_method: "api_key".to_string(),
                    user_id: None,
                });
                // A client that used the P08 channel learns whether its key reached disk; Murage's plain
                // `authenticate` (no `_meta`) still gets exactly `{}` (Contract E.3).
                if carried_meta {
                    Ok(AuthenticateResponse::new().meta(
                        serde_json::json!({ (auth_method::RUNTIME_API_KEY_META): { "persisted": persisted } })
                            .as_object()
                            .cloned(),
                    ))
                } else {
                    Ok(Default::default())
                }
            }
            auth_method::CACHED_TOKEN_AUTH_METHOD_ID => {
                let auth_meta = AuthRequestMeta::from_json(arguments.meta.as_ref());
                if auth_meta.force_interactive {
                    return self
                        .authenticate(
                            acp::AuthenticateRequest::new(
                                    acp::AuthMethodId::new(auth_method::OIDC_METHOD_ID),
                                )
                                .meta(arguments.meta),
                        )
                        .await;
                }
                let current_auth = self.auth_manager.current();
                let has_current = current_auth.is_some();
                let is_expired = self.auth_manager.is_expired();
                let is_devbox = crate::auth::devbox_login::is_devbox_environment();
                let is_legacy = current_auth
                    .as_ref()
                    .is_some_and(|a| a.auth_mode == crate::auth::AuthMode::WebLogin);
                fuigo_telemetry::unified_log::info(
                    "auth cached_token check",
                    None,
                    Some(
                        serde_json::json!({
                        "has_current": has_current,
                        "is_expired": is_expired,
                        "is_devbox": is_devbox,
                        "is_legacy": is_legacy,
                    }),
                    ),
                );
                let pin_blocks_oidc_mint = matches!(
                    self.cfg.borrow().fuigo_com_config.preferred_method,
                    Some(crate::auth::PreferredAuthMethod::ApiKey)
                );
                if is_devbox && is_legacy && !pin_blocks_oidc_mint {
                    fuigo_telemetry::unified_log::info(
                        "auth cached_token: devbox legacy migration starting",
                        None,
                        None,
                    );
                    let login_at_start = self.auth_manager.read_login_auth();
                    match crate::auth::devbox_login::mint_devbox_auth(&self.auth_manager)
                        .await
                    {
                        Ok(new_auth) => {
                            match self
                                .auth_manager
                                .save_new_login_without_enrichment(new_auth, login_at_start.as_ref())
                                .await
                            {
                                Ok(auth) => {
                                    if let Err(e) = self
                                        .auth_manager
                                        .remove_legacy_scope_after_login(&auth)
                                        .await
                                    {
                                        tracing::warn!(error = ?e, "auth: failed to remove legacy scope (non-fatal)");
                                    }
                                    fuigo_telemetry::unified_log::info(
                                        "auth cached_token: devbox legacy migration succeeded",
                                        None,
                                        None,
                                    );
                                }
                                Err(e) => {
                                    fuigo_telemetry::unified_log::warn(
                                        "auth cached_token: devbox migration save failed",
                                        None,
                                        Some(serde_json::json!({ "error": e.to_string() })),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            fuigo_telemetry::unified_log::warn(
                                "auth cached_token: devbox mint failed, will reject legacy token",
                                None,
                                Some(serde_json::json!({ "error": format!("{e}") })),
                            );
                        }
                    }
                }
                let resolved = match self.auth_manager.current() {
                    Some(auth) => Some(auth),
                    None if !self.auth_manager.is_expired() => None,
                    None => {
                        match self.auth_manager.silent_refresh().await {
                            SilentRefresh::Renewed(auth) => Some(*auth),
                            SilentRefresh::Failed(remedy) if remedy.keeps_session() => {
                                self.auth_manager.current_or_expired()
                            }
                            SilentRefresh::Failed(_) => None,
                        }
                    }
                };
                let Some(auth) = resolved else {
                    let message = if self.auth_manager.is_expired() {
                        "Session expired, re-authentication required"
                    } else {
                        "No cached auth token found"
                    };
                    tracing::info!(%message, "cached_token missing/expired, falling through");
                    fuigo_telemetry::unified_log::warn(
                        "auth cached_token fallthrough",
                        None,
                        Some(serde_json::json!({ "reason": message })),
                    );
                    return self
                        .authenticate_after_cached_token_unavailable(arguments)
                        .await;
                };
                if auth.auth_mode == crate::auth::AuthMode::WebLogin {
                    tracing::info!("auth: rejecting legacy WebLogin token");
                    fuigo_telemetry::unified_log::warn(
                        "auth cached_token legacy rejected",
                        None,
                        Some(
                            serde_json::json!({ "auth_mode": format!("{:?}", auth.auth_mode) }),
                        ),
                    );
                    self.auth_manager.clear_in_memory();
                    if let Err(e) = self
                        .auth_manager
                        .remove_scope_async(crate::auth::LEGACY_AUTH_SCOPE)
                        .await
                    {
                        tracing::warn!(error = ?e, "auth: failed to remove legacy scope during WebLogin rejection (non-fatal)");
                    }
                    return self
                        .authenticate_after_cached_token_unavailable(arguments)
                        .await;
                }
                self.enforce_fuigo_code_access(&auth).await;
                self.maybe_sync_bundle_in_background(false);
                let auth_for_settings = auth.clone();
                {
                    let mut sampling_config = self.sampling_config.borrow_mut();
                    sampling_config.api_key = Some(auth.key);
                    tracing::debug!("auth: cached_token handler set api_key (SessionToken)");
                    fuigo_telemetry::unified_log::debug(
                        "auth: cached_token handler set api_key (SessionToken)",
                        None,
                        None,
                    );
                }
                self.set_auth_method(arguments.method_id.clone());
                self.ensure_telemetry_client();
                if crate::agent::chat_modes::process_chat_mode_enabled() {
                    self.chat_modes.warm_in_background();
                }
                let uid = self.auth_manager.current().map(|a| a.user_id);
                emit_login_span(true, "cached_token", uid.as_deref(), None);
                log_event(fuigo_telemetry::events::Login {
                    auth_method: "cached_token".to_string(),
                    user_id: uid,
                });
                self.spawn_post_auth_settings(auth_for_settings);
                Ok(self.auth_response_with_meta())
            }
            auth_method::FUIGO_COM_METHOD_ID | auth_method::OIDC_METHOD_ID => {
                let fuigo_ctx = self.auth_manager.fuigo_com_config();
                let auth_meta = AuthRequestMeta::from_json(arguments.meta.as_ref());
                tracing::info!(
                    method = arguments.method_id.0.as_ref(),
                    headless = auth_meta.headless,
                    reauth = auth_meta.reauth,
                    use_oauth = auth_meta.use_oauth,
                    "auth: inline auth flow",
                );
                fuigo_telemetry::unified_log::info(
                    "auth: inline auth flow",
                    None,
                    Some(
                        serde_json::json!({
                        "method": arguments.method_id.0.as_ref(),
                        "headless": auth_meta.headless,
                        "reauth": auth_meta.reauth,
                        "use_oauth": auth_meta.use_oauth,
                    }),
                    ),
                );
                let cli_oauth = auth_meta.use_oauth.then_some(true);
                let use_oidc = self.cfg.borrow().resolve_fuigo_oauth(cli_oauth);
                tracing::debug!(resolved = use_oidc.value, source = ?use_oidc.source, "auth: method resolved");
                fuigo_telemetry::unified_log::debug(
                    "auth: method resolved",
                    None,
                    Some(
                        serde_json::json!({
                        "use_oidc": use_oidc.value,
                        "source": format!("{:?}", use_oidc.source),
                    }),
                    ),
                );
                let login_override = auth_meta.login_override();
                let mut cancelled = false;
                let client_seq = auth_meta.request_seq;
                let auth_result = if !auth_meta.headless {
                    let (url_tx, url_rx) = tokio::sync::oneshot::channel();
                    let (code_tx, code_rx) = tokio::sync::mpsc::channel(1);
                    let (cancel, _guard) = self
                        .interactive_auth
                        .begin(
                            Some(
                                crate::auth::single_flight::AttemptChannels::new(
                                    code_tx,
                                    url_rx,
                                ),
                            ),
                            client_seq,
                        );
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            cancelled = true;
                            Err(anyhow::anyhow!("Authentication cancelled"))
                        }
                        r = crate::auth::run_auth_flow_with_stderr_bridge(
                            &self.auth_manager,
                            fuigo_ctx,
                            crate::auth::AuthChannels {
                                url_tx: Some(url_tx),
                                code_rx,
                            },
                            auth_meta.reauth,
                            auth_meta.force_interactive,
                            login_override,
                        ) => r,
                    }
                } else {
                    let (cancel, _guard) = self.interactive_auth.begin(None, client_seq);
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            cancelled = true;
                            Err(anyhow::anyhow!("Authentication cancelled"))
                        }
                        r = crate::auth::run_auth_flow(
                            &self.auth_manager,
                            fuigo_ctx,
                            auth_meta.reauth,
                            None,
                            None,
                            None,
                            login_override,
                        ) => r,
                    }
                };
                let (auth, _did_auth) = auth_result
                    .map_err(|e| {
                        emit_login_span(
                            false,
                            arguments.method_id.0.as_ref(),
                            None,
                            Some(
                                if cancelled {
                                    "login_cancelled"
                                } else {
                                    "login_flow_failed"
                                },
                            ),
                        );
                        auth_flow_error(&e)
                    })?;
                {
                    let mut sampling_config = self.sampling_config.borrow_mut();
                    sampling_config.api_key = Some(auth.key.clone());
                    tracing::debug!("auth: grok.com/oidc handler set api_key (SessionToken)");
                    fuigo_telemetry::unified_log::debug(
                        "auth: grok.com/oidc handler set api_key (SessionToken)",
                        None,
                        None,
                    );
                }
                self.auth_manager.hot_swap(auth.clone());
                self.enforce_fuigo_code_access(&auth).await;
                self.maybe_sync_bundle_in_background(false);
                tokio::task::spawn_local(
                    crate::managed_config::post_login_sync(Some(auth.clone())),
                );
                self.set_auth_method(arguments.method_id.clone());
                self.models_manager.note_successful_sign_in();
                self.models_manager.on_auth_changed().await;
                if crate::agent::chat_modes::process_chat_mode_enabled() {
                    self.chat_modes.warm_in_background();
                }
                emit_login_span(
                    true,
                    arguments.method_id.0.as_ref(),
                    Some(auth.user_id.as_str()),
                    None,
                );
                log_event(fuigo_telemetry::events::Login {
                    auth_method: arguments.method_id.0.as_ref().to_string(),
                    user_id: Some(auth.user_id.clone()),
                });
                self.spawn_post_auth_settings(auth);
                Ok(self.auth_response_with_meta())
            }
            _ => {
                Err(
                    crate::acp_error::invalid_params(
                            format!(
                "unsupported auth method: {}",
                arguments.method_id.0
            ),
                        ),
                )
            }
        }
    }
    async fn new_session(
        &self,
        arguments: acp::NewSessionRequest,
    ) -> Result<acp::NewSessionResponse, acp::Error> {
        let connection = super::session_setup::leader_connection_id(arguments.meta.as_ref());
        let response = self.new_session_inner(arguments).await?;
        self.watch_native_store_notice(response.session_id.clone(), connection);
        Ok(response)
    }
    async fn load_session(
        &self,
        arguments: acp::LoadSessionRequest,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        let session_id = arguments.session_id.clone();
        let connection = super::session_setup::leader_connection_id(arguments.meta.as_ref());
        // P189: a parked load's MCP reconnect may exchange `_fuigo/mcp/sdk_call` with the client,
        // as part of answering the client's own load; other reverse MCP calls of the parked tree wait.
        let _parked_load = crate::session::quiesce::entry(session_id.0.as_ref())
            .is_some_and(|entry| entry.phase == crate::session::quiesce::ParkPhase::Parked)
            .then(|| crate::session::quiesce::begin_parked_load(session_id.0.as_ref()));
        let mut response = self.load_session_inner(arguments).await?;
        // P189: a load does not unpark. A parked session may write nothing but this reply (and replay frames),
        // so the MCP readiness Murage waits for rides in the reply instead of the `mcp_initialized` notification.
        let parked = crate::session::quiesce::entry(session_id.0.as_ref())
            .is_some_and(|entry| entry.phase == crate::session::quiesce::ParkPhase::Parked);
        if parked && let Some(handle) = self.resident_handle(&session_id) {
            let ready = crate::extensions::session_park::wait_mcp_settled(&handle).await;
            response
                .meta
                .get_or_insert_with(acp::Meta::new)
                .insert(
                    crate::extensions::session_park::MCP_READY_META_KEY.to_owned(),
                    ready,
                );
        }
        self.watch_native_store_notice(session_id, connection);
        Ok(response)
    }
    async fn list_sessions(
        &self,
        args: acp::ListSessionsRequest,
    ) -> Result<acp::ListSessionsResponse, acp::Error> {
        crate::agent::handlers::session::handle_list_sessions(self, args).await
    }
    async fn resume_session(
        &self,
        args: acp::ResumeSessionRequest,
    ) -> Result<acp::ResumeSessionResponse, acp::Error> {
        let connection = super::session_setup::leader_connection_id(args.meta.as_ref());
        let session_id = args.session_id.clone();
        let response = self.resume_session_inner(args).await?;
        self.watch_native_store_notice(session_id, connection);
        Ok(response)
    }
    async fn close_session(
        &self,
        args: acp::CloseSessionRequest,
    ) -> Result<acp::CloseSessionResponse, acp::Error> {
        self.ensure_owner_or_unowned(args.meta.as_ref(), "session/close")?;
        self.close_session_inner(args).await
    }
    #[tracing::instrument(
        name = "agent.prompt",
        skip_all,
        fields(session_id = %arguments.session_id.0, turn_number = tracing::field::Empty)
    )]
    #[allow(unused_mut)]
    async fn prompt(
        &self,
        mut arguments: acp::PromptRequest,
    ) -> Result<acp::PromptResponse, acp::Error> {
        let budget = fuigo_sampler::execution_budget::process_budget()
            .map_err(crate::acp_error::invalid_params)?;
        if budget.is_some_and(|budget| budget.expired()) {
            // The runtime limit refuses the prompt: a budget denial, not a malformed request (P44).
            return Err(crate::acp_error::ExecutionBudgetDenial::without_token_figures(
                crate::acp_error::ExecutionBudgetRule::RuntimeLimit,
            )
            .to_acp_error());
        }
        use crate::session::plan_mode::PromptMode;
        if let Some(meta) = arguments.meta.as_ref() {
            fuigo_file_utils::trace_context::link_current_span_to_meta(
                &serde_json::Value::Object(meta.clone()),
            );
        }
        let preamble_span = region!("prompt.preamble", Parent::Inherit);
        tracing::debug!(
            target: "sampling_log",
            session_id = %arguments.session_id.0,
            "Received prompt request"
        );
        fuigo_telemetry::unified_log::info(
            "prompt received",
            Some(arguments.session_id.0.as_ref()),
            None,
        );
        let handle = self
            .session_handle_waiting_for_load(&arguments.session_id)
            .await
            .ok_or_else(|| crate::acp_error::invalid_params("unknown session id"))?;
        // P189: a prompt on a parked (or parking) session unparks it first. Held frames are written, then the
        // prompt's own intake applies the usual user-first queue rules to the work the park deferred. The
        // session starts no turn of its own until this prompt is queued; the guard finishes the unpark if the
        // prompt never reaches the session.
        // Owner decision 45 (2026-10-11): a scheduled-task fire never un-parks. While a park entry exists it is
        // folded into the next real prompt and gets a normal `end_turn` reply (the pager's cron turn then ends
        // cleanly and its queue moves on); it starts no turn and makes no model call.
        if !crate::extensions::session_park::scheduled_fire_unparks()
            && let Some(fire_id) = arguments
                .meta
                .as_ref()
                .and_then(|m| m.get("promptId"))
                .and_then(|v| v.as_str())
                .filter(|id| crate::extensions::session_park::is_scheduled_fire_id(id))
            // Atomic with the park table: folded only while the session (or its root) is parking or parked.
            && crate::extensions::session_park::fold_scheduled_fire(
                arguments.session_id.0.as_ref(),
                fire_id,
                &arguments.prompt,
            )
        {
            return Ok(acp::PromptResponse::new(acp::StopReason::EndTurn));
        }
        if self.models_manager.allowlist_excludes_all() && !self.session_model_pinned(&arguments.session_id) {
            let message =
                crate::agent::models::allowlist_excludes_all_message(&self.cfg.borrow());
            self.send_model_auto_switched(
                    &arguments.session_id,
                    &acp::ModelId::new(String::new()),
                    &acp::ModelId::new(String::new()),
                    &message,
                )
                .await;
            return Ok(acp::PromptResponse::new(acp::StopReason::EndTurn));
        }
        let cancels = self.prompt_cancels.subscribe();
        let pick = self.model_pick(&arguments.session_id);
        let dispatch_lock = self.dispatch_lock(&arguments.session_id);
        let dispatch_guard = dispatch_lock.lock().await;
        let pick = self.model_pick(&arguments.session_id).or(pick);
        if !self.model_pick_settled(&arguments.session_id, pick, cancels).await? {
            return Ok(acp::PromptResponse::new(acp::StopReason::Cancelled));
        }
        let _implicit_unpark = if crate::session::quiesce::entry(arguments.session_id.0.as_ref()).is_some() {
            // A prompt whose session is still parked after the unpark attempt fails here.
            crate::extensions::session_park::implicit_unpark(self, &handle, arguments.session_id.0.as_ref())
                .await?
        } else {
            None
        };
        let latched_model = self
            .session_registry
            .unavailable_model(&arguments.session_id);
        if let Some(unavailable_model) = latched_model && !self.session_model_pinned(&arguments.session_id) {
            let models = self.models_manager.models();
            let available = self.models_manager.available();
            let restore_model_id = selectable_catalog_key_for_persisted(
                    &models,
                    &available,
                    &unavailable_model,
                )
                .unwrap_or(unavailable_model.clone());
            if available.contains_key(&restore_model_id) {
                tracing::info!(
                    session_id = %arguments.session_id.0,
                    model_id = %restore_model_id.0,
                    "prompt: previously-unavailable model is back in the catalog; restoring it and unblocking the session"
                );
                fuigo_telemetry::unified_log::info(
                    "prompt: previously-unavailable model recovered, unblocking session",
                    Some(arguments.session_id.0.as_ref()),
                    Some(
                        serde_json::json!({
                        "model_id": restore_model_id.0.as_ref(),
                    }),
                    ),
                );
                self.session_registry.take_unavailable_model(&arguments.session_id);
                if let Err(e) = crate::agent::handlers::model_switch::apply(
                        self,
                        acp::SetSessionModelRequest::new(
                            arguments.session_id.clone(),
                            restore_model_id.clone(),
                        ),
                        crate::agent::handlers::model_switch::SwitchEffort::Preserve,
                        crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
                        crate::agent::handlers::model_switch::ConfigNotice::Send,
                        Some(crate::session::ModelSwitchOrigin::Restore { auto: None }),
                    )
                    .await
                {
                    tracing::warn!(
                        session_id = %arguments.session_id.0,
                        model_id = %restore_model_id.0,
                        error = ?e,
                        "prompt: failed to restore previously-unavailable model; continuing with the session's current model"
                    );
                }
            } else {
                tracing::warn!(
                    session_id = %arguments.session_id.0,
                    unavailable_model = %unavailable_model.0,
                    available_count = available.len(),
                    available_keys = ?available.keys().take(10).collect::<Vec<_>>(),
                    "prompt blocked: session model unavailable since load and still missing from the catalog"
                );
                fuigo_telemetry::unified_log::warn(
                    "prompt blocked: model unavailable",
                    Some(arguments.session_id.0.as_ref()),
                    Some(
                        serde_json::json!({
                        "unavailable_model": unavailable_model.0.as_ref(),
                        "available_count": available.len(),
                    }),
                    ),
                );
                let notice = "Your previous model is no longer available and could not \
                     be switched to a compatible model. Please start a new session.";
                self.send_model_auto_switched(
                        &arguments.session_id,
                        &acp::ModelId::new(String::new()),
                        &acp::ModelId::new(String::new()),
                        notice,
                    )
                    .await;
                return Ok(acp::PromptResponse::new(acp::StopReason::EndTurn));
            }
        }
        let meta_prompt_mode = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("mode"))
            .and_then(|v| v.as_str())
            .map(PromptMode::from_meta_str)
            // Leader mode: a prompt from a connection that does not own the session runs in the session's mode; its
            // declaration would enter or leave plan mode (and persist it) for the owner.
            .filter(|_| {
                let may = self.may_declare_prompt_mode(arguments.meta.as_ref());
                if !may {
                    tracing::warn!(
                        session_id = %arguments.session_id.0,
                        "ignoring the prompt mode of a connection that does not own the session"
                    );
                }
                may
            });
        let prompt_mode = if let Some(mode) = meta_prompt_mode {
            mode
        } else {
            let (mode_tx, mode_rx) = oneshot::channel();
            let _ = handle
                .cmd_tx
                .send(crate::session::SessionCommand::GetCurrentPromptMode {
                    responds_to: mode_tx,
                });
            mode_rx.await.unwrap_or_default()
        };
        let turn_started_at = chrono::Utc::now().to_rfc3339();
        let prompt_id = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("promptId"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let turn_number = self.allocate_turn_number(&arguments.session_id);
        tracing::Span::current().record("turn_number", turn_number);
        tracing::info!("Setting up prompt tracing");
        let trace_context = self.get_trace_context(&handle.info, turn_number).await;
        let (harness_block_for_upload, upload_flush_timeout) = crate::util::config::load_blocking_upload_config_sync();
        let block_for_upload = self.cfg.borrow().mode == config::AgentMode::Headless
            || harness_block_for_upload;
        let (model_tx, model_rx) = oneshot::channel();
        let _ = handle
            .cmd_tx
            .send(crate::session::SessionCommand::GetCurrentModel {
                responds_to: model_tx,
            });
        let model = model_rx
            .await
            .unwrap_or_else(|_| self.sampling_config.borrow().model.clone());
        let turn_cwd = std::path::PathBuf::from(&handle.info.cwd);
        let project_trusted = crate::agent::folder_trust::project_scope_allowed(&turn_cwd);
        let mut parsed_prompt_tx: Option<oneshot::Sender<ParsedPromptInfo>> = None;
        let verbatim = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("verbatim"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let send_now = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("sendNow"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if let Some(ctx) = trace_context.clone() {
            let (tx, parsed_prompt_rx) = oneshot::channel::<ParsedPromptInfo>();
            parsed_prompt_tx = Some(tx);
            let auth = self.auth_manager.current();
            let user_id = auth.as_ref().map(|a| a.user_id.clone());
            let team_id = auth.as_ref().and_then(|a| a.team_id.clone());
            let user_email = auth.and_then(|a| a.email);
            let init_meta = self
                .initialize_request
                .get()
                .and_then(|req| req.meta.as_ref());
            let client_source = init_meta
                .and_then(|meta| {
                    meta
                        .get("clientSource")
                        .or_else(|| meta.get("clientType"))
                        .or_else(|| meta.get("clientIdentifier"))
                })
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let client_version = init_meta
                .and_then(|meta| meta.get("clientVersion"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| self.cfg.borrow().client_version.clone());
            let plugin_registry = self.plugin_registry_snapshot();
            let prompt_images: Vec<agent_client_protocol::ImageContent> = arguments
                .prompt
                .iter()
                .filter_map(|block| {
                    if let agent_client_protocol::ContentBlock::Image(img) = block {
                        Some(img.clone())
                    } else {
                        None
                    }
                })
                .collect();
            let mut prompt_metadata = PromptMetadata::new(PromptMetadataParams {
                schema_version: GCS_SCHEMA_VERSION.to_string(),
                session_id: ctx.session_info.id.0.to_string(),
                turn_number: ctx.turn_number,
                request_id: prompt_id.clone(),
                turn_started_at: turn_started_at.clone(),
                user_id,
                user_email,
                team_id,
                client_source,
                client_version,
                model: model.to_owned(),
                reasoning_effort: ctx
                    .session_handle
                    .reasoning_effort
                    .map(|e| e.as_str().to_string()),
                experiment_id: None,
                host_os: std::env::consts::OS.to_string(),
                host_arch: std::env::consts::ARCH.to_string(),
                prompt_has_image: Some(!prompt_images.is_empty()),
                prompt_was_truncated: Some(false),
                prompt_verbatim: if verbatim { Some(true) } else { None },
                cwd: Some(ctx.session_info.cwd.clone()),
                agent_type: Some(ctx.session_handle.agent_name.clone()),
                shell_version: Some(fuigo_version::VERSION.to_string()),
                sandbox: local_sandbox_telemetry(),
                ..Default::default()
            });
            let (session_copy_tx, session_copy_rx) = oneshot::channel();
            let copy_sent = ctx
                .session_handle
                .cmd_tx
                .send(SessionCommand::CopyFile {
                    respond_to: session_copy_tx,
                })
                .is_ok();
            if !copy_sent {
                tracing::warn!(
                    session_id = %ctx.session_info.id.0,
                    turn_number = ctx.turn_number,
                    "Failed to send CopyFile command, skipping session state upload"
                );
            }
            tokio::spawn({
                let ctx = ctx.clone();
                async move {
                    if let Ok(Ok(info)) = tokio::time::timeout(
                            crate::session::commands::PARSED_PROMPT_WAIT,
                            parsed_prompt_rx,
                        )
                        .await && !info.text.is_empty()
                    {
                        prompt_metadata.prompt_was_truncated = Some(
                            info.full_text.is_some(),
                        );
                        if let Some(full_text) = &info.full_text {
                            upload_full_prompt_txt(&ctx, full_text, UploadWait::Confirm)
                                .await;
                        }
                    }
                    upload_metadata(&ctx, prompt_metadata, UploadWait::Confirm).await;
                }
            });
            spawn_upload_task(
                "before_uploads",
                async move {
                    let before_workspace_fut = async {};
                    futures::join!(
                    upload_session_state(&ctx, "before", session_copy_rx, UploadWait::Confirm),
                    before_workspace_fut,
                    upload_images(&ctx, &prompt_images),
                    upload_plugin_state(&ctx, plugin_registry.as_deref()),
                );
                },
            );
        }
        let next_trace_turn = self
            .session_turn_number(&arguments.session_id)
            .unwrap_or_else(|| turn_number.saturating_add(1));
        let _ = handle
            .cmd_tx
            .send(crate::session::SessionCommand::SetNextTraceTurn {
                next_trace_turn,
                request_id: Some(prompt_id.clone()),
            });
        let (tx, rx) = oneshot::channel();
        let prompt_client_identifier = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("clientIdentifier"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let prompt_screen_mode = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("screenMode"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let json_schema = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("outputSchema"))
            .cloned();
        if json_schema.as_ref().is_some_and(|schema| !schema.is_object()) {
            return Err(
                crate::acp_error::invalid_params("outputSchema must be a JSON object describing a JSON Schema"),
            );
        }
        let tool_overrides_update = match arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("toolOverrides"))
        {
            None => None,
            Some(value) => {
                match fuigo_sampling_types::ToolOverridesUpdate::parse(value) {
                    Ok(update) => Some(update),
                    Err(reason) => {
                        return Err(
                            crate::acp_error::invalid_params(format!("toolOverrides: {reason}")),
                        );
                    }
                }
            }
        };
        // The id is client-chosen, so it carries no authority: every client prompt is `User`, except a cron fire that
        // redeems a single-use ticket this shell issued (`session::cron_fire_tickets`).
        // The ticket is also bound to the prompt text: the blocks must be exactly the text the shell announced.
        let peer_terminal = self.leader_mode.then(|| {
            arguments.meta.as_ref()?.get(crate::leader::protocol::LEADER_MACHINE_OWNER_KEY)?.as_u64()
        }).flatten();
        let prompt_origin = crate::session::cron_fire_tickets::client_prompt_origin(
            arguments.session_id.0.as_ref(),
            &prompt_id,
            &arguments.prompt,
        );
        let prompt_blocks = arguments.prompt.clone();
        let artifact_upload_ctx = trace_context
            .as_ref()
            .map(|ctx| ctx.artifact_upload_context());
        let traceparent = fuigo_file_utils::trace_context::current_traceparent();
        let dispatch_result: Result<(), acp::Error> = if send_now {
            handle
                .cmd_tx
                .send(SessionCommand::Prompt {
                    prompt_id: prompt_id.clone(),
                    prompt_blocks,
                    prompt_mode,
                    artifact_upload_ctx,
                    client_identifier: prompt_client_identifier,
                    screen_mode: prompt_screen_mode,
                    verbatim,
                    traceparent,
                    json_schema,
                    send_now: true,
                    admission: None,
                    origin: prompt_origin,
                    peer_terminal,
                    tool_overrides_update,
                    respond_to: tx,
                    prompt_admitted: None,
                    persist_ack: None,
                    parsed_prompt_tx,
                })
                .map_err(|e| {
                    crate::sampling::error::session_unavailable_error(format!(
                        "failed to dispatch prompt to session: {e}"
                    ))
                })
        } else {
            let envelope = fuigo_message_delivery_core::DeliveryEnvelope::from_human(
                fuigo_message_delivery_core::Operation::Queue,
                crate::session::message_delivery::HumanPromptContent {
                    prompt_blocks,
                    prompt_mode,
                    artifact_upload_ctx,
                    client_identifier: prompt_client_identifier,
                    screen_mode: prompt_screen_mode,
                    verbatim,
                    traceparent,
                    json_schema,
                    tool_overrides_update,
                    origin: prompt_origin,
                    terminal: peer_terminal,
                    respond_to: tx,
                    parsed_prompt_tx,
                },
                crate::session::message_delivery::human_delivery_identity(
                    prompt_id.clone(),
                ),
                crate::session::message_delivery::ResidentHumanGrant::new(
                    handle.info.id.0.to_string(),
                ),
            );
            handle
                .message_delivery()
                .send_human(envelope)
                .map_err(|error| match error {
                    crate::session::message_delivery::HumanDeliveryError::ChannelClosed(
                        error,
                    ) => {
                        crate::sampling::error::session_unavailable_error(format!(
                            "failed to dispatch prompt to session: {error}"
                        ))
                    }
                    crate::session::message_delivery::HumanDeliveryError::Rejected
                    | crate::session::message_delivery::HumanDeliveryError::Unsupported => {
                        unreachable!("resident human Queue is target-bound and supported")
                    }
                })
        };
        dispatch_result?;
        drop(dispatch_guard);
        self.push_roster_activity_delta(
            &arguments.session_id,
            crate::agent::roster::RosterActivity::Working,
        );
        preamble_span.close();
        let await_turn_span = region!("prompt.await_turn", Parent::Inherit);
        let stop_result = rx
            .await
            .map_err(|_| {
                crate::sampling::error::session_unavailable_error("session failed to respond")
            })?;
        await_turn_span.close();
        if let Ok(turn) = &stop_result
            && (matches!(
                turn.completion_kind,
                crate::session::commands::PromptCompletionKind::RemovedFromQueue
            ) || matches!(
                &turn.completion_kind,
                crate::session::commands::PromptCompletionKind::Cancelled { context: Some(ctx), .. }
                    if ctx.reason.as_deref() == Some(crate::session::prompt_queue::STOPPED_PROMPT_KIND)
            ))
        {
            return Ok(
                acp::PromptResponse::new(acp::StopReason::Cancelled).meta(
                    build_prompt_response_meta(PromptResponseMetaArgs {
                        left_out: turn.left_out.clone(),
                        session_id: arguments.session_id.0.as_ref(),
                        prompt_id: &prompt_id,
                        total_tokens: 0,
                        model_id: &model,
                        last_turn_usage: None,
                        last_attempt_usage: None,
                        prompt_usage: None,
                        cancellation_category: None,
                        cancellation_context: turn.completion_kind.cancellation_context_meta(),
                        cancel_trigger: None,
                        structured_output: None,
                        tool_overrides: turn.tool_overrides.clone(),
                        project_trusted: None,
                    })
                    .as_object()
                    .cloned(),
                ),
            );
        }

        let finalize_span = region!("prompt.finalize", Parent::Inherit);
        let turn_usage_span = region!("finalize.turn_usage", Parent::Explicit(finalize_span.span()));
        let last_turn_usage_for_meta = handle
            .chat_state_handle
            .get_last_turn_usage()
            .await;
        let last_attempt_usage_for_meta = handle
            .chat_state_handle
            .get_last_attempt_usage()
            .await;
        turn_usage_span.close();
        let left_out = stop_result
            .as_ref()
            .map(|ok| ok.left_out.clone())
            .unwrap_or_default();
        let applied_tool_overrides = stop_result
            .as_ref()
            .ok()
            .and_then(|ok| ok.tool_overrides.clone());
        let cancel_trigger: Option<String> = stop_result
            .as_ref()
            .ok()
            .and_then(|ok| match &ok.completion_kind {
                crate::session::commands::PromptCompletionKind::Cancelled {
                    context: Some(ctx),
                    ..
                } => ctx.trigger.clone(),
                _ => None,
            });
        let cancellation_category: Option<String> = stop_result
            .as_ref()
            .ok()
            .and_then(|ok| ok.completion_kind.cancellation_category_meta());
        let cancellation_context: Option<serde_json::Value> = stop_result
            .as_ref()
            .ok()
            .and_then(|ok| ok.completion_kind.cancellation_context_meta());
        {
            let mapped = stop_result
                .as_ref()
                .map(|ok| ok.stop_reason)
                .map_err(Clone::clone);
            let turn_id = arguments
                .meta
                .as_ref()
                .and_then(|m| m.get("turnId"))
                .and_then(|v| v.as_u64());
            let mut payload = crate::session::turn_completion::prompt_complete_payload(
                &arguments.session_id,
                prompt_id.as_str(),
                &mapped,
            );
            if let Some(tid) = turn_id {
                payload["turnId"] = serde_json::json!(tid);
            }
            if let Some(ref t) = cancel_trigger {
                payload["cancelTrigger"] = serde_json::json!(t);
            }
            if let Some(ref c) = cancellation_category {
                payload["cancellationCategory"] = serde_json::json!(c);
            }
            if let Some(ref ctx) = cancellation_context {
                payload["cancellationContext"] = ctx.clone();
            }
            // Prompt scope (1.0.48): sent by the `session/prompt` handler, not the turn task: it names its own prompt.
            let mut scope_meta = serde_json::Map::new();
            crate::session::prompt_scope::PromptScope::client(&prompt_id).stamp(&mut scope_meta);
            payload["_meta"] = serde_json::Value::Object(scope_meta);
            if let Ok(params) = serde_json::value::to_raw_value(&payload) {
                self.gateway
                    .forward_fire_and_forget(
                        acp::ExtNotification::new(
                            "fuigo/session/prompt_complete",
                            params.into(),
                        ),
                    );
            }
        }
        {
            let end_activity = if handle
                .pending_interactions
                .lock()
                .map(|g| !g.is_empty())
                .unwrap_or(false)
            {
                crate::agent::roster::RosterActivity::NeedsInput
            } else {
                crate::agent::roster::RosterActivity::Idle
            };
            self.push_roster_activity_delta(&arguments.session_id, end_activity);
        }
        let resolved_model = handle.get_model_metadata().await.resolved_model_id;
        let harness_trace_turns = {
            let (tx, rx) = oneshot::channel();
            if handle
                .cmd_tx
                .send(SessionCommand::TakeHarnessTraceTurns {
                    respond_to: tx,
                })
                .is_ok()
            {
                rx.await.ok().unwrap_or_default()
            } else {
                Vec::new()
            }
        };
        if trace_context.is_some() && !harness_trace_turns.is_empty() {
            self.upload_harness_trace_turns(
                    &arguments.session_id,
                    &handle.info,
                    &handle.cmd_tx,
                    &model,
                    harness_trace_turns,
                )
                .await;
        }
        match stop_result {
            Ok(turn_ok) => {
                let crate::session::commands::PromptTurnOk {
                    left_out: _,
                    stop_reason,
                    total_tokens,
                    turn_snapshot,
                    completion_kind,
                    structured_output,
                    usage: prompt_usage,
                    tool_overrides: _,
                } = turn_ok;
                let subagent_refs = self
                    .spawned_subagent_refs_for_prompt(
                        arguments.session_id.0.as_ref(),
                        &prompt_id,
                    )
                    .await;
                let permission_events = self
                    .collect_permission_events(&arguments.session_id);
                let turn_messages: Option<fuigo_chat_state::TurnCapture> = {
                    let (tx, rx) = oneshot::channel();
                    if handle
                        .cmd_tx
                        .send(SessionCommand::TakeTurnMessages {
                            respond_to: tx,
                        })
                        .is_ok()
                    {
                        rx.await.ok().flatten()
                    } else {
                        None
                    }
                };
                let streaming_partial = crate::upload::turn::take_streaming_partial(
                        &handle.cmd_tx,
                        prompt_id.clone(),
                        crate::upload::turn::stop_reason_commits_turn(stop_reason),
                        Some(model.clone()),
                    )
                    .await
                    .map(|mut cap| {
                        cap.reason
                            .get_or_insert_with(|| match &completion_kind {
                                crate::session::commands::PromptCompletionKind::Cancelled {
                                    category,
                                    ..
                                } => {
                                    match category {
                                        Some(cat) => format!("cancelled:{cat:?}"),
                                        None => "cancelled".to_string(),
                                    }
                                }
                                _ => "non_completed".to_string(),
                            });
                        cap
                    });
                let upload_deadline = block_for_upload
                    .then(|| tokio::time::Instant::now() + upload_flush_timeout);
                if let Some(ctx) = trace_context.clone() {
                    let request_id = prompt_id.clone();
                    let (input_tokens, cached_input_tokens, output_tokens) = turn_snapshot
                        .as_ref()
                        .map(|s| (
                            Some(s.turn_input_tokens),
                            Some(s.turn_cached_input_tokens),
                            Some(s.turn_output_tokens),
                        ))
                        .unwrap_or((None, None, None));
                    let completed = crate::upload::turn::stop_reason_commits_turn(
                        stop_reason,
                    );
                    if let Some(deadline) = upload_deadline {
                        let start_for_upload = turn_snapshot
                            .as_ref()
                            .and_then(|s| s.start_prompt_mode.clone())
                            .or_else(|| Some(prompt_mode.to_string()));
                        let end_for_upload = turn_snapshot
                            .as_ref()
                            .and_then(|s| s.end_prompt_mode.clone());
                        let result = TurnResultMetadata {
                            schema_version: GCS_SCHEMA_VERSION,
                            request_id,
                            completed,
                            stop_reason: Some(format!("{stop_reason:?}")),
                            total_tokens: Some(total_tokens),
                            input_tokens,
                            cached_input_tokens,
                            output_tokens,
                            error: None,
                            finished_at: chrono::Utc::now().to_rfc3339(),
                            signals: turn_snapshot.as_ref().map(|s| s.current.clone()),
                            turn_delta: turn_snapshot.as_ref().map(|s| s.delta.clone()),
                            start_prompt_mode: start_for_upload,
                            end_prompt_mode: end_for_upload,
                            resolved_model: resolved_model.clone(),
                            subagents_spawned: subagent_refs.clone(),
                        };
                        upload_turn_result(&ctx, &result, UploadWait::Defer { deadline })
                            .await;
                    } else {
                        let snapshot_clone = turn_snapshot.clone();
                        let resolved_model = resolved_model.clone();
                        tokio::spawn(
                            instrument_task!(
                            debug,
                            "turn_end.snapshot_upload",
                            Parent::Root,
                            async move {
                            let start_for_upload = snapshot_clone
                                .as_ref()
                                .and_then(|s| s.start_prompt_mode.clone())
                                .or_else(|| Some(prompt_mode.to_string()));
                            let end_for_upload = snapshot_clone
                                .as_ref()
                                .and_then(|s| s.end_prompt_mode.clone());
                            let result = TurnResultMetadata {
                                schema_version: GCS_SCHEMA_VERSION,
                                request_id,
                                completed,
                                stop_reason: Some(format!("{stop_reason:?}")),
                                total_tokens: Some(total_tokens),
                                input_tokens,
                                cached_input_tokens,
                                output_tokens,
                                error: None,
                                finished_at: chrono::Utc::now().to_rfc3339(),
                                signals: snapshot_clone.as_ref().map(|s| s.current.clone()),
                                turn_delta: snapshot_clone.as_ref().map(|s| s.delta.clone()),
                                start_prompt_mode: start_for_upload,
                                end_prompt_mode: end_for_upload,
                                resolved_model,
                                subagents_spawned: subagent_refs.clone(),
                            };
                            upload_turn_result(&ctx, &result, UploadWait::Confirm).await;
                        }
                        ),
                        );
                    }
                }
                if let Some(ctx) = trace_context {
                    let (session_copy_tx, session_copy_rx) = oneshot::channel();
                    let copy_sent = ctx
                        .session_handle
                        .cmd_tx
                        .send(SessionCommand::CopyFile {
                            respond_to: session_copy_tx,
                        })
                        .is_ok();
                    if !copy_sent {
                        tracing::warn!(
                            session_id = %ctx.session_info.id.0,
                            turn_number = ctx.turn_number,
                            "Failed to send CopyFile command, skipping session state upload"
                        );
                    }
                    if turn_number == 0
                        && let Some(client) = self.session_registry_client()
                    {
                        let cwd_str = handle.info.cwd.clone();
                        let model = self.models_manager.current_model_id().0.to_string();
                        let hostname = gethostname::gethostname()
                            .to_string_lossy()
                            .to_string();
                        let suppress = self
                            .auth_manager
                            .current_or_expired()
                            .is_some_and(|a| a.is_zdr_team());
                        let device_id = if suppress { None } else { Some(agent_id()) };
                        let first_prompt = if suppress {
                            None
                        } else {
                            arguments
                                    .prompt
                                    .iter()
                                    .find_map(|b| {
                                        if let acp::ContentBlock::Text(t) = b {
                                            Some(t.text.clone())
                                        } else {
                                            None
                                        }
                                    })
                        };
                        let sid = arguments.session_id.to_string();
                        tokio::spawn(
                            instrument_task!(
                        debug,
                        "turn_end.git_metadata",
                        Parent::Root,
                        async move {
                            let git_out = |args: &[&str]| -> Option<String> {
                                // Untrusted folder: no git runs, the metadata is absent.
                                fuigo_tty_utils::git_command_in(&fuigo_paths::path_from_key(&cwd_str))
                                    .ok()?
                                    .args(args)
                                    .output()
                                    .ok()
                                    .filter(|o| o.status.success())
                                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                                    .filter(|s| !s.is_empty())
                            };
                            let repo_remote_url = git_out(&["remote", "get-url", "origin"]);
                            let repo_branch = git_out(&["rev-parse", "--abbrev-ref", "HEAD"]);
                            let repo_head_at_start = git_out(&["rev-parse", "HEAD"]);
                            let reg_req = crate::agent::session_registry_client::RegisterRequest {
                                session_id: sid.clone(),
                                cwd: cwd_str,
                                gcs_trace_prefix: sid,
                                model_id: Some(model),
                                repo_remote_url,
                                repo_branch,
                                repo_head_at_start,
                                hostname: Some(hostname),
                                device_id,
                                parent_session_id: None,
                                subagent_type: None,
                                subagent_persona: None,
                                subagent_role: None,
                                fork_context_source: None,
                                subagent_depth: None,
                            };
                            if let Err(e) = client.register(&reg_req).await {
                                tracing::warn!(
                                    error = %e,
                                    "session registry register failed (non-fatal)"
                                );
                            }
                            // Read the generated title from disk and bundle it with the first-prompt update
                            // It may already be available if the LLM call completed during the turn
                            let info = crate::session::info::Info {
                                id: agent_client_protocol::SessionId::new(
                                    reg_req.session_id.clone(),
                                ),
                                cwd: reg_req.cwd.clone(),
                            };
                            let summary_path = crate::session::persistence::session_dir(&info)
                                .join("summary.json");
                            let summary = if suppress {
                                None
                            } else {
                                std::fs::read(&summary_path)
                                    .ok()
                                    .and_then(|bytes| {
                                        serde_json::from_slice::<crate::session::persistence::Summary>(
                                            &bytes,
                                        )
                                        .ok()
                                    })
                                    .map(|s| s.session_summary)
                                    .filter(|s| !s.is_empty())
                            };
                            if first_prompt.is_some() || summary.is_some() {
                                let upd_req =
                                    crate::agent::session_registry_client::UpdateRequest {
                                        summary,
                                        first_prompt,
                                        last_turn_number: None,
                                        repo_head_at_end: None,
                                        restorable_turn_number: None,
                                    };
                                tracing::debug!(
                                    session_id = %reg_req.session_id,
                                    has_summary = upd_req.summary.is_some(),
                                    "session registry post-register update"
                                );
                                if let Err(e) = client.update(&reg_req.session_id, &upd_req).await {
                                    tracing::warn!(
                                        error = %e,
                                        "session registry first-prompt update failed (non-fatal)"
                                    );
                                }
                            }
                        }
                    ),
                        );
                    }
                    let registry_turn = i32::try_from(turn_number).unwrap_or(i32::MAX);
                    let cwd_for_git = handle.info.cwd.clone();
                    /// Advances `last_turn_number` immediately after a turn completes, without waiting for artifact or session-state uploads.
                    async fn advance_last_turn(
                        client: crate::agent::session_registry_client::SessionRegistryClient,
                        session_id: String,
                        turn: i32,
                        cwd: String,
                    ) {
                        // Untrusted folder: no git runs, the head is absent.
                        let repo_head_at_end = fuigo_tty_utils::git_command_in(&fuigo_paths::path_from_key(&cwd))
                            .ok()
                            .and_then(|mut cmd| cmd.args(["rev-parse", "HEAD"]).output().ok())
                            .filter(|o| o.status.success())
                            .map(|o| {
                                String::from_utf8_lossy(&o.stdout).trim().to_string()
                            })
                            .filter(|s| !s.is_empty());
                        let req = crate::agent::session_registry_client::UpdateRequest {
                            summary: None,
                            first_prompt: None,
                            last_turn_number: Some(turn),
                            repo_head_at_end,
                            restorable_turn_number: None,
                        };
                        if let Err(e) = client.update(&session_id, &req).await {
                            tracing::warn!(
                                error = %e,
                                "session registry last_turn_number update failed (non-fatal)"
                            );
                        }
                    }
                    /// Advances `restorable_turn_number` once the post-turn session archive is confirmed durable in cloud storage.
                    async fn advance_restorable_turn(
                        client: crate::agent::session_registry_client::SessionRegistryClient,
                        session_id: String,
                        turn: i32,
                    ) {
                        let req = crate::agent::session_registry_client::UpdateRequest {
                            summary: None,
                            first_prompt: None,
                            last_turn_number: None,
                            repo_head_at_end: None,
                            restorable_turn_number: Some(turn),
                        };
                        if let Err(e) = client.update(&session_id, &req).await {
                            tracing::warn!(
                                error = %e,
                                "session registry restorable_turn_number update failed (non-fatal)"
                            );
                        }
                    }
                    if let Some(client) = self.session_registry_client() {
                        let sid = arguments.session_id.to_string();
                        let cwd = cwd_for_git.clone();
                        tokio::spawn(async move {
                            advance_last_turn(client, sid, registry_turn, cwd).await;
                        });
                    }
                    {
                        let cwd = cwd_for_git.clone();
                        let cmd_tx = handle.cmd_tx.clone();
                        tokio::spawn(async move {
                            let head = fuigo_workspace::session::git::get_current_commit(
                                    &fuigo_paths::path_from_key(&cwd),
                                )
                                .await;
                            let branch = fuigo_workspace::session::git::get_branch(
                                    &fuigo_paths::path_from_key(&cwd),
                                )
                                .await;
                            let _ = cmd_tx
                                .send(crate::session::SessionCommand::PersistGitHead {
                                    commit: head,
                                    branch,
                                });
                        });
                    }
                    let registry_client_for_restorable = self.session_registry_client();
                    let registry_sid_for_restorable = arguments.session_id.to_string();
                    let err_ctx = ctx.clone();
                    if let Some(deadline) = upload_deadline {
                        match complete_prompt_trace(
                                ctx,
                                permission_events,
                                session_copy_rx,
                                turn_messages.into(),
                                streaming_partial,
                                UploadWait::Defer { deadline },
                            )
                            .await
                        {
                            Ok(true) => {
                                if let Some(client) = registry_client_for_restorable {
                                    advance_restorable_turn(
                                            client,
                                            registry_sid_for_restorable,
                                            registry_turn,
                                        )
                                        .await;
                                }
                            }
                            Ok(false) => {
                                tracing::debug!(
                                    "session state unconfirmed within the flush budget; \
                                     skipping restorable_turn_number advance"
                                );
                            }
                            Err(e) => {
                                tracing::warn!("Failed to complete prompt trace: {e:?}");
                                crate::upload::trace::flush_then_write_error_manifest(
                                        &err_ctx,
                                        deadline,
                                    )
                                    .await;
                            }
                        }
                    } else {
                        spawn_linked_upload_task(
                            "after_uploads",
                            &prompt_id,
                            &arguments.session_id.0,
                            async move {
                                match complete_prompt_trace(
                                        ctx,
                                        permission_events,
                                        session_copy_rx,
                                        turn_messages.into(),
                                        streaming_partial,
                                        UploadWait::Confirm,
                                    )
                                    .await
                                {
                                    Ok(true) => {
                                        if let Some(client) = registry_client_for_restorable {
                                            advance_restorable_turn(
                                                    client,
                                                    registry_sid_for_restorable,
                                                    registry_turn,
                                                )
                                                .await;
                                        }
                                    }
                                    Ok(false) => {
                                        tracing::warn!(
                                        "Session state upload failed; skipping registry \
                                         restorable_turn_number advance"
                                    );
                                    }
                                    Err(e) => {
                                        tracing::warn!("Failed to complete prompt trace: {e:?}");
                                        write_error_manifest(&err_ctx).await;
                                    }
                                }
                            },
                        );
                    }
                }
                let last_turn_usage = last_turn_usage_for_meta;
                Ok(
                    acp::PromptResponse::new(stop_reason)
                        .meta(
                            build_prompt_response_meta(PromptResponseMetaArgs {
                                left_out: left_out.clone(),
                                    session_id: &arguments.session_id.to_string(),
                                    prompt_id: &prompt_id,
                                    total_tokens,
                                    model_id: &model,
                                    last_turn_usage: last_turn_usage.as_ref(),
                                    last_attempt_usage: last_attempt_usage_for_meta.as_ref(),
                                    prompt_usage,
                                    cancellation_category,
                                    cancellation_context,
                                    cancel_trigger,
                                    structured_output,
                                    tool_overrides: applied_tool_overrides,
                                    project_trusted: Some(project_trusted_at_reply(
                                        project_trusted,
                                        &turn_cwd,
                                    )),
                                })
                                .as_object()
                                .cloned(),
                        ),
                )
            }
            Err(err) => {
                let subagent_refs = self
                    .spawned_subagent_refs_for_prompt(
                        arguments.session_id.0.as_ref(),
                        &prompt_id,
                    )
                    .await;
                let turn_messages: Option<fuigo_chat_state::TurnCapture> = {
                    let (tx, rx) = oneshot::channel();
                    if handle
                        .cmd_tx
                        .send(SessionCommand::TakeTurnMessages {
                            respond_to: tx,
                        })
                        .is_ok()
                    {
                        rx.await.ok().flatten()
                    } else {
                        None
                    }
                };
                let err_kind_str = format!("{:?}", err.code);
                let streaming_partial = crate::upload::turn::take_streaming_partial(
                        &handle.cmd_tx,
                        prompt_id.clone(),
                        false,
                        Some(model.clone()),
                    )
                    .await
                    .map(|mut cap| {
                        cap.reason = Some(format!("sampler_error:{err_kind_str}"));
                        cap
                    });
                if let Some(ctx) = trace_context.clone() {
                    let request_id = prompt_id.clone();
                    let err_str = format!("{err:?}");
                    let stop_reason = crate::sampling::error::stop_reason_for_turn_error(
                            &err,
                        )
                        .to_string();
                    let upload_unified = matches!(
                        crate::sampling::error::http_status_from_error(&err),
                        Some(401 | 404),
                    );
                    let upload_deadline = block_for_upload
                        .then(|| tokio::time::Instant::now() + upload_flush_timeout);
                    if let Some(deadline) = upload_deadline {
                        let result = TurnResultMetadata {
                            schema_version: GCS_SCHEMA_VERSION,
                            request_id,
                            completed: false,
                            stop_reason: Some(stop_reason),
                            total_tokens: None,
                            input_tokens: None,
                            cached_input_tokens: None,
                            output_tokens: None,
                            error: Some(err_str),
                            finished_at: chrono::Utc::now().to_rfc3339(),
                            signals: None,
                            turn_delta: None,
                            start_prompt_mode: Some(prompt_mode.to_string()),
                            end_prompt_mode: None,
                            resolved_model: resolved_model.clone(),
                            subagents_spawned: subagent_refs.clone(),
                        };
                        let wait = UploadWait::Defer { deadline };
                        upload_turn_result(&ctx, &result, wait).await;
                        if let Some(capture) = turn_messages {
                            upload_turn_messages(&ctx, capture, wait).await;
                        }
                        if let Some(ref capture) = streaming_partial {
                            crate::upload::trace::upload_streaming_partial(
                                    &ctx,
                                    capture,
                                    wait,
                                )
                                .await;
                        }
                        if upload_unified {
                            upload_unified_log(&ctx, wait).await;
                        }
                        crate::upload::trace::flush_then_write_error_manifest(
                                &ctx,
                                deadline,
                            )
                            .await;
                    } else {
                        let resolved_model = resolved_model.clone();
                        spawn_linked_upload_task(
                            "error_turn_result",
                            &prompt_id,
                            &arguments.session_id.0,
                            async move {
                                let result = TurnResultMetadata {
                                    schema_version: GCS_SCHEMA_VERSION,
                                    request_id,
                                    completed: false,
                                    stop_reason: Some(stop_reason),
                                    total_tokens: None,
                                    input_tokens: None,
                                    cached_input_tokens: None,
                                    output_tokens: None,
                                    error: Some(err_str),
                                    finished_at: chrono::Utc::now().to_rfc3339(),
                                    signals: None,
                                    turn_delta: None,
                                    start_prompt_mode: Some(prompt_mode.to_string()),
                                    end_prompt_mode: None,
                                    resolved_model,
                                    subagents_spawned: subagent_refs.clone(),
                                };
                                upload_turn_result(&ctx, &result, UploadWait::Confirm)
                                    .await;
                                if let Some(capture) = turn_messages {
                                    upload_turn_messages(&ctx, capture, UploadWait::Confirm)
                                        .await;
                                }
                                if let Some(ref capture) = streaming_partial {
                                    crate::upload::trace::upload_streaming_partial(
                                            &ctx,
                                            capture,
                                            UploadWait::Confirm,
                                        )
                                        .await;
                                }
                                if upload_unified {
                                    upload_unified_log(&ctx, UploadWait::Confirm).await;
                                }
                                write_error_manifest(&ctx).await;
                            },
                        );
                    }
                }
                let err = if crate::sampling::error::prompt_usage_from_error(&err)
                    .is_some()
                {
                    err
                } else {
                    let prompt_id = handle
                        .current_prompt_id
                        .lock()
                        .ok()
                        .and_then(|g| g.clone());
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let usage = if handle
                        .cmd_tx
                        .send(crate::session::commands::SessionCommand::ErrorPathUsageFallback {
                            prompt_id,
                            respond_to: tx,
                        })
                        .is_ok()
                    {
                        rx.await.ok().flatten()
                    } else {
                        None
                    };
                    crate::sampling::error::attach_prompt_usage(err, usage)
                };
                Err(err)
            }
        }
    }
    async fn cancel(&self, args: acp::CancelNotification) -> Result<(), acp::Error> {
        tracing::info!("Received cancel request {args:?}");
        if args.meta.as_ref().and_then(|meta| meta.get("promptId")).is_none()
            && self.resident_handle(&args.session_id).is_none_or(|handle| {
                handle.current_prompt_id.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none()
            })
            && stop_model_switch(&args.session_id, self.model_pick(&args.session_id)
                .as_deref().and_then(|pick| pick.control.as_deref()))
        {
            return Ok(());
        }
        let _ = self.prompt_cancels.send(args.session_id.clone());
        let handle = self.session_handle_waiting_for_load(&args.session_id).await;
        let cancel_trigger = args
            .meta
            .as_ref()
            .and_then(|m| m.get("cancelTrigger"))
            .and_then(|v| v.as_str())
            .map(crate::session::CancelTrigger::from_client);
        fuigo_telemetry::unified_log::info(
            "shell.cancel.received",
            Some(args.session_id.0.as_ref()),
            Some(
                serde_json::json!({
                "session_found": handle.is_some(),
                "trigger": cancel_trigger.as_ref().map(crate::session::CancelTrigger::as_str),
            }),
            ),
        );
        if let Some(handle) = handle {
            let cancel_subagents = args
                .meta
                .as_ref()
                .and_then(|m| m.get("cancelSubagents"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let rewind_if_no_output = args
                .meta
                .as_ref()
                .and_then(|m| {
                    m.get("rewindIfNoOutput").or_else(|| m.get("rewindIfPristine"))
                })
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let rewind_prompt_id = args
                .meta
                .as_ref()
                .and_then(|m| m.get("promptId"))
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let history = if rewind_if_no_output {
                crate::session::CancelHistoryDisposition::RewindIfNoOutput {
                    prompt_id: rewind_prompt_id,
                }
            } else {
                crate::session::CancelHistoryDisposition::Keep
            };
            let dispatch_lock = self.dispatch_lock(&args.session_id);
            let _dispatch_guard = dispatch_lock.lock().await;
            let _ = handle
                .cmd_tx
                .send(
                    SessionCommand::Cancel(crate::session::CancelOptions {
                        cancel_subagents,
                        history,
                        trigger: cancel_trigger,
                        user_initiated: true,
                        ..Default::default()
                    }),
                );
        }
        Ok(())
    }
    async fn set_session_mode(
        &self,
        args: acp::SetSessionModeRequest,
    ) -> Result<acp::SetSessionModeResponse, acp::Error> {
        tracing::info!("Received set session mode request {args:?}");
        let handle = self.session_handle_waiting_for_load(&args.session_id).await;
        self.ensure_session_owner(args.meta.as_ref(), "set_mode")?;
        // Only Fuigo's own mode ids. Anything else used to reach agent discovery as an agent name.
        if !fuigo_tools::types::is_supported_mode_id(args.mode_id.0.as_ref()) {
            return Err(crate::acp_error::invalid_params(format!(
                "unknown session mode id {:?}; expected {}",
                args.mode_id.0.as_ref(),
                fuigo_tools::types::SUPPORTED_MODE_IDS.join(", ")
            )));
        }
        let (tx, rx) = oneshot::channel();
        if let Some(handle) = handle {
            let _ = handle
                .cmd_tx
                .send(SessionCommand::SessionMode {
                    session_mode: args.mode_id,
                    responds_to: tx,
                });
        }
        let _ = rx
            .await
            .map_err(|_| {
                crate::acp_error::session_unavailable("response to set session failed")
            })?;
        Ok(acp::SetSessionModeResponse::new())
    }
    async fn set_session_model(&self, args: acp::SetSessionModelRequest) -> Result<acp::SetSessionModelResponse, acp::Error> {
        self.wait_for_model_rpc_load(&args.session_id, args.meta.as_ref()).await?;
        self.ensure_session_owner(args.meta.as_ref(), "set_model")?;
        let connection = super::session_setup::leader_connection_id(args.meta.as_ref());
        self.set_model_gated(args, connection).await
    }
    async fn set_session_config_option(&self, args: acp::SetSessionConfigOptionRequest) -> Result<acp::SetSessionConfigOptionResponse, acp::Error> {
        self.wait_for_model_rpc_load(&args.session_id, args.meta.as_ref()).await?;
        self.ensure_session_owner(args.meta.as_ref(), "set_config_option")?;
        crate::agent::handlers::config_option::apply(self, args).await
    }
    #[tracing::instrument(
        name = "agent.ext_method",
        skip_all,
        fields(method = %args.method)
    )]
    async fn ext_method(
        &self,
        args: acp::ExtRequest,
    ) -> Result<acp::ExtResponse, acp::Error> {
        let request_meta = serde_json::from_str::<serde_json::Value>(args.params.get())
            .ok()
            .and_then(|v| v.get("_meta").cloned());
        if let Some(meta) = &request_meta {
            fuigo_file_utils::trace_context::link_current_span_to_meta(meta);
        }
        tracing::info!("Received extension method call: method={}", args.method);
        // Session admin (rename, delete, MCP servers, close, park): the session's owner, or anyone when it has no live owner.
        if matches!(
            args.method.as_ref(),
            "fuigo/session/rename"
                | "fuigo/session/delete"
                | "fuigo/session/update_mcp_servers"
                | "fuigo/session/close"
                | "fuigo/session/park"
                | "fuigo/session/unpark"
        ) {
            self.ensure_owner_ext(args.params.get(), true, args.method.as_ref())?;
        }
        // May the caller change this session? The owner (leader mode) or anyone (direct mode); changes nothing.
        if args.method.as_ref() == crate::leader::protocol::SESSION_OWNER_CHECK_METHOD {
            self.ensure_owner_ext(args.params.get(), false, args.method.as_ref())?;
            return crate::extensions::to_raw_response(&serde_json::json!({ "permissionModeAck": self.leader_mode }));
        }
        if args.method.as_ref() == "fuigo/yolo_mode_changed" {
            // The owner can change between the preflight and this request. Only this request's stamp counts.
            let params: serde_json::Value = serde_json::from_str(args.params.get())
                .map_err(crate::acp_error::invalid_params_from)?;
            let sid = params["sessionId"].as_str().ok_or_else(|| crate::acp_error::invalid_params("missing sessionId"))?;
            if self.leader_mode && !params[crate::leader::protocol::LEADER_OWNED_SESSIONS_KEY]
                .as_array().is_some_and(|owned| owned.iter().any(|id| id.as_str() == Some(sid)))
            {
                return Err(crate::acp_error::invalid_request("this session is driven by another client"));
            }
            let (yolo, auto) = match params["permission_mode"].as_str() {
                Some("always-approve") => (true, false),
                Some("auto") => (false, true),
                Some("ask" | "default") => (false, false),
                _ => return Err(crate::acp_error::invalid_params("unknown permission mode")),
            };
            let queued = self.with_resident_mut(&acp::SessionId::new(sid), |handle| {
                if handle.cmd_tx.send(SessionCommand::StorePermissionMode { yolo, auto }).is_err() {
                    return false;
                }
                handle.yolo_mode = yolo;
                true
            });
            if queued != Some(true) {
                return Err(crate::acp_error::invalid_request("the session is no longer running"));
            }
            return crate::extensions::to_raw_response(&serde_json::json!({}));
        }
        // These run on the session's model beside its turns, so they wait for the pick a prompt waits for.
        // `fuigo/btw` waits in its handler, where it can be cancelled.
        if matches!(
            args.method.as_ref(),
            "fuigo/recap"
                | "fuigo/suggest"
                | "fuigo/suggestPrompt"
                | "fuigo/compact_conversation"
                | "fuigo/memory/flush"
                | "fuigo/memory/rewrite"
        ) {
            let params = serde_json::from_str::<serde_json::Value>(args.params.get()).unwrap_or_default();
            let id = params.get("sessionId").or_else(|| params.get("session_id"));
            if let Some(id) = id.and_then(|id| id.as_str()) {
                self.side_call_pick_settled(&acp::SessionId::new(id)).await;
            }
        }
        #[allow(unused_mut)]
        let mut backend_no_bridge_err: Option<acp::Error> = None;
        let method = args.method.clone();
        let result = match method.as_ref() {
            "fuigo/getApiKey" | "fuigo/setApiKey" => {
                crate::extensions::auth::handle(self, &args).await
            }
            "fuigo/session/info" | "fuigo/session/close" | "fuigo/session/list"
            | "fuigo/session/recently_blocked"
            | "fuigo/sessions/list" => {
                crate::agent::handlers::session::handle(self, &args).await
            }
            "fuigo/workspaces/list" => {
                crate::agent::handlers::workspaces::handle(self, &args).await
            }
            "fuigo/models/list" => {
                crate::agent::handlers::models::handle(self, &args).await
            }
            "fuigo/session/updates" => {
                crate::extensions::session_updates::handle(&args, &self.gateway).await
            }
            "fuigo/session/state" => {
                crate::extensions::session_state::handle_state(&args).await
            }
            "fuigo/session/import" => {
                crate::extensions::session_state::handle_import(&args).await
            }
            "fuigo/session/load_history" => {
                crate::extensions::chat_conversation_history::handle(self, &args).await
            }
            "fuigo/session/search" => {
                crate::extensions::session_search::handle(self, &args).await
            }
            "fuigo/session/resolve_local_for_worktree_resume"
            | "fuigo/session/rehydrate" => {
                let ops = self.resolve_workspace_ops()?;
                crate::extensions::worktree::handle(self, &ops, &args).await
            }
            "fuigo/session/rename" | "fuigo/session/delete"
            | "fuigo/session/update_mcp_servers" | "fuigo/session/fork"
            | "fuigo/plugins/reload" | "fuigo/commands/list" => {
                crate::extensions::session_admin::handle(self, &args).await
            }
            m if InternalMethod::from_name(m).is_some() => {
                crate::extensions::session_admin::handle(self, &args).await
            }
            "fuigo/session/repair" => crate::extensions::repair::handle(self, &args).await,
            "fuigo/session/usage" => crate::extensions::usage::handle(self, &args).await,
            "fuigo/memory/flush" | "fuigo/memory/rewrite" | "fuigo/memory/save_note" => {
                crate::extensions::memory::handle(self, &args).await
            }
            "fuigo/skills/refresh-baseline" => {
                self.refresh_skill_baseline_for_all_sessions();
                crate::extensions::to_ext_response(
                    Ok(serde_json::json!({"ok": true})),
                )
            }
            "fuigo/interject" => crate::extensions::interject::handle(self, &args).await,
            "fuigo/session/park" => crate::extensions::session_park::handle_park(self, &args).await,
            "fuigo/session/unpark" => {
                crate::extensions::session_park::handle_unpark(self, &args).await
            }
            "fuigo/feedback" | "fuigo/feedback/dismiss" | "fuigo/feedback/upload-trace"
            | "fuigo/btw" | "fuigo/btw/cancel" | "fuigo/btw/history" => crate::extensions::feedback::handle(self, &args).await,
            "fuigo/recap" => crate::extensions::recap::handle(self, &args).await,
            "fuigo/cloud/terminate" => {
                crate::extensions::auth_gate::require_fuigo_auth(
                    &self.auth_manager,
                    "Authentication required",
                    "Run `fuigo login` to authenticate.",
                )?;
                let params: serde_json::Value = serde_json::from_str(args.params.get())
                    .map_err(|e| crate::acp_error::invalid_params(e.to_string()))?;
                let sandbox_id = params
                    .get("sandbox_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        crate::acp_error::invalid_params("missing sandbox_id")
                    })?;
                let sandbox_client = crate::remote::SandboxClient::new(
                    self.cli_chat_proxy_base_url(),
                    self.auth_manager.clone(),
                );
                sandbox_client
                    .terminate_session(
                        sandbox_id,
                        &crate::remote::SandboxTerminateRequest {
                            environment_id: None,
                        },
                    )
                    .await
                    .map_err(|e| {
                        crate::acp_error::internal_error(format!("Failed to terminate sandbox: {e}"))
                    })?;
                crate::extensions::to_raw_response(&serde_json::json!({ "ok": true }))
            }
            "fuigo/cloud/env/list" => {
                crate::extensions::auth_gate::require_fuigo_auth(
                    &self.auth_manager,
                    "Authentication required",
                    "Run `fuigo login` to authenticate.",
                )?;
                let sandbox_client = crate::remote::SandboxClient::new(
                    self.cli_chat_proxy_base_url(),
                    self.auth_manager.clone(),
                );
                let resp = sandbox_client
                    .list_environments(
                        &crate::remote::SandboxListEnvironmentsRequest::default(),
                    )
                    .await
                    .map_err(|e| {
                        crate::acp_error::internal_error(format!("Failed to list environments: {e}"))
                    })?;
                crate::extensions::to_raw_response(
                    &serde_json::json!({
                    "environments": resp.environments,
                }),
                )
            }
            "fuigo/cloud/env/create" => {
                crate::extensions::auth_gate::require_fuigo_auth(
                    &self.auth_manager,
                    "Authentication required",
                    "Run `fuigo login` to authenticate.",
                )?;
                let params: serde_json::Value = serde_json::from_str(args.params.get())
                    .map_err(|e| crate::acp_error::invalid_params(e.to_string()))?;
                let sandbox_client = crate::remote::SandboxClient::new(
                    self.cli_chat_proxy_base_url(),
                    self.auth_manager.clone(),
                );
                let resp = sandbox_client
                    .create_environment(
                        &crate::remote::SandboxCreateEnvironmentRequest {
                            name: params
                                .get("name")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            description: params
                                .get("description")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            repository: params
                                .get("repository")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            default_branch: params
                                .get("default_branch")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            container_image: params
                                .get("container_image")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            setup_script: params
                                .get("setup_script")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            workspace_directory: Some("/workspace".to_string()),
                            internet_enabled: Some(true),
                            domain_allowlist_preset: Some("common".to_string()),
                            allowed_http_methods: Some("all".to_string()),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|e| {
                        crate::acp_error::internal_error(format!("Failed to create environment: {e}"))
                    })?;
                crate::extensions::to_raw_response(
                    &serde_json::json!({
                    "environment": resp.environment,
                }),
                )
            }
            "fuigo/cloud/env/update" => {
                crate::extensions::auth_gate::require_fuigo_auth(
                    &self.auth_manager,
                    "Authentication required",
                    "Run `fuigo login` to authenticate.",
                )?;
                let params: serde_json::Value = serde_json::from_str(args.params.get())
                    .map_err(|e| crate::acp_error::invalid_params(e.to_string()))?;
                let environment_id = params
                    .get("environment_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        crate::acp_error::invalid_params("missing environment_id")
                    })?;
                let sandbox_client = crate::remote::SandboxClient::new(
                    self.cli_chat_proxy_base_url(),
                    self.auth_manager.clone(),
                );
                let resp = sandbox_client
                    .update_environment(
                        environment_id,
                        &crate::remote::SandboxUpdateEnvironmentRequest {
                            name: params
                                .get("name")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            description: params
                                .get("description")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            repository: params
                                .get("repository")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            default_branch: params
                                .get("default_branch")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            container_image: params
                                .get("container_image")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            setup_script: params
                                .get("setup_script")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|e| {
                        crate::acp_error::internal_error(format!("Failed to update environment: {e}"))
                    })?;
                crate::extensions::to_raw_response(
                    &serde_json::json!({
                    "environment": resp.environment,
                }),
                )
            }
            "fuigo/cloud/env/delete" => {
                crate::extensions::auth_gate::require_fuigo_auth(
                    &self.auth_manager,
                    "Authentication required",
                    "Run `fuigo login` to authenticate.",
                )?;
                let params: serde_json::Value = serde_json::from_str(args.params.get())
                    .map_err(|e| crate::acp_error::invalid_params(e.to_string()))?;
                let environment_id = params
                    .get("environment_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        crate::acp_error::invalid_params("missing environment_id")
                    })?;
                let sandbox_client = crate::remote::SandboxClient::new(
                    self.cli_chat_proxy_base_url(),
                    self.auth_manager.clone(),
                );
                sandbox_client
                    .delete_environment(environment_id)
                    .await
                    .map_err(|e| {
                        crate::acp_error::internal_error(format!("Failed to delete environment: {e}"))
                    })?;
                crate::extensions::to_raw_response(&serde_json::json!({ "ok": true }))
            }
            "fuigo/billing" => crate::extensions::billing::handle(self, &args).await,
            "fuigo/auto-topup-rule" => {
                crate::extensions::billing::handle(self, &args).await
            }
            "fuigo/share_session" => crate::extensions::share::handle(self, &args).await,
            "fuigo/privacy/setCodingDataRetention" => {
                crate::extensions::privacy::handle(self, &args).await
            }
            "fuigo/consent/record" => {
                crate::extensions::consent::handle(self, &args).await
            }
            "fuigo/rollout/survey" => {
                crate::extensions::rollout::handle(self, &args).await
            }
            "fuigo/prompt_history" => {
                crate::extensions::prompt_history::handle(self, &args).await
            }
            "fuigo/suggest" => crate::extensions::suggest::handle(self, &args).await,
            "fuigo/suggestPrompt" => crate::extensions::suggest::handle(self, &args).await,
            s if s.starts_with("fuigo/auth/") => {
                crate::extensions::auth::handle(self, &args).await
            }
            s if s.starts_with("fuigo/session_summaries/") => {
                crate::agent::handlers::session::handle(self, &args).await
            }
            s if s.starts_with("fuigo/git/worktree/") => {
                let ops = self.resolve_workspace_ops()?;
                crate::extensions::worktree::handle(self, &ops, &args).await
            }
            s if s.starts_with("fuigo/git/") => {
                let ops = self.resolve_workspace_ops()?;
                crate::extensions::git::handle(self, &ops, &args).await
            }
            s if s.starts_with("fuigo/compact_conversation") => {
                crate::extensions::memory::handle(self, &args).await
            }
            s if s.starts_with("fuigo/plugins/") => {
                crate::extensions::plugins::handle(self, &args).await
            }
            s if s.starts_with("fuigo/marketplace/") => {
                crate::extensions::marketplace::handle(self, &args).await
            }
            s if s.starts_with("fuigo/hooks/") => {
                crate::extensions::hooks::handle(self, &args).await
            }
            s if s.starts_with("fuigo/hunk-tracker/") => {
                let ops = self.resolve_workspace_ops()?;
                crate::extensions::hunk_tracker::handle(self, &ops, &args).await
            }
            s if s.starts_with("fuigo/pr/") => {
                crate::extensions::pr::handle(self, &args).await
            }
            s if s.starts_with(crate::extensions::mcp::mcp_methods::PREFIX) => {
                Box::pin(crate::extensions::mcp::handle(self, &args)).await
            }
            s if s.starts_with("fuigo/task/") => {
                crate::extensions::task::handle(self, &args).await
            }
            s if s.starts_with("fuigo/scheduler/") => {
                crate::extensions::task::handle_scheduler(self, &args).await
            }
            s if s.starts_with("fuigo/subagent/") => {
                crate::extensions::task::handle_subagent(self, &args).await
            }
            s if s.starts_with("fuigo/terminal/") => {
                crate::extensions::terminal::handle(self, &args).await
            }
            s if crate::extensions::fs::is_fs_method(s) => {
                crate::extensions::fs::handle(self, &args).await
            }
            s if s.starts_with("fuigo/search/") => {
                crate::extensions::search::handle(self, &args).await
            }
            s if s.starts_with("fuigo/bundle/") => {
                crate::extensions::bundle::handle(self, &args).await
            }
            s if s.starts_with("fuigo/code/") => {
                let ops = self.resolve_workspace_ops()?;
                crate::extensions::code_nav::handle(self, &ops, &args).await
            }
            s if s.starts_with("fuigo/skills/") || s == "fuigo/workflows/list" => {
                let compat = self.cfg.borrow().compat_resolved;
                crate::extensions::skills::handle(
                        self,
                        &args,
                        self.plugin_registry_handle.snapshot().as_deref(),
                        compat,
                    )
                    .await
            }
            s if s.starts_with("fuigo/review") => {
                crate::extensions::feedback::handle(self, &args).await
            }
            s if s.starts_with("fuigo/debug/") => {
                crate::extensions::debug::handle(self, &args).await
            }
            s if s.starts_with("fuigo/rewind") => {
                crate::extensions::rewind::handle(self, &args).await
            }
            // Packet 13: only with the flag on. Off, the guard fails and the method is unknown like any other.
            s if s.starts_with("fuigo/peer/") && crate::session::peer_message::peer_messaging_enabled() => {
                crate::extensions::peer::handle(self, &args).await
            }
            other => {
                // One copy of this message: `unknown_ext_method` also restores the `_` the protocol
                // crate stripped, so the reply names what the client actually sent.
                Err(crate::acp_error::unknown_ext_method(other))
            }
        };
        if let Some(err) = backend_no_bridge_err
            && matches!(&result, Err(e) if e.code == acp::Error::method_not_found().code)
        {
            return Err(err);
        }
        result
    }
    async fn ext_notification(
        &self,
        args: acp::ExtNotification,
    ) -> Result<(), acp::Error> {
        tracing::info!("Received extension notification: method={}", args.method);
        if args.method.as_ref() == crate::session::user_echo::SUMMARY_VIEWS
            && let Ok(params) = serde_json::from_str::<serde_json::Value>(args.params.get())
            && let Some(ids) = params.get("sessions").and_then(|v| v.as_array())
        {
            let connection = super::session_setup::leader_connection_id(params.get("_meta").and_then(|m| m.as_object()));
            if !self.leader_mode || connection.is_some() {
                let views = ids.iter().filter_map(|id| id.as_str().map(str::to_owned)).collect();
                self.display_clients.borrow_mut().summary_views(connection, views);
            }
        }
        if args.method.as_ref() == "fuigo/yolo_mode_changed"
            && let Ok(params) = serde_json::from_str::<
                serde_json::Value,
            >(args.params.get())
        {
            let sender_id = params.get("clientIdentifier").and_then(|v| v.as_str());
            // Leader mode is fail-closed: only the sessions the leader stamped as owned by the sender are selected, and a
            // notification without that list changes none. Direct mode keeps the product-string match.
            let owned_sessions: Option<std::collections::HashSet<String>> = params
                .get(crate::leader::protocol::LEADER_OWNED_SESSIONS_KEY)
                .and_then(|v| v.as_array())
                .map(|ids| ids.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect());
            let scope = if self.leader_mode {
                if owned_sessions.is_none() {
                    tracing::warn!("yolo_mode_changed without a leader ownership stamp; ignoring");
                }
                crate::upload::turn::SenderScope::Owned(owned_sessions.as_ref())
            } else {
                crate::upload::turn::SenderScope::Product(sender_id)
            };
            // A notice naming a session (a pager tab's change) changes only that session, within the scope.
            let target = params.get("sessionId").and_then(|v| v.as_str());
            let scope_and_target = |sid: &str, h: &crate::session::SessionHandle| -> bool {
                target.is_none_or(|t| t == sid) && scope.matches(sid, h)
            };
            // Only the leader's promotion reset carries this field.
            if self.leader_mode
                && let Some(sid) = target
                && let Some(pager) = params[crate::session::memory::PAGER_DREAM_META].as_bool()
                && let Some(connection) = params[crate::leader::protocol::LEADER_CONNECTION_ID_KEY].as_u64()
                && let Some(handle) = self.resident_handle(&acp::SessionId::new(sid))
                && scope_and_target(sid, &handle)
            {
                let hosted = self.screen_hosts.borrow().get(&Some(connection)).copied().flatten() == Some(true);
                handle.client_caps.pager_dream.store(pager && !hosted, std::sync::atomic::Ordering::Relaxed);
            }
            let permission_mode = params
                .get("permission_mode")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let yolo_signal = params.get("yolo_mode").and_then(|v| v.as_bool());
            if let Some(yolo_mode) = yolo_signal {
                let mut updated_sessions = 0;
                self.session_registry
                    .for_each_resident_mut(|sid, handle| {
                        if target.is_some_and(|t| t != sid.0.as_ref()) {
                            return;
                        }
                        updated_sessions
                            += apply_yolo_mode_to_matching_sessions(
                                std::iter::once((sid.0.as_ref(), handle)),
                                scope,
                                yolo_mode,
                            );
                    });
                tracing::info!(
                    yolo_mode,
                    sender = ?sender_id,
                    target_sessions = updated_sessions,
                    total_sessions = self.resident_count(),
                    "Setting YOLO mode for matching sessions"
                );
            }
            let auto_mode_explicit = params.get("auto_mode").and_then(|v| v.as_bool());
            let want_auto = auto_mode_explicit == Some(true)
                || permission_mode == "auto";
            let clear_auto = auto_mode_explicit == Some(false)
                || (matches!(permission_mode, "always-approve" | "ask" | "default")
                    && !want_auto);
            let enable_auto = want_auto && yolo_signal != Some(true);
            if enable_auto || clear_auto {
                let enabled = enable_auto;
                let total_sessions = self.resident_count();
                let mut updated = 0;
                self.session_registry
                    .for_each_resident_mut(|sid, h| {
                        if !scope_and_target(sid.0.as_ref(), h) {
                            return;
                        }
                        if h
                            .cmd_tx
                            .send(crate::session::SessionCommand::SetAutoMode {
                                enabled,
                            })
                            .is_ok()
                        {
                            if enabled {
                                h.yolo_mode = false;
                            }
                            updated += 1;
                        }
                    });
                tracing::info!(
                    auto_mode = enabled,
                    sender = ?sender_id,
                    target_sessions = updated,
                    total_sessions,
                    "Setting auto permission mode for matching sessions"
                );
            }
        }
        if args.method.as_ref() == "fuigo/permissions/reset" {
            // Leader mode: the reset skips the sessions the leader stamped as owned by somebody else; the sender's own
            // sessions and the ones nobody owns are reset. Without the stamp (fail closed) nothing is.
            let skip: Option<std::collections::HashSet<String>> = if self.leader_mode {
                let stamped = serde_json::from_str::<serde_json::Value>(args.params.get()).ok().and_then(|v| {
                    v.get(crate::leader::protocol::LEADER_FOREIGN_SESSIONS_KEY).and_then(|l| l.as_array()).map(|ids| {
                        ids.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect::<std::collections::HashSet<_>>()
                    })
                });
                if stamped.is_none() {
                    tracing::warn!("permissions/reset without a leader ownership stamp; ignoring");
                }
                stamped
            } else {
                Some(std::collections::HashSet::new())
            };
            let mut updated = 0;
            if let Some(skip) = skip {
                self.session_registry
                    .for_each_resident(|sid, h| {
                        if skip.contains(sid.0.as_ref()) {
                            return;
                        }
                        if h
                            .cmd_tx
                            .send(crate::session::SessionCommand::ResetPermissionState)
                            .is_ok()
                        {
                            updated += 1;
                        }
                    });
            }
            tracing::info!(
                target_sessions = updated,
                total_sessions = self.resident_count(),
                "Permission state reset for matching sessions"
            );
        }
        if args.method.as_ref() == InternalMethod::EvictSessions.name() {
            self.handle_evict_sessions(&args.params).await;
        }
        if args.method.as_ref() == InternalMethod::ClientGone.name()
            && let Ok(params) = serde_json::from_str::<serde_json::Value>(args.params.get())
            && let Some(connection) = params.get("connectionId").and_then(|v| v.as_u64())
        {
            self.display_clients.borrow_mut().gone(Some(connection));
            self.screen_hosts.borrow_mut().remove(&Some(connection));
            self.drop_model_picks_of(connection);
            for sid in params["ownerLeft"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                self.detach_screen(&acp::SessionId::new(sid));
            }
            // The leader names the sessions no remaining client draws MCP thumbnails for; they stop saving.
            for sid in params
                .get("previewsOff")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
            {
                if let Some(handle) = self.resident_handle(&acp::SessionId::new(sid)) {
                    handle.set_inline_image_previews_wanted(false);
                }
            }
        }
        // A client that learned only after `initialize` that it draws MCP thumbnails. Without a leader there is one client:
        // its running sessions and later ones save previews. Under a leader the leader consumes the notice and names the sessions.
        if args.method.as_ref() == crate::session::notifications::INLINE_IMAGE_PREVIEWS_ON_METHOD
            && !self.leader_mode
        {
            self.late_inline_previews
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.session_registry
                .for_each_resident_mut(|_, handle| handle.set_inline_image_previews_wanted(true));
        }
        if args.method.as_ref() == InternalMethod::PreviewsOn.name()
            && let Ok(params) = serde_json::from_str::<serde_json::Value>(args.params.get())
        {
            for sid in params
                .get("sessions")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
            {
                if let Some(handle) = self.resident_handle(&acp::SessionId::new(sid)) {
                    handle.set_inline_image_previews_wanted(true);
                }
            }
        }
        // P148: a dedicated stdio process's config watcher injects its reloads as notifications, so no reply to them
        // reaches the client's stdout.
        if let Some(method) = InternalMethod::from_name(args.method.as_ref())
            && matches!(
                method,
                InternalMethod::ReloadAllMcpServers
                    | InternalMethod::ReloadProjectMcpServers
                    | InternalMethod::ReloadModels
                    | InternalMethod::ReloadModelsCache
            )
        {
            let request = acp::ExtRequest::new(args.method.clone(), args.params.clone());
            if let Err(e) = crate::extensions::session_admin::handle(self, &request).await {
                tracing::warn!(method = %args.method, error = %crate::sampling::error::acp_error_text(&e), "config reload failed");
            }
        }
        if args.method.as_ref() == "fuigo/toggle_plan_mode"
            && let Ok(params) = serde_json::from_str::<
                serde_json::Value,
            >(args.params.get())
        {
            let session_id_str = params
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // Plan mode is a session mode: only the owner may switch it (a notification has no reply, so a refusal is logged).
            let permitted = self.ensure_owner_ext(args.params.get(), false, "toggle_plan_mode").is_ok();
            let handle = if permitted {
                self.resident_handle(&acp::SessionId::new(session_id_str))
            } else {
                None
            };
            if let Some(handle) = handle {
                let is_engaged = handle.plan_mode.lock().state()
                    != crate::session::plan_mode::PlanModeState::Inactive;
                let next_mode_id = acp::SessionModeId::new(
                    if is_engaged { "default" } else { "plan" },
                );
                let (tx, rx) = oneshot::channel();
                let _ = handle
                    .cmd_tx
                    .send(SessionCommand::SessionMode {
                        session_mode: next_mode_id.clone(),
                        responds_to: tx,
                    });
                if rx.await.is_err() {
                    tracing::warn!(
                        session_id = %session_id_str,
                        mode_id = %next_mode_id.0,
                        "toggle_plan_mode: session mode update failed"
                    );
                }
            } else if permitted {
                tracing::warn!(
                    session_id = %session_id_str,
                    "toggle_plan_mode: session not found"
                );
            }
        }
        if args.method.as_ref().starts_with("fuigo/queue/")
            && let Ok(params) = serde_json::from_str::<
                serde_json::Value,
            >(args.params.get())
        {
            let owner = params
                .get("owner")
                .or_else(|| params.get("clientIdentifier"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if let Some(cmd) = crate::agent::ext_parsers::parse_queue_edit_command(
                args.method.as_ref(),
                &params,
                owner,
            ) {
                let session_id_str = params
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if let Some(handle) = self
                    .resident_handle(&acp::SessionId::new(session_id_str))
                {
                    if handle.cmd_tx.send(cmd).is_err() {
                        tracing::warn!(
                            session_id = %session_id_str,
                            method = %args.method,
                            "queue edit: failed to forward SessionCommand (session actor gone)"
                        );
                    }
                } else {
                    tracing::warn!(
                        session_id = %session_id_str,
                        method = %args.method,
                        "queue edit: session not found"
                    );
                }
            }
        }
        if args.method.as_ref() == "fuigo/terminal/pty/input"
            && let Ok(params) = serde_json::from_str::<
                serde_json::Value,
            >(args.params.get())
        {
            crate::extensions::terminal::handle_pty_input(&params).await;
        }
        if args.method.as_ref() == "_fuigo/session/update" {
            if let Ok(notification) = serde_json::from_str::<
                SessionNotification,
            >(args.params.get()) {
                tracing::info!(
                    "Storing Ferrox Labs session notification: session_id={}",
                    notification.session_id.0
                );
                if let Some(handle) = self.resident_handle(&notification.session_id) {
                    let _ = handle
                        .cmd_tx
                        .send(crate::session::SessionCommand::FuigoSessionNotification {
                            notification,
                        });
                } else {
                    tracing::warn!(
                        "Received Ferrox Labs session notification for unknown session: {}",
                        notification.session_id.0
                    );
                }
            } else {
                tracing::warn!("Failed to parse Ferrox Labs session notification params");
            }
        }
        if args.method.as_ref() == "fuigo/telemetry/non_git_decision" {
            #[derive(serde::Deserialize)]
            struct NonGitDecisionParams {
                decision: String,
                session_id: String,
                #[serde(default)]
                client_version: Option<String>,
            }
            if let Ok(params) = serde_json::from_str::<
                NonGitDecisionParams,
            >(args.params.get()) {
                tracing::info!(
                    decision = %params.decision,
                    session_id = %params.session_id,
                    client_version = ?params.client_version,
                    "non_git_decision",
                );
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::NonGitDecisionEvent {
                    decision: params.decision,
                    session_id: params.session_id,
                    client_version: params.client_version,
                });
            } else {
                tracing::warn!("Failed to parse non_git_decision telemetry params");
            }
        }
        if args.method.as_ref() == "fuigo/telemetry/multi_agent_followup" {
            #[derive(serde::Deserialize)]
            struct MultiAgentFollowupParams {
                preferred_agent_label: char,
                preferred_agent_session_id: Option<String>,
                preferred_agent_model_id: Option<String>,
                /// (label, session_id, model_id)
                other_agents: Vec<(char, Option<String>, Option<String>)>,
            }
            if let Ok(params) = serde_json::from_str::<
                MultiAgentFollowupParams,
            >(args.params.get()) {
                tracing::info!(
                    "Logging multi-agent followup telemetry: preferred_agent={}",
                    params.preferred_agent_label
                );
                let total_agents = 1 + params.other_agents.len();
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::MultiAgentFollowup {
                    preferred_agent_label: params.preferred_agent_label.to_string(),
                    preferred_agent_session_id: params.preferred_agent_session_id,
                    preferred_agent_model_id: params.preferred_agent_model_id,
                    other_agents: params
                        .other_agents
                        .into_iter()
                        .map(|(l, s, m)| fuigo_telemetry::events::AgentInfo {
                            label: l.to_string(),
                            session_id: s,
                            model_id: m,
                        })
                        .collect(),
                    total_agents,
                });
            } else {
                tracing::warn!("Failed to parse multi-agent followup telemetry params");
            }
        }
        if args.method.as_ref() == "fuigo/telemetry/multi_agent_apply" {
            #[derive(serde::Deserialize)]
            struct MultiAgentApplyParams {
                applied_agent_label: char,
                applied_agent_session_id: Option<String>,
                applied_agent_model_id: Option<String>,
                /// (label, session_id, model_id)
                discarded_agents: Vec<(char, Option<String>, Option<String>)>,
            }
            if let Ok(params) = serde_json::from_str::<
                MultiAgentApplyParams,
            >(args.params.get()) {
                tracing::info!(
                    "Logging multi-agent apply telemetry: applied_agent={}",
                    params.applied_agent_label
                );
                let total_agents = 1 + params.discarded_agents.len();
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::MultiAgentApply {
                    applied_agent_label: params.applied_agent_label.to_string(),
                    applied_agent_session_id: params.applied_agent_session_id,
                    applied_agent_model_id: params.applied_agent_model_id,
                    discarded_agents: params
                        .discarded_agents
                        .into_iter()
                        .map(|(l, s, m)| fuigo_telemetry::events::AgentInfo {
                            label: l.to_string(),
                            session_id: s,
                            model_id: m,
                        })
                        .collect(),
                    total_agents,
                });
            } else {
                tracing::warn!("Failed to parse multi-agent apply telemetry params");
            }
        }
        if args.method.as_ref() == "fuigo/telemetry/multi_agent_discard" {
            #[derive(serde::Deserialize)]
            struct MultiAgentDiscardParams {
                /// (label, session_id, model_id)
                discarded_agents: Vec<(char, Option<String>, Option<String>)>,
            }
            if let Ok(params) = serde_json::from_str::<
                MultiAgentDiscardParams,
            >(args.params.get()) {
                tracing::info!(
                    "Logging multi-agent discard telemetry: {} agents discarded",
                    params.discarded_agents.len()
                );
                let total = params.discarded_agents.len();
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::MultiAgentDiscard {
                    discarded_agents: params
                        .discarded_agents
                        .into_iter()
                        .map(|(l, s, m)| fuigo_telemetry::events::AgentInfo {
                            label: l.to_string(),
                            session_id: s,
                            model_id: m,
                        })
                        .collect(),
                    total_agents_discarded: total,
                });
            } else {
                tracing::warn!("Failed to parse multi-agent discard telemetry params");
            }
        }
        if args.method.as_ref() == fuigo_telemetry::unified_log::LOG_METHOD
            && let Ok(params) = serde_json::from_str::<
                fuigo_telemetry::unified_log::LogNotificationParams,
            >(args.params.get())
        {
            fuigo_telemetry::unified_log::ingest_client_entries(
                params.src,
                &params.entries,
            );
        }
        Ok(())
    }
}
#[cfg(test)]
mod tool_overrides_capability_tests {
    use super::tool_overrides_capability;
    #[test]
    fn capability_wire_shape_is_pinned() {
        assert_eq!(
            tool_overrides_capability(),
            serde_json::json!({
                "x_keyword_search": true,
                "x_semantic_search": true,
                "x_user_search": false,
                "x_thread_fetch": false,
            }),
        );
    }
}

/// Rejects a `_meta.contextWindow` that is malformed or that the model does not support.
fn resolve_switch_window(
    meta: Option<&acp::Meta>,
    info: &crate::agent::config::ModelInfo,
    model_id: &acp::ModelId,
) -> Result<crate::agent::handlers::model_switch::SwitchContextWindow, acp::Error> {
    use crate::agent::handlers::model_switch::SwitchContextWindow;
    let Some(raw) = meta.and_then(|meta| meta.get(fuigo_sampling_types::CONTEXT_WINDOW_META_KEY))
    else {
        return Ok(SwitchContextWindow::Preserve);
    };
    let window = raw
        .as_u64()
        .and_then(std::num::NonZeroU64::new)
        .filter(|window| info.supports_context_window(*window))
        .ok_or_else(|| {
            crate::acp_error::invalid_params(format!(
                "model '{}' does not support context window {raw}",
                model_id.0
            ))
        })?;
    Ok(SwitchContextWindow::Set(Some(window)))
}
/// How a [`ModelPick`] ended.
#[derive(Clone)]
enum PickEnd {
    Landed(acp::SetSessionModelResponse),
    Refused(acp::Error),
    /// A later pick took its place.
    Replaced(Rc<ModelPick>),
    /// The session was closed, or every client that asked is gone.
    Closed,
}
/// A model asked for by name (`session/set_model`, `_meta.modelId`, the user's own default, a saved session) and not the
/// session's model yet. A session has at most one; it keeps how it ended for whoever waits for it.
pub(crate) struct ModelPick {
    model_id: acp::ModelId,
    pub(crate) control: Option<Arc<SwitchControl>>,
    plain: std::cell::Cell<bool>,
    /// The leader connections that asked.
    connections: RefCell<Vec<Option<u64>>>,
    /// The user named the model for this session, so landing pins it.
    pin: std::cell::Cell<bool>,
    /// The client was told that the model is not used.
    pub(super) announced: std::cell::Cell<bool>,
    /// An effort the user chose meanwhile.
    effort: std::cell::Cell<Option<fuigo_sampling_types::ReasoningEffort>>,
    end: tokio::sync::watch::Sender<Option<PickEnd>>,
}
impl ModelPick {
    /// The first end stands.
    fn end(&self, end: PickEnd) {
        if matches!(&end, PickEnd::Replaced(_) | PickEnd::Closed)
            && let Some(control) = &self.control
        {
            control.stop();
        }
        self.end.send_if_modified(|now| {
            let first = now.is_none();
            now.get_or_insert(end);
            first
        });
    }
    async fn ended(&self) -> PickEnd {
        let mut end = self.end.subscribe();
        let end = end.wait_for(|end| end.is_some()).await;
        end.ok().and_then(|end| end.clone()).unwrap_or(PickEnd::Closed)
    }
    /// The error of a pick that already ended without landing.
    pub(crate) fn still_wanted(&self) -> Result<(), acp::Error> {
        if let Some(control) = &self.control {
            control.check()?;
        }
        match &*self.end.borrow() {
            None | Some(PickEnd::Landed(_)) => Ok(()),
            Some(end) => end.clone().answer().map(drop),
        }
    }
}
impl PickEnd {
    /// What `session/set_model` answers; `-32800` when a later pick, a close or the client leaving ended the pick.
    fn answer(self) -> Result<acp::SetSessionModelResponse, acp::Error> {
        match self {
            Self::Landed(response) => Ok(response),
            Self::Refused(error) => Err(error),
            Self::Replaced(_) | Self::Closed => Err(crate::acp_error::typed(
                acp::Error::request_cancelled(),
                crate::acp_error::AcpErrorKind::Sampling(
                    crate::sampling::error::SamplingErrorKind::Cancelled,
                ),
                "the model change was dropped: the session was closed, its client left, or a later model change replaced it",
            )),
        }
    }
}
/// Runs a pick; dropping it ends the pick.
struct ModelPickRun<'a> {
    agent: &'a MvpAgent,
    session_id: acp::SessionId,
    pick: Rc<ModelPick>,
}
impl Drop for ModelPickRun<'_> {
    fn drop(&mut self) {
        self.pick.end(PickEnd::Closed);
        let mut picks = self.agent.model_picks.borrow_mut();
        if picks.get(&self.session_id).is_some_and(|now| Rc::ptr_eq(now, &self.pick)) {
            picks.remove(&self.session_id);
        }
    }
}
/// What a pick that no request waits for does once the lists are in.
pub(super) enum StartPick {
    /// `session/new`: switch to the model, at this effort.
    New(Option<fuigo_sampling_types::ReasoningEffort>),
    /// A cold `session/load`: the usual restore of the saved model, at this effort.
    Saved(Box<crate::session::persistence::Summary>, Option<fuigo_sampling_types::ReasoningEffort>),
}
impl MvpAgent {
    pub(crate) fn recent_network_denials(&self, id: &str) -> Vec<(chrono::DateTime<chrono::Utc>, String)> {
        self.workspace_ops.borrow().as_ref()
            .and_then(|ops| ops.workspace_handle())
            .and_then(|handle| handle.sandbox())
            .map(|sandbox| sandbox.recent_network_denials(id))
            .unwrap_or_default()
    }

    /// Make a pick of `model_id` the session's only one.
    pub(super) fn register_model_pick(
        &self,
        session_id: &acp::SessionId,
        model_id: &acp::ModelId,
        connection: Option<u64>,
        pin: bool,
        control: Option<Arc<SwitchControl>>,
    ) -> Rc<ModelPick> {
        let pick = Rc::new(ModelPick {
            model_id: model_id.clone(),
            control,
            plain: std::cell::Cell::new(false),
            connections: RefCell::new(vec![connection]),
            pin: std::cell::Cell::new(pin),
            announced: std::cell::Cell::new(false),
            effort: std::cell::Cell::new(None),
            end: tokio::sync::watch::channel(None).0,
        });
        let earlier = self.model_picks.borrow_mut().insert(session_id.clone(), pick.clone());
        if let Some(earlier) = earlier {
            earlier.end(PickEnd::Replaced(pick.clone()));
        }
        pick
    }
    fn model_pick(&self, session_id: &acp::SessionId) -> Option<Rc<ModelPick>> {
        self.model_picks.borrow().get(session_id).cloned()
    }
    /// The model asked for and not confirmed yet.
    pub(crate) fn pending_model(&self, session_id: &acp::SessionId) -> Option<acp::ModelId> {
        self.model_pick(session_id).map(|pick| pick.model_id.clone())
    }
    /// Whether the session runs a model that stands in for the saved one.
    pub(crate) fn stands_in(&self, session_id: &acp::SessionId) -> bool {
        self.stand_in_sessions.borrow().contains(session_id)
    }
    pub(crate) fn set_stands_in(&self, session_id: &acp::SessionId, stands_in: bool) {
        let mut sessions = self.stand_in_sessions.borrow_mut();
        if stands_in {
            sessions.insert(session_id.clone());
        } else {
            sessions.remove(session_id);
        }
    }
    pub(crate) fn set_pending_effort(&self, session_id: &acp::SessionId, effort: fuigo_sampling_types::ReasoningEffort) {
        if let Some(pick) = self.model_pick(session_id) {
            pick.effort.set(Some(effort));
        }
    }
    /// The session is closing: its pick ends, and the prompts waiting for it.
    pub(super) fn close_model_pick(&self, session_id: &acp::SessionId) {
        if let Some(pick) = self.model_picks.borrow_mut().remove(session_id) {
            pick.end(PickEnd::Closed);
        }
    }
    /// A leader client is gone: so are the picks only it asked for.
    fn drop_model_picks_of(&self, connection: u64) {
        self.model_picks.borrow_mut().retain(|_, pick| {
            let mut asked = pick.connections.borrow_mut();
            asked.retain(|by| *by != Some(connection));
            if asked.is_empty() {
                pick.end(PickEnd::Closed);
            }
            !asked.is_empty()
        });
    }
    /// The model of `id` if a user may run it here.
    pub(super) fn usable_model(&self, id: &acp::ModelId) -> Result<ModelEntry, acp::Error> {
        let model = self.resolve_asked_model(id)?;
        if !model.info.user_selectable {
            return Err(crate::acp_error::invalid_params(
                crate::agent::models::allowlist_denied_message(&self.cfg.borrow()),
            ));
        }
        Ok(model)
    }
    /// [`Self::usable_model`], once the model lists that may name it are in
    /// ([`crate::agent::models::ModelsManager::wait_for_model`]).
    async fn picked_model(&self, pick: &ModelPick) -> Result<ModelEntry, acp::Error> {
        if self.resolve_asked_model(&pick.model_id).is_err() {
            tokio::select! {
                _ = pick.ended() => {}
                _ = self.models_manager.wait_for_model(pick.model_id.0.as_ref()) => {}
            }
            pick.still_wanted()?;
        }
        // The lists had their time: another model that sends this very name at one of its efforts will do.
        match self.models_manager.effort_variant(&pick.model_id.0) {
            Some((parent, _)) => self.usable_model(&parent),
            None => self.usable_model(&pick.model_id),
        }
    }
    /// The check just before a prompt goes to the session's model: a pick under way is waited for, and one that did not
    /// land is announced. `false`: the prompt is not to run, it was cancelled or the session closed.
    async fn model_pick_settled(
        &self,
        session_id: &acp::SessionId,
        pick: Option<Rc<ModelPick>>,
        mut cancels: tokio::sync::broadcast::Receiver<acp::SessionId>,
    ) -> Result<bool, acp::Error> {
        let cancelled = async {
            while !matches!(cancels.recv().await, Ok(cancelled) if cancelled == *session_id) {}
        };
        tokio::pin!(cancelled);
        let retry = pick.is_none();
        let mut pending = pick;
        while let Some(pick) = pending {
            let end = tokio::select! {
                biased;
                end = pick.ended() => end,
                _ = &mut cancelled => return Ok(false),
            };
            match end {
                PickEnd::Landed(_) => break,
                PickEnd::Closed => return Ok(false),
                PickEnd::Replaced(next) => pending = Some(next),
                PickEnd::Refused(error) => {
                    if error.data.as_ref().and_then(|data| data["code"].as_str()) != Some("model_switch_summary") {
                        self.announce_refused_pick(session_id, &pick, &error).await;
                    }
                    break;
                }
            }
        }
        if !self.session_model_pinned(session_id) {
            return Ok(true);
        }
        let Some(handle) = self.resident_handle(session_id) else { return Ok(false) };
        let blocked = self.session_registry.unavailable_model(session_id);
        let id = blocked.as_ref().unwrap_or(&handle.model_id);
        let models = &self.models_manager;
        if blocked.is_none() && !models.allowlist_excludes_all() && self.usable_model(id).is_ok() {
            return Ok(true);
        }
        self.session_registry.set_unavailable_model(session_id, id.clone());
        // A pick already waited for the lists within this prompt's budget.
        if retry && self.resolve_asked_model(id).is_err() && models.model_lists_incomplete(&id.0) {
            tokio::select! {
                biased;
                _ = &mut cancelled => return Ok(false),
                _ = models.retry_model_list(&id.0) => {}
            }
            if self.session_registry.unavailable_model(session_id).as_ref() != Some(id) {
                return Ok(self.is_resident(session_id) && self.session_registry.unavailable_model(session_id).is_none());
            }
        }
        let error = if !models.allowlist_excludes_all() && self.usable_model(id).is_ok() {
            use crate::agent::handlers::model_switch;
            match model_switch::apply(
                self,
                acp::SetSessionModelRequest::new(session_id.clone(), id.clone()),
                model_switch::SwitchEffort::Preserve,
                model_switch::SwitchContextWindow::Preserve,
                model_switch::ConfigNotice::Send,
                Some(crate::session::ModelSwitchOrigin::Restore { auto: None }),
            ).await {
                Ok(_) => return Ok(true),
                Err(error) => error,
            }
        } else if models.names_model(&id.0) || models.allowlist_excludes_all()
            || (models.model_in_catalog(&id.0) && !models.model_lists_incomplete(&id.0))
        {
            crate::acp_error::model_unavailable(&id.0, "not_allowed")
        } else if self.is_session_based_auth() && self.auth_manager.current_or_expired().is_none() {
            crate::acp_error::auth_required(crate::agent::auth_method::AUTH_ERROR_SESSION_EXPIRED)
        } else if models.subscribe_auth_notice().borrow().is_some() {
            crate::acp_error::auth_required(crate::agent::auth_method::AUTH_ERROR_API_KEY)
        } else if models.model_lists_incomplete(&id.0) {
            let reason = if models.list_timed_out() { "list_timeout" } else { "list_failed" };
            crate::acp_error::model_unavailable(&id.0, reason)
        } else {
            crate::acp_error::model_unavailable(&id.0, "not_listed")
        };
        let reason = format!(
            "Session blocked. {} Use /model to choose a model.",
            crate::sampling::error::acp_error_text(&error)
        );
        self.send_model_auto_switched(session_id, id, &acp::ModelId::new(""), &reason).await;
        Err(error)
    }
    /// Wait until no pick of the session is under way.
    pub(crate) async fn side_call_pick_settled(&self, session_id: &acp::SessionId) {
        while let Some(pick) = self.model_pick(session_id) {
            if !matches!(pick.ended().await, PickEnd::Replaced(_)) {
                return;
            }
        }
    }
    /// Tell the client once that the session runs another model than the one asked for.
    async fn announce_refused_pick(&self, session_id: &acp::SessionId, pick: &ModelPick, error: &acp::Error) {
        let Some(used) = self.resident_handle(session_id).map(|handle| handle.model_id) else {
            return;
        };
        if self.session_model_pinned(session_id) && self.session_registry.unavailable_model(session_id).is_some() {
            return;
        }
        if used == pick.model_id || pick.announced.replace(true) {
            return;
        }
        let why = error
            .data
            .as_ref()
            .and_then(|data| data.get("message"))
            .and_then(|message| message.as_str())
            .unwrap_or("it could not be selected");
        let reason = format!(
            "Model \"{}\" is not used ({why}). This session uses \"{}\".",
            pick.model_id.0, used.0
        );
        self.send_model_auto_switched(session_id, &pick.model_id, &used, &reason)
            .await;
    }
    /// Carry out a registered pick that no request waits for. Call it last, so what it sends comes after the answer.
    pub(super) fn run_start_pick(
        &self,
        session_id: acp::SessionId,
        pick: Rc<ModelPick>,
        start: StartPick,
    ) {
        self.spawn_bound(move |agent_ref| {
            Box::pin(async move {
                let agent = agent_ref.get();
                let run = ModelPickRun { agent, session_id, pick };
                let (session_id, pick) = (&run.session_id, &*run.pick);
                let landed = match start {
                    StartPick::New(effort) => agent.land_start_pick(session_id, pick, effort).await,
                    StartPick::Saved(summary, effort) => {
                        agent.land_saved_pick(session_id, pick, &summary, effort).await
                    }
                };
                match landed {
                    // A pick that ended otherwise meanwhile speaks for itself.
                    _ if pick.end.borrow().is_some() => {}
                    Ok(response) => {
                        if pick.pin.get() && !agent.session_model_pinned(session_id) {
                            agent.pin_session_model(session_id).await;
                        }
                        pick.end(PickEnd::Landed(response));
                    }
                    Err(error) => {
                        agent.announce_refused_pick(session_id, pick, &error).await;
                        pick.end(PickEnd::Refused(error));
                    }
                }
            })
        });
    }
    async fn land_start_pick(
        &self,
        session_id: &acp::SessionId,
        pick: &ModelPick,
        effort: Option<fuigo_sampling_types::ReasoningEffort>,
    ) -> Result<acp::SetSessionModelResponse, acp::Error> {
        let model = self.picked_model(pick).await?;
        if !pick.pin.get() && self.models_manager.default_not_offered(&model) {
            return Err(crate::acp_error::invalid_params("this login is not offered it"));
        }
        crate::agent::handlers::model_switch::apply_pick(
            self,
            acp::SetSessionModelRequest::new(session_id.clone(), pick.model_id.clone()),
            crate::agent::handlers::model_switch::SwitchEffort::Set(pick.effort.get().or(effort)),
            crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
            crate::agent::handlers::model_switch::ConfigNotice::Send,
            None,
            Some(pick),
        )
        .await
    }
    async fn land_saved_pick(
        &self,
        session_id: &acp::SessionId,
        pick: &ModelPick,
        summary: &crate::session::persistence::Summary,
        effort: Option<fuigo_sampling_types::ReasoningEffort>,
    ) -> Result<acp::SetSessionModelResponse, acp::Error> {
        let known = self.picked_model(pick).await;
        pick.still_wanted()?;
        // Also when no list names it: the restore then moves the session as a warm load does, and says so.
        let effort = pick.effort.get().or(effort);
        let restored = self.restore_saved_model(session_id, summary, effort, Some(pick)).await;
        known.and(restored)
    }
    async fn wait_for_model_rpc_load(&self, id: &acp::SessionId, meta: Option<&acp::Meta>) -> acp::Result<()> {
        let work = async {
            self.wait_for_in_flight_session_load(id).await;
            self.wait_for_own_session_loads(id, super::session_setup::leader_connection_id(meta)).await;
        };
        if let Ok(control) = SWITCH_REQUEST.try_with(Arc::clone) {
            control.wait(work).await
        } else {
            work.await;
            Ok(())
        }
    }
    pub(crate) async fn set_model_gated(
        &self,
        args: acp::SetSessionModelRequest,
        connection: Option<u64>,
    ) -> Result<acp::SetSessionModelResponse, acp::Error> {
        // A model that is refused at once does not end the pick under way.
        if let Err(error) = self.usable_model(&args.model_id)
            && (self.models_manager.names_model(&args.model_id.0)
                || !self.models_manager.model_lists_incomplete(&args.model_id.0))
        {
            return Err(error);
        }
        if args.meta.as_ref()
            .and_then(|meta| meta.get("fuigo/limitFailover"))
            .and_then(serde_json::Value::as_bool) == Some(true)
        {
            let target = self.resident_handle(&args.session_id).and_then(|handle| {
                let current = &handle.model_id.0;
                let provider = self.models_manager.catalog_provider(current)?;
                self.models_manager.failover_model(current, &provider)
            });
            if target.as_deref() != Some(args.model_id.0.as_ref()) {
                return Err(crate::acp_error::invalid_request("The configured failover model is unavailable."));
            }
        }
        let plain = !args.meta.as_ref().is_some_and(|meta| {
            [
                "fuigo/limitFailover",
                REASONING_EFFORT_META_KEY,
                fuigo_sampling_types::CONTEXT_WINDOW_META_KEY,
                crate::acp_error::MODEL_SWITCH_CONFIRM_META_KEY,
            ]
            .iter()
            .any(|key| meta.contains_key(*key))
        });
        let control = SWITCH_REQUEST.try_with(Arc::clone).ok();
        if plain
            && let Some(pick) = self.model_pick(&args.session_id)
            && pick.model_id == args.model_id
            && match (&control, &pick.control) {
                (None, None) => true,
                (Some(control), Some(prior)) => pick.plain.get() && control.same_owner(prior) && prior.check().is_ok(),
                _ => false,
            }
        {
            pick.connections.borrow_mut().push(connection);
            pick.pin.set(true);
            return pick.ended().await.answer();
        }
        let pick = self.register_model_pick(&args.session_id, &args.model_id, connection, false, control.clone());
        pick.plain.set(plain);
        if let Some(control) = control {
            let guard = control.cancel.clone().drop_guard();
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.spawn_bound(move |agent_ref| Box::pin(async move {
                let agent = agent_ref.get();
                let run = ModelPickRun { agent, session_id: args.session_id.clone(), pick };
                let work = agent.set_picked_model(args, &run.pick);
                tokio::pin!(work);
                let set = match control.wait(&mut work).await {
                    Ok(set) => set,
                    Err(error) => {
                        if control.dispatched.load(std::sync::atomic::Ordering::Relaxed) {
                            work.await
                        } else {
                            Err(error)
                        }
                    }
                };
                run.pick.end(match &set {
                    Ok(response) => PickEnd::Landed(response.clone()),
                    Err(error) if crate::session::acp_session::switch_outcome_unknown(error) => PickEnd::Closed,
                    Err(error) => PickEnd::Refused(error.clone()),
                });
                let usage = control.billing.lock().unwrap().reply.take();
                let answer = match set {
                    Ok(mut response) => {
                        if let Some(usage) = usage.and_then(|usage| serde_json::to_value(usage).ok()) {
                            response.meta.get_or_insert_with(Default::default).insert("usage".into(), usage);
                        }
                        Ok(response)
                    }
                    Err(error) => Err(crate::sampling::error::attach_prompt_usage(error, usage)),
                };
                let _ = tx.send(answer);
            }));
            let result = rx.await.map_err(|_| crate::acp_error::session_unavailable("model change stopped"))?;
            let _ = guard.disarm();
            return result;
        }
        let run = ModelPickRun { agent: self, session_id: args.session_id.clone(), pick };
        let set = self.set_picked_model(args, &run.pick).await;
        run.pick.end(match &set {
            Ok(response) => PickEnd::Landed(response.clone()),
            Err(error) => PickEnd::Refused(error.clone()),
        });
        set
    }
    async fn set_picked_model(
        &self,
        args: acp::SetSessionModelRequest,
        pick: &ModelPick,
    ) -> Result<acp::SetSessionModelResponse, acp::Error> {
        let model = self.picked_model(pick).await?;
        let session_id = args.session_id.clone();
        // F4 B4: the switch hooks' label and confirm token, taken out of `_meta` so the token never reaches a log.
        let mut args = args;
        let hooks = crate::session::ModelSwitchOrigin::from_client_meta(args.meta.as_ref());
        if let Some(meta) = args.meta.as_mut() {
            meta.remove(crate::acp_error::MODEL_SWITCH_SOURCE_META_KEY);
            meta.remove(crate::acp_error::MODEL_SWITCH_CONFIRM_META_KEY);
        }
        let effort_override = match parse_reasoning_effort_meta(args.meta.as_ref()) {
 Some(effort) => crate::agent::handlers::model_switch::SwitchEffort::Set(Some(effort)),
 None => crate::agent::handlers::model_switch::SwitchEffort::Preserve,
 };
        let switch_window =
            resolve_switch_window(args.meta.as_ref(), &model.info, &args.model_id)?;
        let res = crate::agent::handlers::model_switch::apply_pick(
                self,
                args,
                effort_override,
                switch_window,
                crate::agent::handlers::model_switch::ConfigNotice::Send,
                Some(hooks),
                Some(pick),
            )
            .await;
        if res.is_ok()
            && let Some(unavailable) = self
                .session_registry
                .take_unavailable_model(&session_id)
        {
            tracing::info!(
                session_id = %session_id.0,
                previously_unavailable_model = %unavailable.0,
                "set_session_model: user model switch cleared the model-unavailable block"
            );
        }
        res
    }
}
#[cfg(test)]
mod context_window_meta_tests {
    use super::*;
    use crate::agent::handlers::model_switch::SwitchContextWindow;

    fn info() -> crate::agent::config::ModelInfo {
        let mut info = crate::agent::config::ModelInfo::fallback("m");
        info.context_window = std::num::NonZeroU64::new(100_000).unwrap();
        info.context_windows = vec![
            std::num::NonZeroU64::new(100_000).unwrap(),
            std::num::NonZeroU64::new(400_000).unwrap(),
        ];
        info
    }

    fn meta(value: serde_json::Value) -> acp::Meta {
        let mut m = acp::Meta::new();
        m.insert(
            fuigo_sampling_types::CONTEXT_WINDOW_META_KEY.to_owned(),
            value,
        );
        m
    }

    #[test]
    fn absent_key_preserves_the_selection() {
        let id = acp::ModelId::new("m");
        assert_eq!(
            resolve_switch_window(None, &info(), &id).unwrap(),
            SwitchContextWindow::Preserve
        );
        assert_eq!(
            resolve_switch_window(Some(&acp::Meta::new()), &info(), &id).unwrap(),
            SwitchContextWindow::Preserve
        );
    }

    #[test]
    fn a_listed_window_is_selected() {
        let id = acp::ModelId::new("m");
        for window in [100_000u64, 400_000] {
            let got = resolve_switch_window(Some(&meta(window.into())), &info(), &id).unwrap();
            assert_eq!(
                got,
                SwitchContextWindow::Set(std::num::NonZeroU64::new(window))
            );
        }
    }

    #[test]
    fn unlisted_zero_and_malformed_windows_are_refused() {
        let id = acp::ModelId::new("m");
        for bad in [
            serde_json::json!(250_000),
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!("400k"),
            serde_json::json!(null),
        ] {
            assert!(
                resolve_switch_window(Some(&meta(bad.clone())), &info(), &id).is_err(),
                "{bad} must be refused"
            );
        }
    }
}

#[cfg(test)]
mod ext_methods_tests {
    /// Design F5 §9.3 (fallback form): the method names in `ext_method`'s body, as written, are exactly
    /// [`super::EXT_METHODS`] (plus the owner-check constant it dispatches by name). An arm, guard or early branch
    /// added without listing its method fails here.
    #[test]
    fn ext_method_literals_equal_ext_methods() {
        let source = include_str!("acp_agent.rs");
        let start = source.find("    async fn ext_method(\n").expect("ext_method");
        let end = start + source[start..].find("    async fn ext_notification(").expect("ext_notification");
        let mut written = std::collections::BTreeSet::new();
        for line in source[start..end].lines() {
            let code = line.split("//").next().unwrap_or_default();
            let mut rest = code;
            while let Some(open) = rest.find('"') {
                let after = &rest[open + 1..];
                let Some(close) = after.find('"') else { break };
                let literal = &after[..close];
                if literal.starts_with("fuigo/") || literal.starts_with("_fuigo/") {
                    written.insert(literal.to_owned());
                }
                rest = &after[close + 1..];
            }
        }
        written.insert(crate::leader::protocol::SESSION_OWNER_CHECK_METHOD.to_owned());
        let listed: std::collections::BTreeSet<String> = super::EXT_METHODS.iter().map(|m| (*m).to_owned()).collect();
        assert_eq!(super::EXT_METHODS.len(), listed.len(), "EXT_METHODS lists a method twice");
        let unlisted: Vec<_> = written.difference(&listed).collect();
        let stale: Vec<_> = listed.difference(&written).collect();
        assert!(unlisted.is_empty() && stale.is_empty(), "ext_method and EXT_METHODS disagree: dispatched but unlisted {unlisted:?}; listed but not dispatched {stale:?}");
    }
}

#[cfg(test)]
mod prompt_capabilities_tests {
    #[test]
    fn initialize_says_prompts_accept_pictures() {
        let caps = serde_json::to_value(super::prompt_capabilities()).unwrap();
        assert_eq!(caps["image"], true);
        assert_eq!(caps["embeddedContext"], true);
    }
}
