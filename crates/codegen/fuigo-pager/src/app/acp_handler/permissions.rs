use super::*;

pub(super) fn handle_permission_request(
    perm: fuigo_acp_lib::AcpArgs<acp::RequestPermissionRequest>,
    app: &mut AppView,
) -> bool {
    let matched = match find_session_match(app, &perm.request.session_id) {
        Some(m) => m,
        None => {
            tracing::warn!(
                session_id = %perm.request.session_id.0,
                "Permission request for unknown session_id; cancelling"
            );
            cancel_permission(perm);
            return false;
        }
    };
    let owning_agent_id = matched.agent_id();
    let is_active = is_matched_agent_active(app, owning_agent_id);
    let Some(agent) = app.agents.get_mut(&owning_agent_id) else {
        cancel_permission(perm);
        return false;
    };

    let screen = screen_question(&perm.request);
    agent.session.tracker.screen_turn |= screen;
    // A waiting question needs a person's answer even if it arrives after the load response.
    if agent.session.is_yolo()
        && !screen
        && !app.reconnect_pending
        && !NotificationMeta::from_json(perm.request.meta.as_ref()).is_replay
        && let Some(allow) = perm
            .request
            .options
            .iter()
            .find(|o| o.kind == acp::PermissionOptionKind::AllowOnce)
    {
        let option_id = allow.option_id.clone();
        perm.response_tx
            .send(Ok(acp::RequestPermissionResponse::new(
                acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
                    option_id,
                )),
            )))
            .ok();
        return false;
    }

    // REM/R5: every queued approval is checked for a phone push, outside the terminal's once-per-queue guard below.
    app.phone.push_due();

    if !app
        .notification_service
        .should_suppress_permission_notification()
    {
        let body = permission_notification_body(agent, &perm.request.session_id);
        app.notification_service.notify(NotificationEvent {
            kind: NotificationEventKind::ApprovalRequired,
            title: "Fuigo".into(),
            body,
            session_id: Some(perm.request.session_id.0.to_string()),
        });
        app.notification_service.mark_permission_notified();
    }

    let needs_redraw = enqueue_permission(perm, agent);
    needs_redraw && is_active
}

/// Notification text for an approval request: names the subagent or titled session that is asking, so a card waiting in a background session is identifiable.
pub(super) fn permission_notification_body(
    agent: &AgentView,
    session_id: &acp::SessionId,
) -> String {
    let base = NotificationEventKind::ApprovalRequired.as_str();
    let sid = session_id.0.as_ref();
    let who = match agent.subagent_sessions.get(sid) {
        Some(info) => Some(info.description.to_string()),
        None => agent.generated_session_title.clone(),
    };
    match who.map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()) {
        Some(who) => format!("{base}: {who}"),
        None => base.to_owned(),
    }
}

