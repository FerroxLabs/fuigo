#![cfg_attr(rustfmt, rustfmt::skip)]
use fuigo_shell::sampling::error::acp_error_text;
use std::path::Path;
use crate::config_write_queue::WriteFailure;
use agent_client_protocol as acp;
use tokio::task::JoinSet;
use fuigo_acp_lib::{AcpAgentTx, acp_send};
use super::actions::{
    PermissionModePersist, PermissionModeResult, ProbedAttachment, SubagentKillOutcome, TaskResult,
};
use super::agent::AgentId;
use crate::unified_log as ulog;
use fuigo_shell::sampling::error::{
    RATE_LIMITED_ERROR_CODE, error_detail_from_data, error_kind_str_from_error,
    format_rate_limited_user_message_with, http_status_from_error,
};
use fuigo_shell::session::ExtMethodResult;
use fuigo_shell::session::helpers::session_compact::{
    COMPACT_CANCELLED_MSG, CompactErrorKind, compact_error_kind,
};
use fuigo_shell::session::unified_list::ListScope;
/// Floor for the session create/load RPCs.
const SESSION_RPC_FLOOR: std::time::Duration = std::time::Duration::from_secs(180);
/// Headroom over the agent-side `.envrc` budget for the rest of session setup.
const SESSION_RPC_SLACK: std::time::Duration = std::time::Duration::from_secs(50);
/// Always covers the agent-side `.envrc` budget so the backstop cannot fire before the agent's own deadline.
/// Reads `FUIGO_ENVRC_TIMEOUT_SECS` in this process; the agent inherits the same environment.
pub(super) fn session_rpc_timeout() -> std::time::Duration {
    SESSION_RPC_FLOOR.max(fuigo_workspace::envrc::loader_budget() + SESSION_RPC_SLACK)
}
/// `acp_send` bounded by [`session_rpc_timeout`]; on expiry, an error naming `action` instead of an eternal spinner.
pub(crate) async fn acp_send_bounded<R, T>(
    request: T,
    tx: &tokio::sync::mpsc::UnboundedSender<R>,
    action: &str,
) -> Result<T::Response, acp::Error>
where
    T: fuigo_acp_lib::AcpRequest,
    R: From<fuigo_acp_lib::AcpArgs<T>> + std::fmt::Debug,
{
    let timeout = session_rpc_timeout();
    match tokio::time::timeout(timeout, acp_send(request, tx)).await {
        Ok(result) => result,
        Err(_elapsed) => {
            Err(
                acp::Error::new(
                    acp::ErrorCode::InternalError.into(),
                    format!(
                "{action} timed out after {}s. It may still finish in the background; \
                 retrying right away can run into the same delay.",
                timeout.as_secs()
            ),
                ),
            )
        }
    }
}
/// Typed progress message for session restore.
/// Keeps the progress channel from accepting arbitrary `TaskResult` variants.
pub(crate) struct RestoreProgressMsg {
    pub agent_id: AgentId,
    pub message: String,
}
pub(super) fn log_prompt_result(
    session_id: &acp::SessionId,
    result: &Result<acp::PromptResponse, acp::Error>,
) {
    let sid = &session_id.0;
    match result {
        Ok(_) => ulog::info("agent response complete", Some(sid), None),
        Err(e) => {
            ulog::error(
                "agent response failed",
                Some(sid),
                Some(serde_json::json!({"error": acp_error_text(e)})),
            )
        }
    }
}
/// Delay between post-install MCP-list re-probes (`Effect::RetryPluginCtaMcps`).
pub(super) const CTA_MCP_RETRY_DELAY_MS: u64 = 1000;
/// How long the CTA shows its "installed" confirmation before auto-dismissing.
pub(super) const CTA_INSTALLED_DISMISS_MS: u64 = 4000;
/// Origin check for a bracketed paste, run for every terminal: IME commits and a diverged tmux buffer arrive as
/// bracketed text that is not the clipboard text, and attaching the (unrelated) clipboard image for them is wrong.
/// `None` means the probe may continue; `Some` is the verdict that ends it.
pub(super) fn bracketed_origin_verdict<E>(
    bracketed: bool,
    payload: Option<&str>,
    came_from_clipboard: impl FnOnce(&str) -> Result<bool, E>,
) -> Option<ProbedAttachment> {
    if !bracketed {
        return None;
    }
    match came_from_clipboard(payload.unwrap_or("")) {
        Ok(true) => None,
        Ok(false) => Some(ProbedAttachment::ProbeDropped),
        Err(_) => Some(ProbedAttachment::ProbeFailed),
    }
}

/// Upper bound on the off-thread clipboard-attachment probe.
/// A wedged osascript read must not pin `paste_probe_in_flight` and silently stash every later send.
pub(super) const CLIPBOARD_PROBE_TIMEOUT_SECS: u64 = 10;
/// Picker search debounce ([`Effect::DebounceSessionSearch`]): long enough to coalesce a typing burst, short enough to feel live.
pub(super) const SESSION_SEARCH_DEBOUNCE_MS: u64 = 250;
/// Serializes ext-method params; `serde_json::Value` params cannot fail, so the logged `null` fallback is unreachable.
pub(super) fn raw_params<T: serde::Serialize>(params: &T) -> Box<serde_json::value::RawValue> {
    serde_json::value::to_raw_value(params).unwrap_or_else(|error| {
        tracing::error!(%error, "ext params did not serialize");
        serde_json::value::RawValue::NULL.to_owned()
    })
}
pub(crate) async fn fetch_working_diff(
    agent_view_id: AgentId,
    session_id: acp::SessionId,
    tx: AcpAgentTx,
) -> TaskResult {
    const MAX_BYTES: usize = 2 * 1024 * 1024;
    const MAX_LINES: usize = 20_000;
    let params = serde_json::json!({
        "sessionId": session_id.0.as_ref(), "from": "HEAD", "to": "working",
        "includePatch": true, "maxPatchBytes": MAX_BYTES, "maxPatchLines": MAX_LINES,
    });
    let req = acp::ExtRequest::new(
        "fuigo/git/diffs",
        raw_params(&params).into(),
    );
    let result = acp_send(req, &tx).await.map_err(|e| acp_error_user_text(&e)).and_then(|resp| {
        let reply: ExtMethodResult<fuigo_workspace::session::git::GitDiffsData> =
            serde_json::from_str(resp.0.get()).map_err(|_| "Invalid git diff response")?;
        if let Some(error) = reply.error {
            let message = error.as_str().or_else(|| error["message"].as_str()).unwrap_or("Could not load git diff");
            return Err(sanitize_user_error(message));
        }
        let data = reply.result.ok_or("Missing git diff result")?;
        // Bound each patch even if an older peer ignores the request limits.
        for patch in data.files.iter().filter_map(|file| file.patch.as_deref()) {
            if patch.len() > MAX_BYTES || patch.lines().count() > MAX_LINES {
                return Err("Diff exceeds size limits".into());
            }
        }
        data.collect_patches().filter(|s| !s.trim().is_empty())
            .ok_or_else(|| if data.files.is_empty() { "No working tree changes" } else { "No text patch available" }.to_owned())
    });
    TaskResult::WorkingDiffLoaded { agent_view_id, session_id, result }
}

