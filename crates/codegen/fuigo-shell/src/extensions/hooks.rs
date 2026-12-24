use std::collections::{HashMap, HashSet};

use agent_client_protocol as acp;
use fuigo_hooks::event::{HookEventEnvelope, HookEventName};
use fuigo_hooks::matcher::HookMatcher;
use fuigo_hooks_plugins_types::{HookEvent, HookHandlerType, HookInfo};
use serde::Deserialize;

use crate::agent::MvpAgent;

type ExtResult = Result<acp::ExtResponse, acp::Error>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListRequest {
    session_id: String,
}

/// Current hooks as wire DTOs for `HooksListResponse` / `HooksChanged`
/// payloads. Reads the disabled set and registered dirs fresh from disk so
/// every producer converts with the same inputs.
pub(crate) fn current_hook_infos(
    registry: Option<&fuigo_hooks::discovery::HookRegistry>,
    session_id: &str,
    workspace_root: &str,
) -> Vec<HookInfo> {
    let Some(registry) = registry else {
        return Vec::new();
    };
    let disabled = fuigo_hooks::trust::DisabledHooks::load();
    let registered = crate::config::registered_hook_paths();
    let health = HealthScope {
        session_id,
        workspace_root,
    };
    hook_specs_to_infos(&registry.all_hooks(), &disabled, &registered, &health)
}

/// Every hook `fuigo doctor` can see for `cwd` (config-layer, hook-file and plugin hooks, gated on folder trust like a session's),
/// each with its source, state, reason and fix hint. Standalone, so it knows what cannot start but not what failed at runtime.
pub fn standalone_hook_infos(cwd: &std::path::Path) -> Vec<HookInfo> {
    let trusted = crate::agent::folder_trust::resolve_and_record(cwd, None, false);
    let handle = fuigo_agent::plugins::SharedPluginRegistryHandle::new(None, Vec::new());
    let disk_cfg = crate::config::resolve_effective_plugins_config(cwd).to_discovery_config();
    let plugins = handle.build_for_cwd(cwd, &disk_cfg, &[], trusted);
    let compat = fuigo_tools::types::compat::CompatConfig::default();
    let (registry, _errors) =
        crate::session::acp_session::SessionActor::build_session_hook_registry(
            cwd,
            &compat,
            plugins.as_deref(),
            trusted,
        );
    current_hook_infos(Some(&registry), "doctor", &cwd.display().to_string())
}

/// Which session's record of hook failures, and which workspace, a listing is judged against.
pub(crate) struct HealthScope<'a> {
    pub session_id: &'a str,
    pub workspace_root: &'a str,
}

/// Convert a whole spec list to wire DTOs. `removable` is source-level:
/// `HooksAction::Remove` unregisters the entire `source_dir`, and a
/// managed-policy member pins the directory (removal is refused), so no
/// hook in such a source is removable.
fn hook_specs_to_infos(
    specs: &[&fuigo_hooks::config::HookSpec],
    disabled: &fuigo_hooks::trust::DisabledHooks,
    registered_dirs: &HashSet<String>,
    health: &HealthScope<'_>,
) -> Vec<HookInfo> {
    let pinned_dirs: HashSet<String> = specs
        .iter()
        .filter(|s| s.is_managed_policy())
        .map(|s| s.source_dir.display().to_string())
        .collect();
    specs
        .iter()
        .map(|spec| hook_spec_to_info_with(spec, disabled, registered_dirs, &pinned_dirs, health))
        .collect()
}

