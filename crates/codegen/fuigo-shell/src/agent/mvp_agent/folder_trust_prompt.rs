//! The interactive folder-trust prompt, an ACP round-trip (`fuigo/folder_trust/request`) from the agent to a GUI client (fuigo-desktop).
//! It asks the client to decide trust for an untrusted workspace that has repo configs.
//! On a grant it reloads the now-trusted project servers without a restart.
//!
//! Dormant in production: it fires only when the connected client advertised the v2 capability
//! (`fuigo/folderTrust` with `"v2": true`; u35 t1), and the folder's decision is
//! [`fuigo_workspace::folder_trust::TrustDecision::Prompt`]. The v2 question covers the folder's settings AND its shell
//! commands (`scope: "configAndCommands"`), and the reply must say the same scope. A v1-only or capability-less client is
//! never asked and can never grant: its sessions still honour existing durable trust, a `[folder_trust]
//! trusted_folders` entry and `--trust` (the one decision), and an untrusted folder asks per command through
//! `session/request_permission`. No client advertises the capability until the desktop UI ships.
//! The TUI and headless clients never advertise it (they gate trust themselves, client-side), so they are never double-prompted.
//! The module is a child of `mvp_agent` and glob-imports it (`use super::*`).
//!
//! After a grant, MCP, plugins, and each session's own project hooks are hot-reloaded in place.
//! The reload covers every session sharing the granted workspace (same `workspace_key`), each reloaded against its own cwd.
//! Project LSP is not hot-reloaded: the LSP backend is baked into the tool bridge at build time and has no in-place reconfigure API.
//! Repo-local `.fuigo/lsp.json` servers therefore start on the next session open (the durable grant makes that re-spawn trusted).
//! `lsp` is still reported in the prompt's `configKinds` because it is a real reason the folder is gated; only the post-grant hot-reload skips it.

use super::*;

/// Max wait for a GUI client's trust decision before giving up (fail-closed); generous because a human is deciding.
/// It bounds the detached task: a client that stays connected without answering (modal left open, a client bug) would otherwise hold it forever.
const TRUST_PROMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// ACP `fuigo/folder_trust/request` payload, sent by the agent to the GUI client.
/// Serialized as `camelCase` for the ACP JSON-RPC wire format.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FolderTrustRequest {
    /// The session this prompt belongs to.
    /// Required for leader Tier-2 routing: the leader delivers reverse-requests that are not interactions to the driver keyed on `params.sessionId`.
    /// Omitting it makes the leader silently drop the message, so the prompt would never reach the client.
    pub session_id: String,
    /// The session cwd whose workspace is being gated.
    pub cwd: String,
    /// Display path of the canonical workspace key (the trust grant's scope).
    pub workspace: String,
    /// The detected repo-local config kinds (e.g. `mcp`, `hooks`, `lsp`), shown by the prompt UI. Display-only.
    pub config_kinds: Vec<String>,
    /// u35 t1: what trusting grants: always `"configAndCommands"` (the folder's settings and its shell commands).
    pub scope: String,
    /// u35 t1: `"new"` (never decided) or `"upgrade"` (trusted before 1.0.35 for its settings only; asked once more).
    pub reason: String,
}

/// The only scope a v2 trust question asks about, and the only one a reply may grant.
pub(crate) const FOLDER_TRUST_SCOPE: &str = "configAndCommands";

/// The only `duration` a reply may carry: trust for this process, saving nothing.
const FOLDER_TRUST_PROCESS_DURATION: &str = "process";

/// The one notice a mid-session grant sends a client that advertised `fuigo/folderTrust.reopenNotice`. Part of trust
/// (nested instruction files, project skills, some config) applies only when the session is reopened.
pub(crate) const FOLDER_TRUST_REOPEN_NOTICE: &str = "Folder trust is on. Reopen this session to use it.";

/// F5-N (design F5 §4.1): the ext notification a client that advertised `fuigo/folderTrust.reload` is sent, once per
/// session per durable grant, so it closes and reloads the session when idle. Ephemeral: it goes straight to the client,
/// never through the session's update log, so a `session/load` never replays it.
pub(crate) const FOLDER_TRUST_RELOAD_METHOD: &str = "fuigo/session/update";
/// The `sessionUpdate` of [`FOLDER_TRUST_RELOAD_METHOD`].
pub(crate) const FOLDER_TRUST_RELOAD_UPDATE: &str = "folder_trust_reload";
/// The load or resume response `_meta` key that tells a reattaching `reload` client the reload is still owed.
pub(crate) const FOLDER_TRUST_RELOAD_OWED_META: &str = "fuigo/folderTrustReload";

/// F5-N: only a grant that newly reached the trust store offers or owes a reload. A grant that was not saved, one already
/// durable (nothing changed), one held for this process only and a refusal never do.
pub(crate) fn grant_offers_reload(outcome: &fuigo_workspace::folder_trust::GrantOutcome) -> bool {
    matches!(
        outcome,
        fuigo_workspace::folder_trust::GrantOutcome::Granted {
            persist: fuigo_workspace::folder_trust::PersistStatus::Durable,
            ..
        }
    )
}

/// Outcome of the trust prompt, sent by the GUI client to the agent.
/// Fail-closed: any value other than `"trust"`, including unknown strings via `#[serde(other)]`, decodes to [`FolderTrustOutcome::Reject`].
/// Only an explicit grant unblocks. `TrustForProcess` has no wire name: it comes from the reply's `duration`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FolderTrustOutcome {
    Trust,
    #[serde(skip_deserializing)]
    TrustForProcess,
    #[serde(other)]
    Reject,
}

/// ACP `fuigo/folder_trust/request` response, sent by the GUI client to the agent. u35 t1: a grant must be exactly
/// `{"outcome": "trust", "scope": "configAndCommands"}`, with `"duration": "process"` to trust for this process only;
/// an unknown field, another scope, a missing scope or any other `duration` is a reject.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FolderTrustResponse {
    pub outcome: FolderTrustOutcome,
    #[serde(default)]
    pub scope: Option<String>,
    /// `None`: the field is absent, a durable grant. `Some(None)`: an explicit `null`, which is a reject.
    #[serde(default, deserialize_with = "present_duration")]
    pub duration: Option<Option<String>>,
}