/// Run the `fuigo/mcp/list` read after a CTA install and map it into a `TaskResult::PluginCtaMcpsLoaded`.
/// The read is uncached, which also nudges the shell to retry auth-required servers.
/// Shared by the immediate fetch and the delayed re-probe.
pub(super) async fn fetch_plugin_cta_mcps(
    agent_id: AgentId,
    session_id: acp::SessionId,
    plugin_name: String,
    tx: AcpAgentTx,
) -> TaskResult {
    let params = serde_json::json!({
        "sessionId": session_id.0.to_string(),
        "cache": false,
    });
    let req = acp::ExtRequest::new(
        "fuigo/mcp/list",
        serde_json::value::to_raw_value(&params)
            .expect("serialize mcp/list params")
            .into(),
    );
    let result = match acp_send(req, &tx).await {
        Ok(resp) => {
            let wrapper: serde_json::Value = serde_json::from_str(resp.0.get())
                .unwrap_or_default();
            let inner = wrapper.get("result").unwrap_or(&wrapper);
            serde_json::from_value::<
                crate::views::mcps_modal::McpsListResponse,
            >(inner.clone())
                .map(crate::views::mcps_modal::convert_list_response)
                .map_err(|_| "couldn't load server list".to_string())
        }
        Err(e) => Err(sanitize_user_error(&format!(
            "couldn't load server list: {}", acp_error_text(&e)
        ))),
    };
    TaskResult::PluginCtaMcpsLoaded {
        agent_id,
        plugin_name,
        result,
    }
}
pub(super) async fn fetch_btw_history(
    agent_id: AgentId,
    session_id: acp::SessionId,
    binding_epoch: u32,
    tx: AcpAgentTx,
) -> TaskResult {
    let req = acp::ExtRequest::new(
        "fuigo/btw/history",
        raw_params(&serde_json::json!({ "sessionId": session_id })).into(),
    );
    let result = match acp_send_bounded(req, &tx, "fuigo/btw/history").await {
        Ok(resp) => serde_json::from_str(resp.0.get())
            .map_err(|error| error.to_string()),
        Err(error) => Err(acp_error_text(&error)),
    };
    TaskResult::BtwHistoryLoaded { agent_id, binding_epoch, result }
}
/// Convert an ACP error to a user-friendly string for display.
/// Rate-limit errors render the free-usage paywall, else the server detail, else the auth-aware fallback (see [`format_rate_limited_user_message_with`]).
/// The server detail is rewritten in EVERY auth mode when the body pushes the provider's own
/// consumer subscription; only the auth-appropriate replacement copy differs.
/// All other errors render as the formatted request-failure banner text (status headline and sanitized detail).
pub(super) fn format_acp_error(err: &acp::Error, is_api_key_auth: bool) -> String {
    let verdicts = fuigo_shell::sampling::error_verdicts::error_verdicts_from_error(err);
    // P119: a disk-full verdict outranks the (possibly scrubbed) text.
    if verdicts.as_ref().is_some_and(|v| v.disk_full) {
        return sanitize_user_error(fuigo_fast_worktree::ENOSPC_OS_MESSAGE);
    }
    if fuigo_shell::acp_error::is_model_unavailable(err) {
        return sanitize_user_error_whole(&err.message);
    }
    if i32::from(err.code) == RATE_LIMITED_ERROR_CODE {
        let detail = error_data_detail(err);
        return sanitize_user_error(
            &format_rate_limited_user_message_with(
                detail.as_deref(),
                is_api_key_auth,
                verdicts.as_ref(),
            ),
        );
    }
    if err.code == acp::ErrorCode::InvalidParams && let Some(data) = &err.data
        && let Some(msg) = error_detail_from_data(data) && !msg.is_empty()
    {
        return sanitize_user_error(&msg);
    }
    let raw = error_data_detail(err)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| acp_error_text(err));
    crate::app::error_display::format_request_failure_typed(
            http_status_from_error(err),
            crate::app::error_display::wire_error_kind(error_kind_str_from_error(err)),
            &raw,
            verdicts.as_ref(),
        )
        .message()
}
/// One-line user text for an `acp::Error` shown outside the request-failure banner (session setup, list and action toasts).
pub(crate) fn acp_error_user_text(err: &acp::Error) -> String {
    sanitize_user_error(&acp_error_text(err))
}
/// Detail string carried in the error's `data` payload, if any.
fn error_data_detail(err: &acp::Error) -> Option<String> {
    err.data.as_ref().and_then(error_detail_from_data)
}
/// Error text for the manual `/compact` result.
/// A typed `data.kind` means the shell already normalized the payload at its wire boundary (`compact_error_data`), so it passes through untouched.
/// Re-sanitizing would re-truncate (our 200-char cap against the shell's 300 bytes).
/// Old-shell bare strings get the full scrub.
/// Cancel text survives verbatim for the dispatch match; empty data yields an empty message (terse render); Display is used only when data is absent.
pub(crate) fn compact_error_message(err: &acp::Error) -> String {
    if compact_error_kind(err).is_some() {
        return error_data_detail(err).unwrap_or_default();
    }
    let raw = if err.data.is_some() {
        error_data_detail(err).unwrap_or_default()
    } else {
        acp_error_text(err)
    };
    sanitize_user_error(&raw)
}
/// Manual `/compact` RPC failure, routed on the shell's typed discriminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactError {
    pub cancelled: bool,
    pub message: String,
}
/// Cancel-vs-failure comes from the typed `data.kind`; the text match is only the old-shell fallback (upstream bodies can echo the cancel phrase).
pub(crate) fn compact_error(err: &acp::Error) -> CompactError {
    let message = compact_error_message(err);
    let cancelled = match compact_error_kind(err) {
        Some(CompactErrorKind::Cancelled) => true,
        Some(CompactErrorKind::Failed) => false,
        None => message.contains(COMPACT_CANCELLED_MSG),
    };
    CompactError { cancelled, message }
}
/// Format a Duration for user-visible restore progress messages.
pub(super) fn format_restore_elapsed(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 {
        crate::views::dock::fmt_elapsed(secs)
    } else {
        format!("{}.{:01}s", secs, d.subsec_millis() / 100)
    }
}
/// CANONICAL wire parser for the worktree resume response.
/// Any other code consuming the `codeRestored` / `restoreSummary` / `restoreDegree` shape MUST go through this function; do not re-implement.
pub(crate) fn parse_worktree_restore_payload(
    result_obj: &serde_json::Value,
) -> (bool, Option<String>, Option<fuigo_workspace::session::git::RestoreDegree>) {
    let code_restored = result_obj
        .get("codeRestored")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let restore_summary = result_obj
        .get("restoreSummary")
        .and_then(|v| v.as_str())
        .map(String::from);
    let restore_degree = result_obj
        .get("restoreDegree")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok());
    (code_restored, restore_summary, restore_degree)
}
/// CANONICAL wire parser for `LoadSessionResponse._meta.codeRestore`.
/// Any other code consuming this shape MUST go through this function; do not re-implement.
pub(super) fn parse_session_load_restore_meta(
    resp_meta: Option<&acp::Meta>,
) -> (bool, Option<String>, Option<fuigo_workspace::session::git::RestoreDegree>) {
    let code_restore = resp_meta.and_then(|m| m.get("codeRestore"));
    let code_restored = code_restore
        .and_then(|r| r.get("restored"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let restore_summary = code_restore
        .and_then(|r| r.get("summary"))
        .and_then(|v| v.as_str())
        .map(String::from);
    let restore_degree = code_restore
        .and_then(|r| r.get("degree"))
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok());
    (code_restored, restore_summary, restore_degree)
}
/// CANONICAL wire parser for `LoadSessionResponse._meta["fuigo/runningPromptId"]`.
///
/// Returns the session's in-flight running prompt id when the session was loaded MID-turn (some other client is driving), otherwise `None`.
/// The loader adopts this id so subsequent live `session/update` deltas pass the `current_prompt_id` gate (see `app/acp_handler.rs`).
/// `pub(super)` for the reconnect re-init in `event_loop.rs`, which reads the same response meta.
pub(crate) fn parse_session_load_running_prompt_id(
    resp_meta: Option<&acp::Meta>,
) -> Option<String> {
    resp_meta
        .and_then(|m| m.get("fuigo/runningPromptId"))
        .and_then(|v| v.as_str())
        .map(String::from)
}
/// CANONICAL wire parser for the `session/new` / `session/load` response `_meta[SCHEDULER_BACKGROUND_LOOPS_META_KEY]`.
///
/// Carries whether THIS session's scheduled fires run as detached background subagents, as the shell resolved it when the session's actor spawned.
/// The pager stores it per session and must not re-resolve the setting.
/// A mid-session flip would make `/loop`'s wording describe a runtime the already-spawned session will never use.
/// `None` when the shell predates the key (or for gateway chat sessions, which have no local fires), leaving the reader on the startup seed.
pub(crate) fn parse_session_scheduler_background_loops(
    resp_meta: Option<&acp::Meta>,
) -> Option<bool> {
    resp_meta
        .and_then(|m| {
            m.get(fuigo_shell::session::SCHEDULER_BACKGROUND_LOOPS_META_KEY)
        })
        .and_then(|v| v.as_bool())
}
/// Whether `raw` is (or wraps) a disk-full / ENOSPC failure.
pub(crate) fn is_disk_full_error(raw: &str) -> bool {
    fuigo_shell::sampling::error_verdicts::is_disk_full_text(raw)
}
/// Sanitize an error string before showing it to the user.
///
/// Strips protocol jargon (ACP, JSON-RPC) and other technical noise that would be meaningless in a toast, and collapses known disk-full markers.
pub(crate) fn sanitize_user_error(raw: &str) -> String {
    sanitize_user_error_with_cap(raw, true)
}
/// [`sanitize_user_error`] without the 200-character cut, for a refusal or load reason that has to reach the person whole
/// (held elsewhere, a copy or rename refusal, a session load failure). Those render in scrollback, which wraps.
pub(crate) fn sanitize_user_error_whole(raw: &str) -> String {
    sanitize_user_error_with_cap(raw, false)
}
fn sanitize_user_error_with_cap(raw: &str, cap: bool) -> String {
    if is_disk_full_error(raw) {
        return fuigo_fast_worktree::ENOSPC_OS_MESSAGE.to_string();
    }
    static REPLACEMENTS: &[(&str, &str)] = &[
        ("ACP error:", "error:"),
        ("ACP request failed:", "request failed:"),
        ("JSON-RPC error", "request error"),
        ("acp_send", "request"),
        ("ExtRequest", "request"),
        ("ExtNotification", "notification"),
        ("Authentication required: ", ""),
        ("Authentication failed: ", ""),
    ];
    let mut result = fuigo_shell::sampling::error::rewrite_service_names(raw);
    for (pattern, replacement) in REPLACEMENTS {
        result = result.replace(pattern, replacement);
    }
    if cap && result.chars().count() > 200 {
        let truncated: String = result.chars().take(180).collect();
        result = format!("{truncated}...");
    }
    result
}
/// Additive session creation flags passed from the CLI through AppView into effects.
///
/// The flags map to built-in `BuiltinAgentName` profiles (`agentProfile`).
/// Independently, they gate the `ask_user_question` tool at the builder (`askUserQuestion`).
/// `--no-ask-user` always strips the tool, regardless of which profile was selected.
///
/// The `askUserQuestion` column is the value the pager stamps into `_meta`; `omitted` means the shell resolves the gate itself (default ON).
///
/// | plan  | subagents | ask-user | agentProfile                   | askUserQuestion    |
/// |-------|-----------|----------|--------------------------------|--------------------|
/// | false | false     | false    | `fuigo-build` (default)         | `false`            |
/// | false | true      | false    | `fuigo-build` (default)         | `false`            |
/// | false | false     | true     | `fuigo-build-ask-user`          | omitted (shell gate) |
/// | false | true      | true     | `fuigo-build-ask-user`          | omitted (shell gate) |
/// | true  | false     | false    | `fuigo-build-plan-no-subagents` | `false`            |
/// | true  | true      | false    | `fuigo-build-plan`              | `false`            |
/// | true  | false     | true     | `fuigo-build-plan-no-subagents` | omitted (shell gate) |
/// | true  | true      | true     | `fuigo-build-plan`              | omitted (shell gate) |
///
/// When [`Self::chat_mode`] is set (gateway light-frontend / `--chat`), Build `agentProfile` injection is omitted.
/// `_meta["fuigo/session"].kind` is stamped `"chat"` so the shell takes the `require_gateway` / thin profile.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionFlags {
    pub pager_dream: bool,
    pub plan_mode: bool,
    pub subagents: bool,
    pub ask_user: bool,
    /// Restore code state on resume (`--restore-code`).
    /// Injected as `fuigo/restore_code` into `LoadSession` meta, or passed
    /// as `restoreCode` in the `resume_session` ACP payload for worktrees.
    pub restore_code: Option<bool>,
    pub agent_override: Option<serde_json::Value>,
    /// Always-approve for this session (`_meta.yoloMode`).
    pub yolo_mode: bool,
    /// Auto (classifier) permission mode (`_meta.autoMode`). Mutually exclusive
    /// with `yolo_mode` on the agent; both may be set only if yolo wins at spawn.
    pub auto_mode: bool,
    /// Gateway light-frontend (`kind: "chat"`); `--chat` / `/chat`.
    /// Mutually exclusive with Build plan profiles: profiles are omitted and a warn is logged when plan flags are also set.
    pub chat_mode: bool,
    /// Effective screen mode label (`ScreenMode::meta_label`), stamped into every `PromptRequest._meta.screenMode`.
    /// Feeds minimal-vs-regular usage telemetry.
    /// `None` (key omitted) only under `Default` in tests; real launches always know their mode.
    pub screen_mode_label: Option<&'static str>,
    /// Active auth is API key (not OAuth/session); drives rate-limit copy in `format_acp_error`.
    /// Default `false` (OAuth copy) for tests.
    pub is_api_key_auth: bool,
    /// Startup resume target deferred to the worktree handler after missing local id/title resolution.
    /// Worktree failure messages append the no-match hint only when the failing target equals this value.
    pub resume_local_miss: Option<String>,
    pub pinned_local_resume: Option<(String, std::path::PathBuf)>,
    /// `--always-approve` / `--permission-mode` was given: it wins over a resumed session's stored mode (F3-SNAP-14).
    pub permission_mode_from_cli: bool,
}
impl SessionFlags {
    /// Resolve the agent profile name from the flags.
    ///
    /// Returns `None` for the default `fuigo-build` profile (no `_meta` needed; it already includes TaskTool).
    /// Chat mode never injects a Build profile (remote owns agent behavior).
    pub(super) fn agent_profile(&self) -> Option<&'static str> {
        if self.chat_mode {
            return None;
        }
        match (self.plan_mode, self.subagents, self.ask_user) {
            (true, true, _) => Some("fuigo-build-plan"),
            (true, false, _) => Some("fuigo-build-plan-no-subagents"),
            (false, _, true) => Some("fuigo-build-ask-user"),
            (false, _, false) => None,
        }
    }
    /// Build the `_meta` JSON value for ACP `NewSessionRequest` / `LoadSessionRequest`.
    ///
    /// In practice always `Some`: the permission seeds (`yoloMode` / `autoMode`) are emitted unconditionally.
    /// An absent key is not the same as off; see the emit-site comment below.
    /// `--no-ask-user` always forces `askUserQuestion: false` into the meta, even when paired with `FUIGO_AGENT`.
    /// The env var chooses the *agent*, but the tool-strip is independent.
    /// Chat mode additionally stamps `fuigo/session.kind`.
    pub(crate) fn to_meta(&self) -> Option<acp::Meta> {
        let mut meta = serde_json::Map::new();
        if self.pager_dream {
            crate::client_identity::stamp_pager_dream(&mut meta);
        }
        if self.chat_mode {
            if self.plan_mode || self.agent_override.is_some()
                || std::env::var("FUIGO_AGENT").ok().is_some_and(|s| !s.trim().is_empty())
            {
                tracing::warn!(
                    "chat mode active: omitting Build agentProfile (plan/agent override ignored)"
                );
            }
        } else if let Some(ref profile) = self.agent_override {
            meta.insert("agentProfile".into(), profile.clone());
        } else if std::env::var("FUIGO_AGENT").ok().is_some_and(|s| !s.trim().is_empty())
        {} else if let Some(profile) = self.agent_profile() {
            meta.insert("agentProfile".into(), serde_json::json!(profile));
        }
        if self.chat_mode {
            meta.insert("fuigo/session".into(), serde_json::json!({ "kind": "chat" }));
        }
        if !self.ask_user {
            meta.insert("askUserQuestion".into(), serde_json::json!(false));
        }
        meta.insert("yoloMode".into(), serde_json::json!(self.yolo_mode));
        meta.insert(
            "autoMode".into(),
            serde_json::json!(super::dispatch::effective_auto(
                self.yolo_mode,
                self.auto_mode
            )),
        );
        // The shell stores a command-line mode, even `ask`, so a later resume is never looser.
        if self.permission_mode_from_cli {
            meta.insert("fuigo/permissionModeFromCli".into(), serde_json::json!(true));
        }
        if meta.is_empty() { None } else { Some(meta) }
    }
}
/// Workspace-bind `_meta` keys **always** forbidden on chat create/load.
///
/// [`scrub_chat_workspace_bind_meta`] also strips `fuigo/cloud_existing_workspace`.
#[allow(dead_code)]
pub(super) const CHAT_FORBIDDEN_WORKSPACE_BIND_KEYS: &[&str] = &[
    "envId",
    "fuigo/cloud_server_id",
];
/// Stamp `_meta["fuigo/session"].kind = "chat"` and strip Build `agentProfile`.
pub(super) fn apply_chat_kind_meta(meta: &mut Option<acp::Meta>) {
    let obj = meta.get_or_insert_with(acp::Meta::new);
    obj.insert("fuigo/session".into(), serde_json::json!({ "kind": "chat" }));
    obj.remove("agentProfile");
}
/// Shared chat create/load/worktree meta finalize: chat kind, then scrub.
pub(super) fn finalize_chat_session_meta(meta: &mut Option<acp::Meta>, is_chat_path: bool) {
    if !is_chat_path {
        return;
    }
    apply_chat_kind_meta(meta);
    scrub_chat_workspace_bind_meta(meta);
}
/// Remove client workspace-bind keys from chat create/load meta (defense in depth).
///
/// Never keep `envId`, Direct hub `fuigo/cloud_server_id`, or `fuigo/cloud_existing_workspace`.
pub(super) fn scrub_chat_workspace_bind_meta(meta: &mut Option<acp::Meta>) {
    let Some(obj) = meta.as_mut() else {
        return;
    };
    for key in CHAT_FORBIDDEN_WORKSPACE_BIND_KEYS {
        obj.remove(*key);
    }
    obj.remove("fuigo/cloud_existing_workspace");
}
/// Metadata returned from effect execution so the event loop can patch state that requires a spawned task handle (e.g., auth AbortHandle).
#[derive(Default)]
pub(crate) struct EffectMeta {
    /// Auth abort handle and its request sequence.
    /// The event loop must install this into `AppView.auth_state` if the current auth state still matches the sequence.
    pub auth_abort_handle: Option<(u64, tokio::task::AbortHandle)>,
    /// Auth URL poll abort handle and request sequence (installed on `AppView.auth_url_poll_handle` when the seq still matches).
    pub auth_url_poll_handle: Option<(u64, tokio::task::AbortHandle)>,
}
/// Extract the first user prompt text from a session's `chat_history.jsonl`.
///
/// Returns the first line of the `<user_query>` content (if present), or the first line of the raw user message text.
#[allow(clippy::disallowed_methods, reason = "read-only: reads chat_history.jsonl for the first-prompt preview")]
pub(super) fn extract_first_user_prompt(
    info: &fuigo_shell::session::info::Info,
) -> Option<String> {
    use std::io::BufRead;
    let history_path = fuigo_shell::session::persistence::session_dir(info)
        .join("chat_history.jsonl");
    let file = std::fs::File::open(history_path).ok()?;
    let reader = std::io::BufReader::new(file);
    for line in reader.lines() {
        let line = line.ok()?;
        let v: serde_json::Value = serde_json::from_str(&line).ok()?;
        if v.get("type").and_then(|t| t.as_str()) != Some("user") {
            continue;
        }
        let content = v.get("content");
        let text = content
            .and_then(|c| c.as_array())
            .and_then(|arr| {
                arr
                    .iter()
                    .find_map(|block| {
                        if block.get("type")?.as_str()? == "text" {
                            block.get("text")?.as_str().map(String::from)
                        } else {
                            None
                        }
                    })
            })
            .or_else(|| content.and_then(|c| c.as_str()).map(String::from))?;
        if let Some(start) = text.find("<user_query>") {
            let after = &text[start + "<user_query>".len()..];
            let end = after.find("</user_query>").unwrap_or(after.len());
            let query = after[..end].trim();
            if !query.is_empty() && !query.starts_with('<') {
                return Some(query.to_string());
            }
        }
    }
    None
}
/// Typed deserialization so schema drift is caught at compile time.
/// Synthetic user messages (auto-continue, doom-loop) are excluded.
pub(super) fn count_chat_history_stats(history_path: &Path) -> (usize, usize) {
    use std::io::BufRead;
    use fuigo_shell::sampling::{AssistantItem, ConversationItem, UserItem};
    let mut turn_count = 0usize;
    let mut tool_call_count = 0usize;
    let Ok(file) = std::fs::File::open(history_path) else {
        return (0, 0);
    };
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        match serde_json::from_str::<ConversationItem>(&line) {
            Ok(ConversationItem::User(UserItem { synthetic_reason: None, .. })) => {
                turn_count += 1;
            }
            Ok(ConversationItem::Assistant(AssistantItem { ref tool_calls, .. })) => {
                tool_call_count += tool_calls.len();
            }
            _ => {}
        }
    }
    (turn_count, tool_call_count)
}
/// Degraded conversations lane on `fuigo/session/list`, parsed from the response's `_meta["fuigo/partial"]` envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationsPartial {
    NoOauth,
    Timeout,
    Error,
}
impl ConversationsPartial {
    /// Picker notice for a degraded conversations lane.
    pub(crate) fn picker_notice(self) -> &'static str {
        match self {
            Self::NoOauth => "Couldn't load your chats: log in with /login",
            Self::Timeout | Self::Error => "Couldn't load conversations: retry",
        }
    }
}
/// Read `_meta["fuigo/partial"]` from a session-list payload.
/// `None` when the conversations lane completed (or was skipped); unknown reasons degrade to [`ConversationsPartial::Error`].
pub(super) fn parse_session_list_partial(
    payload: &serde_json::Value,
) -> Option<ConversationsPartial> {
    let partial = payload.get("_meta")?.get("fuigo/partial")?;
    if partial.get("conversations").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    Some(
        match partial.get("reason").and_then(|v| v.as_str()) {
            Some("no_oauth") => ConversationsPartial::NoOauth,
            Some("timeout") => ConversationsPartial::Timeout,
            _ => ConversationsPartial::Error,
        },
    )
}
/// Reads `_meta["fuigo/listScope"]` from a session-list payload.
pub(super) fn parse_session_list_scope(payload: &serde_json::Value) -> ListScope {
    match payload
        .get("_meta")
        .and_then(|m| m.get("fuigo/listScope"))
        .and_then(|v| v.as_str())
    {
        Some("repo") => ListScope::Repo,
        Some("all") => ListScope::All,
        _ => ListScope::Cwd,
    }
}
/// Parse the `fuigo/session/list` response payload (the unwrapped `{ "sessions": [...] }` object) into [`SessionPickerEntry`] rows.
///
/// Shared by the resume picker ([`Effect::FetchSessionList`]) and the dashboard's non-leader idle-session fallback ([`Effect::FetchDashboardSessions`]).
/// Sharing one parser keeps both label sets identical.
/// Sessions older than 30 days, and sessions with no usable user prompt (empty `summary` after fallbacks), are dropped.
pub(super) fn parse_session_picker_entries(
    payload: &serde_json::Value,
) -> Vec<crate::app::app_view::SessionPickerEntry> {
    parse_session_picker_entries_with(payload, |ids| {
        fuigo_shell::session::resolve_local_session_ids_any_cwd(ids)
    })
}