fn hook_spec_to_info_with(
    spec: &fuigo_hooks::config::HookSpec,
    disabled: &fuigo_hooks::trust::DisabledHooks,
    registered_dirs: &HashSet<String>,
    pinned_source_dirs: &HashSet<String>,
    health: &HealthScope<'_>,
) -> HookInfo {
    use fuigo_hooks::event::HookEventName;

    let event = match spec.event {
        HookEventName::SessionStart => HookEvent::SessionStart,
        HookEventName::SessionEnd => HookEvent::SessionEnd,
        HookEventName::Stop => HookEvent::Stop,
        HookEventName::StopFailure => HookEvent::StopFailure,
        HookEventName::StopCancelled => HookEvent::StopCancelled,
        HookEventName::PreToolUse => HookEvent::PreToolUse,
        HookEventName::PostToolUse => HookEvent::PostToolUse,
        HookEventName::PostToolUseFailure => HookEvent::PostToolUseFailure,
        HookEventName::PermissionDenied => HookEvent::PermissionDenied,
        HookEventName::PermissionRequest => HookEvent::PermissionRequest,
        HookEventName::UserPromptSubmit => HookEvent::UserPromptSubmit,
        HookEventName::Notification => HookEvent::Notification,
        HookEventName::SubagentStart => HookEvent::SubagentStart,
        HookEventName::SubagentStop | HookEventName::SubagentEnd => HookEvent::SubagentStop,
        HookEventName::PreCompact => HookEvent::PreCompact,
        HookEventName::PostCompact => HookEvent::PostCompact,
        HookEventName::PostToolBatch => HookEvent::PostToolBatch,
        HookEventName::CwdChanged => HookEvent::CwdChanged,
        HookEventName::FileChanged => HookEvent::FileChanged,
        HookEventName::WorktreeCreate => HookEvent::WorktreeCreate,
        HookEventName::WorktreeRemove => HookEvent::WorktreeRemove,
        HookEventName::PreModelSwitch => HookEvent::PreModelSwitch,
        HookEventName::PostModelSwitch => HookEvent::PostModelSwitch,
        HookEventName::PreSkillShellCommand => HookEvent::PreSkillShellCommand,
    };

    // A 1.0.50 pager knows only `command` and `http` and has no fallback, so the legacy field keeps 1.0.50's mapping and
    // the real type rides beside it.
    let handler_type = if spec.url.is_some() {
        HookHandlerType::Http
    } else {
        HookHandlerType::Command
    };
    let handler_kind = {
        use fuigo_hooks::config::HandlerType;
        match spec.handler_type {
            HandlerType::Command => HookHandlerType::Command,
            HandlerType::Http => HookHandlerType::Http,
            HandlerType::McpTool => HookHandlerType::McpTool,
            HandlerType::Prompt => HookHandlerType::Prompt,
            HandlerType::Agent => HookHandlerType::Agent,
        }
    };

    let command_display = spec
        .command_raw
        .clone()
        .or_else(|| spec.command.as_ref().map(|p| p.display().to_string()))
        .or_else(|| {
            spec.mcp_tool
                .as_ref()
                .map(|t| format!("mcp_tool {}:{}", t.server, t.tool))
        });
    let url_display = spec.url_raw.clone().or_else(|| spec.url.clone());

    let source_dir = spec.source_dir.display().to_string();
    let removable =
        registered_dirs.contains(&source_dir) && !pinned_source_dirs.contains(&source_dir);
    HookInfo {
        name: spec.name.clone(),
        event,
        handler_type,
        matcher: spec.configured_matcher.clone(),
        command: command_display,
        url: url_display,
        timeout_ms: spec.timeout_ms,
        source_dir,
        disabled: fuigo_hooks::trust::hook_disabled_for_display_with(spec, disabled),
        pinned: spec.is_managed_policy(),
        removable,
        health: hook_health_info(spec, disabled, health),
        source_file: spec.source_file.clone(),
        prompt_preview: spec.prompt.as_deref().map(prompt_preview),
        model: spec.model.clone(),
        handler_kind: Some(handler_kind),
    }
}

/// The start of a prompt or agent hook's instruction, as `/hooks` shows it: `Block any Bash…`.
fn prompt_preview(prompt: &str) -> String {
    const CHARS: usize = 40;
    let prompt = prompt.trim();
    if prompt.chars().count() <= CHARS {
        return prompt.to_string();
    }
    let head: String = prompt.chars().take(CHARS).collect();
    format!("{}…", head.trim_end())
}

/// Source, state, reason and fix hint of one hook, for `/hooks`.
fn hook_health_info(
    spec: &fuigo_hooks::config::HookSpec,
    disabled: &fuigo_hooks::trust::DisabledHooks,
    scope: &HealthScope<'_>,
) -> fuigo_hooks_plugins_types::HookHealthInfo {
    use fuigo_hooks::health::DiagState;
    use fuigo_hooks_plugins_types::{HookHealthInfo, HookState};
    let d = fuigo_hooks::health::diagnose(spec, scope.session_id, scope.workspace_root, disabled);
    HookHealthInfo {
        source: d.source,
        state: match d.state {
            DiagState::Ok => HookState::Ok,
            DiagState::Skipped => HookState::Skipped,
            DiagState::Failing => HookState::Failing,
        },
        reason: d.reason,
        fix_hint: d.fix_hint,
    }
}