fn present_duration<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<Option<String>>, D::Error> {
    <Option<String> as serde::Deserialize>::deserialize(value).map(Some)
}

impl FolderTrustResponse {
    /// What this reply grants (settings and commands), for how long.
    pub(crate) fn decision(&self) -> FolderTrustOutcome {
        if self.outcome != FolderTrustOutcome::Trust || self.scope.as_deref() != Some(FOLDER_TRUST_SCOPE) {
            return FolderTrustOutcome::Reject;
        }
        match &self.duration {
            None => FolderTrustOutcome::Trust,
            Some(Some(duration)) if duration == FOLDER_TRUST_PROCESS_DURATION => FolderTrustOutcome::TrustForProcess,
            Some(_) => FolderTrustOutcome::Reject,
        }
    }
}

/// Decode a client's reply: anything that is not exactly a v2 grant is a reject (fail closed).
pub(crate) fn decode_trust_reply(raw: &str) -> FolderTrustOutcome {
    serde_json::from_str::<FolderTrustResponse>(raw).map_or(FolderTrustOutcome::Reject, |reply| reply.decision())
}

impl MvpAgent {
    /// Parse the folder-trust v2 capability (`_meta["fuigo/folderTrust"]["v2"] == true`) from an initialize request.
    /// Returns `false` if absent or not `true`; a v1-only client (`interactive` alone) is never asked (u35 t1).
    /// Mirrors [`Self::parse_code_nav_capability`].
    pub(crate) fn parse_interactive_trust_capability(init: &acp::InitializeRequest) -> bool {
        init.client_capabilities
            .meta
            .as_ref()
            .and_then(|m| m.get("fuigo/folderTrust"))
            .and_then(|v| v.get("v2"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Parse the opt-in for the post-grant reopen notice (`_meta["fuigo/folderTrust"]["reopenNotice"] == true`).
    /// Absent or not `true`: the client gets no notice, and its wire is unchanged.
    pub(crate) fn parse_folder_trust_reopen_notice_capability(init: &acp::InitializeRequest) -> bool {
        init.client_capabilities
            .meta
            .as_ref()
            .and_then(|m| m.get("fuigo/folderTrust"))
            .and_then(|v| v.get("reopenNotice"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// F5-N: whether the client advertised `fuigo/folderTrust.reload == true` (it closes and reloads a session on
    /// `folder_trust_reload`). Absent or not `true`: its wire is 1.0.40's.
    pub(crate) fn parse_folder_trust_reload_capability(init: &acp::InitializeRequest) -> bool {
        init.client_capabilities
            .meta
            .as_ref()
            .and_then(|m| m.get("fuigo/folderTrust"))
            .and_then(|v| v.get("reload"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Every resident session sharing the granted workspace `key` (the grant's scope), each with its own cwd.
    fn grant_targets(&self, key: &std::path::Path) -> Vec<ReloadTarget> {
        let mut targets = Vec::new();
        self.session_registry.for_each_resident(|sid, h| {
            if fuigo_workspace::trust::workspace_key(std::path::Path::new(&h.info.cwd)) == key {
                targets.push(ReloadTarget {
                    session_id: sid.clone(),
                    cmd_tx: h.cmd_tx.clone(),
                    initial_client_mcp_servers: h.initial_client_mcp_servers.clone(),
                    plugins: h.plugin_registry.clone(),
                    cwd: PathBuf::from(&h.info.cwd),
                });
            }
        });
        targets
    }

    /// Tell every resident session, of whatever folder, that a folder's trust changed (R-440); `told` follow it already.
    fn tell_trust_change(&self, told: &[acp::SessionId]) {
        self.session_registry.for_each_resident(|sid, h| {
            if !told.contains(sid) {
                let _ = h.cmd_tx.send(crate::session::SessionCommand::FolderTrustChanged);
            }
        });
    }

    /// Start settling the grants sessions make themselves (`/trust`, the `/hooks` Trust action); idempotent. The loop is
    /// bound to the agent (`spawn_bound`) and ends with it.
    pub(super) fn ensure_folder_trust_grant_listener(&self) {
        let Some(mut grants) = self.folder_trust_grant_rx.borrow_mut().take() else {
            return;
        };
        self.spawn_bound(move |agent_ref| {
            Box::pin(async move {
                use crate::session::notifications::SessionTrustChange;
                while let Some(change) = grants.recv().await {
                    let agent = agent_ref.get();
                    match change {
                        SessionTrustChange::Granted(grant) => agent.settle_session_grant(grant).await,
                        SessionTrustChange::Revoked { session_id, key } => {
                            agent.interactive_trust_prompted.borrow_mut().remove(&key);
                            agent.tell_trust_change(&[session_id]);
                        }
                        SessionTrustChange::GrantedByPrompt { reloaded } => agent.tell_trust_change(&reloaded),
                    }
                }
            })
        });
    }

    /// A grant a session made itself, settled exactly as the modal settles its grant once the grant took effect (design
    /// F5 §2 goal 1, §9.4 B2): after a durable save only, the reopen notice to the granting session of a `reopenNotice`
    /// client, and every same-workspace session owed a reload and sent one when the client advertised `reload` (or the
    /// leader decides per connection). A grant not saved, already durable, held for this process only or refused sends
    /// nothing and owes nothing; a client that opted in to neither sees 1.0.40's frames.
    pub(crate) async fn settle_session_grant(&self, grant: crate::session::notifications::SessionGrant) {
        if grant.outcome.resolution() == fuigo_workspace::folder_trust::GrantResolution::Trusted {
            self.tell_trust_change(std::slice::from_ref(&grant.session_id));
        }
        if !grant_offers_reload(&grant.outcome) {
            return;
        }
        let targets = self.grant_targets(&fuigo_workspace::trust::workspace_key(&grant.cwd));
        let reopen_notice = self.leader_mode || self.folder_trust_reopen_notice.get();
        let reload_notify = self.leader_mode || self.folder_trust_reload.get();
        send_reopen_notice(reopen_notice, &grant.session_id, &targets);
        for reload in offer_reload(&grant.outcome, reload_notify, &targets, &self.folder_trust_reload_owed) {
            send_folder_trust_reload(&self.gateway, &reload).await;
        }
    }

    /// Ask a GUI client to decide trust for `session_id`'s workspace, then grant and reload on accept.
    /// Dormant: it does nothing unless the client advertised `fuigo/folderTrust.interactive` and [`folder_trust::prompt_warranted`] holds.
    ///
    /// Non-blocking: the session was already created with project servers gated (the untrusted resolve in `new_session`/`load_session`).
    /// Nothing repo-local spawns while the prompt is open.
    /// The round-trip and reload run in a detached `spawn_local` task, so the `new_session` response does not wait on the user's decision.
    /// There is at most one outstanding request per workspace per process (the dedup set), and the await is bounded by [`TRUST_PROMPT_TIMEOUT`].
    pub(crate) fn maybe_spawn_interactive_trust_prompt(
        &self,
        session_id: &acp::SessionId,
        cwd: &std::path::Path,
        remote: Option<&crate::util::config::RemoteSettings>,
    ) {
        if !self.interactive_trust_client.get() {
            return;
        }
        let Some(reason) = folder_trust::prompt_reason(cwd) else {
            return;
        };
        let _ = remote;
        let key = fuigo_workspace::trust::workspace_key(cwd);
        // Dedup: skip if this workspace was already prompted or decided (a reconnect) or has a prompt in flight (a concurrent sibling session)
        // `insert` returns false when already present
        // The set is owned by the agent, not the process, and is captured into the task so failure or timeout can release the key
        let prompted = self.interactive_trust_prompted.clone();
        if !prompted.borrow_mut().insert(key.clone()) {
            return;
        }

        // Capture every session sharing the granted workspace (same `workspace_key`, the grant's scope and the dedup key), each with its own cwd
        // A grant then reloads every sibling against its own project config
        // That matches the per-cwd `handle_reload_project_mcp_servers` and `broadcast_plugin_registry_to_sessions`
        // `&self` can't be borrowed across the `spawn_local` boundary, so capture owned clones now
        //
        // Intentional fail-safe limitation: this is a one-time snapshot taken when the prompt spawns
        // A same-workspace session created while the modal is open is deduped (no second prompt) and absent here, so the grant won't reload it
        // It stays gated until its own next session open, so the miss never over-exposes anything
        // Re-querying at grant time would need the `sessions` map (a non-`Rc` `RefCell` field) shared into the detached task, which we cannot do
        // That gap is accepted instead
        let targets = self.grant_targets(&key);
        if targets.is_empty() {
            prompted.borrow_mut().remove(&key);
            return;
        }

        let gateway = self.gateway.clone();
        let sessions_announcing = self.sessions_announcing.clone();
        let plugin_handle = self.plugin_registry_handle.clone();
        let trust_changes = self.folder_trust_grant_tx.clone();
        let compat = self.cfg.borrow().compat_resolved;
        let cwd = cwd.to_path_buf();
        let workspace = key.display().to_string();
        let config_kinds = folder_trust::detected_config_kinds(&cwd);
        // Under the leader the opt-in is per connection, so the leader holds it: the notice is always emitted here and the
        // leader delivers it only to the opted-in client the trust request went to (`is_folder_trust_reopen_notice`).
        // The agent's own flag is only the last `initialize` it saw, never one connection's.
        let reopen_notice = self.leader_mode || self.folder_trust_reopen_notice.get();
        // F5-N: the same for `folder_trust_reload`; the leader delivers it only to the session's owner when that owner
        // advertised `reload`.
        let reload_notify = self.leader_mode || self.folder_trust_reload.get();
        let reload_owed = self.folder_trust_reload_owed.clone();
        let prompting_session = session_id.clone();
        let session_id = session_id.0.to_string();
        // Regression guard: every reverse-request must carry a non-empty sessionId or leader Tier-2 routing silently drops it
        debug_assert!(
            !session_id.is_empty(),
            "folder_trust reverse-request must carry a non-empty sessionId (design §5.4)"
        );

        // Before the session is handed back, so a first prompt sees the request whatever the task's scheduling.
        let in_flight = folder_trust::TrustRequestInFlight::new(key.clone());
        tokio::task::spawn_local(async move {
            let request = FolderTrustRequest {
                session_id,
                cwd: cwd.to_string_lossy().into_owned(),
                workspace,
                config_kinds,
                scope: FOLDER_TRUST_SCOPE.to_owned(),
                reason: match reason {
                    fuigo_workspace::folder_trust::PromptReason::New => "new",
                    fuigo_workspace::folder_trust::PromptReason::Upgrade => "upgrade",
                }
                .to_owned(),
            };
            // Non-panicking: a struct of `String` and `Vec<String>` fields can't fail to serialize, but avoid `expect` in prod
            // On the impossible error, bail and release the dedup key rather than aborting the task thread
            let raw_params = match serde_json::value::to_raw_value(&request) {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(error = %e, "folder trust: request serialization failed");
                    prompted.borrow_mut().remove(&key);
                    return;
                }
            };
            let ext_request = acp::ExtRequest::new("fuigo/folder_trust/request", raw_params.into());

            use agent_client_protocol::Client as _;
            let outcome = match tokio::time::timeout(
                TRUST_PROMPT_TIMEOUT,
                gateway.ext_method(ext_request),
            )
            .await
            {
                // A decodable response carries the user's decision
                // An undecodable success payload is a client or protocol error, not a decision
                // Stay gated (fail-closed) but release the dedup key so a later session can re-prompt, same as transport and timeout below
                Ok(Ok(raw)) => decode_trust_reply(raw.0.get()),
                Ok(Err(e)) => {
                    // A disconnect or transport error is not a decision: release the key so a later session can re-prompt
                    tracing::debug!(error = %crate::sampling::error::acp_error_text(&e), "folder trust: client trust request failed");
                    prompted.borrow_mut().remove(&key);
                    return;
                }
                Err(_elapsed) => {
                    // The client stayed connected but silent past the deadline: stay gated, release the key so a future session may re-prompt
                    tracing::info!(
                        cwd = %cwd.display(),
                        "folder trust: no client decision before timeout; staying gated"
                    );
                    prompted.borrow_mut().remove(&key);
                    return;
                }
            };
            if outcome == FolderTrustOutcome::Reject {
                // The client decided "reject": keep the dedup key so the user is not re-prompted for this workspace on every reconnect
                tracing::info!(
                    cwd = %cwd.display(),
                    "folder trust: GUI client declined; workspace stays gated"
                );
                return;
            }

            // Re-check the dedup key before granting
            // `HooksAction::Untrust` removes this workspace's key (and revokes asynchronously) when the user untrusts
            // If that fired while the modal was open, the key is gone: honor the untrust and drop this now-stale "trust"
            // Re-persisting would restore a grant the user just revoked
            // The single-threaded LocalSet makes this check and the grant atomic with respect to the untrust task (no await in between)
            if !prompted.borrow().contains(&key) {
                tracing::info!(
                    cwd = %cwd.display(),
                    "folder trust: workspace untrusted while prompt was open; ignoring stale grant"
                );
                return;
            }

            // Persist the grant for the key the client was shown (not re-derived), then flip the cached untrusted verdict to trusted
            // The `Some(false)` arm of `resolve_and_record` re-reads the store (and this process's own grant)
            let outcome = if outcome == FolderTrustOutcome::TrustForProcess {
                fuigo_workspace::folder_trust::grant_folder_trust_key_for_process(&key)
            } else {
                fuigo_workspace::folder_trust::grant_folder_trust_key(&key)
            };
            let notify: Vec<_> = targets.iter().map(|t| t.cmd_tx.clone()).collect();
            if !settle_gui_grant(&outcome, &cwd, &notify, &prompted, &key) {
                return;
            }
            send_reopen_notice(reopen_notice, &prompting_session, &targets);
            for reload in offer_reload(&outcome, reload_notify, &targets, &reload_owed) {
                send_folder_trust_reload(&gateway, &reload).await;
            }
            // The grant is stored: a first turn waiting on it goes ahead without the MCP reload below.
            drop(in_flight);
            let _ = trust_changes.send(crate::session::notifications::SessionTrustChange::GrantedByPrompt {
                reloaded: targets.iter().map(|target| target.session_id.clone()).collect(),
            });

            // A snapshot: the reload awaits, and a session starting meanwhile updates the set.
            let announcing = sessions_announcing.borrow().clone();
            reload_project_servers_after_grant(ReloadAfterGrant {
                gateway: &gateway,
                targets,
                sessions_announcing: &announcing,
                plugin_handle: &plugin_handle,
                compat: &compat,
                prompt_cwd: &cwd,
            })
            .await;

            tracing::info!(
                cwd = %cwd.display(),
                "folder trust: granted via GUI client; reloaded project servers"
            );
        });
    }
}

/// One session to reload after a grant, with its own cwd.
/// The MCP merge and plugin build then use the session's own project config (matching the per-cwd canonical reloaders), not the prompt's cwd.
struct ReloadTarget {
    session_id: acp::SessionId,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
    initial_client_mcp_servers: crate::session::managed_mcp::ClientMcpSeed,
    /// The session's own plugin set.
    plugins: crate::session::LivePluginRegistry,
    cwd: PathBuf,
}

/// What the GUI prompt does with a grant result. Returns true when the grant takes effect in this process (reload and
/// resolve go ahead), false when nothing was recorded and the workspace stays gated.
///
/// A grant that was not saved is told to the user in every session it covers, not only logged (Astra r1 #4). An
/// unrecorded grant also releases the dedup key so a later session can ask again once the cause is fixed.
fn settle_gui_grant(
    outcome: &fuigo_workspace::folder_trust::GrantOutcome,
    cwd: &std::path::Path,
    sessions: &[tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>],
    prompted: &RefCell<std::collections::HashSet<PathBuf>>,
    key: &std::path::Path,
) -> bool {
    if !outcome.dismisses_gate() {
        for cmd_tx in sessions {
            let _ = cmd_tx.send(crate::session::SessionCommand::NotifyConfigNoticeIfNew {
                notice: outcome.to_string(),
            });
        }
    }
    match outcome.resolution() {
        fuigo_workspace::folder_trust::GrantResolution::Trusted => true,
        // Nothing saved (a denied write, unreadable store, no home, moved folder): stay gated, and release the dedup key so a
        // later session can ask again once the cause is fixed.
        fuigo_workspace::folder_trust::GrantResolution::Unrecorded => {
            tracing::warn!(
                cwd = %cwd.display(),
                error = %outcome,
                "folder trust: grant refused; workspace stays gated"
            );
            prompted.borrow_mut().remove(key);
            false
        }
    }
}

/// After a grant that took effect, tell an opted-in client once, on the session it was asked in, that reopening applies
/// the rest of trust. Transient (`NotifyConfigNotice` is never persisted), so a `session/load` never replays it. Returns
/// whether the notice was queued.
fn send_reopen_notice(enabled: bool, prompting_session: &acp::SessionId, targets: &[ReloadTarget]) -> bool {
    if !enabled {
        return false;
    }
    targets
        .iter()
        .find(|target| &target.session_id == prompting_session)
        .is_some_and(|target| {
            target
                .cmd_tx
                .send(crate::session::SessionCommand::NotifyConfigNotice {
                    notice: FOLDER_TRUST_REOPEN_NOTICE.to_owned(),
                })
                .is_ok()
        })
}

/// F5-N: after a grant that took effect, a durable one owes every session it covers a reload: record each as owed and
/// return the sessions to notify (one `folder_trust_reload` each), none unless `notify` (the client advertised `reload`,
/// or the leader decides per connection). Any other grant owes nothing and notifies nobody.
fn offer_reload(
    outcome: &fuigo_workspace::folder_trust::GrantOutcome,
    notify: bool,
    targets: &[ReloadTarget],
    owed: &RefCell<std::collections::HashSet<acp::SessionId>>,
) -> Vec<acp::SessionId> {
    if !grant_offers_reload(outcome) {
        return Vec::new();
    }
    owed.borrow_mut().extend(targets.iter().map(|target| target.session_id.clone()));
    if !notify {
        return Vec::new();
    }
    targets.iter().map(|target| target.session_id.clone()).collect()
}

/// The `folder_trust_reload` params for one session.
pub(crate) fn folder_trust_reload_params(session_id: &acp::SessionId) -> serde_json::Value {
    serde_json::json!({
        "sessionId": session_id.0.as_ref(),
        "update": { "sessionUpdate": FOLDER_TRUST_RELOAD_UPDATE },
    })
}

/// Send one `folder_trust_reload` straight to the client (never through the session, so never logged or replayed).
async fn send_folder_trust_reload(gateway: &GatewaySender, session_id: &acp::SessionId) {
    use agent_client_protocol::Client as _;
    let raw = match serde_json::value::to_raw_value(&folder_trust_reload_params(session_id)) {
        Ok(raw) => raw,
        Err(e) => {
            tracing::error!(error = %e, "folder trust: reload notification serialization failed");
            return;
        }
    };
    if let Err(e) = gateway
        .ext_notification(acp::ExtNotification::new(FOLDER_TRUST_RELOAD_METHOD, raw.into()))
        .await
    {
        tracing::debug!(session_id = %session_id.0, error = %crate::sampling::error::acp_error_text(&e), "folder trust: reload notification not delivered");
    }
}

/// Inputs for [`reload_project_servers_after_grant`], bundled to avoid a long positional arg list.
struct ReloadAfterGrant<'a> {
    gateway: &'a GatewaySender,
    /// Every session sharing the granted workspace, each with its own cwd.
    targets: Vec<ReloadTarget>,
    /// Sessions still announcing their startup notes, with their setup's notice scope (P148): the grant's refusals for
    /// them are recorded there, so that announcement tells them once.
    sessions_announcing: &'a std::collections::HashMap<acp::SessionId, fuigo_config::key_naming::NoticeScope>,
    plugin_handle: &'a fuigo_agent::plugins::SharedPluginRegistryHandle,
    compat: &'a fuigo_tools::types::CompatConfig,
    /// The prompting session's cwd, used only for the client catalog push.
    prompt_cwd: &'a std::path::Path,
}

/// Reload each granted-workspace session's now-trusted project servers in place (no restart), against each session's own cwd.
/// Drives the same primitives as the canonical reloaders `handle_reload_project_mcp_servers` and `broadcast_plugin_registry_to_sessions`.
/// LSP is baked in at bridge build and applies on the next session open (see module docs).
/// The caller must have granted and recorded trust first.
async fn reload_project_servers_after_grant(ctx: ReloadAfterGrant<'_>) {
    for target in ctx.targets {
        // Per-session cwd: a sibling session in a subdir of the granted workspace must get its own project config, not the prompt's
        let session_cwd = target.cwd.as_path();
        // MCP: `merge_managed_mcp_servers` re-reads disk and runs `filter_untrusted_project_mcp`
        // The filter now keeps project servers because the cached verdict was flipped to trusted (same workspace key)
        // Synchronous with the snapshot (no await between them), so an announcing session's scope is still open here.
        reload_target_mcp_after_grant(
            &target.session_id,
            &target.cmd_tx,
            session_cwd,
            target.initial_client_mcp_servers,
            ctx.sessions_announcing,
            target.plugins.get().as_deref(),
            ctx.compat,
        );
        // Plugins (and plugin-contributed hooks) are built for this session's own cwd on the folder-trust verdict
        // This mirrors `broadcast_plugin_registry_to_sessions`
        // The grant and `resolve_and_record` above flipped the cached verdict to trusted
        let disk_cfg =
            crate::config::resolve_effective_plugins_config(session_cwd).to_discovery_config();
        let project_trusted = folder_trust::project_scope_allowed(session_cwd);
        // Session `_meta.pluginDirs` are re-merged by the receiving actor (`preserve_session_plugin_dirs` on `ReloadPlugins`)
        let registry =
            ctx.plugin_handle
                .build_for_cwd(session_cwd, &disk_cfg, &[], project_trusted);
        let _ = target
            .cmd_tx
            .send(crate::session::SessionCommand::ReloadPlugins { registry });
        // This reloads the session's own project hooks (`.fuigo/hooks`, `.cursor/hooks.json`), which `ReloadPlugins` does not touch
        // `reload_hooks_impl` re-discovers them against the actor's own `session_info.cwd` on the now-trusted verdict
        let _ = target
            .cmd_tx
            .send(crate::session::SessionCommand::ReloadHooks);
    }

    // Push the refreshed MCP catalog (for the prompting session's cwd) so the client UI reflects the now-trusted repo-local servers
    let local = folder_trust::filter_untrusted_project_mcp(
        ctx.prompt_cwd,
        crate::util::config::load_mcp_servers(ctx.prompt_cwd, ctx.compat),
    );
    crate::extensions::mcp::notify_servers_updated(ctx.gateway, &local).await;
}

/// The grant's MCP reload for one session (P148, Astra r3 MEDIUM). A session still announcing its startup notes gets
/// the merge's refusals recorded into its open setup scope, so its own announcement tells it each once (a queued
/// re-parse could run after that scope closed, and the note would only be logged). A session that already announced is
/// sent the refusals it was not told yet.
fn reload_target_mcp_after_grant(
    session_id: &acp::SessionId,
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<crate::session::SessionCommand>,
    session_cwd: &std::path::Path,
    initial_client_mcp_servers: crate::session::managed_mcp::ClientMcpSeed,
    sessions_announcing: &std::collections::HashMap<acp::SessionId, fuigo_config::key_naming::NoticeScope>,
    plugin_snapshot: Option<&fuigo_agent::plugins::PluginRegistry>,
    compat: &fuigo_tools::types::CompatConfig,
) {
    if let Some(scope) = sessions_announcing.get(session_id).copied() {
        let _ = scope.run(|| {
            crate::session::managed_mcp::merge_and_send_managed_mcp_update(
                cmd_tx,
                session_cwd,
                initial_client_mcp_servers,
                plugin_snapshot,
                compat,
            )
        });
    } else {
        let _ = crate::session::managed_mcp::merge_and_send_managed_mcp_update_with_notices(
            cmd_tx,
            session_cwd,
            initial_client_mcp_servers,
            plugin_snapshot,
            compat,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_with_meta(meta: Option<serde_json::Value>) -> acp::InitializeRequest {
        // Production reads `client_capabilities.meta`, not top-level request meta.
        let mut caps = acp::ClientCapabilities::new()
            .fs(acp::FileSystemCapabilities::new())
            .terminal(false);
        if let Some(m) = meta
            && let Some(map) = m.as_object().cloned()
        {
            caps = caps.meta(map);
        }
        acp::InitializeRequest::new(acp::ProtocolVersion::V1).client_capabilities(caps)
    }

    /// A seed whose server holds a reference to the saved key: every merge refuses it.
    fn p148_refused_seed() -> crate::session::managed_mcp::ClientMcpSeed {
        vec![acp::McpServer::Http(
            acp::McpServerHttp::new("p148-grant-sibling", "https://g.p148.invalid/mcp")
                .headers(vec![acp::HttpHeader::new("Authorization", "Bearer ${FUIGO_API_KEY}")]),
        )]
        .into()
    }

    /// Drain `rx`: (config notices of either kind, MCP updates).
    fn p148_drain(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>,
    ) -> (Vec<String>, usize) {
        let (mut notices, mut updates) = (Vec::new(), 0);
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                crate::session::SessionCommand::NotifyConfigNotice { notice }
                | crate::session::SessionCommand::NotifyConfigNoticeIfNew { notice } => notices.push(notice),
                crate::session::SessionCommand::UpdateMcpServers { .. } => updates += 1,
                _ => {}
            }
        }
        (notices, updates)
    }

    /// P148 Astra r3 MEDIUM: a grant for a sibling that is still announcing records the refusal it finds into that
    /// sibling's open setup scope (its announcement then tells it once), and sends the sibling no note of its own. The
    /// refusal must not be left to the sibling's queued re-parse, which can run after the scope closed.
    #[test]
    fn a_grant_records_an_announcing_siblings_refusal_into_its_open_setup_scope() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _key = fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY");
        let _home = fuigo_test_support::FuigoHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let compat = fuigo_tools::types::CompatConfig::default();
        let sibling = acp::SessionId::new("p148-announcing-sibling");
        let scope = fuigo_config::key_naming::NoticeScope::new();
        let announcing = std::collections::HashMap::from([(sibling.clone(), scope)]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        reload_target_mcp_after_grant(&sibling, &tx, cwd.path(), p148_refused_seed(), &announcing, None, &compat);

        let (sent, updates) = p148_drain(&mut rx);
        assert_eq!(updates, 1, "the sibling's servers are reloaded");
        assert!(sent.is_empty(), "the grant told the announcing sibling itself (its announcement repeats it): {sent:?}");
        let recorded = scope.notes();
        assert_eq!(
            recorded.iter().filter(|n| n.contains("p148-grant-sibling") && n.contains("FUIGO_API_KEY")).count(),
            1,
            "the refusal is not in the sibling's setup scope, so its announcement loses it: {recorded:?}"
        );
    }

    /// A session that already announced is sent the grant's refusal (as a note it was not told yet).
    #[test]
    fn a_grant_tells_an_already_announced_session_its_refusal() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _key = fuigo_test_support::EnvGuard::unset("FUIGO_API_KEY");
        let _home = fuigo_test_support::FuigoHome::new();
        let cwd = tempfile::tempdir().unwrap();
        let compat = fuigo_tools::types::CompatConfig::default();
        let session = acp::SessionId::new("p148-announced");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        reload_target_mcp_after_grant(
            &session,
            &tx,
            cwd.path(),
            p148_refused_seed(),
            &std::collections::HashMap::new(),
            None,
            &compat,
        );

        let (sent, updates) = p148_drain(&mut rx);
        assert_eq!(updates, 1);
        assert!(
            sent.iter().any(|n| n.contains("p148-grant-sibling") && n.contains("FUIGO_API_KEY")),
            "the announced session was told nothing: {sent:?}"
        );
    }

    #[test]
    fn parse_interactive_trust_capability_present_and_true() {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "fuigo/folderTrust".to_string(),
            serde_json::json!({ "interactive": true, "v2": true }),
        );
        let init = init_with_meta(Some(serde_json::Value::Object(meta)));
        assert!(MvpAgent::parse_interactive_trust_capability(&init));
        // T9: a v1-only client (it would grant settings alone) is never asked.
        let mut v1 = serde_json::Map::new();
        v1.insert("fuigo/folderTrust".to_string(), serde_json::json!({ "interactive": true }));
        assert!(!MvpAgent::parse_interactive_trust_capability(&init_with_meta(Some(serde_json::Value::Object(v1)))));
    }

    #[test]
    fn parse_interactive_trust_capability_absent_returns_false() {
        let init = init_with_meta(None);
        assert!(!MvpAgent::parse_interactive_trust_capability(&init));
    }

    #[test]
    fn parse_interactive_trust_capability_false_returns_false() {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "fuigo/folderTrust".to_string(),
            serde_json::json!({ "interactive": false }),
        );
        let init = init_with_meta(Some(serde_json::Value::Object(meta)));
        assert!(!MvpAgent::parse_interactive_trust_capability(&init));
    }

    #[test]
    fn parse_reopen_notice_capability_is_opt_in() {
        let with = |value: serde_json::Value| {
            let mut meta = serde_json::Map::new();
            meta.insert("fuigo/folderTrust".to_string(), value);
            init_with_meta(Some(serde_json::Value::Object(meta)))
        };
        assert!(MvpAgent::parse_folder_trust_reopen_notice_capability(&with(
            serde_json::json!({ "interactive": true, "v2": true, "reopenNotice": true })
        )));
        for value in [
            serde_json::json!({ "interactive": true, "v2": true }),
            serde_json::json!({ "v2": true, "reopenNotice": false }),
            serde_json::json!({ "v2": true, "reopenNotice": "true" }),
        ] {
            assert!(!MvpAgent::parse_folder_trust_reopen_notice_capability(&with(value.clone())), "{value}");
        }
        assert!(!MvpAgent::parse_folder_trust_reopen_notice_capability(&init_with_meta(None)));
    }

    fn reopen_target(
        id: &str,
    ) -> (ReloadTarget, tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>) {
        let (cmd_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let target = ReloadTarget {
            session_id: acp::SessionId::new(id),
            cmd_tx,
            initial_client_mcp_servers: Default::default(),
            plugins: crate::session::LivePluginRegistry::new(None),
            cwd: PathBuf::from("/u40/ws"),
        };
        (target, rx)
    }

    fn reopen_notices(rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>) -> Vec<String> {
        let mut notices = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let crate::session::SessionCommand::NotifyConfigNotice { notice } = cmd {
                notices.push(notice);
            }
        }
        notices
    }

    /// u40 P1: an opted-in client gets exactly one notice, on the prompting session only; a client that did not opt in
    /// gets nothing.
    #[test]
    fn reopen_notice_goes_once_to_the_prompting_session_of_an_opted_in_client() {
        let (asked, mut asked_rx) = reopen_target("asked");
        let (sibling, mut sibling_rx) = reopen_target("sibling");
        let prompting = acp::SessionId::new("asked");
        let targets = [asked, sibling];

        assert!(!send_reopen_notice(false, &prompting, &targets));
        assert!(reopen_notices(&mut asked_rx).is_empty());
        assert!(reopen_notices(&mut sibling_rx).is_empty());

        assert!(send_reopen_notice(true, &prompting, &targets));
        assert_eq!(reopen_notices(&mut asked_rx), vec![FOLDER_TRUST_REOPEN_NOTICE.to_owned()]);
        assert!(reopen_notices(&mut sibling_rx).is_empty());

        assert!(!send_reopen_notice(true, &acp::SessionId::new("gone"), &targets));
        assert!(reopen_notices(&mut asked_rx).is_empty());
    }

    #[test]
    fn request_serializes_camel_case_with_session_id() {
        let req = FolderTrustRequest {
            session_id: "sess-1".into(),
            cwd: "/repo".into(),
            workspace: "/repo".into(),
            config_kinds: vec!["mcp".into()],
            scope: FOLDER_TRUST_SCOPE.into(),
            reason: "upgrade".into(),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["scope"], "configAndCommands");
        assert_eq!(json["reason"], "upgrade");
        assert!(json.get("configKinds").is_some());
        assert!(json.get("config_kinds").is_none());
        // Leader Tier-2 routing reads `params.sessionId`; it must be present and non-empty
        // Regression guard: without it the leader silently drops the request
        assert_eq!(json["sessionId"], "sess-1");
        assert!(!json["sessionId"].as_str().unwrap().is_empty());
    }

    #[test]
    fn response_decodes_trust_reject_and_unknown_fail_closed() {
        // T9 (u35 t1): only an exact v2 grant trusts; a v1 reply (no scope), another scope, an unknown field, an
        // unknown outcome or garbage is a reject.
        assert_eq!(
            decode_trust_reply(r#"{"outcome":"trust","scope":"configAndCommands"}"#),
            FolderTrustOutcome::Trust
        );
        for raw in [
            r#"{"outcome":"trust"}"#,
            r#"{"outcome":"trust","scope":"config"}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","forever":true}"#,
            r#"{"outcome":"reject","scope":"configAndCommands"}"#,
            r#"{"outcome":"banana"}"#,
            "not json",
        ] {
            assert_eq!(decode_trust_reply(raw), FolderTrustOutcome::Reject, "{raw}");
        }
    }

    /// u38 F5: `duration` is absent (durable) or exactly `"process"`; every other shape is a reject, and the wire can't
    /// name the process outcome itself.
    #[test]
    fn u38_f5_decode_table() {
        assert_eq!(
            decode_trust_reply(r#"{"outcome":"trust","scope":"configAndCommands","duration":"process"}"#),
            FolderTrustOutcome::TrustForProcess
        );
        assert_eq!(
            decode_trust_reply(r#"{"outcome":"trust","scope":"configAndCommands"}"#),
            FolderTrustOutcome::Trust
        );
        for raw in [
            r#"{"outcome":"trust","scope":"configAndCommands","duration":"forever"}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","duration":"session"}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","duration":"Process"}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","duration":""}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","duration":null}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","duration":1}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","duration":["process"]}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","duration":"process","duration":"forever"}"#,
            r#"{"outcome":"trust","duration":"process"}"#,
            r#"{"outcome":"trust","scope":"config","duration":"process"}"#,
            r#"{"outcome":"reject","scope":"configAndCommands","duration":"process"}"#,
            r#"{"outcome":"trust_for_process","scope":"configAndCommands"}"#,
            r#"{"outcome":"trust_for_process","scope":"configAndCommands","duration":"process"}"#,
            r#"{"outcome":"trust","scope":"configAndCommands","duration":"process","forever":true}"#,
        ] {
            assert_eq!(decode_trust_reply(raw), FolderTrustOutcome::Reject, "{raw}");
        }
    }

    fn p180_drain_notices(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::session::SessionCommand>,
    ) -> Vec<String> {
        let mut notices = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let crate::session::SessionCommand::NotifyConfigNoticeIfNew { notice } = cmd {
                notices.push(notice);
            }
        }
        notices
    }

    /// P180 (P167 Astra LOW): the GUI prompt tells every covered session when a grant was not saved, and keeps the
    /// workspace gated (releasing the dedup key) when nothing was recorded.
    #[test]
    fn p180_gui_prompt_sends_a_notice_when_a_grant_is_not_saved() {
        use fuigo_workspace::folder_trust::{GrantOutcome, GrantRefuse, PersistStatus};
        let key = PathBuf::from("/p180/ws");
        let cwd = PathBuf::from("/p180/ws");
        let prompted = RefCell::new(std::collections::HashSet::from([key.clone()]));
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        let sessions = [tx1, tx2];

        // Not saved (u35 t1: no session-only grant): both sessions are told, the grant stops, the key is released.
        let not_saved = GrantOutcome::Granted {
            key: key.clone(),
            persist: PersistStatus::NotSaved { error: std::io::Error::other("denied") },
        };
        assert!(!settle_gui_grant(&not_saved, &cwd, &sessions, &prompted, &key));
        for rx in [&mut rx1, &mut rx2] {
            let notices = p180_drain_notices(rx);
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert!(notices[0].contains("stays untrusted"), "{notices:?}");
        }
        assert!(!prompted.borrow().contains(&key));
        prompted.borrow_mut().insert(key.clone());

        // Unrecorded: both sessions are told, the grant stops, the dedup key is released.
        let refused = GrantOutcome::Refused { reason: GrantRefuse::Unreadable };
        assert!(!settle_gui_grant(&refused, &cwd, &sessions, &prompted, &key));
        for rx in [&mut rx1, &mut rx2] {
            let notices = p180_drain_notices(rx);
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert!(notices[0].contains("trust store could not be read"), "{notices:?}");
        }
        assert!(!prompted.borrow().contains(&key), "an unrecorded grant releases the dedup key");

        // Saved: no notice, the grant goes ahead.
        prompted.borrow_mut().insert(key.clone());
        let saved = GrantOutcome::Granted { key: key.clone(), persist: PersistStatus::Durable };
        assert!(settle_gui_grant(&saved, &cwd, &sessions, &prompted, &key));
        for rx in [&mut rx1, &mut rx2] {
            assert!(p180_drain_notices(rx).is_empty());
        }
    }

    /// F5-N (owner requirement 2): a reload is offered and owed only on a grant that newly reached the trust store; never
    /// on one that was not saved (EROFS, EACCES), one already durable, one held for this process only, or a refusal.
    #[test]
    fn f5n_reload_is_offered_and_owed_only_on_a_durable_grant() {
        use fuigo_workspace::folder_trust::{GrantOutcome, GrantRefuse, PersistStatus};
        let key = PathBuf::from("/f5n/ws");
        let (asked, _asked_rx) = reopen_target("asked");
        let (sibling, _sibling_rx) = reopen_target("sibling");
        let targets = [asked, sibling];
        let not_saved = |errno| GrantOutcome::Granted {
            key: key.clone(),
            persist: PersistStatus::NotSaved { error: std::io::Error::from_raw_os_error(errno) },
        };
        let no_reload = [
            not_saved(30),
            not_saved(13),
            GrantOutcome::AlreadyDurable { key: key.clone() },
            GrantOutcome::Granted { key: key.clone(), persist: PersistStatus::ProcessOnly },
            GrantOutcome::Refused { reason: GrantRefuse::Unreadable },
            GrantOutcome::Refused { reason: GrantRefuse::InertBuild },
        ];
        for outcome in &no_reload {
            let owed = RefCell::new(std::collections::HashSet::new());
            assert!(!grant_offers_reload(outcome), "{outcome:?}");
            assert!(offer_reload(outcome, true, &targets, &owed).is_empty(), "{outcome:?} offers a reload");
            assert!(owed.borrow().is_empty(), "{outcome:?} owes a reload");
        }
        let durable = GrantOutcome::Granted { key, persist: PersistStatus::Durable };
        let ids = |sessions: Vec<acp::SessionId>| sessions.into_iter().map(|s| s.0.to_string()).collect::<Vec<_>>();
        let owed = RefCell::new(std::collections::HashSet::new());
        assert_eq!(ids(offer_reload(&durable, true, &targets, &owed)), ["asked", "sibling"], "one per covered session");
        assert_eq!(owed.borrow().len(), 2);
        // A direct client without `reload` is sent nothing, but the reload is still owed.
        let owed = RefCell::new(std::collections::HashSet::new());
        assert!(offer_reload(&durable, false, &targets, &owed).is_empty());
        assert_eq!(owed.borrow().len(), 2);
    }

    /// F5-N (owner requirement 3): a grant against a read-only trust store (a real EACCES from the kernel, and EROFS)
    /// comes back not saved: no reload is offered or owed, the folder stays untrusted, and every covered session is told
    /// the grant could not be saved and the folder stays untrusted.
    #[cfg(target_os = "linux")]
    #[test]
    fn f5n_a_read_only_trust_store_offers_no_reload_and_warns() {
        use fuigo_workspace::folder_trust::{GrantOutcome, PersistStatus};
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let _release = fuigo_test_support::EnvGuard::set(fuigo_version::TEST_VERSION_ENV, "0.0.0-sim");
        let _env_trust = fuigo_test_support::EnvGuard::unset("FUIGO_FOLDER_TRUST");
        let repo = tempfile::tempdir().unwrap();
        let key = dunce::canonicalize(repo.path()).unwrap();
        // `/sys` refuses every new file with EACCES, even to root (a chmod would not stop root).
        let denied = fuigo_workspace::folder_trust::grant_folder_trust_key_in(std::path::Path::new("/sys"), &key);
        assert!(
            matches!(&denied, GrantOutcome::Granted { persist: PersistStatus::NotSaved { error }, .. }
                if error.kind() == std::io::ErrorKind::PermissionDenied),
            "{denied:?}"
        );
        let read_only = GrantOutcome::Granted {
            key: key.clone(),
            persist: PersistStatus::NotSaved { error: std::io::Error::from_raw_os_error(30) },
        };
        for outcome in [denied, read_only] {
            let prompted = RefCell::new(std::collections::HashSet::from([key.clone()]));
            let owed = RefCell::new(std::collections::HashSet::new());
            let (target, mut rx) = reopen_target("f5n-read-only");
            let sessions = [target.cmd_tx.clone()];
            assert!(!settle_gui_grant(&outcome, &key, &sessions, &prompted, &key), "{outcome:?} took effect");
            assert!(offer_reload(&outcome, true, &[target], &owed).is_empty(), "{outcome:?} offers a reload");
            assert!(owed.borrow().is_empty(), "{outcome:?} owes a reload");
            let notices = p180_drain_notices(&mut rx);
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert!(
                notices[0].contains("Couldn't save folder trust") && notices[0].contains("the folder stays untrusted"),
                "{notices:?}"
            );
            assert!(!fuigo_workspace::folder_trust::decide_key(&key, false).is_trusted(), "the folder stays untrusted");
        }
    }
}