/// [`parse_session_picker_entries`] with an injectable local-session resolver.
///
/// `resolve_local` receives candidate ids and returns the subset persisted on disk; each call is a full
/// `~/.fuigo/sessions` walk, so the relabel pass must hand it the whole list at once.
pub(super) fn parse_session_picker_entries_with(
    payload: &serde_json::Value,
    resolve_local: impl Fn(&[&str]) -> std::io::Result<std::collections::HashSet<String>>,
) -> Vec<crate::app::app_view::SessionPickerEntry> {
    use crate::app::app_view::SessionPickerEntry;
    let entries: Vec<serde_json::Value> = payload
        .get("sessions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let now = chrono::Utc::now();
    let cutoff = now - chrono::Duration::days(30);
    let mut parsed: Vec<SessionPickerEntry> = entries
        .into_iter()
        .filter_map(|v| {
            let id = v
                .get("sessionId")
                .or_else(|| v.get("session_id"))
                .and_then(|s| s.as_str())?
                .to_string();
            let summary = v
                .get("summary")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            let first_prompt = v
                .get("firstPrompt")
                .or_else(|| v.get("first_prompt"))
                .and_then(|s| s.as_str())
                .map(String::from);
            let is_conversation = v
                .get("_meta")
                .and_then(|m| m.get("fuigo/session"))
                .and_then(|s| s.get("kind"))
                .and_then(|k| k.as_str()) == Some("chat");
            let parsed_updated: Option<chrono::DateTime<chrono::Utc>> = v
                .get("updatedAt")
                .or_else(|| v.get("updated_at"))
                .and_then(|s| s.as_str())
                .and_then(|s| s.parse().ok());
            let parsed_created: Option<chrono::DateTime<chrono::Utc>> = v
                .get("createdAt")
                .or_else(|| v.get("created_at"))
                .and_then(|s| s.as_str())
                .and_then(|s| s.parse().ok());
            let updated_at: chrono::DateTime<chrono::Utc> = match parsed_updated {
                Some(ts) => {
                    if !is_conversation && ts < cutoff {
                        return None;
                    }
                    ts
                }
                None => {
                    if !is_conversation {
                        return None;
                    }
                    parsed_created.unwrap_or(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH)
                }
            };
            use fuigo_tools::implementations::skills::skill::extract_skill_display_text;
            let display = if let Some(ref fp) = first_prompt {
                if let Some(d) = extract_skill_display_text(fp) {
                    d
                } else if !summary.is_empty() {
                    extract_skill_display_text(&summary).unwrap_or(summary)
                } else {
                    fp.lines().next().unwrap_or_default().trim().to_string()
                }
            } else if !summary.is_empty() {
                extract_skill_display_text(&summary).unwrap_or(summary)
            } else {
                let info_cwd = v
                    .get("cwd")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string();
                let info = fuigo_shell::session::info::Info {
                    id: acp::SessionId::new(id.clone()),
                    cwd: info_cwd,
                };
                extract_first_user_prompt(&info).unwrap_or_default()
            };
            let created_at: chrono::DateTime<chrono::Utc> = parsed_created
                .unwrap_or(updated_at);
            let cwd_str = v
                .get("cwd")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            let hostname = v.get("hostname").and_then(|s| s.as_str()).map(String::from);
            let source = if is_conversation {
                "conversation".to_string()
            } else {
                v.get("source").and_then(|s| s.as_str()).unwrap_or("local").to_string()
            };
            let model_id = v
                .get("modelId")
                .or_else(|| v.get("model_id"))
                .and_then(|s| s.as_str())
                .map(String::from);
            let num_messages = v
                .get("numMessages")
                .or_else(|| v.get("num_messages"))
                .and_then(|n| n.as_u64())
                .unwrap_or(0) as usize;
            let last_active_at: Option<chrono::DateTime<chrono::Utc>> = v
                .get("lastActiveAt")
                .or_else(|| v.get("last_active_at"))
                .and_then(|s| s.as_str())
                .and_then(|s| s.parse().ok());
            let branch = v.get("branch").and_then(|s| s.as_str()).map(String::from);
            let worktree_label = v
                .get("worktreeLabel")
                .or_else(|| v.get("worktree_label"))
                .and_then(|s| s.as_str())
                .map(String::from);
            let last_turn_summary = v
                .get("lastTurnSummary")
                .or_else(|| v.get("last_turn_summary"))
                .and_then(|s| s.as_str())
                .map(String::from);
            let last_recap = v
                .get("lastRecap")
                .or_else(|| v.get("last_recap"))
                .and_then(|s| s.as_str())
                .map(String::from);
            let session_kind = v
                .get("sessionKind")
                .or_else(|| v.get("session_kind"))
                .and_then(|s| s.as_str())
                .map(String::from);
            let repo_name = crate::views::session_picker::repo_name_from_cwd(&cwd_str);
            Some(SessionPickerEntry {
                id,
                summary: display,
                updated_at,
                created_at,
                cwd: cwd_str,
                hostname,
                source,
                model_id,
                num_messages,
                last_active_at,
                branch,
                repo_name,
                worktree_label,
                last_turn_summary,
                last_recap,
                session_kind,
                card_detail: None,
            })
        })
        .filter_map(|mut e| {
            if e.summary.is_empty() {
                if e.source == "conversation" {
                    e.summary = "Untitled".to_string();
                } else {
                    return None;
                }
            }
            Some(e)
        })
        .collect();
    // The shell labels a row `remote` when it is absent from the cwd buckets it scanned, so a session stored
    // under another cwd is still local. One storage walk classifies the whole list; the shell's labels are
    // still usable without the disk check, so a failed walk degrades instead of failing
    let remote_ids: Vec<&str> = parsed
        .iter()
        .filter(|e| e.source == "remote")
        .map(|e| e.id.as_str())
        .collect();
    if remote_ids.is_empty() {
        return parsed;
    }
    let local_ids = match resolve_local(&remote_ids) {
        Ok(ids) => ids,
        Err(error) => {
            tracing::warn!(%error, "session list local-session resolution failed");
            return parsed;
        }
    };
    // A conversation row can share an id with a Build row; only the rows that supplied the ids may flip
    for e in parsed
        .iter_mut()
        .filter(|e| e.source == "remote" && local_ids.contains(&e.id))
    {
        e.source = "local".to_string();
    }
    parsed
}
/// Convert a resume-picker session into a dormant dashboard roster row.
///
/// Used by the non-leader dashboard fallback.
/// Local on-disk sessions have no live activity signal, so they map to [`RosterActivity::Dormant`] and render in the dashboard's **Inactive** group.
/// The label, cwd, model, and worktree badge all come straight from the picker entry.
pub(super) fn session_picker_entry_to_roster(
    e: &crate::app::app_view::SessionPickerEntry,
) -> crate::app::roster::RosterEntry {
    use crate::app::roster::{RosterActivity, RosterEntry, RosterOrigin};
    let last_change = e.last_active_at.unwrap_or(e.updated_at);
    RosterEntry {
        session_id: e.id.clone(),
        title: Some(e.summary.clone()).filter(|s| !s.trim().is_empty()),
        cwd: e.cwd.clone(),
        is_worktree: e.worktree_label.is_some(),
        model_id: e.model_id.clone(),
        yolo: false,
        activity: RosterActivity::Dormant,
        last_turn_summary: e.last_turn_summary.clone(),
        resident: false,
        last_change_unix_ms: last_change.timestamp_millis(),
        origin: RosterOrigin {
            kind: e.source.clone(),
            host: e.hostname.clone(),
        },
    }
}
/// `keep_saved_key`: an account switch, which leaves the saved key alone. `Some`: a Flux browser key was signed out.
pub(super) async fn send_logout(
    tx: &AcpAgentTx,
    keep_saved_key: bool,
) -> Result<Option<fuigo_shell::auth::flux_signin::SignedOut>, String> {
    let req = acp::ExtRequest::new(
        "fuigo/auth/logout",
        serde_json::value::to_raw_value(&serde_json::json!({ "keepSavedKey": keep_saved_key }))
            .expect("serialize auth/logout params")
            .into(),
    );
    acp_send(req, tx)
        .await
        .map(|response| flux_sign_out(&response))
        .map_err(|error| acp_error_user_text(&error))
}
/// What the agent says a Flux sign-out did, directly in the result or in the extension envelope's `result`.
pub(super) fn flux_sign_out(
    response: &acp::ExtResponse,
) -> Option<fuigo_shell::auth::flux_signin::SignedOut> {
    let value: serde_json::Value = serde_json::from_str(response.0.get()).ok()?;
    let field = fuigo_shell::auth::flux_signin::SignedOut::FIELD;
    let found = value.get(field).or_else(|| value.get("result")?.get(field))?;
    serde_json::from_value(found.clone()).ok()
}
/// Best-effort `fuigo/auth/cancel`: stops the shell's device/loopback wait so a later login is single-flight.
/// Errors are ignored; the UI already left `Authenticating`.
/// `request_seq` scopes the cancel to the abandoned attempt.
pub(super) async fn send_auth_cancel(tx: &AcpAgentTx, request_seq: u64) -> TaskResult {
    let req = acp::ExtRequest::new(
        "fuigo/auth/cancel",
        serde_json::value::to_raw_value(
                &serde_json::json!({ "request_seq": request_seq }),
            )
            .expect("serialize auth/cancel params")
            .into(),
    );
    if let Err(e) = acp_send(req, tx).await {
        tracing::debug!(error = %acp_error_text(&e), "auth cancel ext request failed (ignored)");
    }
    TaskResult::AuthCancelComplete
}
/// Best-effort `fuigo/btw/cancel`: the shell stops the side question's model call. Errors are ignored; the panel is already gone.
pub(super) async fn send_btw_cancel(
    tx: &AcpAgentTx,
    session_id: &acp::SessionId,
    request_id: uuid::Uuid,
) -> TaskResult {
    let req = acp::ExtRequest::new(
        "fuigo/btw/cancel",
        serde_json::value::to_raw_value(
                &serde_json::json!({
                    "sessionId": session_id.0.to_string(),
                    "requestId": request_id.to_string(),
                }),
            )
            .expect("serialize btw/cancel params")
            .into(),
    );
    if let Err(e) = acp_send(req, tx).await {
        tracing::debug!(error = %acp_error_text(&e), "btw cancel ext request failed (ignored)");
    }
    TaskResult::BtwCancelComplete
}
pub(super) async fn send_check_subscription(
    tx: &AcpAgentTx,
    verify: Option<u64>,
) -> TaskResult {
    let req = acp::ExtRequest::new(
        "fuigo/auth/check_subscription",
        serde_json::value::to_raw_value(&serde_json::json!({}))
            .expect("serialize check_subscription params")
            .into(),
    );
    match acp_send(req, tx).await {
        Ok(resp) => {
            let meta = serde_json::from_str::<serde_json::Value>(resp.0.get())
                .ok()
                .and_then(|v| v.get("meta").cloned());
            TaskResult::CheckSubscriptionComplete {
                verify,
                meta,
            }
        }
        Err(e) => {
            tracing::warn!(error = %acp_error_text(&e), "check_subscription failed");
            crate::unified_log::warn(
                "subscription.check.rpc_failed",
                None,
                Some(serde_json::json!({
                    "verify": verify,
                    "error": acp_error_text(&e),
                })),
            );
            TaskResult::CheckSubscriptionComplete {
                verify,
                meta: None,
            }
        }
    }
}
/// One-shot subscription re-check for the credit-limit retry flow.
/// Same ACP call as `send_check_subscription` but returns a `CreditLimitRecheckComplete`.
/// The dispatch layer then decides whether to retry the stashed prompt or show the upsell.
pub(super) async fn send_credit_limit_recheck(
    tx: &AcpAgentTx,
    agent_id: AgentId,
) -> TaskResult {
    let req = acp::ExtRequest::new(
        "fuigo/auth/check_subscription",
        serde_json::value::to_raw_value(&serde_json::json!({}))
            .expect("serialize check_subscription params")
            .into(),
    );
    match acp_send(req, tx).await {
        Ok(resp) => {
            let meta = serde_json::from_str::<serde_json::Value>(resp.0.get())
                .ok()
                .and_then(|v| v.get("meta").cloned());
            TaskResult::CreditLimitRecheckComplete {
                agent_id,
                meta,
            }
        }
        Err(e) => {
            tracing::warn!(error = %acp_error_text(&e), "credit_limit_recheck failed");
            TaskResult::CreditLimitRecheckComplete {
                agent_id,
                meta: None,
            }
        }
    }
}
pub(super) async fn send_authenticate(
    tx: &AcpAgentTx,
    request_seq: u64,
    method_id: acp::AuthMethodId,
    use_oauth: bool,
    force_interactive: bool,
) -> TaskResult {
    let mut meta = serde_json::json!({
        "use_oauth": use_oauth,
        "request_seq": request_seq,
    });
    if force_interactive {
        meta["force_interactive"] = serde_json::json!(true);
    }
    let req = acp::AuthenticateRequest::new(method_id).meta(meta.as_object().cloned());
    match acp_send(req, tx).await {
        Ok(resp) => {
            ulog::info("auth completed", None, None);
            TaskResult::AuthComplete {
                request_seq,
                meta: resp.meta.map(serde_json::Value::Object),
            }
        }
        Err(e) => {
            let error = sanitize_user_error(&acp_error_text(&e));
            ulog::error(
                "auth failed",
                None,
                Some(serde_json::json!({"error": &error})),
            );
            TaskResult::AuthFailed {
                request_seq,
                error,
            }
        }
    }
}
/// Translate a settings-registry key and value into the matching shell helper call.
/// Type mismatches return an error (not panic) so a spawned task doesn't crash the pager.
/// Unknown keys also return a descriptive error.
pub(crate) async fn persist_setting(
    key: crate::settings::SettingKey,
    value: crate::settings::SettingValue,
) -> Result<(), String> {
    use crate::settings::SettingValue;
    fn kind_mismatch(key: &str, expected: &str, got: &SettingValue) -> String {
        format!("persist_setting({key}) expected {expected}, got {got:?}")
    }
    match key {
        "compact_mode" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("compact_mode", "Bool", &value));
            };
            fuigo_shell::util::config::set_compact_mode(b)
                .await
                .map_err(|e| e.to_string())
        }
        "trace_upload" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("trace_upload", "Bool", &value));
            };
            fuigo_shell::util::config::set_trace_upload(b)
                .await
                .map_err(|e| e.to_string())
        }
        "feedback_trace_card" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("feedback_trace_card", "Bool", &value));
            };
            fuigo_shell::util::config::set_feedback_trace_card(b)
                .await
                .map_err(|e| e.to_string())
        }
        "show_timestamps" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("show_timestamps", "Bool", &value));
            };
            fuigo_shell::util::config::set_show_timestamps(b)
                .await
                .map_err(|e| e.to_string())
        }
        "page_flip_on_send" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("page_flip_on_send", "Bool", &value));
            };
            fuigo_shell::util::config::set_page_flip_on_send(b)
                .await
                .map_err(|e| e.to_string())
        }
        "confirm_before_rewind" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("confirm_before_rewind", "Bool", &value));
            };
            fuigo_shell::util::config::set_confirm_before_rewind(b)
                .await
                .map_err(|e| e.to_string())
        }
        "combine_queued_prompts" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("combine_queued_prompts", "Bool", &value));
            };
            fuigo_shell::util::config::set_combine_queued_prompts(b)
                .await
                .map_err(|e| e.to_string())
        }
        "follow_up_behavior" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("follow_up_behavior", "Enum", &value));
            };
            fuigo_shell::util::config::set_follow_up_behavior(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "show_timeline" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("show_timeline", "Bool", &value));
            };
            fuigo_shell::util::config::set_show_timeline(b)
                .await
                .map_err(|e| e.to_string())
        }
        "simple_mode" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("simple_mode", "Bool", &value));
            };
            fuigo_shell::util::config::set_simple_mode(b)
                .await
                .map_err(|e| e.to_string())
        }
        "contextual_hints.undo" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("contextual_hints.undo", "Bool", &value));
            };
            fuigo_shell::util::config::set_contextual_hint_undo(b)
                .await
                .map_err(|e| e.to_string())
        }
        "contextual_hints.plan_mode" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("contextual_hints.plan_mode", "Bool", &value));
            };
            fuigo_shell::util::config::set_contextual_hint_plan_mode(b)
                .await
                .map_err(|e| e.to_string())
        }
        "contextual_hints.image_input" => {
            let SettingValue::Bool(b) = value else {
                return Err(
                    kind_mismatch("contextual_hints.image_input", "Bool", &value),
                );
            };
            fuigo_shell::util::config::set_contextual_hint_image_input(b)
                .await
                .map_err(|e| e.to_string())
        }
        "contextual_hints.send_now" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("contextual_hints.send_now", "Bool", &value));
            };
            fuigo_shell::util::config::set_contextual_hint_send_now(b)
                .await
                .map_err(|e| e.to_string())
        }
        "contextual_hints.small_screen" => {
            let SettingValue::Bool(b) = value else {
                return Err(
                    kind_mismatch("contextual_hints.small_screen", "Bool", &value),
                );
            };
            fuigo_shell::util::config::set_contextual_hint_small_screen(b)
                .await
                .map_err(|e| e.to_string())
        }
        "contextual_hints.word_select" => {
            let SettingValue::Bool(b) = value else {
                return Err(
                    kind_mismatch("contextual_hints.word_select", "Bool", &value),
                );
            };
            fuigo_shell::util::config::set_contextual_hint_word_select(b)
                .await
                .map_err(|e| e.to_string())
        }
        "contextual_hints.ssh_wrap" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("contextual_hints.ssh_wrap", "Bool", &value));
            };
            fuigo_shell::util::config::set_contextual_hint_ssh_wrap(b)
                .await
                .map_err(|e| e.to_string())
        }
        "contextual_hints.export_copy" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch(
                    "contextual_hints.export_copy",
                    "Bool",
                    &value,
                ));
            };
            fuigo_shell::util::config::set_contextual_hint_export_copy(b)
                .await
                .map_err(|e| e.to_string())
        }
        "theme" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("theme", "Enum", &value));
            };
            fuigo_shell::util::config::set_theme(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "auto_dark_theme" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("auto_dark_theme", "Enum", &value));
            };
            fuigo_shell::util::config::set_auto_dark_theme(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "auto_light_theme" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("auto_light_theme", "Enum", &value));
            };
            fuigo_shell::util::config::set_auto_light_theme(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "default_model" => {
            let SettingValue::String(s) = value else {
                return Err(kind_mismatch("default_model", "String", &value));
            };
            fuigo_shell::util::config::set_default_model(s)
                .await
                .map_err(|e| e.to_string())
        }
        "scroll_speed" => {
            let SettingValue::Int(i) = value else {
                return Err(kind_mismatch("scroll_speed", "Int", &value));
            };
            fuigo_shell::util::config::set_scroll_speed(i)
                .await
                .map_err(|e| e.to_string())
        }
        "scroll_mode" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("scroll_mode", "Enum", &value));
            };
            fuigo_shell::util::config::set_scroll_mode(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "invert_scroll" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("invert_scroll", "Bool", &value));
            };
            fuigo_shell::util::config::set_invert_scroll(b)
                .await
                .map_err(|e| e.to_string())
        }
        "display_refresh_auto_cadence" => {
            let SettingValue::Bool(b) = value else {
                return Err(
                    kind_mismatch("display_refresh_auto_cadence", "Bool", &value),
                );
            };
            fuigo_shell::util::config::set_display_refresh_auto_cadence(b)
                .await
                .map_err(|e| e.to_string())
        }
        "scroll_lines" => {
            let SettingValue::Int(i) = value else {
                return Err(kind_mismatch("scroll_lines", "Int", &value));
            };
            fuigo_shell::util::config::set_scroll_lines(i)
                .await
                .map_err(|e| e.to_string())
        }
        "default_selected_permission" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("default_selected_permission", "Enum", &value));
            };
            fuigo_shell::util::config::set_default_selected_permission(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "cancel_subagents_on_turn_cancel" => {
            let SettingValue::Enum(s) = value else {
                return Err(
                    kind_mismatch("cancel_subagents_on_turn_cancel", "Enum", &value),
                );
            };
            fuigo_shell::util::config::set_cancel_subagents_on_turn_cancel(
                    s.to_string(),
                )
                .await
                .map_err(|e| e.to_string())
        }
        "vim_mode" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("vim_mode", "Bool", &value));
            };
            fuigo_shell::util::config::set_vim_mode(b)
                .await
                .map_err(|e| e.to_string())
        }
        "remember_tool_approvals" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("remember_tool_approvals", "Bool", &value));
            };
            fuigo_shell::util::config::set_remember_tool_approvals(b)
                .await
                .map_err(|e| e.to_string())
        }
        "toolset.ask_user_question.timeout_enabled" => {
            let SettingValue::Bool(b) = value else {
                return Err(
                    kind_mismatch(
                        "toolset.ask_user_question.timeout_enabled",
                        "Bool",
                        &value,
                    ),
                );
            };
            fuigo_shell::util::config::set_ask_user_question_timeout_enabled(b)
                .await
                .map_err(|e| e.to_string())
        }
        "features.subagent_model_inheritance" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch(
                    "features.subagent_model_inheritance",
                    "Bool",
                    &value,
                ));
            };
            fuigo_shell::util::config::set_subagent_model_inheritance(b)
                .await
                .map_err(|e| e.to_string())
        }
        "show_thinking_blocks" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("show_thinking_blocks", "Bool", &value));
            };
            fuigo_shell::util::config::set_show_thinking_blocks(b)
                .await
                .map_err(|e| e.to_string())
        }
        "group_tool_verbs" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("group_tool_verbs", "Bool", &value));
            };
            fuigo_shell::util::config::set_group_tool_verbs(b)
                .await
                .map_err(|e| e.to_string())
        }
        "collapsed_edit_blocks" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("collapsed_edit_blocks", "Bool", &value));
            };
            fuigo_shell::util::config::set_collapsed_edit_blocks(b)
                .await
                .map_err(|e| e.to_string())
        }
        "prompt_suggestions" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("prompt_suggestions", "Bool", &value));
            };
            fuigo_shell::util::config::set_prompt_suggestions(b)
                .await
                .map_err(|e| e.to_string())
        }
        "keep_text_selection" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("keep_text_selection", "Enum", &value));
            };
            fuigo_shell::util::config::set_keep_text_selection(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "respect_manual_folds" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("respect_manual_folds", "Bool", &value));
            };
            tokio::task::spawn_blocking(move || crate::appearance::persist_respect_manual_folds(
                    b,
                ))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
        }
        "render_mermaid" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("render_mermaid", "Enum", &value));
            };
            fuigo_shell::util::config::set_render_mermaid(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "hunk_tracker_mode" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("hunk_tracker_mode", "Enum", &value));
            };
            fuigo_shell::util::config::set_hunk_tracker_mode(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "screen_mode" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("screen_mode", "Enum", &value));
            };
            fuigo_shell::util::config::set_screen_mode(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "tool_density" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("tool_density", "Enum", &value));
            };
            fuigo_shell::util::config::set_tool_density(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "voice_keybind_enabled" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("voice_keybind_enabled", "Bool", &value));
            };
            fuigo_shell::util::config::set_voice_keybind_enabled(b)
                .await
                .map_err(|e| e.to_string())
        }
        "voice_capture_mode" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("voice_capture_mode", "Enum", &value));
            };
            fuigo_shell::util::config::set_voice_capture_mode(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "voice_stt_language" => {
            let SettingValue::Enum(s) = value else {
                return Err(kind_mismatch("voice_stt_language", "Enum", &value));
            };
            fuigo_shell::util::config::set_voice_stt_language(s.to_string())
                .await
                .map_err(|e| e.to_string())
        }
        "max_thoughts_width" => {
            let SettingValue::Int(i) = value else {
                return Err(kind_mismatch("max_thoughts_width", "Int", &value));
            };
            fuigo_shell::util::config::set_max_thoughts_width(i)
                .await
                .map_err(|e| e.to_string())
        }
        "show_tips" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("show_tips", "Bool", &value));
            };
            fuigo_shell::util::config::set_show_tips(b)
                .await
                .map_err(|e| e.to_string())
        }
        "auto_update" => {
            let SettingValue::Bool(b) = value else {
                return Err(kind_mismatch("auto_update", "Bool", &value));
            };
            fuigo_shell::util::config::set_auto_update(b)
                .await
                .map_err(|e| e.to_string())
        }
        "fork_secondary_model" => {
            let SettingValue::String(s) = value else {
                return Err(kind_mismatch("fork_secondary_model", "String", &value));
            };
            fuigo_shell::util::config::set_fork_secondary_model(s)
                .await
                .map_err(|e| e.to_string())
        }
        other => Err(format!("unknown setting key for persist: `{other}`")),
    }
}
/// [`persist_permission_mode_and_notify`] with the tab and mode its result settles.
pub(crate) async fn persist_permission_mode_tracked(
    canonical: &'static str,
    session_id: Option<acp::SessionId>,
    persist: PermissionModePersist,
    before: crate::app::actions::PermissionModeSnapshot,
    tx: AcpAgentTx,
) -> TaskResult {
    persist_permission_mode_latest(canonical, session_id, persist, before, tx, None, None).await
}
/// Enqueue synchronously. Only the disk work runs on the FIFO, never an ACP round trip.
pub(crate) fn queue_config_write<T: Send + 'static>(
    write: impl Future<Output = Result<T, String>> + Send + 'static,
) -> impl Future<Output = Result<T, WriteFailure>> {
    let runtime = tokio::runtime::Handle::current();
    let done = crate::config_write_queue::run(move || runtime.block_on(write));
    async move {
        done.await.unwrap_or_else(|_| Err(WriteFailure::unqueued("the write did not finish")))
    }
}
/// [`persist_permission_mode_tracked`] where `latest` holds the newest change asked for on the tab.
/// A change that loosens the tab and is no longer the newest is neither checked, saved nor sent (checked before the
/// owner check and again before the save). `stale` holds the window default's newest writer, the request id
/// through which the tab's changes are void (it closed or runs another session), and the state shared with the event loop
/// (the window default when it was tightened with no save). A later writer saves its own value, so this one never writes
/// over it; a change that did not loosen the window default applied to it at once, so it is saved even when void, as the
/// window default of now when that is tighter.
pub(crate) async fn persist_permission_mode_latest(
    canonical: &'static str,
    session_id: Option<acp::SessionId>,
    persist: PermissionModePersist,
    before: crate::app::actions::PermissionModeSnapshot,
    tx: AcpAgentTx,
    latest: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    stale: Option<(
        std::sync::Arc<std::sync::atomic::AtomicU64>,
        Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
        crate::app::actions::SharedModeSaves,
    )>,
) -> TaskResult {
    let (tab, request) = (before.tab, before.request);
    let (loosening, tab_waits) = change_waits(canonical, persist, &before);
    let superseded = move || {
        tab_waits
            && latest
                .as_ref()
                .is_some_and(|l| l.load(std::sync::atomic::Ordering::SeqCst) != request)
    };
    let loosens_window = crate::app::actions::approval_rank(canonical)
        > crate::app::actions::approval_rank(before.window_canonical());
    // The window default to save, decided when asked; `None` when this change's does not apply (for a tightening: only
    // when a later one was saved, as a later one that is refused saves nothing). A loosening with one to save has started
    // its save (quit then waits for it).
    let settle = stale.as_ref().map(|(_, _, saves)| saves.clone());
    let save_value = move || {
        let Some((window, void, saves)) = stale.as_ref() else {
            return Some(canonical);
        };
        let after = |id: &std::sync::atomic::AtomicU64| id.load(std::sync::atomic::Ordering::SeqCst) > request;
        let mut saves = crate::app::actions::ModeSaves::lock(saves);
        let tightened = saves.tightened_since(request);
        if !loosening {
            saves.note_tightening_saved(request);
        }
        if after(window) || loosens_window && (tightened.is_some() || void.as_deref().is_some_and(after)) {
            return (!loosening && !saves.tightening_saved_after(request)).then_some(canonical);
        }
        if loosening {
            saves.start(request);
        }
        // The file may still hold the looser default this change replaced, so a tighter one of now is saved, not skipped.
        Some(
            tightened
                .filter(|now| {
                    crate::app::actions::approval_rank(now) < crate::app::actions::approval_rank(canonical)
                })
                .unwrap_or(canonical),
        )
    };
    let result = if superseded() {
        PermissionModeResult::Superseded
    } else {
        permission_mode_result(canonical, session_id, persist, before, tx, superseded, save_value).await
    };
    // A best-effort (pre-session) save or a restore was never counted in flight, so it settles nothing.
    if matches!(
        persist,
        PermissionModePersist::BestEffort | PermissionModePersist::Restore(_)
    ) {
        if let Some(saves) = settle.as_ref() {
            crate::app::actions::ModeSaves::lock(saves).settle(request);
        }
        return result.into_task_result();
    }
    TaskResult::PermissionModeResolved { tab, canonical, request, loosening, tab_waits, result }
}
/// Body for `Effect::PersistPermissionMode`. Factored out for testability.
///
/// 0. For an existing session, ask whether this window may change it (with the shared leader only its owner may); a refused
///    change is reported like a failed save and neither saved nor announced.
/// 1. A shared leader that acknowledges changes accepts the session change before the default is saved.
/// 2. Older agents receive the notification first for a loosening and after the save otherwise.
/// 3. Return the matching `TaskResult`.
pub(crate) async fn persist_permission_mode_and_notify(
    canonical: &'static str,
    session_id: Option<acp::SessionId>,
    persist: PermissionModePersist,
    before: crate::app::actions::PermissionModeSnapshot,
    tx: AcpAgentTx,
) -> TaskResult {
    permission_mode_result(canonical, session_id, persist, before, tx, || false, move || Some(canonical))
        .await
        .into_task_result()
}
/// Whether a refusable change loosens its tab or the window default (so that part waits), and whether it loosens
/// the tab itself. A pre-session change is never refusable, so nothing of it waits.
fn change_waits(
    canonical: &'static str,
    persist: PermissionModePersist,
    before: &crate::app::actions::PermissionModeSnapshot,
) -> (bool, bool) {
    use crate::app::actions::{approval_rank, loosens};
    match persist {
        PermissionModePersist::WithRollback(tab_mode) | PermissionModePersist::Cycle(tab_mode) => (
            loosens(canonical, tab_mode, before),
            approval_rank(canonical) > approval_rank(tab_mode),
        ),
        PermissionModePersist::BestEffort | PermissionModePersist::Restore(_) => (false, false),
    }
}
/// [`persist_permission_mode_and_notify`] as a [`PermissionModeResult`].
async fn permission_mode_result(
    canonical: &'static str,
    session_id: Option<acp::SessionId>,
    persist: PermissionModePersist,
    before: crate::app::actions::PermissionModeSnapshot,
    tx: AcpAgentTx,
    superseded: impl Fn() -> bool + Send + Sync + 'static,
    save_value: impl Fn() -> Option<&'static str> + Send + Sync + 'static,
) -> PermissionModeResult {
    let config_str: &'static str = canonical;
    if let PermissionModePersist::Restore(written) = persist {
        // Only a file still holding the unapplied value goes back; retried once.
        let put_back = queue_config_write(async move {
            use fuigo_shell::util::config::restore_ui_permission_mode;
            if restore_ui_permission_mode(written, config_str).await.is_err() {
                restore_ui_permission_mode(written, config_str).await.map_err(|e| e.to_string())?;
            }
            Ok(())
        }).await;
        return permission_mode_outcome(put_back, persist, config_str, before);
    }
    // `ui.permission_mode` is the default every new window starts from: a change the leader refuses for this session (a
    // window that does not own it) must not become that default (1.0.30 Windows check).
    let mut supports_ack = false;
    if let Some(sid) = session_id.as_ref() {
        match session_owner_check(sid, &tx).await {
            OwnerCheck::Allowed { mode_ack } => supports_ack = mode_ack,
            OwnerCheck::Refused(refusal) => {
                tracing::warn!(%refusal, "permission mode change refused for this session; not saved as the default");
                return match persist {
                    PermissionModePersist::WithRollback(rollback) | PermissionModePersist::Cycle(rollback) => {
                        PermissionModeResult::Refused { session_id: sid.clone(), rollback, before, error: refusal }
                    }
                    PermissionModePersist::BestEffort | PermissionModePersist::Restore(_) => {
                        permission_mode_outcome(Err(WriteFailure::unqueued(refusal)), persist, config_str, before)
                    }
                };
            }
            OwnerCheck::OutOfDateLeader => {
                tracing::warn!("the shared leader predates owner_check; permission mode not saved or sent");
                return match persist {
                    PermissionModePersist::WithRollback(rollback) | PermissionModePersist::Cycle(rollback) => {
                        PermissionModeResult::NotSavedOldLeader { rollback, before }
                    }
                    PermissionModePersist::BestEffort | PermissionModePersist::Restore(_) => permission_mode_outcome(
                        Err(WriteFailure::unqueued("the shared leader is out of date")),
                        persist,
                        config_str,
                        before,
                    ),
                };
            }
        }
    }
    // The owner check can be slow: a newer change asked for meanwhile wins before anything is sent.
    if superseded() {
        return PermissionModeResult::Superseded;
    }
    let (loosening, tab_waits) = change_waits(canonical, persist, &before);
    if (supports_ack || loosening) && let Some(sid) = session_id.as_ref() {
        let mut sent = send_yolo_mode_changed(config_str, sid, &tx, supports_ack).await;
        let refused = |e: &acp::Error| supports_ack && e.code == acp::Error::invalid_request().code;
        if !tab_waits && sent.as_ref().is_err_and(|e| !refused(e)) {
            sent = send_yolo_mode_changed(config_str, sid, &tx, supports_ack).await;
        }
        if let Err(e) = sent {
            let error = acp_error_text(&e);
            return match persist {
                PermissionModePersist::WithRollback(rollback) | PermissionModePersist::Cycle(rollback) => {
                    if refused(&e) {
                        PermissionModeResult::Refused { session_id: sid.clone(), rollback, before, error }
                    } else {
                        // A lost reply can hide a successful loosening. Put the stricter mode back.
                        if supports_ack && tab_waits
                            && let Err(e) = send_yolo_mode_changed(rollback, sid, &tx, true).await
                        {
                            tracing::warn!("could not put the session back to {rollback}: {}", acp_error_text(&e));
                        }
                        PermissionModeResult::NotNotified { rollback, before, error: WriteFailure::unqueued(error) }
                    }
                }
                _ => permission_mode_outcome(Err(WriteFailure::unqueued(error)), persist, config_str, before),
            };
        }
    }
    if loosening
        && let Some(sid) = session_id.as_ref()
        && let PermissionModePersist::WithRollback(rollback) | PermissionModePersist::Cycle(rollback) = persist
    {
        // A newer change asked for while the session was being told, or while this save waited for the file,
        // wins; nothing of this one is saved.
        let confirmed = Some(PermissionModeResult::Saved { value: config_str });
        let saved = if superseded() {
            Ok(None)
        } else if save_value().is_none() {
            // The tab still confirms, but a later window default keeps the file.
            Ok(confirmed)
        } else {
            queue_config_write(async move {
                if superseded() {
                    return Ok(None);
                }
                let mut skipped = false;
                let result = fuigo_shell::util::config::update_config_as_user(|cfg| {
                    skipped = superseded();
                    if !skipped && let Some(value) = save_value() {
                        cfg.ui.permission_mode = Some(value.to_string());
                    }
                }).await;
                match result {
                    _ if skipped => Ok(None),
                    Ok(()) => Ok(confirmed),
                    Err(_) if superseded() => Ok(None),
                    Err(e) if tab_waits && e.is::<fuigo_shell::util::config::ConfigWriteFailure>() => {
                        Ok(Some(PermissionModeResult::SessionOnly { error: WriteFailure::pending(e.to_string()) }))
                    }
                    Err(e) => Err(e.to_string()),
                }
            }).await
        };
        if let Ok(Some(result)) = saved {
            return result;
        }
        // A tab that waited is not loosened after all, so its session goes straight back (a tightening).
        let mut back = Ok(());
        if tab_waits {
            back = send_yolo_mode_changed(rollback, sid, &tx, supports_ack).await;
            if back.is_err() {
                back = send_yolo_mode_changed(rollback, sid, &tx, supports_ack).await;
            }
        }
        if let Err(e) = &back {
            tracing::warn!("could not put the session back to {rollback}: {}", acp_error_text(e));
        }
        return match saved {
            Err(mut error) => {
                if let Err(e) = back {
                    error.message.push_str(&format!("; the session could not be put back: {}", acp_error_text(&e)));
                }
                permission_mode_outcome(Err(error), persist, config_str, before)
            }
            _ => PermissionModeResult::Superseded,
        };
    }
    let disk_outcome = queue_config_write(async move {
        fuigo_shell::util::config::update_config_as_user(|cfg| {
            let value = save_value();
            let held = cfg
                .ui
                .permission_mode
                .as_deref()
                .and_then(crate::app::actions::PermissionModeKind::from_canonical);
            // `None`: a change asked for after this one was saved. Its value stays when it is stricter.
            let keep = value.is_none()
                && held.is_some_and(|held| held.approval_rank() < crate::app::actions::approval_rank(config_str));
            if !keep {
                cfg.ui.permission_mode = Some(value.unwrap_or(config_str).to_string());
            }
        })
        .await
        .map_err(|e| e.to_string())
    }).await;
    // A tab that tightened stays tighter even when its save fails, so the session is told about it either way.
    if !supports_ack && let Some(sid) = session_id.as_ref()
        && (should_send_yolo_acp_notification(&disk_outcome, persist) || !tab_waits)
    {
        let mut sent = send_yolo_mode_changed(config_str, sid, &tx, false).await;
        if sent.is_err() && !tab_waits {
            // The tab already shows the tighter mode, so try once more before the session is left looser.
            sent = send_yolo_mode_changed(config_str, sid, &tx, false).await;
        }
        if let Err(e) = sent {
            tracing::warn!("Failed to send yolo_mode_changed notification: {}", acp_error_text(&e));
            if let PermissionModePersist::WithRollback(rollback) | PermissionModePersist::Cycle(rollback) = persist {
                let error = match disk_outcome {
                    Ok(()) => WriteFailure::unqueued(acp_error_text(&e)),
                    Err(mut error) => {
                        error.message = format!("{}; also could not save the default: {}", acp_error_text(&e), error.message);
                        error
                    }
                };
                return PermissionModeResult::NotNotified { rollback, before, error };
            }
        }
    }
    permission_mode_outcome(disk_outcome, persist, config_str, before)
}
/// `fuigo/yolo_mode_changed` for `canonical`, sent to the agent for the tab's session `session_id` only (Astra
/// R6 H1: a tab's change never reaches its sibling sessions in the window).
async fn send_yolo_mode_changed(
    canonical: &'static str,
    session_id: &acp::SessionId,
    tx: &AcpAgentTx,
    supports_ack: bool,
) -> Result<(), acp::Error> {
    let params = serde_json::json!({
        "yolo_mode": canonical == "always-approve",
        "auto_mode": canonical == "auto",
        "permission_mode": canonical,
        "sessionId": session_id.0.as_ref(),
    });
    if supports_ack {
        let request = acp::ExtRequest::new("fuigo/yolo_mode_changed", raw_params(&params).into());
        return acp_send(request, tx).await.map(|_| ());
    }
    let notification = acp::ExtNotification::new(
        "fuigo/yolo_mode_changed",
        raw_params(&params).into(),
    );
    acp_send(notification, tx).await
}
/// Whether this client may change `session_id`: [`fuigo_shell::leader::protocol::SESSION_OWNER_CHECK_METHOD`] (refused
/// for a window that does not own the session under the shared leader; always allowed in direct mode).
async fn session_owner_check(session_id: &acp::SessionId, tx: &AcpAgentTx) -> OwnerCheck {
    let params = serde_json::json!({ "sessionId": session_id.0.to_string() });
    let request = acp::ExtRequest::new(
        fuigo_shell::leader::protocol::SESSION_OWNER_CHECK_METHOD,
        serde_json::value::to_raw_value(&params)
            .expect("serialize owner_check params")
            .into(),
    );
    match acp_send(request, tx).await {
        Ok(response) => OwnerCheck::Allowed {
            mode_ack: serde_json::from_str::<serde_json::Value>(response.0.get())
                .is_ok_and(|v| v["permissionModeAck"] == true),
        },
        // A leader older than the method (kept running after an upgrade) cannot say who owns the session.
        Err(e) if e.code == acp::Error::method_not_found().code => OwnerCheck::OutOfDateLeader,
        Err(e) => OwnerCheck::Refused(acp_error_text(&e)),
    }
}
/// The answer to [`session_owner_check`].
enum OwnerCheck {
    Allowed { mode_ack: bool },
    Refused(String),
    OutOfDateLeader,
}
/// Whether to fire the ACP `fuigo/yolo_mode_changed` notification.
/// `WithRollback` and `Cycle` suppress on disk failure (the change rolls back, so the agent must not see the optimistic
/// value); `BestEffort` always fires.
pub(super) fn should_send_yolo_acp_notification<E>(
    disk_outcome: &Result<(), E>,
    persist: PermissionModePersist,
) -> bool {
    match (disk_outcome, persist) {
        (_, PermissionModePersist::BestEffort) => true,
        (_, PermissionModePersist::Restore(_)) => false,
        (Ok(()), PermissionModePersist::WithRollback(_) | PermissionModePersist::Cycle(_)) => true,
        (Err(_), PermissionModePersist::WithRollback(_) | PermissionModePersist::Cycle(_)) => false,
    }
}
pub(super) fn marketplace_outcome_succeeded(
    outcome: &fuigo_hooks_plugins_types::ActionOutcome,
) -> bool {
    outcome.status == fuigo_hooks_plugins_types::OutcomeStatus::Success
}
/// Extract the typed kill outcome from an `fuigo/task/kill` ext response.
///
/// The agent serializes `ExtMethodResult<KillTaskResponse>`, so the outcome lives at `result.outcome` (`{"result":{"taskId":..,"outcome":"not_found"}}`).
/// Deserializes through the same wire DTOs the agent serializes so the contract stays typed end-to-end.
/// Those DTOs are `fuigo_shell::extensions::task::KillTaskResponse` and `fuigo_shell::session::result::ExtMethodResult`.
/// Returns `None` for error envelopes (`result: null`) or unparseable payloads; the dispatcher treats that as "clear pending state, keep the row".
/// Probing the top level with untyped JSON here was why the tasks-pane ✗ never removed stale (`not_found`) rows after a session resume.
pub(super) fn parse_kill_outcome(
    resp: &str,
) -> Option<fuigo_tools::types::KillOutcome> {
    use fuigo_shell::extensions::task::KillTaskResponse;
    use fuigo_shell::session::result::ExtMethodResult;
    serde_json::from_str::<ExtMethodResult<KillTaskResponse>>(resp)
        .ok()
        .and_then(|envelope| envelope.result)
        .map(|payload| payload.outcome)
}
/// Map an `fuigo/subagent/cancel` response (payload under `result`) to a kill outcome.
/// Prefers the typed `outcome`; falls back to the legacy `cancelled` bool for an older shell or an unknown future `kind`.
/// An error/unparseable body is `RpcFailed` (the subagent may still be running, so leave the row alone).
pub(super) fn parse_subagent_kill_outcome(resp: &str) -> SubagentKillOutcome {
    use fuigo_shell::extensions::task::{
        CancelSubagentResponse, SubagentCancelOutcomeDto,
    };
    let Some(payload) = serde_json::from_str::<
        ExtMethodResult<CancelSubagentResponse>,
    >(resp)
        .ok()
        .and_then(|envelope| envelope.result) else {
        return SubagentKillOutcome::RpcFailed;
    };
    match payload.outcome {
        Some(SubagentCancelOutcomeDto::Cancelled) => SubagentKillOutcome::StoppedLive,
        Some(SubagentCancelOutcomeDto::AlreadyFinished { status }) => {
            SubagentKillOutcome::NothingLive {
                status: Some(status),
            }
        }
        Some(SubagentCancelOutcomeDto::NotFound) => {
            SubagentKillOutcome::NothingLive {
                status: None,
            }
        }
        Some(SubagentCancelOutcomeDto::Unknown) | None => {
            if payload.cancelled {
                SubagentKillOutcome::StoppedLive
            } else {
                SubagentKillOutcome::NothingLive {
                        status: None,
                    }
            }
        }
    }
}
/// Map disk-write outcome and persist variant to the correct `TaskResult`.
pub(super) fn route_permission_mode_result(
    disk_outcome: Result<(), String>,
    persist: PermissionModePersist,
    config_str: &'static str,
    before: crate::app::actions::PermissionModeSnapshot,
) -> TaskResult {
    permission_mode_outcome(disk_outcome.map_err(WriteFailure::unqueued), persist, config_str, before).into_task_result()
}
/// [`route_permission_mode_result`] as a [`PermissionModeResult`]. A failed save of a change that can roll back
/// (`WithRollback`, and a Shift+Tab `Cycle`) rolls it back; only a pre-session save keeps the optimistic mode.
fn permission_mode_outcome(
    disk_outcome: Result<(), WriteFailure>,
    persist: PermissionModePersist,
    config_str: &'static str,
    before: crate::app::actions::PermissionModeSnapshot,
) -> PermissionModeResult {
    match (disk_outcome, persist) {
        (Ok(()), _) => PermissionModeResult::Saved { value: config_str },
        (
            Err(e),
            PermissionModePersist::WithRollback(prev_canonical) | PermissionModePersist::Cycle(prev_canonical),
        ) => {
            tracing::warn!("failed to save permission mode preference: {} — rolling back", e.message);
            PermissionModeResult::SaveFailed {
                rollback: prev_canonical,
                before,
                error: e,
            }
        }
        (Err(e), PermissionModePersist::BestEffort | PermissionModePersist::Restore(_)) => {
            tracing::warn!("failed to save permission mode preference (best-effort): {}", e.message);
            PermissionModeResult::BestEffortSaveFailed { error: e }
        }
    }
}
/// Fire-and-forget blocking write of one `[hints]` value to config.toml.
/// `what` names the preference for log messages.
pub(super) fn persist_hint(
    tasks: &mut JoinSet<TaskResult>,
    key: &'static str,
    value: impl Into<toml_edit::Value> + Send + 'static,
    what: &'static str,
) {
    tasks
        .spawn(async move {
            match tokio::task::spawn_blocking(move || crate::config_toml_edit::set_hint(
                    key,
                    value,
                ))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("failed to persist {what}: {e}"),
                Err(e) => tracing::warn!("failed to persist {what} (join error): {e}"),
            }
            TaskResult::CancelComplete
        });
}
/// Fire-and-forget write of `[keys].vim` to config.toml, on the ordered config write queue so two quick changes
/// commit in the order they were made (independent blocking writes could leave the older value).
pub(super) fn persist_keys_vim(tasks: &mut JoinSet<TaskResult>, value: &'static str) {
    let done = crate::config_write_queue::run(move || {
        crate::config_toml_edit::set_keys_vim(value).map_err(|e| e.to_string())
    });
    tasks.spawn(async move {
        match done.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("failed to persist [keys] vim: {}", e.acknowledge()),
            Err(_) => tracing::warn!("failed to persist [keys] vim: the write queue went away"),
        }
        TaskResult::CancelComplete
    });
}
/// Map a billing config into a [`CreditBalance`].
///
/// Prefers the newer credits-config fields (`credit_usage_percent`, `current_period`).
/// Falls back to the deprecated `monthly_limit`/`used`/`billing_period_end`.
/// Shared by `Effect::FetchBilling` and `Effect::FetchAppBilling` so every pager UI path derives identical usage values from the same config.
pub(super) fn credit_balance_from_config(
    c: fuigo_shell::extensions::billing::BillingConfig,
) -> crate::views::credit_bar::CreditBalance {
    let limit = c.monthly_limit.map(|v| v.val).unwrap_or(0);
    let used = c.used.map(|v| v.val).unwrap_or(0);
    let has_credit_pct = c.credit_usage_percent.is_some();
    let usage_pct = match c.credit_usage_percent {
        Some(pct) => pct.clamp(0.0, 100.0),
        None if limit > 0 => (used as f64 / limit as f64 * 100.0).min(100.0),
        None => 0.0,
    };
    let period_end_display = c
        .current_period
        .as_ref()
        .and_then(|p| p.end.clone())
        .or(c.billing_period_end)
        .and_then(|s| {
            chrono::DateTime::parse_from_rfc3339(&s)
                .ok()
                .map(|dt| {
                    dt.with_timezone(&chrono::Local).format("%B %-d, %H:%M").to_string()
                })
        });
    let on_demand_val = c.on_demand_cap.map(|v| v.val).unwrap_or(0);
    let pay_as_you_go = on_demand_val > 0;
    let on_demand_cap_cents = if on_demand_val > 0 { Some(on_demand_val) } else { None };
    let on_demand_used_cents = c
        .on_demand_used
        .map(|v| v.val)
        .unwrap_or_else(|| (used - limit).max(0));
    let effective_usage_pct = if on_demand_val > 0 {
        if usage_pct >= 100.0 {
            (on_demand_used_cents as f64 / on_demand_val as f64 * 100.0).min(100.0)
        } else if has_credit_pct {
            usage_pct
        } else {
            let total_budget = limit + on_demand_val;
            if total_budget > 0 {
                (used as f64 / total_budget as f64 * 100.0).min(100.0)
            } else {
                0.0
            }
        }
    } else {
        usage_pct
    };
    let period_type = c.current_period.as_ref().and_then(|p| p.period_type.clone());
    crate::views::credit_bar::CreditBalance {
        usage_pct,
        effective_usage_pct,
        period_end_display,
        pay_as_you_go,
        on_demand_cap_cents,
        on_demand_used_cents: Some(on_demand_used_cents),
        prepaid_balance_cents: c.prepaid_balance.map(|v| v.val),
        period_type,
        is_unified_billing_user: c.is_unified_billing_user,
    }
}
/// Whether the balance carries a non-zero prepaid credit balance (signed cents).
pub(super) fn has_prepaid_credits(
    balance: Option<&crate::views::credit_bar::CreditBalance>,
) -> bool {
    balance.and_then(|b| b.prepaid_balance_cents).map(i64::abs).is_some_and(|c| c > 0)
}
/// Fetch the user's auto top-up rule via the `fuigo/auto-topup-rule` extension.
/// A transport failure yields [`AutoTopupFetch::Unchanged`] so the caller keeps any cached rule rather than treating the blip as "no auto top-up".
pub(super) async fn fetch_auto_topup_info(
    tx: &fuigo_acp_lib::AcpAgentTx,
) -> crate::views::credit_bar::AutoTopupFetch {
    use crate::views::credit_bar::AutoTopupFetch;
    let req = acp::ExtRequest::new(
        "fuigo/auto-topup-rule",
        serde_json::value::to_raw_value(&serde_json::json!({}))
            .expect("serialize auto-topup params")
            .into(),
    );
    let Ok(resp) = acp_send(req, tx).await else {
        return AutoTopupFetch::Unchanged;
    };
    let wrapper: serde_json::Value = serde_json::from_str(resp.0.get())
        .unwrap_or_default();
    let result = wrapper.get("result").unwrap_or(&wrapper);
    parse_auto_topup_response(result)
}
/// Map an `fuigo/auto-topup-rule` payload to an [`AutoTopupFetch`].
/// A body that fails to deserialize is a fetch error (`Unchanged`, keep the cached rule), not a definitive "no rule".
/// A malformed response therefore can't silently flip the credits warning.
pub(super) fn parse_auto_topup_response(
    result: &serde_json::Value,
) -> crate::views::credit_bar::AutoTopupFetch {
    use crate::views::credit_bar::{AutoTopupFetch, AutoTopupInfo};
    use fuigo_shell::extensions::billing::GetAutoTopupRuleResponse;
    match serde_json::from_value::<GetAutoTopupRuleResponse>(result.clone()) {
        Ok(parsed) => {
            AutoTopupFetch::Resolved(
                parsed
                    .rule
                    .map_or_else(
                        AutoTopupInfo::disabled,
                        |rule| AutoTopupInfo {
                            enabled: rule.enabled,
                            topup_amount_cents: rule.topup_amount.map(|c| c.val),
                            max_amount_cents: rule.max_amount_per_month.map(|c| c.val),
                        },
                    ),
            )
        }
        Err(_) => AutoTopupFetch::Unchanged,
    }
}
/// Runs on the event-loop thread, so it must not wait on the registry lock: the registry is
/// best-effort and a registration that cannot take the lock promptly is skipped with a warning.
pub(super) fn register_active_session_best_effort_in(
    root: &Path,
    session: fuigo_active_sessions::ActiveSession,
) {
    if let Err(e) = fuigo_active_sessions::register_in(root, session) {
        tracing::warn!(?e, "Failed to register active session");
    }
}
/// A blocking flock on the shared, possibly-network `~/.fuigo` lock must never
/// stall the event-loop thread (and would hang exit on `/quit`); the registry
/// is best-effort, so skip on contention.
pub(super) fn unregister_active_session_best_effort(session_id: &acp::SessionId) {
    unregister_active_session_best_effort_in(
        &fuigo_shell::util::fuigo_home::fuigo_home(),
        session_id,
    );
}
pub(super) fn unregister_active_session_best_effort_in(
    root: &Path,
    session_id: &acp::SessionId,
) {
    match fuigo_active_sessions::try_unregister_in(root, session_id) {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(
            session_id = %session_id.0,
            "Skipped active-session unregister under lock contention; \
             reaped by collect_crashed on next launch"
        )
        }
        Err(e) => tracing::warn!(?e, "Failed to unregister active session"),
    }
}