pub(super) fn enqueue_permission(
    perm: fuigo_acp_lib::AcpArgs<acp::RequestPermissionRequest>,
    agent: &mut AgentView,
) -> bool {
    let bash_highlights: Option<BashCommandHighlights> = perm
        .request
        .meta
        .as_ref()
        .and_then(|meta| serde_json::from_value(serde_json::Value::Object(meta.clone())).ok());
    let bash_selection_count = bash_highlights
        .as_ref()
        .map(|h| fuigo_workspace::permission::default_always_allow_scope(&h.highlighted_words))
        .unwrap_or(0);
    let bash_deny_selection_count = bash_highlights
        .as_ref()
        .map(|h| fuigo_workspace::permission::default_always_deny_scope(&h.highlighted_words))
        .unwrap_or(0);

    if let Some(h) = bash_highlights.as_ref() {
        let offers_allow_row = perm.request.options.iter().any(|o| {
            o.option_id.0.as_ref() == crate::views::permission_view::ALLOW_ALWAYS_COMMAND_OPTION_ID
        });
        if offers_allow_row
            && !fuigo_workspace::permission::always_allow_scope_persists(h, bash_selection_count)
        {
            tracing::warn!(
                scope = bash_selection_count,
                words = ?h.highlighted_words,
                "allow-always-command row offered but default scope does not persist"
            );
        }
    }

    let mcp_scope = perm
        .request
        .options
        .iter()
        .find(|o| o.option_id.0.as_ref() == "allow-always-mcp")
        .and_then(|opt| opt.meta.as_ref())
        .and_then(|m| {
            serde_json::from_value::<fuigo_workspace::permission::McpToolPermission>(
                serde_json::Value::Object(m.clone()),
            )
            .ok()
        })
        .map(|perm| McpScopeState {
            tool_name: perm.tool_name,
            server_prefix: perm.server_prefix,
            selected: McpScope::Tool,
        });

    let subagent_label = resolve_subagent_label(agent, &perm.request.session_id);

    let (title, mut description, bash_command_raw) =
        build_permission_display(&perm.request, bash_highlights.as_ref());
    if let Some(raw) = perm.request.tool_call.fields.raw_input.as_ref() {
        description.extend(existing_contents_lines(raw, &agent.session.cwd));
    }

    let auto_review = auto_review(&perm.request);

    let perm_id = agent.next_perm_req_id;
    agent.next_perm_req_id += 1;

    if agent.permission_queue.is_empty() && agent.permission_stashed_prompt.is_none() {
        agent.permission_stashed_prompt = Some(agent.prompt.stash());
        agent.prompt.set_text("");
    }

    if agent.permission_queue.is_empty()
        && agent.active_pane == AgentPane::Scrollback
        && agent.permission_stashed_pane.is_none()
    {
        agent.permission_stashed_pane = Some(AgentPane::Scrollback);
        agent.set_active_pane(AgentPane::Prompt, true);
    }

    let options = perm.request.options.clone();

    let active_idx = crate::appearance::permission_cursor::resolve_initial_cursor(&options);

    agent.permission_queue.push_back(PermissionViewState {
        request: perm,
        id: perm_id,
        focus: PermissionFocus::Options,
        options,
        active_idx,
        bash_highlights,
        bash_selection_count,
        bash_deny_selection_count,
        bash_command_raw,
        mcp_scope,
        title,
        description,
        args_expanded: false,
        desc_scroll: 0,
        subagent_label,
        auto_review,
        painted_rows: vec![],
        pattern: String::new(),
        options_scroll_offset: 0,
    });

    if agent.line_viewer.as_ref().is_some_and(|viewer| {
        viewer.kind == crate::views::file_search::line_viewer::LineViewerKind::WorkflowPreview
    }) {
        agent.line_viewer = None;
        agent.extensions_modal = None;
    }
    agent.guard_new_permission_card();
    agent.last_active_at = Some(std::time::Instant::now());

    true
}

fn resolve_subagent_label(agent: &AgentView, session_id: &acp::SessionId) -> Option<String> {
    let sid = session_id.0.as_ref();
    if let Some(ref root_sid) = agent.session.session_id
        && root_sid.0.as_ref() == sid
    {
        return None;
    }
    if let Some(info) = agent.subagent_sessions.get(sid) {
        return Some(format!(
            "Subagent \"{}\" ({}):",
            info.description, info.subagent_type
        ));
    }
    Some("Child session (untracked):".to_string())
}