#[derive(Debug, Clone)]
pub struct ClientHookGroup {
    pub matcher: Option<HookMatcher>,
    pub callback_ids: Vec<String>,
    pub timeout: Option<std::time::Duration>,
}

pub(crate) type ClientHooks = HashMap<HookEventName, Vec<ClientHookGroup>>;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientHookDispatch<'a> {
    pub hook_callback_id: &'a str,
    #[serde(flatten)]
    pub envelope: &'a HookEventEnvelope,
}

pub(crate) const ADVERTISED_BLOCKING_EVENTS: &[fuigo_hooks::event::HookEventName] = &[
    fuigo_hooks::event::HookEventName::PreToolUse,
    fuigo_hooks::event::HookEventName::Stop,
    fuigo_hooks::event::HookEventName::SubagentStop,
];

pub(crate) const ADVERTISED_DECISIONS: &[&str] = &["deny", "block"];

pub(crate) const ADVERTISED_STOP_SIGNALS: &[&str] =
    &["continue", "stopReason", "additionalContext"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClientHookDecision {
    #[default]
    Continue,
    #[serde(alias = "block")]
    Deny,
    Ask,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientHookResponse {
    #[serde(default)]
    pub decision: ClientHookDecision,
    #[serde(default, alias = "reason")]
    pub system_message: Option<String>,
    #[serde(default, rename = "continue")]
    pub continue_: Option<bool>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub additional_context: Option<String>,
}

pub(crate) fn parse_client_hooks(meta: Option<&acp::Meta>) -> ClientHooks {
    let mut hooks = ClientHooks::new();
    let Some(map) = meta
        .and_then(|m| m.get("fuigo/hooks"))
        .and_then(|h| h.as_object())
    else {
        return hooks;
    };
    for (event_name, value) in map {
        let de = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(event_name);
        let Ok(event) = HookEventName::deserialize(de) else {
            tracing::warn!(event = %event_name, "ignoring unknown fuigo/hooks event");
            continue;
        };
        let Some(array) = value.as_array() else {
            tracing::warn!(event = %event_name, "fuigo/hooks event value is not an array; skipping");
            continue;
        };
        let groups: Vec<ClientHookGroup> = array
            .iter()
            .filter_map(|group| parse_hook_group(event, group))
            .collect();
        if !groups.is_empty() {
            hooks.entry(event.canonical()).or_default().extend(groups);
        }
    }
    hooks
}

pub(crate) fn reconnect_client_hooks(meta: Option<&acp::Meta>) -> Option<ClientHooks> {
    meta.and_then(|m| m.get("fuigo/hooks"))
        .map(|_| parse_client_hooks(meta))
}

fn parse_hook_group(event: HookEventName, value: &serde_json::Value) -> Option<ClientHookGroup> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct WireGroup {
        #[serde(default)]
        matcher: Option<String>,
        #[serde(default)]
        hook_callback_ids: Vec<String>,
        #[serde(default)]
        timeout: Option<f64>,
    }

    let group = WireGroup::deserialize(value)
        .inspect_err(|err| tracing::warn!(%event, %err, "ignoring malformed fuigo/hooks group"))
        .ok()?;
    if group.hook_callback_ids.is_empty() {
        tracing::warn!(%event, "ignoring fuigo/hooks group with no hookCallbackIds");
        return None;
    }
    const MAX_HOOK_TIMEOUT_SECS: f64 = 600.0;
    let timeout = group
        .timeout
        .filter(|s| s.is_finite() && *s > 0.0)
        .map(|s| std::time::Duration::from_secs_f64(s.min(MAX_HOOK_TIMEOUT_SECS)));
    let matcher = match group.matcher.as_deref() {
        None | Some("") | Some("*") => None,
        Some(pattern) if event.traits().matcher == fuigo_hooks::event::MatcherPolicy::Ignored => {
            tracing::warn!(%event, pattern, "matcher on a {event} hook group is ignored (this event always fires)");
            None
        }
        Some(pattern) => match HookMatcher::for_event(event, pattern) {
            Ok(matcher) => Some(matcher),
            Err(err) => {
                tracing::warn!(%event, pattern, %err, "ignoring fuigo/hooks group with invalid matcher");
                return None;
            }
        },
    };
    Some(ClientHookGroup {
        matcher,
        callback_ids: group.hook_callback_ids,
        timeout,
    })
}

pub async fn handle(agent: &MvpAgent, args: &acp::ExtRequest) -> ExtResult {
    match args.method.as_ref() {
        // The response's `projectTrusted` is part of the host contract (documented in the agent-mode guide); a test pins it.
        "fuigo/hooks/list" => {
            let req: ListRequest = super::parse_params(args)?;
            let sid = acp::SessionId::new(req.session_id);

            let result = agent
                .list_hooks(&sid)
                .await
                .ok_or_else(|| anyhow::anyhow!("session not found"));
            super::to_ext_response(result)
        }
        "fuigo/hooks/action" => {
            let req: fuigo_hooks_plugins_types::HooksActionRequest = super::parse_params(args)?;
            let sid = acp::SessionId::new(req.session_id);

            let result = agent
                .execute_hooks_action(&sid, req.action)
                .await
                .ok_or_else(|| anyhow::anyhow!("session not found"));
            super::to_ext_response(result)
        }
        _ => Err(crate::acp_error::unknown_ext_method(&args.method)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_hooks::config::HookSpec;
    use fuigo_hooks::event::HookEventName;
    use std::path::PathBuf;

    fn test_scope() -> HealthScope<'static> {
        HealthScope {
            session_id: "hooks-info-tests",
            workspace_root: "/tmp",
        }
    }

    fn make_spec(
        command_raw: Option<&str>,
        command: Option<&str>,
        url_raw: Option<&str>,
        url: Option<&str>,
    ) -> HookSpec {
        HookSpec {
            name: "test:pre_tool_use[0].hooks[0]".to_string(),
            event: HookEventName::PreToolUse,
            handler_type: fuigo_hooks::config::HandlerType::Command,
            configured_matcher: None,
            matcher: None,
            enabled: true,
            command: command.map(PathBuf::from),
            command_raw: command_raw.map(str::to_string),
            args: None,
            shell: None,
            url: url.map(str::to_string),
            url_raw: url_raw.map(str::to_string),
            timeout_ms: 5000,
            fail_closed: false,
            source_dir: PathBuf::from("/tmp"),
            extra_env: HashMap::new(),
            layer: fuigo_hooks::config::HookProvenance::File,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        }
    }

    #[test]
    fn hook_spec_to_info_raw_display_wins_so_secrets_never_reach_dto() {
        let no_disabled = fuigo_hooks::trust::DisabledHooks::from_names([]);
        let no_dirs = HashSet::new();
        let command = |raw, resolved| {
            hook_specs_to_infos(
                &[&make_spec(raw, resolved, None, None)],
                &no_disabled,
                &no_dirs,
                &test_scope(),
            )
            .remove(0)
            .command
        };
        assert_eq!(
            command(Some("${VAR}/x"), Some("/resolved/x")).as_deref(),
            Some("${VAR}/x")
        );
        assert_eq!(
            command(None, Some("/legacy/x")).as_deref(),
            Some("/legacy/x")
        );
        assert!(command(None, None).is_none());

        let url = |raw, resolved| {
            hook_specs_to_infos(
                &[&make_spec(None, None, raw, resolved)],
                &no_disabled,
                &no_dirs,
                &test_scope(),
            )
            .remove(0)
            .url
        };
        assert_eq!(
            url(
                Some("https://${HOST}/p?token=${TOKEN}"),
                Some("https://api/p?token=ghp_X")
            )
            .as_deref(),
            Some("https://${HOST}/p?token=${TOKEN}"),
        );
        assert_eq!(
            url(None, Some("https://h/c")).as_deref(),
            Some("https://h/c")
        );
        assert!(url(None, None).is_none());
    }

    /// `removable` must mean "Remove can succeed": a managed-policy member
    /// pins the whole source directory even when it is user-registered, and
    /// an unpinned sibling in that directory is pinned along with it.
    /// Both managed tiers (`SystemManaged` and `Requirements`) pin identically.
    #[test]
    fn hook_specs_to_infos_pins_removable_at_source_level() {
        let no_disabled = fuigo_hooks::trust::DisabledHooks::from_names([]);
        let registered: HashSet<String> = [
            "/reg/policy".to_string(),
            "/reg/req".to_string(),
            "/reg/user".to_string(),
        ]
        .into();

        let mut policy = make_spec(Some("a"), None, None, None);
        policy.source_dir = PathBuf::from("/reg/policy");
        policy.layer = fuigo_hooks::config::HookProvenance::SystemManaged;
        let mut sibling = make_spec(Some("b"), None, None, None);
        sibling.source_dir = PathBuf::from("/reg/policy");
        let mut req = make_spec(Some("r"), None, None, None);
        req.source_dir = PathBuf::from("/reg/req");
        req.layer = fuigo_hooks::config::HookProvenance::Requirements;
        let mut req_sibling = make_spec(Some("s"), None, None, None);
        req_sibling.source_dir = PathBuf::from("/reg/req");
        let mut user = make_spec(Some("c"), None, None, None);
        user.source_dir = PathBuf::from("/reg/user");
        let unregistered = make_spec(Some("d"), None, None, None); // stays at /tmp

        let infos = hook_specs_to_infos(
            &[&policy, &sibling, &req, &req_sibling, &user, &unregistered],
            &no_disabled,
            &registered,
            &test_scope(),
        );
        assert!(infos[0].pinned && !infos[0].removable);
        assert!(
            !infos[1].pinned && !infos[1].removable,
            "unpinned sibling of a managed-policy hook must not be removable"
        );
        assert!(
            infos[2].pinned && !infos[2].removable,
            "Requirements tier must pin its source like SystemManaged"
        );
        assert!(
            !infos[3].pinned && !infos[3].removable,
            "unpinned sibling of a Requirements hook must not be removable"
        );
        assert!(infos[4].removable);
        assert!(!infos[5].removable, "unregistered dirs are never removable");
    }

    /// 1.0.32 HOOKS-COMPAT: `/hooks` lists each hook with its source, state, reason and a fix hint.
    #[test]
    fn hooks_list_reports_source_state_reason_and_fix_hint() {
        use fuigo_hooks_plugins_types::HookState;
        let mut broken = make_spec(
            Some("compat-missing-bin-xyz"),
            Some("compat-missing-bin-xyz"),
            None,
            None,
        );
        broken.name = "plugin/stripe/hooks:session_start[0].hooks[0]".into();
        broken.layer = fuigo_hooks::config::HookProvenance::Plugin;
        let mut fine = make_spec(Some("echo hi"), Some("echo hi"), None, None);
        fine.name = "global/lint:session_start[0].hooks[0]".into();
        let mut off = make_spec(Some("echo hi"), Some("echo hi"), None, None);
        off.name = "global/off:session_start[0].hooks[0]".into();
        let disabled = fuigo_hooks::trust::DisabledHooks::from_names([off.name.clone()]);
        let infos = hook_specs_to_infos(
            &[&broken, &fine, &off],
            &disabled,
            &HashSet::new(),
            &HealthScope {
                session_id: "hooks-list-test",
                workspace_root: "/tmp",
            },
        );

        assert_eq!(infos[0].health.source, "stripe");
        assert_eq!(infos[0].health.state, HookState::Skipped);
        let reason = infos[0].health.reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("compat-missing-bin-xyz") && reason.contains("not found"),
            "{reason:?}"
        );
        assert!(
            infos[0].health.fix_hint.is_some(),
            "a skipped hook says what to do"
        );

        assert_eq!(infos[1].health.source, "global");
        assert_eq!(infos[1].health.state, HookState::Ok);
        assert!(infos[1].health.reason.is_none());

        assert_eq!(infos[2].health.state, HookState::Skipped);
        assert!(
            infos[2]
                .health
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("disabled")
        );
    }

    /// 1.0.32 HOOKS-COMPAT: a hook that ran and failed lists as failing with its last error, and healthy again after a good run.
    #[test]
    fn hooks_list_reports_a_runtime_failure_as_failing_with_the_last_error() {
        use fuigo_hooks_plugins_types::HookState;
        let mut spec = make_spec(Some("echo hi"), Some("echo hi"), None, None);
        spec.name = "plugin/acme/hooks:stop[0].hooks[0]".into();
        spec.layer = fuigo_hooks::config::HookProvenance::Plugin;
        let scope = HealthScope {
            session_id: "hooks-list-failing",
            workspace_root: "/tmp",
        };
        let list = |spec: &HookSpec| {
            hook_specs_to_infos(
                &[spec],
                &fuigo_hooks::trust::DisabledHooks::from_names([]),
                &HashSet::new(),
                &scope,
            )
            .remove(0)
        };
        assert_eq!(list(&spec).health.state, HookState::Ok);
        fuigo_hooks::health::record_runtime_failure(
            "hooks-list-failing",
            &spec.name,
            "exit 3: it broke",
        );
        let info = list(&spec);
        assert_eq!(info.health.state, HookState::Failing);
        assert_eq!(info.health.source, "acme");
        assert!(
            info.health
                .reason
                .as_deref()
                .unwrap_or_default()
                .contains("it broke")
        );
        assert!(info.health.fix_hint.is_some());
        fuigo_hooks::health::reset_session("hooks-list-failing");
        assert_eq!(list(&spec).health.state, HookState::Ok);
    }

    #[test]
    fn parse_client_hooks_parses_valid_groups() {
        let meta = serde_json::json!({
            "fuigo/hooks": {
                "PreToolUse": [
                    { "matcher": "run_terminal_command", "hookCallbackIds": ["cb_0"] },
                    { "matcher": null, "hookCallbackIds": ["cb_1"] },
                    { "matcher": "*", "hookCallbackIds": ["cb_2"] }
                ],
                "post_tool_use": [{ "hookCallbackIds": ["cb_3"] }]
            }
        });
        let hooks = parse_client_hooks(meta.as_object());

        let pre = &hooks[&HookEventName::PreToolUse];
        assert_eq!(pre.len(), 3);
        assert_eq!(pre[0].callback_ids, ["cb_0"]);
        let matcher = pre[0].matcher.as_ref().unwrap();
        assert!(matcher.is_match("run_terminal_command"));
        assert!(!matcher.is_match("read_file"));
        assert!(pre[1].matcher.is_none());
        assert!(pre[2].matcher.is_none());
        assert!(hooks.contains_key(&HookEventName::PostToolUse));
    }

    #[test]
    fn parse_client_hooks_drops_invalid_and_absent() {
        assert!(parse_client_hooks(None).is_empty());
        assert!(
            parse_client_hooks(serde_json::json!({ "askUserQuestion": true }).as_object())
                .is_empty()
        );

        let meta = serde_json::json!({
            "NotARealEvent": [{ "hookCallbackIds": ["x"] }],
            "fuigo/hooks": {
                "PreToolUse": [
                    { "matcher": "[invalid", "hookCallbackIds": ["bad_regex"] },
                    { "matcher": "run_terminal_command", "hookCallbackIds": [] },
                    { "matcher": "read_file", "hookCallbackIds": ["good"] }
                ]
            }
        });
        let groups = &parse_client_hooks(meta.as_object())[&HookEventName::PreToolUse];
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].callback_ids, ["good"]);
    }

    #[test]
    fn parse_client_hooks_reads_group_timeout() {
        let meta = serde_json::json!({
            "fuigo/hooks": {
                "PreToolUse": [
                    { "hookCallbackIds": ["a"], "timeout": 5.0 },
                    { "hookCallbackIds": ["b"], "timeout": 0 },
                    { "hookCallbackIds": ["c"] },
                    { "hookCallbackIds": ["d"], "timeout": 100000 }
                ]
            }
        });
        let groups = &parse_client_hooks(meta.as_object())[&HookEventName::PreToolUse];
        assert_eq!(groups[0].timeout, Some(std::time::Duration::from_secs(5)));
        assert_eq!(groups[1].timeout, None);
        assert_eq!(groups[2].timeout, None);
        assert_eq!(groups[3].timeout, Some(std::time::Duration::from_secs(600)));
    }

    #[test]
    fn parse_client_hooks_canonicalizes_subagent_alias() {
        let meta = serde_json::json!({
            "fuigo/hooks": { "SubagentEnd": [{ "hookCallbackIds": ["cb"] }] }
        });
        let hooks = parse_client_hooks(meta.as_object());
        assert!(hooks.contains_key(&HookEventName::SubagentStop));
        assert!(!hooks.contains_key(&HookEventName::SubagentEnd));
    }

    #[test]
    fn reconnect_client_hooks_only_when_key_present() {
        assert!(reconnect_client_hooks(None).is_none());
        assert!(reconnect_client_hooks(serde_json::json!({ "other": true }).as_object()).is_none());

        let cleared = reconnect_client_hooks(serde_json::json!({ "fuigo/hooks": {} }).as_object());
        assert!(cleared.is_some_and(|h| h.is_empty()));

        let set = reconnect_client_hooks(
            serde_json::json!({
                "fuigo/hooks": { "PreToolUse": [{ "hookCallbackIds": ["cb"] }] }
            })
            .as_object(),
        );
        assert!(set.is_some_and(|h| h.contains_key(&HookEventName::PreToolUse)));
    }

    #[test]
    fn client_hook_response_deserialization() {
        let deny: ClientHookResponse =
            serde_json::from_str(r#"{"decision":"deny","systemMessage":"blocked"}"#).unwrap();
        assert_eq!(deny.decision, ClientHookDecision::Deny);
        assert_eq!(deny.system_message.as_deref(), Some("blocked"));

        let unknown: ClientHookResponse =
            serde_json::from_str(r#"{"decision":"maybe_later"}"#).unwrap();
        assert_eq!(unknown.decision, ClientHookDecision::Other);

        let empty: ClientHookResponse = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.decision, ClientHookDecision::Continue);
        assert!(empty.system_message.is_none());
        assert_eq!(
            ClientHookResponse::default().decision,
            ClientHookDecision::Continue
        );

        let stop: ClientHookResponse = serde_json::from_str(
            r#"{"continue":false,"stopReason":"budget","additionalContext":"ctx"}"#,
        )
        .unwrap();
        assert_eq!(stop.decision, ClientHookDecision::Continue);
        assert_eq!(stop.continue_, Some(false));
        assert_eq!(stop.stop_reason.as_deref(), Some("budget"));
        assert_eq!(stop.additional_context.as_deref(), Some("ctx"));

        let blocked: ClientHookResponse =
            serde_json::from_str(r#"{"decision":"block","reason":"run the tests"}"#).unwrap();
        assert_eq!(blocked.decision, ClientHookDecision::Deny);
        assert_eq!(blocked.system_message.as_deref(), Some("run the tests"));
    }

    #[test]
    fn advertised_blocking_events_are_gates() {
        use fuigo_hooks::event::GateKind;
        for event in ADVERTISED_BLOCKING_EVENTS {
            assert_ne!(
                event.traits().gate,
                GateKind::Observe,
                "advertised blocking event {event:?} has no decision gate"
            );
        }
    }

    #[test]
    fn advertised_capabilities_match_response_parser() {
        for decision in ADVERTISED_DECISIONS {
            let parsed: ClientHookDecision =
                serde_json::from_value(serde_json::json!(decision)).unwrap();
            assert_eq!(
                parsed,
                ClientHookDecision::Deny,
                "advertised decision {decision:?} must parse as a blocking decision"
            );
        }

        let signal_values = serde_json::json!({
            "continue": false,
            "stopReason": "r",
            "additionalContext": "c",
        });
        for signal in ADVERTISED_STOP_SIGNALS {
            let response: ClientHookResponse = serde_json::from_value(
                serde_json::json!({ *signal: signal_values[*signal].clone() }),
            )
            .unwrap();
            let captured = match *signal {
                "continue" => response.continue_ == Some(false),
                "stopReason" => response.stop_reason.as_deref() == Some("r"),
                "additionalContext" => response.additional_context.as_deref() == Some("c"),
                other => panic!("unknown advertised stop signal {other:?}"),
            };
            assert!(captured, "advertised stop signal {signal:?} was not parsed");
        }
    }

    #[test]
    fn client_hook_dispatch_serializes_envelope() {
        use fuigo_hooks::event::{HookEventEnvelope, HookPayload};

        let envelope = HookEventEnvelope {
            hook_event_name: HookEventName::PreToolUse,
            session_id: "s1".into(),
            cwd: "/work".into(),
            workspace_root: "/work".into(),
            timestamp: "t".into(),
            transcript_path: None,
            client_identifier: None,
            prompt_id: None,
            permission_mode: Some("default".into()),
            run_kind: None,
            run_id: None,
            parent_session_id: None,
            payload: HookPayload::PreToolUse {
                tool_name: "run_terminal_command".into(),
                tool_use_id: "call_1".into(),
                tool_input: serde_json::json!({ "command": "ls" }),
                tool_input_truncated: fuigo_hooks::event::PayloadCut::Here,
                subagent_type: None,
                origin: None,
                peer_influenced: None,
            },
        };
        let dispatch = ClientHookDispatch {
            hook_callback_id: "cb_0",
            envelope: &envelope,
        };
        let value = serde_json::to_value(&dispatch).unwrap();
        assert_eq!(value["hookCallbackId"], "cb_0");
        assert_eq!(value["hookEventName"], "pre_tool_use");
        assert_eq!(value["sessionId"], "s1");
        assert_eq!(value["cwd"], "/work");
        assert_eq!(value["toolUseId"], "call_1");
        assert_eq!(value["toolName"], "run_terminal_command");
        assert_eq!(value["toolInput"]["command"], "ls");
        assert_eq!(value["toolInputTruncated"], true);
        assert_eq!(value["permissionMode"], "default");
    }

    /// R-17 (d): a 1.0.50 pager decodes the hook list a new shell sends, for every handler type. Its `HookHandlerType`
    /// had only `command` and `http` and no fallback, so the legacy field must stay within those values.
    #[test]
    fn hook_info_decodes_with_the_1_0_50_handler_type() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        #[serde(rename_all = "snake_case")]
        enum HookHandlerType1050 {
            Command,
            Http,
        }
        // `HookInfo` as 1.0.50 declared it (serde ignores the fields added since).
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        #[allow(dead_code)]
        struct HookInfo1050 {
            name: String,
            event: HookEvent,
            handler_type: HookHandlerType1050,
            matcher: Option<String>,
            command: Option<String>,
            url: Option<String>,
            timeout_ms: u64,
            source_dir: String,
            #[serde(default)]
            disabled: bool,
            #[serde(default)]
            pinned: bool,
            #[serde(default)]
            removable: bool,
            #[serde(default)]
            health: fuigo_hooks_plugins_types::HookHealthInfo,
        }
        use fuigo_hooks::config::HandlerType;
        let mut specs = Vec::new();
        for (ty, legacy) in [
            (HandlerType::Command, HookHandlerType1050::Command),
            (HandlerType::Http, HookHandlerType1050::Http),
            (HandlerType::McpTool, HookHandlerType1050::Command),
            (HandlerType::Prompt, HookHandlerType1050::Command),
            (HandlerType::Agent, HookHandlerType1050::Command),
        ] {
            let mut spec = match ty {
                HandlerType::Http => {
                    make_spec(None, None, Some("https://h/x"), Some("https://h/x"))
                }
                HandlerType::Command => make_spec(Some("a.sh"), Some("/tmp/a.sh"), None, None),
                _ => make_spec(None, None, None, None),
            };
            spec.handler_type = ty;
            if matches!(ty, HandlerType::Prompt | HandlerType::Agent) {
                spec.prompt = Some("Block any Bash call that deletes files".into());
                spec.model = Some("fast".into());
                spec.continue_on_block = true;
            }
            spec.source_file = Some("settings.json".into());
            specs.push((spec, ty, legacy));
        }
        let refs: Vec<&HookSpec> = specs.iter().map(|(s, _, _)| s).collect();
        let infos = hook_specs_to_infos(
            &refs,
            &fuigo_hooks::trust::DisabledHooks::from_names([]),
            &HashSet::new(),
            &test_scope(),
        );
        let wire = serde_json::to_string(&infos).unwrap();
        let old: Vec<HookInfo1050> =
            serde_json::from_str(&wire).expect("a 1.0.50 pager decodes the list");
        for ((_, ty, legacy), info) in specs.iter().zip(&old) {
            assert_eq!(&info.handler_type, legacy, "{ty:?}");
        }
        // The new pager reads the real type.
        let new: Vec<HookInfo> = serde_json::from_str(&wire).unwrap();
        let real: Vec<HookHandlerType> = new.iter().map(HookInfo::effective_handler_type).collect();
        assert_eq!(
            real,
            [
                HookHandlerType::Command,
                HookHandlerType::Http,
                HookHandlerType::McpTool,
                HookHandlerType::Prompt,
                HookHandlerType::Agent,
            ]
        );
    }
}