/// Decode the `fuigo/memory/save_note` reply into the path written. Success needs `saved == true` and a non-empty
/// `path`; anything else is a failure, so the UI never says "Memory saved" for a note that was not written.
pub(crate) fn decode_memory_save_response(
    result: Result<agent_client_protocol::ExtResponse, agent_client_protocol::Error>,
) -> Result<String, String> {
    let resp = result.map_err(|e| sanitize_user_error(&acp_error_text(&e)))?;
    let not_saved = || "The shell did not confirm the note was saved, so it was not saved.".to_string();
    let v: serde_json::Value = serde_json::from_str(resp.0.get()).map_err(|_| not_saved())?;
    if v.get("saved").and_then(|s| s.as_bool()) != Some(true) {
        return Err(not_saved());
    }
    match v.get("path").and_then(|p| p.as_str()) {
        Some(p) if !p.is_empty() => Ok(p.to_owned()),
        _ => Err(not_saved()),
    }
}

#[cfg(test)]
mod elapsed_tests {
    use super::format_restore_elapsed;
    use std::time::Duration;

    /// Restore progress keeps tenths under a minute and rolls into hours past one.
    #[test]
    fn restore_elapsed_rolls_into_hours() {
        assert_eq!(format_restore_elapsed(Duration::from_millis(4_300)), "4.3s");
        assert_eq!(format_restore_elapsed(Duration::from_secs(65)), "1m05s");
        assert_eq!(
            format_restore_elapsed(Duration::from_secs(194 * 60 + 4)),
            "3h14m"
        );
    }
}

#[cfg(test)]
mod bracketed_origin_tests {
    use super::{ProbedAttachment, bracketed_origin_verdict};

    fn run(bracketed: bool, came: Result<bool, ()>) -> Option<ProbedAttachment> {
        bracketed_origin_verdict(bracketed, Some("typed"), |_| came)
    }

    #[test]
    fn a_bracketed_payload_that_is_not_the_clipboard_text_drops_the_probe() {
        assert!(matches!(run(true, Ok(false)), Some(ProbedAttachment::ProbeDropped)));
    }

    #[test]
    fn a_bracketed_payload_that_is_the_clipboard_text_keeps_probing() {
        assert!(run(true, Ok(true)).is_none());
    }

    #[test]
    fn an_unreadable_clipboard_fails_the_probe() {
        assert!(matches!(run(true, Err(())), Some(ProbedAttachment::ProbeFailed)));
    }

    #[test]
    fn a_plain_paste_is_never_gated_and_never_reads_the_clipboard_text() {
        assert!(bracketed_origin_verdict::<()>(false, Some("x"), |_| panic!("must not read")).is_none());
    }
}