pub(in crate::app) fn screen_question(req: &acp::RequestPermissionRequest) -> bool {
    req.meta
        .as_ref()
        .and_then(|meta| meta.get("fuigo/screen"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

pub(super) fn build_permission_display(
    req: &acp::RequestPermissionRequest,
    bash_highlights: Option<&BashCommandHighlights>,
) -> (String, Vec<String>, Option<String>) {
    if screen_question(req)
        && let Some(title) = &req.tool_call.fields.title
    {
        let mut lines = title.lines();
        return (
            lines.next().unwrap_or_default().into(),
            lines.map(String::from).collect(),
            None,
        );
    }
    let is_bash = bash_highlights.is_some();

    let bash_input = req.tool_call.fields.raw_input.as_ref().and_then(|v| {
        serde_json::from_value::<fuigo_tools::implementations::BashToolInput>(v.clone()).ok()
    });

    let ask = hook_ask(req);
    let acp_title = req
        .tool_call
        .fields
        .title
        .as_deref()
        .map(|title| match &ask {
            Some(ask) => ask.strip_prompt_header(title),
            None => title,
        });

    let raw_command = bash_input.as_ref().map(|b| b.command.clone()).or_else(|| {
        acp_title
            .and_then(|t| t.strip_prefix("Execute `"))
            .and_then(|t| t.strip_suffix('`'))
            .map(|s| s.to_string())
    });

    let bash_description = bash_input.map(|b| b.description);

    let is_execute = is_bash
        || req.tool_call.fields.kind == Some(acp::ToolKind::Execute)
        || raw_command.is_some();

    let title = if is_execute {
        bash_description
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| t.to_string())
            .unwrap_or_else(
                || match bash_highlights.and_then(|h| h.highlighted_words.first()) {
                    Some(bin) => format!("Allow `{bin}`?"),
                    None => "Allow Execute?".to_string(),
                },
            )
    } else if is_edit_permission(req) {
        let file_path = req
            .tool_call
            .fields
            .raw_input
            .as_ref()
            .and_then(|v| v.get("file_path"))
            .and_then(|v| v.as_str());
        if let Some(path) = file_path {
            format!("Allow Edit to {}?", path)
        } else if let Some(t) = acp_title {
            format!(
                "Allow {}?",
                fuigo_workspace::permission::mcp_pretty_name_if_qualified(t)
            )
        } else {
            "Allow Edit?".to_string()
        }
    } else if let Some(t) = acp_title {
        format!(
            "Allow {}?",
            fuigo_workspace::permission::mcp_pretty_name_if_qualified(t)
        )
    } else {
        match req.tool_call.fields.kind {
            Some(acp::ToolKind::Edit) => "Allow Edit?".to_string(),
            Some(acp::ToolKind::Execute) => "Allow Execute?".to_string(),
            Some(acp::ToolKind::Delete) => "Allow Delete?".to_string(),
            _ => "Allow?".to_string(),
        }
    };

    let description = permission_description_lines(req, ask.as_ref());
    let bash_cmd = if is_execute { raw_command } else { None };
    (title, description, bash_cmd)
}

/// Most lines of an existing file a write approval card previews.
const EXISTING_PREVIEW_LINES: usize = 12;
/// Longest line (in chars) the preview shows before cutting it.
const EXISTING_PREVIEW_LINE_CHARS: usize = 160;
/// Largest file read for the preview; a bigger one is only named.
const EXISTING_PREVIEW_MAX_BYTES: u64 = 256 * 1024;

/// What a whole-file write is about to replace: a preview of the file as it is now.
///
/// Only a request that carries `file_path` and the full `content` is a whole-file write (an edit, which carries `old_string`, shows its own diff).
/// A path that does not exist yet replaces nothing and adds no lines.
/// A relative path is resolved against `cwd`.
pub(super) fn existing_contents_lines(
    raw_input: &serde_json::Value,
    cwd: &std::path::Path,
) -> Vec<String> {
    let Some(object) = raw_input.as_object() else {
        return Vec::new();
    };
    if object.contains_key("old_string") || !object.contains_key("content") {
        return Vec::new();
    }
    let Some(file_path) = object.get("file_path").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    let path = cwd.join(file_path);
    let Ok(meta) = std::fs::metadata(&path) else {
        return Vec::new();
    };
    if !meta.is_file() {
        return Vec::new();
    }
    if meta.len() == 0 {
        return vec!["Replaces an empty file.".to_string()];
    }
    if meta.len() > EXISTING_PREVIEW_MAX_BYTES {
        return vec![format!(
            "Replaces an existing file ({} bytes, too large to preview)",
            meta.len()
        )];
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let total = text.lines().count();
    let noun = if total == 1 { "line" } else { "lines" };
    let mut out = vec![format!("Replaces existing contents ({total} {noun}):")];
    for line in text.lines().take(EXISTING_PREVIEW_LINES) {
        let mut shown: String = line
            .replace('\t', "    ")
            .chars()
            .filter(|c| !c.is_control())
            .take(EXISTING_PREVIEW_LINE_CHARS)
            .collect();
        if line.chars().count() > EXISTING_PREVIEW_LINE_CHARS {
            shown.push('\u{2026}');
        }
        out.push(shown);
    }
    if total > EXISTING_PREVIEW_LINES {
        out.push(format!(
            "\u{2026} (+{} more lines)",
            total - EXISTING_PREVIEW_LINES
        ));
    }
    out
}

fn permission_description_lines(
    req: &acp::RequestPermissionRequest,
    hook_ask: Option<&fuigo_workspace::permission::HookAsk>,
) -> Vec<String> {
    let mut lines = mcp_args_lines(req);
    if is_edit_permission(req)
        && let Some(desc) = protected_edit_description(req)
    {
        lines.insert(0, desc);
    }
    if let Some(ask) = hook_ask {
        lines.insert(0, ask.ask_line());
    }
    lines
}

fn hook_ask(req: &acp::RequestPermissionRequest) -> Option<fuigo_workspace::permission::HookAsk> {
    let value = req
        .meta
        .as_ref()?
        .get(fuigo_workspace::permission::HOOK_ASK_META_KEY)?;
    serde_json::from_value(value.clone()).ok()
}

/// W-TUI-74: why auto mode put this call to the user: the reviewer's reason, or the trigger in words.
fn auto_review(req: &acp::RequestPermissionRequest) -> Option<String> {
    use fuigo_workspace::permission::types::{AUTO_REVIEW_META_KEY, AutoReview};
    let value = req.meta.as_ref()?.get(AUTO_REVIEW_META_KEY)?;
    let review: AutoReview = serde_json::from_value(value.clone()).ok()?;
    let reason = review.reason.filter(|reason| !reason.trim().is_empty());
    Some(reason.unwrap_or_else(|| review.trigger.replace('_', " ")))
}

fn protected_edit_description(req: &acp::RequestPermissionRequest) -> Option<String> {
    let meta = req.meta.as_ref()?;
    let protected: fuigo_workspace::permission::ProtectedEditPermission =
        serde_json::from_value(serde_json::Value::Object(meta.clone())).ok()?;
    protected.description.filter(|s| !s.is_empty())
}

pub(super) const MCP_ARGS_MAX_LINES: usize = 200;

pub(super) const MCP_ARGS_MAX_LINE_CHARS: usize = 2000;

pub(super) fn mcp_args_lines(req: &acp::RequestPermissionRequest) -> Vec<String> {
    let Some(raw) = req.tool_call.fields.raw_input.as_ref() else {
        return Vec::new();
    };
    let is_mcp = matches!(
        raw.get("variant").and_then(|v| v.as_str()),
        Some("UseTool") | Some("MCPTool")
    );
    if !is_mcp {
        return Vec::new();
    }
    let args = match raw.get("tool_input") {
        Some(serde_json::Value::Null) | None => return Vec::new(),
        Some(args) => args,
    };
    let pretty = match serde_json::to_string_pretty(args) {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    let mut lines: Vec<String> = pretty
        .lines()
        .map(|l| match l.char_indices().nth(MCP_ARGS_MAX_LINE_CHARS) {
            Some((byte_idx, _)) => format!("{}…", &l[..byte_idx]),
            None => l.to_owned(),
        })
        .collect();
    if lines.len() > MCP_ARGS_MAX_LINES {
        let hidden = lines.len() - MCP_ARGS_MAX_LINES;
        lines.truncate(MCP_ARGS_MAX_LINES);
        lines.push(format!("… (+{hidden} more lines)"));
    }
    lines
}

fn is_edit_permission(req: &acp::RequestPermissionRequest) -> bool {
    req.options.iter().any(|o| {
        o.kind == acp::PermissionOptionKind::AllowAlways && o.name.to_lowercase().contains("edit")
    })
}

fn cancel_permission(perm: fuigo_acp_lib::AcpArgs<acp::RequestPermissionRequest>) {
    perm.response_tx
        .send(Ok(acp::RequestPermissionResponse::new(
            acp::RequestPermissionOutcome::Cancelled,
        )))
        .ok();
}

pub(super) fn should_drop_late_auto_recap(
    auto: bool,
    is_replay: bool,
    agent: &crate::app::agent_view::AgentView,
) -> bool {
    auto && !is_replay && !cli_is_idle_for_recap(agent)
}

fn cli_is_idle_for_recap(agent: &crate::app::agent_view::AgentView) -> bool {
    use crate::app::agent::BgTaskStatus;

    if !agent.session.state.is_idle() {
        return false;
    }
    // Auto-wake turns (monitor exit, task or subagent completion) run non-adopted
    // `session.state` stays idle while they stream, so check them explicitly.
    if agent.running_wake_turn.is_some() {
        return false;
    }
    if agent.session.in_flight_prompt.is_some() || agent.has_held_user_queue() {
        return false;
    }
    if agent.subagent_sessions.values().any(|s| !s.finished) {
        return false;
    }
    if agent
        .session
        .bg_tasks
        .values()
        .any(|t| t.status == BgTaskStatus::Running && !t.is_monitor)
    {
        return false;
    }
    if scrollback_waiting_on_user_turn(&agent.scrollback) {
        return false;
    }
    true
}

fn scrollback_waiting_on_user_turn(scrollback: &crate::scrollback::state::ScrollbackState) -> bool {
    use crate::scrollback::block::RenderBlock;

    for idx in (0..scrollback.len()).rev() {
        let Some(entry) = scrollback.get(idx) else {
            continue;
        };
        if entry.block.is_user_prompt() {
            return true;
        }
        if matches!(
            &entry.block,
            RenderBlock::AgentMessage(_) | RenderBlock::Thinking(_) | RenderBlock::ToolCall(_)
        ) {
            return false;
        }
        if let RenderBlock::SessionEvent(b) = &entry.block
            && session_event_settles_turn(&b.event)
        {
            return false;
        }
    }
    false
}

fn session_event_settles_turn(event: &crate::scrollback::blocks::SessionEvent) -> bool {
    use crate::scrollback::blocks::SessionEvent;

    event.is_turn_terminal()
        || matches!(
            event,
            SessionEvent::ReAuthRequired
                | SessionEvent::ContextTooLarge
                | SessionEvent::DiskFull
                | SessionEvent::CompactionFailed { .. }
                | SessionEvent::RetryFailed { .. }
        )
}

pub(super) fn should_drop_duplicate_auto_recap(
    auto: bool,
    is_replay: bool,
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    auto && !is_replay && scrollback_has_recap_since_last_user(scrollback)
}

fn scrollback_has_recap_since_last_user(
    scrollback: &crate::scrollback::state::ScrollbackState,
) -> bool {
    use crate::scrollback::block::RenderBlock;
    use crate::scrollback::blocks::SessionEvent;

    let mut recap_since_user = false;
    for (_, entry) in scrollback.iter_entries() {
        if entry.block.is_user_prompt() {
            recap_since_user = false;
            continue;
        }
        if let RenderBlock::SessionEvent(b) = &entry.block
            && matches!(b.event, SessionEvent::Recap { .. })
        {
            recap_since_user = true;
        }
    }
    recap_since_user
}

pub(super) fn apply_recap_block(agent: &mut AgentView, auto: bool, recap_block: RenderBlock) {
    let fill_id = if auto {
        None
    } else {
        agent
            .pending_recap_entry
            .take()
            .filter(|&id| agent.scrollback.get_by_id(id).is_some())
    };
    // Compact mode keeps recaps to their one-line preview
    let mode = agent
        .prompt
        .compact()
        .then_some(crate::scrollback::DisplayMode::Collapsed);
    let fresh_entry = |block: RenderBlock| {
        let mut entry = crate::scrollback::entry::ScrollbackEntry::new(block);
        if let Some(mode) = mode {
            entry.set_display_mode(mode);
        }
        entry
    };
    match fill_id {
        Some(id) if agent.scrollback.is_committed(id) => {
            agent.scrollback.remove_entry(id);
            agent.scrollback.push(fresh_entry(recap_block));
        }
        Some(id) => {
            if let Some(entry) = agent.scrollback.get_by_id_mut(id) {
                entry.block = recap_block;
                if let Some(mode) = mode {
                    entry.set_display_mode(mode);
                }
            }
            agent.scrollback.finish_running(id);
        }
        None => {
            agent.scrollback.push(fresh_entry(recap_block));
        }
    }
}
