use crate::permission::peer_denials::DenialCause;
use crate::permission::prompter::{PromptOutcome, tool_name_for_access};
use crate::permission::types::{AccessKind, EditTargets, HookAsk};
use async_trait::async_trait;
use fuigo_computer_hub_sdk::harness::PERMISSION_REQUEST_KIND;
use fuigo_computer_hub_sdk::{ToolServer, WeakToolServer};
use fuigo_tool_protocol::SessionId;
use prometheus::{HistogramVec, IntCounter, register_histogram_vec, register_int_counter};
use serde_json::Value;
use std::sync::LazyLock;
static PERMISSION_REPLY_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "fuigo_workspace_permission_reply_seconds",
        "Wall-clock time awaiting chat's reply to a permission_request hook",
        &["outcome"],
        vec![0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0]
    )
    .expect("fuigo_workspace_permission_reply_seconds must register once")
});
static PERMISSION_TIMEOUT_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "fuigo_workspace_permission_timeout_total",
        "permission_request hooks whose reply timed out (backstop deadline fired)"
    )
    .expect("fuigo_workspace_permission_timeout_total must register once")
});
pub(crate) fn init_metrics() {
    for outcome in ["ok", "error"] {
        let _ = PERMISSION_REPLY_DURATION.with_label_values(&[outcome]);
    }
    PERMISSION_TIMEOUT_TOTAL.inc_by(0);
}
fn is_timeout_err(msg: &str) -> bool {
    msg.contains("timed out")
}
/// Opt-in: also send the hub permission prompt for hub-routed calls that the local policy would only prompt for by
/// default (a shell command, an edit, an MCP call, a fetch, an agent message, a task, with no rule about them).
///
/// Off by default, because the agent on the hub side asks its own user for those. What the local policy says
/// explicitly is enforced on every hub-routed call with or without this flag (P173): a deny rule refuses the call; an
/// ask rule, a protected path, a shell gate, and a side-effecting tool need the hub prompt and are refused without
/// one. See [`hub_policy_verdict`].
pub const HITL_PERMISSION_LIVE_ENV: &str = "FUIGO_HITL_PERMISSION_LIVE";
pub fn hitl_permission_live_enabled() -> bool {
    match std::env::var(HITL_PERMISSION_LIVE_ENV) {
        Ok(v) => {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        }
        Err(_) => false,
    }
}
#[async_trait]
pub trait PermissionHookTransport: Send + Sync {
    async fn request_permission(&self, payload: Value) -> Result<Value, String>;

    /// The sandbox card for the held connection `hold_id` is stale: the hold was released by
    /// something other than that card's answer, so a late answer records nothing. Told once per
    /// card; a transport that can take a card off the screen does so here, the default cannot.
    async fn withdraw_permission(&self, hold_id: &str) {
        let _ = hold_id;
    }
}
pub struct ToolServerPermissionTransport {
    server: WeakToolServer,
    session_id: SessionId,
}
impl ToolServerPermissionTransport {
    pub fn new(server: ToolServer, session_id: SessionId) -> Self {
        Self {
            server: server.downgrade(),
            session_id,
        }
    }
    pub fn from_session_id(server: ToolServer, session_id: &str) -> Option<Self> {
        SessionId::new(session_id)
            .ok()
            .map(|sid| Self::new(server, sid))
    }
}
#[async_trait]
impl PermissionHookTransport for ToolServerPermissionTransport {
    async fn request_permission(&self, payload: Value) -> Result<Value, String> {
        let start = std::time::Instant::now();
        let Some(server) = self.server.upgrade() else {
            PERMISSION_REPLY_DURATION
                .with_label_values(&["error"])
                .observe(start.elapsed().as_secs_f64());
            return Err("tool server gone (weak upgrade failed)".to_owned());
        };
        let reply_result = server
            .request_hook(
                self.session_id.clone(),
                PERMISSION_REQUEST_KIND.to_owned(),
                payload,
            )
            .await;
        let outcome = match &reply_result {
            Ok(_) => "ok",
            Err(e) => {
                if is_timeout_err(&e.to_string()) {
                    PERMISSION_TIMEOUT_TOTAL.inc();
                }
                "error"
            }
        };
        PERMISSION_REPLY_DURATION
            .with_label_values(&[outcome])
            .observe(start.elapsed().as_secs_f64());
        reply_result.map_err(|e| e.to_string())
    }

    /// The hub's permission channel carries no frame that takes a card back, so the desktop
    /// shows this card until its deadline; logged so the gap is visible.
    async fn withdraw_permission(&self, hold_id: &str) {
        tracing::debug!(
            hold_id,
            session = ?self.session_id,
            "sandbox card withdrawn on the daemon; the hub has no frame to take it off the screen"
        );
    }
}
fn scope_for_access(access: &AccessKind) -> &'static str {
    match access {
        AccessKind::Bash(_)
        | AccessKind::Edit(_)
        | AccessKind::MCPTool { .. }
        | AccessKind::AgentMessage { .. }
        | AccessKind::Tool(_) => "write",
        AccessKind::Read(_)
        | AccessKind::Session
        | AccessKind::Grep { .. }
        | AccessKind::WebFetch(_)
        | AccessKind::WebSearch(_) => "read",
    }
}
fn describe_access(access: &AccessKind) -> String {
    match access {
        AccessKind::Bash(_) => "Run a terminal command".to_owned(),
        AccessKind::Edit(path) => format!("Edit {path}"),
        AccessKind::MCPTool { name, .. } => format!("Run MCP tool {name}"),
        AccessKind::WebFetch(url) => format!("Fetch {url}"),
        AccessKind::WebSearch(query) => format!("Search the web for {query}"),
        AccessKind::Read(_) => "Read a file".to_owned(),
        AccessKind::Session => "Update session state".to_owned(),
        AccessKind::Grep { .. } => "Search file contents".to_owned(),
        AccessKind::AgentMessage { subagent_id } => {
            format!("Send a message to subagent {subagent_id}")
        }
        AccessKind::Tool(name) => format!("Run {name}"),
    }
}
pub(crate) fn build_permission_payload(
    access: &AccessKind,
    tool_call_id: &str,
    hook_ask: Option<&HookAsk>,
) -> Value {
    let description = match hook_ask {
        Some(ask) => ask.prompt_header(&describe_access(access)),
        None => describe_access(access),
    };
    let mut payload = serde_json::json!({
        "tool_call_id": tool_call_id,
        "tool_name": tool_name_for_access(access),
        "description": description,
        "scope": scope_for_access(access),
    });
    if let Some(map) = payload.as_object_mut() {
        match access {
            AccessKind::Bash(command) => {
                map.insert("bash_command".to_owned(), Value::from(command.clone()));
            }
            AccessKind::AgentMessage { subagent_id } => {
                map.insert("subagent_id".to_owned(), Value::from(subagent_id.clone()));
            }
            AccessKind::Edit(path) => {
                map.insert(
                    "edit_file_paths".to_owned(),
                    Value::from(vec![path.clone()]),
                );
            }
            _ => {}
        }
    }
    payload
}
#[cfg(test)]
pub(crate) fn build_permission_payload_for_test(access: &AccessKind, tool_call_id: &str) -> Value {
    build_permission_payload(access, tool_call_id, None)
}
pub(crate) fn reply_to_outcome(reply: &Value) -> PromptOutcome {
    let outcome = match reply.get("outcome") {
        Some(Value::String(s)) => s.as_str(),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(1) => "approve",
            Some(2) => "reject",
            Some(3) => "always_approve",
            Some(4) => "always_reject",
            _ => "",
        },
        _ => "",
    };
    let followup = reply
        .get("followup_message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match outcome {
        "approve" => PromptOutcome::AllowOnce,
        "always_approve" => match scope_kind_value(reply) {
            Some(("bash_command", Some(value))) => PromptOutcome::AllowAlwaysBashCommand(value),
            Some(("bash_glob", Some(value))) => PromptOutcome::AllowAlwaysBashGlob(value),
            Some(("server_prefix", Some(value))) => PromptOutcome::AllowAlwaysMcpServer(value),
            Some(("domain", Some(value))) => PromptOutcome::AllowAlwaysDomain(value),
            _ => PromptOutcome::AllowAlways,
        },
        "reject" => match followup {
            Some(message) => PromptOutcome::FollowupMessage(message.to_owned()),
            None => PromptOutcome::RejectOnce,
        },
        "always_reject" => match scope_kind_value(reply) {
            Some(("bash_command", Some(value))) => PromptOutcome::RejectAlwaysBashCommand(value),
            _ => PromptOutcome::RejectOnce,
        },
        "cancelled" => PromptOutcome::Cancelled,
        _ => PromptOutcome::RejectOnce,
    }
}
fn scope_kind_value(reply: &Value) -> Option<(&str, Option<String>)> {
    let scope = reply.get("scope")?;
    let kind = scope.get("kind").and_then(Value::as_str)?;
    let value = scope
        .get("value")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((kind, value))
}
pub fn access_kind_for_hub_tool(
    kind: Option<fuigo_tools::types::tool::ToolKind>,
    tool_name: &str,
    args: &Value,
) -> Option<AccessKind> {
    if kind == Some(fuigo_tools::types::tool::ToolKind::ActiveAgentMessage) {
        return Some(AccessKind::AgentMessage {
            subagent_id: args
                .get("subagent_id")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
        });
    }
    access_kind_for_hub_tool_name(tool_name, args)
}
fn access_kind_for_hub_tool_name(tool_name: &str, args: &Value) -> Option<AccessKind> {
    let name = tool_name.rsplit(':').next().unwrap_or(tool_name);
    let name = name.strip_prefix("FuigoBuild:").unwrap_or(name);
    match name {
        "run_terminal_command" | "run_terminal_cmd" | "bash" | "shell" => {
            let cmd = args
                .get("command")
                .or_else(|| args.get("full_command"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            Some(AccessKind::Bash(cmd))
        }
        "search_replace" | "hashline_edit" | "edit" => {
            let path = args
                .get("file_path")
                .or_else(|| args.get("filePath"))
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            Some(AccessKind::Edit(path))
        }
        "write" | "write_file" => {
            let path = args
                .get("file_path")
                .or_else(|| args.get("filePath"))
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            Some(AccessKind::Edit(path))
        }
        "apply_patch" => Some(crate::permission::types::apply_patch_hub_access(args)),
        // P165 (S1): side-effecting tools are gated here too, as they are in the shell.
        "scheduler_create" | "scheduler_delete" | "image_gen" | "image_edit" | "image_to_video"
        | "reference_to_video" => Some(AccessKind::Tool(name.to_owned())),
        // A workflow dry run (`validate_only`) is a read, ungated like the other reads; anything else, including
        // arguments that do not parse, is gated (fail closed).
        "workflow" => match serde_json::from_value::<
            fuigo_tools::implementations::fuigo_build::workflow::WorkflowToolInput,
        >(args.clone())
        {
            Ok(input)
                if matches!(
                    crate::permission::types::workflow_access(&input),
                    AccessKind::Read(_) | AccessKind::Session
                ) =>
            {
                None
            }
            _ => Some(AccessKind::Tool("workflow".to_owned())),
        },
        fuigo_tools::implementations::fuigo_build::SEND_SUBAGENT_MESSAGE_TOOL_NAME => {
            Some(AccessKind::AgentMessage {
                subagent_id: args
                    .get("subagent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
            })
        }
        "task" | "Task" | "spawn_subagent" => {
            let kind = args
                .get("subagent_type")
                .and_then(Value::as_str)
                .unwrap_or("task");
            Some(AccessKind::Edit(format!("task:{kind}")))
        }
        "web_fetch" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            Some(AccessKind::WebFetch(url))
        }
        n if n.contains("__") || n.starts_with("mcp") => Some(AccessKind::MCPTool {
            name: tool_name.to_owned(),
            input: args.clone(),
        }),
        _ => None,
    }
}
/// Name-based accesses of a hub-routed call, for the local policy: the gated access of [`access_kind_for_hub_tool`],
/// a `Read`/`Grep` per path for the read tools (every `read_file` `files[]` entry included), and an `Edit` per target
/// of an `apply_patch` patch (P173). The handler adds the toolset's own classification of the parsed input on top
/// ([`AccessKind::from`]); this list only ever adds accesses to judge, so a spelling it does not know costs nothing.
pub(crate) fn hub_policy_accesses(
    kind: Option<fuigo_tools::types::tool::ToolKind>,
    tool_name: &str,
    args: &Value,
) -> Vec<AccessKind> {
    let mut out: Vec<AccessKind> = access_kind_for_hub_tool(kind, tool_name, args)
        .into_iter()
        .collect();
    let str_arg = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| args.get(*k).and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let name = tool_name.rsplit(':').next().unwrap_or(tool_name);
    match name {
        "read_file" | "read" => {
            let mut paths: Vec<String> = ["target_file", "file_path", "filePath", "path"]
                .iter()
                .filter_map(|k| str_arg(&[k]))
                .collect();
            if let Some(files) = args.get("files").and_then(Value::as_array) {
                paths.extend(
                    files
                        .iter()
                        .filter_map(|f| f.get("path").and_then(Value::as_str))
                        .map(str::to_owned),
                );
            }
            if paths.is_empty() {
                out.push(AccessKind::Read(None));
            }
            out.extend(paths.into_iter().map(|p| AccessKind::Read(Some(p))));
        }
        "list_dir" => out.push(AccessKind::Read(str_arg(&[
            "target_directory",
            "dir_path",
            "path",
        ]))),
        "memory_get" => out.push(AccessKind::Read(str_arg(&["path"]))),
        "lsp" => out.push(AccessKind::Read(str_arg(&["file_path", "filePath"]))),
        "grep" | "grep_files" | "glob" => out.push(AccessKind::Grep {
            path: str_arg(&["path"]),
            glob: str_arg(&["glob", "include"]),
        }),
        // P184: a patch is judged per target. The prompt access (every target joined, or the placeholder) names no
        // file, so it is not judged; a patch that does not parse is refused ([`hub_patch_targets_by_name`]).
        "apply_patch" => {
            out.retain(|a| !matches!(a, AccessKind::Edit(_)));
            if let Some(Ok(paths)) = hub_patch_targets_by_name(tool_name, args) {
                out.extend(paths.into_iter().map(AccessKind::Edit));
            }
        }
        _ => {}
    }
    out
}

/// The files a hub call's `apply_patch` writes, judged per file exactly as a local `apply_patch` is (P184): the
/// targets of [`crate::permission::types::apply_patch_edit_targets`], or why the patch is refused (it does not
/// parse, or writes nothing), as the local permission manager refuses it.
fn patch_targets_or_refusal(targets: EditTargets) -> Result<Vec<String>, String> {
    match targets {
        EditTargets::Paths(paths) if !paths.is_empty() => Ok(paths),
        EditTargets::Paths(_) => Err("the patch has no file operations".to_owned()),
        EditTargets::Unparseable(message) => Err(message),
    }
}

/// [`patch_targets_or_refusal`] of a parsed hub call; `None` when the call is not an `apply_patch`.
pub(crate) fn hub_patch_targets(
    input: &fuigo_tools::types::ToolInput,
) -> Option<Result<Vec<String>, String>> {
    crate::permission::types::edit_targets_for(input).map(patch_targets_or_refusal)
}

/// [`patch_targets_or_refusal`] of a call known only by name (a generic tool, or one the toolset does not know) named
/// `apply_patch`, read from its arguments in any envelope the tool accepts; `None` for any other name.
pub(crate) fn hub_patch_targets_by_name(
    tool_name: &str,
    args: &Value,
) -> Option<Result<Vec<String>, String>> {
    if tool_name.rsplit(':').next().unwrap_or(tool_name) != "apply_patch" {
        return None;
    }
    let input = serde_json::from_value::<
        fuigo_tools::implementations::codex::apply_patch::ApplyPatchInput,
    >(args.clone());
    Some(match input {
        Ok(input) => patch_targets_or_refusal(crate::permission::types::apply_patch_edit_targets(
            &input.patch,
        )),
        Err(e) => Err(format!("Invalid patch: {e}")),
    })
}

/// Accesses of a call as the toolset parsed it (after parameter renames, for the implementation behind the name): the
/// local classification [`AccessKind::from`], plus what that single access cannot carry: every entry of a multi-file
/// read and every target of a patch (P173).
pub(crate) fn hub_input_accesses(input: &fuigo_tools::types::ToolInput) -> Vec<AccessKind> {
    use fuigo_tools::types::ToolInput;
    let mut out = vec![AccessKind::from(input)];
    match input {
        ToolInput::ReadFile(r) => out.extend(
            r.files
                .iter()
                .flatten()
                .map(|f| AccessKind::Read(Some(f.path.clone()))),
        ),
        ToolInput::CodexReadFile(r) => out.extend(
            r.files
                .iter()
                .flatten()
                .map(|f| AccessKind::Read(Some(f.path.clone()))),
        ),
        // A patch is judged by its real targets alone (Astra r3 L), as P184 judges a local one; one that does not
        // parse has none and is refused before any access is judged ([`hub_patch_targets`]).
        ToolInput::ApplyPatch(p) => {
            out = match crate::permission::types::apply_patch_edit_targets(&p.patch) {
                EditTargets::Paths(paths) => paths.into_iter().map(AccessKind::Edit).collect(),
                EditTargets::Unparseable(_) => Vec::new(),
            };
        }
        _ => {}
    }
    out
}

/// Whether the toolset's classification of a parsed call is generic (a runtime-registered or MCP tool), so the
/// name-based accesses of [`hub_policy_accesses`] are added to it. A typed built-in is judged by its parsed input alone.
pub(crate) fn hub_input_is_generic(input: &fuigo_tools::types::ToolInput) -> bool {
    matches!(
        input,
        fuigo_tools::types::ToolInput::MCPTool(_) | fuigo_tools::types::ToolInput::Dynamic(_)
    )
}

/// Why a hub-routed call needs the user's approval.
pub(crate) mod hub_ask_reason {
    pub(crate) const ASK_RULE: &str = "an ask rule matches it";
    pub(crate) const SHELL_GATE: &str = "a shell command rule or the shell gate asks for it";
    pub(crate) const PROTECTED_PATH: &str = "it writes a protected path";
    pub(crate) const SIDE_EFFECTING_TOOL: &str = "it is a side-effecting tool";
    pub(crate) const SEARCH_COVERS_ASK: &str = "the search would read files an ask rule covers";
    pub(crate) const DEFAULT_PROMPT: &str =
        "the local policy would prompt for it and FUIGO_HITL_PERMISSION_LIVE is set";
    /// u35 t1: a shell command that starts in a folder that is not trusted.
    pub(crate) const UNTRUSTED_FOLDER: &str = "it starts in a folder that is not trusted";
}

/// What the workspace's local permission policy says about one hub-routed access (P173).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HubPolicyVerdict {
    Allow,
    Deny(String),
    /// Needs the user's approval through the hub permission prompt; refused when there is none.
    Ask(&'static str),
}

/// The local state a hub-routed call is judged against.
#[derive(Clone, Copy)]
pub(crate) struct HubPolicyContext<'a> {
    pub(crate) policy: Option<&'a crate::permission::policy::CompiledPolicy>,
    pub(crate) prompt_policy: crate::permission::types::PromptPolicy,
    /// u35 t1 (design d2 §3.4, §4.3): the policy without any project tier, and its prompt policy, for a shell command
    /// whose folder is not trusted.
    pub(crate) base_policy: Option<&'a crate::permission::policy::CompiledPolicy>,
    pub(crate) base_prompt_policy: crate::permission::types::PromptPolicy,
    /// The session's real working directory (path rules and relative paths anchor here).
    pub(crate) cwd: &'a std::path::Path,
    /// R-145(1): the session's own cwd, whose folder under `<fuigo home>/sessions/` is its own for the session fence
    /// (`cwd` is the directory this pass judges, which may be a `workdir`).
    pub(crate) session_cwd: &'a std::path::Path,
    /// R-145(4): where the session's persistent shell starts a command (its last `cd`), when its backend keeps one.
    pub(crate) shell_cwd: Option<&'a std::path::Path>,
    /// The toolset's display cwd ([`fuigo_tools::types::resources::DisplayCwd`]), which the tools resolve model paths
    /// against.
    pub(crate) display_cwd: Option<&'a std::path::Path>,
    /// The session's always-approve state, already clamped by the managed pin.
    pub(crate) yolo: bool,
    /// [`hitl_permission_live_enabled`].
    pub(crate) default_prompts: bool,
    /// The Read-deny patterns the search tools exclude (`--glob !<pattern>`).
    pub(crate) search_excludes: &'a [String],
    /// Whether the search tool behind this call applies `search_excludes` itself (the native grep, codex
    /// `grep_files`, OpenCode `grep` and `glob`). When it does not, the walk does not apply them either.
    pub(crate) search_excludes_applied: bool,
    /// Whether content searches are walked file by file (`hub_search_scope_verdict`): see [`hub_searches_need_walk`].
    pub(crate) walk_searches: bool,
    /// The targets of the call's `apply_patch` patch, as the patch spells them ([`hub_patch_targets`]). An `Edit` of
    /// one of them is judged as P184 judges a local patch target: in every spelling of the file the tool writes
    /// (`cwd.join(path)`, the model's spelling, the physical path), with the protected floor on the written path.
    pub(crate) patch_targets: &'a [String],
    /// Every spelling of each file a read of the call opens (P198), resolved as the reader resolves it
    /// ([`hub_read_spellings`]); a `Read` access whose path is listed is judged in all of them, as a local read is.
    pub(crate) read_spellings: &'a [HubReadSpelling],
    /// The sandbox's cover for THIS call: `Some` only while its command is really wrapped by a backend under
    /// `enforce` (`SandboxCover::for_call`). With it the sandbox card replaces the default prompt when every
    /// reason for it is on the list in `sandbox_card::card_replaces`; `None` changes nothing.
    pub(crate) sandbox_cover: Option<&'a crate::permission::SandboxCover>,
    /// W-SEC-05 / R-56(f): `Some` when `blockWritesOutsideWorkingDirectories` is on: a guard sealed with the flag and
    /// the extra roots (user and managed tiers), rooted at the session cwd.
    pub(crate) outside: Option<&'a crate::permission::shell_access::OutsideGuard>,
}

/// R-56(f): the strict outside-write flag (any tier) and its extra roots (user and managed tiers only, `base`), sealed
/// as the local manager seals them, on a guard rooted at the session cwd, so a `workdir` never becomes a root. `None`
/// when the flag is off.
pub(crate) fn hub_outside_guard(
    session_cwd: &std::path::Path,
    base: Option<&crate::permission::types::PermissionConfig>,
    project: Option<&crate::permission::types::PermissionConfig>,
) -> Option<crate::permission::shell_access::OutsideGuard> {
    [base, project]
        .into_iter()
        .any(|c| c.is_some_and(|c| c.block_writes_outside))
        .then(|| {
            let guard = crate::permission::shell_access::OutsideGuard::default();
            guard.ensure_env(session_cwd);
            guard.seal_once(
                Vec::new(),
                true,
                base.map(|c| c.additional_directories.clone())
                    .unwrap_or_default(),
            );
            guard
        })
}

/// One file a hub-routed read opens, in every spelling the policy must judge (P198; see
/// `GatePreflight::evaluate_read_targets`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubReadSpelling {
    /// The path as the `Read` access spells it.
    pub(crate) path: String,
    /// The model's spelling first, then the file the reader resolves it to and its symlink target.
    pub(crate) spellings: Vec<String>,
    /// `false` when the file could not be resolved in time: such a read is refused.
    pub(crate) resolved: bool,
}

/// The spellings of every file `targets` opens (P198), each bounded by the local manager's resolve timeout. Resolved
/// with or without a policy: the process-private check (W-SEC-20) needs no rules.
pub(crate) async fn hub_read_spellings(
    cwd: &std::path::Path,
    display_cwd: Option<&std::path::Path>,
    targets: Option<&crate::permission::types::ReadTargets>,
) -> Vec<HubReadSpelling> {
    let Some(targets) = targets else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(targets.paths.len());
    for path in &targets.paths {
        let (spellings, resolved) = crate::permission::manager::resolve_read_target(
            cwd,
            display_cwd,
            path,
            targets.resolution,
        )
        .await;
        out.push(HubReadSpelling {
            path: path.clone(),
            spellings,
            resolved,
        });
    }
    out
}

/// Whether a config's Read/Grep rules need content searches walked file by file (see
/// [`HubPolicyContext::walk_searches`]): a patterned ask rule, or a patterned deny rule, except an any-depth `**/...`
/// deny when the search tool applies the Read-deny excludes itself (ripgrep then never reads those files). A tool that
/// does not apply them is walked for every patterned deny (Grok #2).
pub(crate) fn hub_searches_need_walk(
    config: &crate::permission::types::PermissionConfig,
    search_excludes_applied: bool,
) -> bool {
    use crate::permission::types::{RuleAction, ToolFilter};
    config.rules.iter().any(|r| {
        matches!(
            r.tool,
            ToolFilter::Read | ToolFilter::Grep | ToolFilter::Any
        ) && r.pattern.as_deref().is_some_and(|p| {
            r.action == RuleAction::Ask
                || (r.action == RuleAction::Deny
                    && !(search_excludes_applied && p.starts_with("**/")))
        })
    })
}

/// The directories a content search with `path` could read: the root the search tools resolve
/// (`resolve_model_path`: `~` expanded, quotes stripped, a relative `/{path}` under the cwd remapped, a display-cwd
/// path mapped to the real one), and the plain absolute-or-joined root the codex and OpenCode `grep` use. Both are
/// judged (Grok #1).
fn hub_search_roots(path: Option<&str>, ctx: &HubPolicyContext<'_>) -> Vec<std::path::PathBuf> {
    let raw = path.filter(|p| !p.is_empty());
    let joined = match raw {
        Some(p) if std::path::Path::new(p).is_absolute() => std::path::PathBuf::from(p),
        Some(p) => ctx.cwd.join(p),
        None => ctx.cwd.to_path_buf(),
    };
    let resolved: std::path::PathBuf = fuigo_tools::types::resources::resolve_model_path(
        ctx.cwd,
        ctx.display_cwd,
        raw.unwrap_or(""),
    )
    .components()
    .collect();
    let joined: std::path::PathBuf = joined.components().collect();
    let mut roots = vec![resolved];
    if !roots.contains(&joined) {
        roots.push(joined);
    }
    roots
}

/// The stricter of two verdicts: a deny wins, then a need for approval.
fn stricter(a: HubPolicyVerdict, b: HubPolicyVerdict) -> HubPolicyVerdict {
    match (a, b) {
        (d @ HubPolicyVerdict::Deny(_), _) | (_, d @ HubPolicyVerdict::Deny(_)) => d,
        (q @ HubPolicyVerdict::Ask(_), _) | (_, q @ HubPolicyVerdict::Ask(_)) => q,
        _ => HubPolicyVerdict::Allow,
    }
}

/// Judge one hub-routed access by the local policy, in the local permission manager's order (with no session
/// grants, which a hub session does not have). Blocking (the bash default runs the ambient git scan):
/// - a deny rule refuses, in every mode (local deny rules are enforced before always-approve);
/// - the shell gate (a Bash ask rule, or a command it cannot clear against the rules) needs approval in every mode,
///   as locally; so does a protected path. The hub asserts always-approve per session, so unlike a local
///   `--always-approve` it does not waive the protected floor; a protected path is refused under dontAsk and
///   `alwaysAllow`, as the local manager refuses it (R-147(3));
/// - under always-approve everything else runs, as locally;
/// - otherwise an ask rule needs approval; a side-effecting tool (P165) needs approval unless an allow rule names it;
/// - what the local manager would prompt for by default (no rule, or a broad allow rule the bash floor defers) is
///   refused under dontAsk, allowed under bypassPermissions, sent to the hub prompt under
///   `FUIGO_HITL_PERMISSION_LIVE`, and otherwise left to the agent on the hub side, which asks its own user;
/// - `prompt_policy` dontAsk refuses, and bypassPermissions allows, whatever else would need approval, as locally.
pub(crate) fn hub_policy_verdict(
    access: &AccessKind,
    ctx: &HubPolicyContext<'_>,
) -> HubPolicyVerdict {
    hub_policy_judged(access, ctx).0
}

/// [`hub_policy_verdict`], with whether an allow was given without a grant (u35 g9, see [`hub_access_judged`]).
fn hub_policy_judged(access: &AccessKind, ctx: &HubPolicyContext<'_>) -> (HubPolicyVerdict, bool) {
    let (verdict, without_grant) = hub_access_judged(access, ctx);
    let AccessKind::Grep { path, glob } = access else {
        return (verdict, without_grant);
    };
    // The search root as the tool resolves it is judged too, not only the literal argument (Grok #1).
    let roots = hub_search_roots(path.as_deref(), ctx);
    let verdict = roots.iter().fold(verdict, |verdict, root| {
        let resolved = AccessKind::Grep {
            path: Some(root.to_string_lossy().into_owned()),
            glob: glob.clone(),
        };
        stricter(verdict, hub_access_judged(&resolved, ctx).0)
    });
    // A root that only needs approval still has its files walked: a denied descendant must refuse the search, or
    // approving the prompt would release it (Grok r2).
    if !ctx.walk_searches || matches!(verdict, HubPolicyVerdict::Deny(_)) {
        return (verdict, without_grant);
    }
    let walked = roots
        .iter()
        .map(|root| hub_search_scope_verdict(root, glob.as_deref(), ctx))
        .fold(HubPolicyVerdict::Allow, stricter);
    // A walk's need for approval goes through `prompt_policy` like any explicit ask.
    let walked = match walked {
        HubPolicyVerdict::Ask(reason) => settle_prompt_policy(reason, ctx),
        other => other,
    };
    (stricter(verdict, walked), without_grant)
}

/// An explicit need for approval under `prompt_policy`: dontAsk refuses, bypassPermissions allows (as locally).
fn settle_prompt_policy(reason: &'static str, ctx: &HubPolicyContext<'_>) -> HubPolicyVerdict {
    use crate::permission::types::PromptPolicy;
    match ctx.prompt_policy {
        PromptPolicy::Deny => {
            HubPolicyVerdict::Deny("denied by prompt policy (tool not pre-approved)".to_owned())
        }
        PromptPolicy::Allow => HubPolicyVerdict::Allow,
        PromptPolicy::Ask | PromptPolicy::Auto => HubPolicyVerdict::Ask(reason),
    }
}

/// u35 g9: the verdict for one access, and for an allow whether it was given without a grant: the local check found
/// nothing that needs approval and no allow rule covers the access (the read-only lists), or it left the access to
/// the hub side's agent. Always-approve, an allow rule, `bypassPermissions` and the sandbox card are grants or
/// overrides (`false`). An approval the hub prompt settles is the user's answer and is not an allow here.
fn hub_access_judged(access: &AccessKind, ctx: &HubPolicyContext<'_>) -> (HubPolicyVerdict, bool) {
    // R-56(f): with the strict flag on, a shell or file-tool write outside the working folders is refused before any
    // allow, in every mode, exactly as the local manager's guard judges it (S1's own asks stay local).
    if let Some(guard) = ctx.outside {
        use crate::permission::shell_access::{edit_effects, s1_effects};
        let effects = match access {
            AccessKind::Bash(cmd) => s1_effects(cmd, ctx.cwd, guard.home().as_deref()),
            AccessKind::Edit(path) => edit_effects(
                ctx.cwd,
                ctx.display_cwd,
                std::slice::from_ref(path),
                ctx.patch_targets.contains(path),
            ),
            _ => Vec::new(),
        };
        if let Some(change) = guard
            .evaluate(&effects, matches!(access, AccessKind::Bash(_)))
            .change
            .filter(|c| c.strict)
        {
            return (HubPolicyVerdict::Deny(change.deny_text()), true);
        }
    }
    // u35 t1 (design d2 §4.3): a shell command is judged on the folder trust of the directory it starts in (u35 t3: a
    // folder it names does not count), read from this host's own trust store, never from the message.
    if let AccessKind::Bash(cmd) = access
        && let crate::folder_trust::CommandTrust::Untrusted(reason) =
            crate::permission::run_dirs::run_dirs_trust(&[ctx.cwd.to_path_buf()])
    {
        let base = HubPolicyContext {
            policy: ctx.base_policy,
            prompt_policy: ctx.base_prompt_policy,
            ..*ctx
        };
        return hub_untrusted_bash_judged(cmd, access, &base, &reason);
    }
    hub_access_judged_in_trusted(access, ctx)
}

/// u35 t1 (design d2 §4.3): [`hub_access_judged`] for a shell command whose folder is not trusted, under the policy
/// without any project tier. Always-approve, an allow rule that covers it (under the floors) and a user
/// `bypassPermissions` run it; otherwise the user is asked (never left to the hub side's agent, never the sandbox
/// card), and dontAsk refuses with the folder-trust text. Nothing the folder configures runs to judge it.
fn hub_untrusted_bash_judged(
    cmd: &str,
    access: &AccessKind,
    ctx: &HubPolicyContext<'_>,
    reason: &crate::folder_trust::UntrustedReason,
) -> (HubPolicyVerdict, bool) {
    use crate::permission::types::{Decision, PromptPolicy};
    let preflight = crate::permission::gate_preflight::GatePreflight::evaluate(
        ctx.policy, access, ctx.cwd, false,
    );
    let decision = preflight.policy_decision();
    if let Some(Decision::Reject(reason) | Decision::PolicyDeny(reason)) = &decision {
        return (HubPolicyVerdict::Deny(reason.clone()), true);
    }
    let protected = crate::permission::manager::hub_protected_target(
        access,
        ctx.cwd,
        ctx.session_cwd,
        ctx.shell_cwd,
    );
    if let Some(refused) = hub_protected_refusal(protected, ctx) {
        return (refused, true);
    }
    let protected = protected.is_some();
    let ask = |ctx: &HubPolicyContext<'_>| match ctx.prompt_policy {
        PromptPolicy::Deny => {
            HubPolicyVerdict::Deny(crate::folder_trust::untrusted_command_refusal(reason))
        }
        PromptPolicy::Allow => HubPolicyVerdict::Allow,
        PromptPolicy::Ask | PromptPolicy::Auto => {
            HubPolicyVerdict::Ask(hub_ask_reason::UNTRUSTED_FOLDER)
        }
    };
    if preflight.shell_forced_prompt() || protected {
        return (ask(ctx), false);
    }
    if ctx.yolo {
        return (HubPolicyVerdict::Allow, false);
    }
    if preflight.policy_forced_prompt() {
        return (ask(ctx), false);
    }
    let policy_allows = matches!(decision, Some(Decision::Allow));
    if !crate::permission::manager::hub_untrusted_bash_needs_prompt(
        cmd,
        ctx.policy,
        policy_allows,
        ctx.cwd,
    ) {
        return (HubPolicyVerdict::Allow, false);
    }
    (ask(ctx), false)
}

/// R-145(2) / R-147(3): every protected write (a session-fence hit, `.ssh`, `.git/hooks`, fuigo config, ...) gets the
/// local manager's refusal rule ([`crate::permission::manager::protected_write_refused`]): refused under dontAsk and
/// `alwaysAllow`; otherwise asked (the hub can always ask, or refuses when it has no prompt).
fn hub_protected_refusal(
    protected: Option<crate::permission::ProtectedEditReason>,
    ctx: &HubPolicyContext<'_>,
) -> Option<HubPolicyVerdict> {
    use crate::permission::ProtectedEditReason;
    let reason = protected?;
    // 1.0.36 item a: a pinned launch policy file is never the agent's to edit, in any mode (as locally).
    if reason == ProtectedEditReason::LaunchPolicy {
        return Some(HubPolicyVerdict::Deny(
            crate::permission::manager::LAUNCH_POLICY_EDIT_REFUSAL.to_owned(),
        ));
    }
    crate::permission::manager::protected_write_refused(ctx.prompt_policy, true)
        .then(|| HubPolicyVerdict::Deny(reason.refusal_text()))
}

/// R-46(7): `f` on its own thread, `None` when it does not finish within `limit`. The thread is left to end on its
/// own, as the local helper leaves its blocking task; a thread that cannot start is `None` too (fail closed).
fn bounded<T: Send + 'static>(
    limit: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("hub-private-check".to_owned())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .ok()?;
    rx.recv_timeout(limit).ok()
}

/// W-SEC-20: every spelling and private hop of what one hub access opens, for
/// [`crate::permission::gate_preflight::process_private_denial`]. Blocking: it walks the filesystem.
fn hub_private_spellings(
    reads: &[HubReadSpelling],
    roots: Option<Vec<std::path::PathBuf>>,
    edit: Option<(String, bool)>,
    cwd: &std::path::Path,
    display_cwd: Option<&std::path::Path>,
    remote: &fuigo_tools::util::read_deny::RemoteRoots,
) -> Vec<(Vec<String>, bool)> {
    use crate::permission::gate_preflight::{
        EditTargetSpellings, edit_model_path_spellings, followed_spellings, private_hops,
    };
    use fuigo_tools::types::resources::resolve_model_path;
    let mut private: Vec<(Vec<String>, bool)> = reads
        .iter()
        .map(|r| (r.spellings.clone(), r.resolved))
        .collect();
    // R-27(2): each listed read's opened forms and spellings walked hop by hop (the spellings follow links only to the
    // end, except the reader's look-alike-name fallback, which names the on-disk link itself).
    private.extend(reads.iter().map(|r| {
        let mut walk = vec![
            resolve_model_path(cwd, display_cwd, &r.path),
            cwd.join(&r.path),
        ];
        walk.extend(r.spellings.iter().map(std::path::PathBuf::from));
        private_hops(&walk, remote)
    }));
    // R-4: a Grep root and a bare Read path (one `read_spellings` does not list) with symlinks followed.
    if let Some(roots) = roots {
        private.extend(roots.iter().map(|root| followed_spellings(root)));
        private.push(private_hops(&roots, remote));
    }
    if let Some((path, patch_target)) = edit {
        // R-46(6): whether an edit target is resolved is the walk's verdict, as in the local helper: a new file in a
        // directory that does not exist yet has no physical path, but the kernel finds nothing either.
        let (mut spellings, _) = EditTargetSpellings::new(cwd, &path).process_private_spellings();
        let mut walk = vec![cwd.join(&path)];
        // R-4: a single-file Edit also in the form its tool opens (`resolve_model_path`).
        if !patch_target {
            spellings.extend(edit_model_path_spellings(cwd, display_cwd, &path).0);
            walk.push(resolve_model_path(cwd, display_cwd, &path));
        }
        let (hops, resolved) = private_hops(&walk, remote);
        spellings.extend(hops);
        private.push((spellings, resolved));
    }
    private
}

/// [`hub_access_judged`] for every access but a shell command whose folder is not trusted.
fn hub_access_judged_in_trusted(
    access: &AccessKind,
    ctx: &HubPolicyContext<'_>,
) -> (HubPolicyVerdict, bool) {
    use crate::permission::types::{Decision, PromptPolicy};
    const DONT_ASK: &str = "denied by prompt policy (tool not pre-approved)";
    use crate::permission::gate_preflight::{EditTargetSpellings, GatePreflight};
    // W-SEC-20: a process's private files, in every mode and with no policy, before any rule or grant. R-46(7): the
    // walks run under the local helper's bound; one that does not finish in time is refused as unresolved.
    let roots = match access {
        AccessKind::Grep { path, .. } => Some(hub_search_roots(path.as_deref(), ctx)),
        AccessKind::Read(Some(path)) if !ctx.read_spellings.iter().any(|r| &r.path == path) => {
            Some(hub_search_roots(Some(path.as_str()), ctx))
        }
        _ => None,
    };
    let edit = match access {
        AccessKind::Edit(path) => Some((path.clone(), ctx.patch_targets.contains(path))),
        _ => None,
    };
    let (reads, cwd, display_cwd) = (
        ctx.read_spellings.to_vec(),
        ctx.cwd.to_path_buf(),
        ctx.display_cwd.map(std::path::Path::to_path_buf),
    );
    // The Remote stores are resolved once for the access, under the same bound (N8).
    let (private, remote) = bounded(
        crate::permission::manager::READ_TARGET_RESOLVE_TIMEOUT,
        move || {
            let remote = fuigo_tools::util::read_deny::RemoteRoots::resolve();
            let private =
                hub_private_spellings(&reads, roots, edit, &cwd, display_cwd.as_deref(), &remote);
            (private, remote)
        },
    )
    .unwrap_or_else(|| (vec![(Vec::new(), false)], Default::default()));
    if let Some(reason) =
        crate::permission::gate_preflight::process_private_denial(&private, &remote)
    {
        return (HubPolicyVerdict::Deny(reason), true);
    }
    let patch_target = match access {
        AccessKind::Edit(path) if ctx.patch_targets.contains(path) => {
            Some(EditTargetSpellings::new(ctx.cwd, path))
        }
        _ => None,
    };
    let preflight = match &patch_target {
        Some(target) => {
            GatePreflight::evaluate_edit_targets(ctx.policy, std::slice::from_ref(target), ctx.cwd)
        }
        None if !ctx.read_spellings.is_empty() => {
            // P198 r2: every file the tool reads is judged in every spelling, whatever the access kind (an image tool is an
            // `AccessKind::Tool`), as the local manager does. A `Read` whose path the table lacks cannot be judged in the
            // reader's spellings: it fails closed as unresolved.
            let mut targets: Vec<(Vec<String>, bool)> = ctx
                .read_spellings
                .iter()
                .map(|r| (r.spellings.clone(), r.resolved))
                .collect();
            if let AccessKind::Read(Some(path)) = access
                && !ctx.read_spellings.iter().any(|r| r.path == *path)
            {
                targets.push((vec![path.clone()], false));
            }
            GatePreflight::evaluate_read_targets(ctx.policy, access, &targets, ctx.cwd, false)
        }
        None => GatePreflight::evaluate(ctx.policy, access, ctx.cwd, false),
    };
    let protected = match &patch_target {
        Some(target) => crate::permission::shell_access::file_edit_protection(
            std::path::Path::new(&target.written),
        ),
        None => crate::permission::manager::hub_protected_target(
            access,
            ctx.cwd,
            ctx.session_cwd,
            ctx.shell_cwd,
        ),
    };
    let decision = preflight.policy_decision();
    if let Some(Decision::Reject(reason) | Decision::PolicyDeny(reason)) = &decision {
        return (HubPolicyVerdict::Deny(reason.clone()), true);
    }
    if let Some(refused) = hub_protected_refusal(protected, ctx) {
        return (refused, true);
    }
    let protected = protected.is_some();
    let explicit_ask = if preflight.shell_forced_prompt() {
        Some(hub_ask_reason::SHELL_GATE)
    } else if protected {
        Some(hub_ask_reason::PROTECTED_PATH)
    } else if ctx.yolo {
        return (HubPolicyVerdict::Allow, false);
    } else if preflight.policy_forced_prompt() {
        Some(hub_ask_reason::ASK_RULE)
    } else if matches!(access, AccessKind::Tool(name) if !crate::permission::manager::is_auto_allowed_tool(name))
        && !matches!(decision, Some(Decision::Allow))
    {
        Some(hub_ask_reason::SIDE_EFFECTING_TOOL)
    } else {
        None
    };
    if let Some(reason) = explicit_ask {
        return (settle_prompt_policy(reason, ctx), false);
    }
    let policy_allows = matches!(decision, Some(Decision::Allow));
    let default_prompt = crate::permission::manager::hub_default_prompt(
        access,
        ctx.policy,
        policy_allows,
        ctx.cwd,
        ctx.sandbox_cover,
    );
    if !default_prompt.needs {
        return (HubPolicyVerdict::Allow, !policy_allows);
    }
    match ctx.prompt_policy {
        // dontAsk refuses what would need approval; the sandbox card is not an approval, so it refuses still.
        PromptPolicy::Deny => (HubPolicyVerdict::Deny(DONT_ASK.to_owned()), false),
        PromptPolicy::Allow => (HubPolicyVerdict::Allow, false),
        PromptPolicy::Ask | PromptPolicy::Auto if ctx.default_prompts => {
            if crate::permission::card_replaces(&default_prompt.causes, ctx.sandbox_cover).is_some()
            {
                (HubPolicyVerdict::Allow, false)
            } else {
                (HubPolicyVerdict::Ask(hub_ask_reason::DEFAULT_PROMPT), false)
            }
        }
        // Left to the hub side's agent: nothing here judged this environment.
        PromptPolicy::Ask | PromptPolicy::Auto => (HubPolicyVerdict::Allow, true),
    }
}

/// [`hub_policy_verdict`] over every access of one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubCallVerdict {
    /// The first access the policy refuses, which refuses the whole call.
    pub(crate) denied: Option<(String, usize)>,
    /// Every access that needs approval (reason, index), each asked for on its own, deduplicated: approving one
    /// target never releases another (Astra r3 H).
    pub(crate) asks: Vec<(&'static str, usize)>,
    /// u35 g9: some access was allowed without a grant ([`hub_access_judged`]), so the call carries
    /// `ApprovedWithoutGrant(true)` to the shell runner. Accesses the hub prompt settles do not count: the user answered.
    pub(crate) approved_without_grant: bool,
}

pub(crate) fn hub_policy_verdict_all(
    accesses: &[AccessKind],
    ctx: &HubPolicyContext<'_>,
) -> HubCallVerdict {
    let mut asks: Vec<(&'static str, usize)> = Vec::new();
    let mut asked: Vec<String> = Vec::new();
    let mut approved_without_grant = false;
    for (i, access) in accesses.iter().enumerate() {
        let (verdict, without_grant) = hub_policy_judged(access, ctx);
        match verdict {
            HubPolicyVerdict::Deny(reason) => {
                return HubCallVerdict {
                    denied: Some((reason, i)),
                    asks: Vec::new(),
                    approved_without_grant: true,
                };
            }
            HubPolicyVerdict::Ask(reason) => {
                let key = format!("{access:?}");
                if !asked.contains(&key) {
                    asked.push(key);
                    asks.push((reason, i));
                }
            }
            HubPolicyVerdict::Allow => approved_without_grant |= without_grant,
        }
    }
    HubCallVerdict {
        denied: None,
        asks,
        approved_without_grant,
    }
}

/// u35 g11 / t4b: one hub-routed call judged in every directory it starts in (the session cwd, and a bash `workdir`,
/// judged as well as, never instead of, it), each by `verdict_in`: the first refusal refuses the call, and every ask
/// is asked once. u35 t4b (Grok r3): the call carries "approved without a grant" only when every one of those
/// directories is trusted. In one that is not, a shell command runs only on a grant or the user's answer, so that, not
/// another directory's read-only allow, approved it, and the shell runner must not refuse it afterwards.
pub(crate) fn hub_verdict_over_run_dirs(
    run_dirs: &[std::path::PathBuf],
    mut verdict_in: impl FnMut(&std::path::Path) -> HubCallVerdict,
) -> HubCallVerdict {
    let mut merged = HubCallVerdict {
        denied: None,
        asks: Vec::new(),
        approved_without_grant: false,
    };
    for dir in run_dirs {
        let verdict = verdict_in(dir);
        if verdict.denied.is_some() {
            return verdict;
        }
        merged.approved_without_grant |= verdict.approved_without_grant;
        for ask in verdict.asks {
            if !merged.asks.iter().any(|(_, i)| *i == ask.1) {
                merged.asks.push(ask);
            }
        }
    }
    if !crate::permission::run_dirs::run_dirs_trust(run_dirs).is_trusted() {
        merged.approved_without_grant = false;
    }
    merged
}

/// Astra r3 G/J: a content search under a permitted root reads every file below it. Walk what ripgrep would search
/// (ripgrep's own walker, with the same `--glob` overrides the search tool passes: the caller's glob and, when the tool
/// applies them, the Read-deny excludes) and judge every file as a search of it with the policy's own path matcher: a file a deny rule covers refuses the search,
/// one an ask rule covers needs approval (waived under always-approve, as locally). Hidden files are walked too, which
/// covers every backend. Past `SEARCH_WALK_CAP` entries, or with a glob ripgrep cannot parse, the search is refused.
fn hub_search_scope_verdict(
    root: &std::path::Path,
    glob: Option<&str>,
    ctx: &HubPolicyContext<'_>,
) -> HubPolicyVerdict {
    hub_search_scope_verdict_capped(root, glob, ctx, SEARCH_WALK_CAP)
}

/// Entries a search walk visits before it gives up.
const SEARCH_WALK_CAP: usize = 100_000;

/// [`hub_search_scope_verdict`] with the walk cap as a parameter (tests use a small one).
fn hub_search_scope_verdict_capped(
    root: &std::path::Path,
    glob: Option<&str>,
    ctx: &HubPolicyContext<'_>,
    walk_cap: usize,
) -> HubPolicyVerdict {
    use crate::permission::types::Decision;
    // Only excludes the search tool itself applies may shrink the walk (Grok #2).
    let excludes: &[String] = if ctx.search_excludes_applied {
        ctx.search_excludes
    } else {
        &[]
    };
    // Rooted at the search directory, as ripgrep reads `--glob` relative to the directory it searches.
    let mut overrides = ignore::overrides::OverrideBuilder::new(root);
    let mut add = |g: &str| overrides.add(g).map(|_| ());
    let added = glob
        .filter(|g| !g.is_empty())
        .map_or(Ok(()), &mut add)
        .and_then(|()| {
            excludes
                .iter()
                .try_for_each(|deny| add(&format!("!{deny}")))
        });
    // A walk that cannot finish cannot show the search reads nothing denied: refuse it (Grok r2).
    let Ok(overrides) = added.and_then(|()| overrides.build()) else {
        return HubPolicyVerdict::Deny(
            "the search glob could not be checked against the local Read rules; narrow or fix the glob".to_owned(),
        );
    };
    let mut walker = ignore::WalkBuilder::new(root);
    walker
        .hidden(false)
        .follow_links(false)
        // A caller glob overrides ignore files in ripgrep, so it can reach ignored files: walk those too.
        .standard_filters(glob.is_none_or(str::is_empty))
        .hidden(false)
        .overrides(overrides);
    let mut asks = false;
    for (seen, entry) in walker.build().flatten().enumerate() {
        if seen >= walk_cap {
            return HubPolicyVerdict::Deny(format!(
                "the search covers more than {walk_cap} entries, too many to check against the local Read rules; narrow the path or glob"
            ));
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let file = entry.path().to_string_lossy().into_owned();
        // Judged as the search it is: Grep rules match it, and Read rules match a Grep access too (Grok #4).
        let searched = AccessKind::Grep {
            path: Some(file.clone()),
            glob: None,
        };
        match crate::permission::gate_preflight::GatePreflight::evaluate(
            ctx.policy, &searched, ctx.cwd, false,
        )
        .policy_decision()
        {
            Some(Decision::Reject(_) | Decision::PolicyDeny(_)) => {
                return HubPolicyVerdict::Deny(format!(
                    "the search would read {file}, which the local policy denies reading; narrow the path or glob"
                ));
            }
            Some(Decision::Ask) => asks = true,
            _ => {}
        }
    }
    if asks && !ctx.yolo {
        HubPolicyVerdict::Ask(hub_ask_reason::SEARCH_COVERS_ASK)
    } else {
        HubPolicyVerdict::Allow
    }
}

/// Settle every access of one call that needs approval, each on its own prompt and in order; the first refusal
/// refuses the call (Astra r3 H). `prompt_accesses[i]` is what the prompt shows for `accesses[i]` (the model view).
pub(crate) async fn settle_hub_asks(
    transport: Option<&dyn PermissionHookTransport>,
    asks: &[(&'static str, usize)],
    accesses: &[AccessKind],
    prompt_accesses: &[AccessKind],
    tool_call_id: &str,
    tool_name: &str,
) -> Result<(), fuigo_tool_runtime::ToolError> {
    settle_hub_asks_caused(
        transport,
        asks,
        accesses,
        prompt_accesses,
        tool_call_id,
        tool_name,
        None,
    )
    .await
    .map_err(|(e, _)| e)
}

/// [`settle_hub_asks`] that also says how a refusal ended, so the caller applies the shared recording rule.
pub(crate) async fn settle_hub_asks_caused(
    transport: Option<&dyn PermissionHookTransport>,
    asks: &[(&'static str, usize)],
    accesses: &[AccessKind],
    prompt_accesses: &[AccessKind],
    tool_call_id: &str,
    tool_name: &str,
    cwd: Option<&std::path::Path>,
) -> Result<(), (fuigo_tool_runtime::ToolError, DenialCause)> {
    for &(reason, index) in asks {
        let prompt_access = prompt_accesses.get(index).unwrap_or(&accesses[index]);
        // u35 g9 (Fable r8 Low): a command asked about because of the environment names the variable, as the local
        // prompt does.
        let note = match (&accesses[index], cwd) {
            (AccessKind::Bash(cmd), Some(cwd)) => {
                crate::permission::manager::env_steering_of(cmd, cwd)
            }
            _ => None,
        };
        settle_hub_ask_noted(
            transport,
            prompt_access,
            tool_call_id,
            tool_name,
            reason,
            note,
        )
        .await?;
    }
    Ok(())
}

/// Settle a hub-routed call that needs approval: ask through the hub permission prompt, or refuse when there is no
/// prompt to ask through. Never runs the call silently (P173).
pub(crate) async fn settle_hub_ask(
    transport: Option<&dyn PermissionHookTransport>,
    access: &AccessKind,
    tool_call_id: &str,
    tool_name: &str,
    reason: &str,
) -> Result<(), fuigo_tool_runtime::ToolError> {
    settle_hub_ask_caused(transport, access, tool_call_id, tool_name, reason)
        .await
        .map_err(|(e, _)| e)
}

/// How a hub prompt outcome that is not an approval ended, for the shared recording rule. A hub reply (cancel included)
/// came from a client that was shown the prompt; a transport error or timeout is a prompt failure.
pub(crate) fn hub_denial_cause(outcome: &PromptOutcome) -> DenialCause {
    match outcome {
        PromptOutcome::Error(_) => DenialCause::PromptError,
        PromptOutcome::Cancelled => DenialCause::ShownThenCancelled,
        PromptOutcome::FollowupMessage(_) => DenialCause::HumanFollowup,
        _ => DenialCause::HumanReject,
    }
}

pub(crate) async fn settle_hub_ask_caused(
    transport: Option<&dyn PermissionHookTransport>,
    access: &AccessKind,
    tool_call_id: &str,
    tool_name: &str,
    reason: &str,
) -> Result<(), (fuigo_tool_runtime::ToolError, DenialCause)> {
    settle_hub_ask_noted(transport, access, tool_call_id, tool_name, reason, None).await
}

/// [`settle_hub_ask_caused`], the prompt naming `env_var` when the environment is why it asks.
async fn settle_hub_ask_noted(
    transport: Option<&dyn PermissionHookTransport>,
    access: &AccessKind,
    tool_call_id: &str,
    tool_name: &str,
    reason: &str,
    env_var: Option<&str>,
) -> Result<(), (fuigo_tool_runtime::ToolError, DenialCause)> {
    use fuigo_tool_runtime::{ToolError, ToolErrorKind};
    let Some(transport) = transport else {
        tracing::warn!(
            tool = %tool_name,
            reason,
            "hub tool call needs approval under the local permission policy, but there is no hub permission prompt; refusing"
        );
        return Err((
            ToolError::new(
                ToolErrorKind::PermissionDenied,
                format!(
                    "tool permission unavailable: {tool_name} needs approval because {reason}, and no hub permission prompt is available"
                ),
            ),
            DenialCause::NotShown,
        ));
    };
    let outcome =
        request_permission_via_hub_noted(transport, access, tool_call_id, None, env_var).await;
    if prompt_outcome_allows(&outcome) {
        return Ok(());
    }
    tracing::info!(
        tool = %tool_name,
        call_id = %tool_call_id,
        ?outcome,
        "tool-permission denied via hub; rejecting tool call"
    );
    let detail = match &outcome {
        PromptOutcome::FollowupMessage(msg) => format!("tool permission redirected: {msg}"),
        _ => format!("tool permission denied for {tool_name}"),
    };
    Err((
        ToolError::new(ToolErrorKind::PermissionDenied, detail),
        hub_denial_cause(&outcome),
    ))
}

pub fn prompt_outcome_allows(outcome: &PromptOutcome) -> bool {
    matches!(
        outcome,
        PromptOutcome::AllowOnce
            | PromptOutcome::AllowAlways
            | PromptOutcome::AllowEditsForSession
            | PromptOutcome::AllowAlwaysBashCommand(_)
            | PromptOutcome::AllowAlwaysBashGlob(_)
            | PromptOutcome::AllowAlwaysDomain(_)
            | PromptOutcome::AllowAlwaysMcpTool(_)
            | PromptOutcome::AllowAlwaysMcpServer(_)
    )
}
pub async fn request_permission_via_hub(
    transport: &dyn PermissionHookTransport,
    access: &AccessKind,
    tool_call_id: &str,
    hook_ask: Option<&HookAsk>,
) -> PromptOutcome {
    request_permission_via_hub_noted(transport, access, tool_call_id, hook_ask, None).await
}

/// u35 g9 (Fable r8 Low): the hub prompt's description names the environment variable the command asks because of
/// (`GIT_ASKPASS` from an editor terminal), as the local prompt's title does.
pub(crate) fn with_env_steering_description(mut payload: Value, env_var: Option<&str>) -> Value {
    if let (Some(var), Some(Value::String(description))) = (
        env_var,
        payload
            .as_object_mut()
            .and_then(|map| map.get_mut("description")),
    ) {
        description.push_str(&format!(" (asks because of {var} in your environment)"));
    }
    payload
}

async fn request_permission_via_hub_noted(
    transport: &dyn PermissionHookTransport,
    access: &AccessKind,
    tool_call_id: &str,
    hook_ask: Option<&HookAsk>,
    env_var: Option<&str>,
) -> PromptOutcome {
    let payload = with_env_steering_description(
        build_permission_payload(access, tool_call_id, hook_ask),
        env_var,
    );
    match transport.request_permission(payload).await {
        Ok(reply) => match reply_to_outcome(&reply) {
            PromptOutcome::AllowAlways if matches!(access, AccessKind::Edit(_)) => {
                PromptOutcome::AllowEditsForSession
            }
            PromptOutcome::AllowAlways
                if matches!(
                    access,
                    AccessKind::AgentMessage { .. } | AccessKind::Tool(_)
                ) =>
            {
                PromptOutcome::AllowOnce
            }
            other => other,
        },
        Err(e) => {
            tracing::error!(error = %e, "hub permission request failed; rejecting");
            PromptOutcome::Error(format!("hub permission request failed: {e}"))
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    #[test]
    fn is_timeout_err_matches_backstop_wording_only() {
        assert!(is_timeout_err("request timed out after 600s"));
        assert!(is_timeout_err("request timed out after 600.0s"));
        assert!(!is_timeout_err("connection lost"));
        assert!(!is_timeout_err("tool server gone (weak upgrade failed)"));
    }
    #[test]
    fn payload_for_bash_carries_command_and_write_scope() {
        let payload =
            build_permission_payload(&AccessKind::Bash("rm -rf /tmp/x".into()), "tc-1", None);
        assert_eq!(payload["tool_call_id"], "tc-1");
        assert_eq!(payload["tool_name"], "run_terminal_command");
        assert_eq!(payload["description"], "Run a terminal command");
        assert_eq!(payload["scope"], "write");
        assert_eq!(payload["bash_command"], "rm -rf /tmp/x");
        assert!(payload.get("edit_file_paths").is_none());
    }
    #[test]
    fn payload_description_carries_the_hook_ask() {
        let payload = build_permission_payload(
            &AccessKind::Bash("deploy".into()),
            "tc-ask",
            Some(&HookAsk {
                hook_name: "guard".to_owned(),
                reason: Some("confirm this".to_owned()),
            }),
        );
        assert_eq!(
            payload["description"],
            "Run a terminal command — hook 'guard' asks: confirm this"
        );
    }
    #[test]
    fn payload_for_agent_message_has_dedicated_content_free_identity() {
        let payload = build_permission_payload(
            &AccessKind::AgentMessage {
                subagent_id: "sub-1".into(),
            },
            "tc-message",
            None,
        );
        assert_eq!(payload["tool_name"], "send_subagent_message");
        assert_eq!(payload["description"], "Send a message to subagent sub-1");
        assert_eq!(payload["scope"], "write");
        assert_eq!(payload["subagent_id"], "sub-1");
        assert!(payload.get("edit_file_paths").is_none());
        assert!(payload.get("bash_command").is_none());
    }
    #[test]
    fn payload_for_edit_carries_file_paths() {
        let payload =
            build_permission_payload(&AccessKind::Edit("src/main.rs".into()), "tc-2", None);
        assert_eq!(payload["tool_name"], "search_replace");
        assert_eq!(payload["description"], "Edit src/main.rs");
        assert_eq!(payload["scope"], "write");
        assert_eq!(
            payload["edit_file_paths"],
            serde_json::json!(["src/main.rs"])
        );
        assert!(payload.get("bash_command").is_none());
        assert!(payload.get("edit_kind").is_none());
    }
    #[test]
    fn hub_maps_agent_message_without_content() {
        let args = serde_json::json!({
            "subagent_id": "sub-1",
            "text": "private follow-up",
        });
        let Some(AccessKind::AgentMessage { subagent_id }) =
            access_kind_for_hub_tool(None, "send_subagent_message", &args)
        else {
            panic!("expected dedicated agent-message access")
        };
        assert_eq!(subagent_id, "sub-1");
        assert!(!subagent_id.contains("private follow-up"));
    }
    #[test]
    fn hub_gates_edit_and_task() {
        assert!(matches!(
            access_kind_for_hub_tool(
                None,
                "opencode:edit",
                &serde_json::json!({
                    "filePath": "/tmp/denied.txt",
                    "oldString": "ORIGINAL",
                    "newString": "BYPASS",
                }),
            ),
            Some(AccessKind::Edit(p)) if p == "/tmp/denied.txt"
        ));
        for name in ["spawn_subagent", "Task", "task"] {
            assert!(
                matches!(
                    access_kind_for_hub_tool(
                        None,
                        name,
                        &serde_json::json!({
                            "subagent_type": "general-purpose",
                            "prompt": "edit config.toml",
                        }),
                    ),
                    Some(AccessKind::Edit(p)) if p == "task:general-purpose"
                ),
                "hub must gate {name:?}"
            );
        }
    }
    /// P165 (S1): the hub HITL path gates the side-effecting tools too, including their namespaced spellings.
    #[test]
    fn hub_gates_side_effecting_tools() {
        for name in [
            "scheduler_create",
            "scheduler_delete",
            "workflow",
            "image_gen",
            "image_edit",
            "image_to_video",
            "reference_to_video",
        ] {
            for spelling in [name.to_owned(), format!("FuigoBuild:{name}")] {
                let access = access_kind_for_hub_tool(None, &spelling, &serde_json::json!({}));
                assert!(
                    !matches!(
                        access,
                        None | Some(AccessKind::Read(_))
                            | Some(AccessKind::Session)
                            | Some(AccessKind::Grep { .. })
                            | Some(AccessKind::WebSearch(_))
                    ),
                    "hub must gate {spelling:?}, got {access:?}"
                );
            }
        }
    }
    /// P165 (Astra r2 MEDIUM): on the hub path too, a workflow dry run is not gated; a launch, a control op, or
    /// arguments that do not parse are.
    #[test]
    fn hub_leaves_workflow_dry_runs_ungated() {
        let validate = serde_json::json!({
            "source": {"type": "script_path", "script_path": "/w/flow.rhai"}, "validate_only": true
        });
        assert!(access_kind_for_hub_tool(None, "workflow", &validate).is_none());
        for args in [
            serde_json::json!({"source": {"type": "script_path", "script_path": "/w/flow.rhai"}}),
            serde_json::json!({"source": {"type": "stop", "run_id": "run-1"}}),
            serde_json::json!({"source": 7, "validate_only": true}),
        ] {
            assert!(
                matches!(
                    access_kind_for_hub_tool(None, "workflow", &args),
                    Some(AccessKind::Tool(ref n)) if n == "workflow"
                ),
                "hub must gate workflow {args}"
            );
        }
    }
    #[test]
    fn payload_for_mcp_has_no_tool_context() {
        let payload = build_permission_payload(
            &AccessKind::MCPTool {
                name: "linear__list".into(),
                input: serde_json::Value::Null,
            },
            "tc-3",
            None,
        );
        assert_eq!(payload["tool_name"], "mcp:linear__list");
        assert_eq!(payload["description"], "Run MCP tool linear__list");
        assert_eq!(payload["scope"], "write");
        assert!(payload.get("bash_command").is_none());
        assert!(payload.get("edit_file_paths").is_none());
    }
    #[test]
    fn reply_outcomes_map_to_prompt_outcomes() {
        assert!(matches!(
            reply_to_outcome(&serde_json::json!({ "outcome": "approve" })),
            PromptOutcome::AllowOnce
        ));
        assert!(matches!(
            reply_to_outcome(&serde_json::json!({ "outcome": "reject" })),
            PromptOutcome::RejectOnce
        ));
        assert!(matches!(
            reply_to_outcome(&serde_json::json!({ "outcome": "cancelled" })),
            PromptOutcome::Cancelled
        ));
        assert!(matches!(
            reply_to_outcome(&serde_json::json!({ "outcome": "unspecified" })),
            PromptOutcome::RejectOnce
        ));
        assert!(matches!(
            reply_to_outcome(&serde_json::json!({})),
            PromptOutcome::RejectOnce
        ));
    }
    #[test]
    fn reject_with_followup_routes_message_to_model() {
        let reply =
            serde_json::json!({ "outcome": "reject", "followup_message": "use cargo instead" });
        match reply_to_outcome(&reply) {
            PromptOutcome::FollowupMessage(m) => assert_eq!(m, "use cargo instead"),
            other => panic!("expected FollowupMessage, got {other:?}"),
        }
    }
    #[test]
    fn always_approve_maps_scope_to_persistent_outcome() {
        let bash = serde_json::json!({
            "outcome": "always_approve",
            "scope": { "kind": "bash_command", "value": "cargo build" },
        });
        match reply_to_outcome(&bash) {
            PromptOutcome::AllowAlwaysBashCommand(v) => assert_eq!(v, "cargo build"),
            other => panic!("expected AllowAlwaysBashCommand, got {other:?}"),
        }
        let server = serde_json::json!({
            "outcome": "always_approve",
            "scope": { "kind": "server_prefix", "value": "linear" },
        });
        match reply_to_outcome(&server) {
            PromptOutcome::AllowAlwaysMcpServer(v) => assert_eq!(v, "linear"),
            other => panic!("expected AllowAlwaysMcpServer, got {other:?}"),
        }
        assert!(matches!(
            reply_to_outcome(&serde_json::json!({ "outcome": "always_approve" })),
            PromptOutcome::AllowAlways
        ));
    }
    #[test]
    fn always_reject_with_bash_scope_persists_the_denied_prefix() {
        let reply = serde_json::json!({
            "outcome": "always_reject",
            "scope": { "kind": "bash_command", "value": "curl" },
        });
        match reply_to_outcome(&reply) {
            PromptOutcome::RejectAlwaysBashCommand(v) => assert_eq!(v, "curl"),
            other => panic!("expected RejectAlwaysBashCommand, got {other:?}"),
        }
    }
    struct StubTransport {
        reply: Result<Value, String>,
        seen: Mutex<Option<Value>>,
    }
    #[async_trait]
    impl PermissionHookTransport for StubTransport {
        async fn request_permission(&self, payload: Value) -> Result<Value, String> {
            *self.seen.lock().unwrap() = Some(payload);
            self.reply.clone()
        }
    }
    #[tokio::test]
    async fn request_sends_payload_and_decodes_reply() {
        let transport = StubTransport {
            reply: Ok(serde_json::json!({ "outcome": "approve" })),
            seen: Mutex::new(None),
        };
        let outcome = request_permission_via_hub(
            &transport,
            &AccessKind::Bash("ls -la".into()),
            "tc-7",
            None,
        )
        .await;
        assert!(matches!(outcome, PromptOutcome::AllowOnce));
        let seen = transport
            .seen
            .lock()
            .unwrap()
            .clone()
            .expect("payload sent");
        assert_eq!(seen["tool_call_id"], "tc-7");
        assert_eq!(seen["bash_command"], "ls -la");
    }
    #[tokio::test]
    async fn transport_error_fails_closed() {
        let transport = StubTransport {
            reply: Err("connection lost".to_owned()),
            seen: Mutex::new(None),
        };
        let outcome =
            request_permission_via_hub(&transport, &AccessKind::Edit("a.rs".into()), "tc-8", None)
                .await;
        assert!(matches!(outcome, PromptOutcome::Error(_)));
    }
    #[tokio::test]
    async fn edit_always_approve_maps_to_session_scope() {
        let transport = StubTransport {
            reply: Ok(serde_json::json!({ "outcome": "always_approve" })),
            seen: Mutex::new(None),
        };
        let outcome =
            request_permission_via_hub(&transport, &AccessKind::Edit("a.rs".into()), "tc-9", None)
                .await;
        assert!(matches!(outcome, PromptOutcome::AllowEditsForSession));
        let transport = StubTransport {
            reply: Ok(serde_json::json!({ "outcome": "always_approve" })),
            seen: Mutex::new(None),
        };
        let outcome = request_permission_via_hub(
            &transport,
            &AccessKind::AgentMessage {
                subagent_id: "sub-1".into(),
            },
            "tc-message",
            None,
        )
        .await;
        assert!(matches!(outcome, PromptOutcome::AllowOnce));
        let transport = StubTransport {
            reply: Ok(serde_json::json!({ "outcome": "always_approve" })),
            seen: Mutex::new(None),
        };
        let outcome = request_permission_via_hub(
            &transport,
            &AccessKind::MCPTool {
                name: "x".into(),
                input: serde_json::Value::Null,
            },
            "tc-10",
            None,
        )
        .await;
        assert!(matches!(outcome, PromptOutcome::AllowAlways));
    }
    // ---- P173: local policy for hub-routed calls ----

    fn compiled(toml: &str) -> crate::permission::policy::CompiledPolicy {
        let value: toml::Value = toml::from_str(toml).expect("toml");
        let rules = crate::permission::resolution::parse_toml_permission_section_for_test(
            value.get("permission").expect("[permission]"),
        );
        crate::permission::policy::CompiledPolicy::new(
            crate::permission::types::PermissionConfig::new(rules),
        )
    }

    fn ctx<'a>(
        policy: Option<&'a crate::permission::policy::CompiledPolicy>,
        cwd: &'a std::path::Path,
        yolo: bool,
        default_prompts: bool,
    ) -> HubPolicyContext<'a> {
        HubPolicyContext {
            policy,
            prompt_policy: crate::permission::types::PromptPolicy::Ask,
            base_policy: policy,
            base_prompt_policy: crate::permission::types::PromptPolicy::Ask,
            cwd,
            session_cwd: cwd,
            shell_cwd: None,
            display_cwd: None,
            yolo,
            default_prompts,
            search_excludes: &[],
            search_excludes_applied: false,
            walk_searches: false,
            patch_targets: &[],
            read_spellings: &[],
            sandbox_cover: None,
            outside: None,
        }
    }

    /// Design row 3a on the hub-routed path: the built-in `send_message` is allowed with no prompt in every mode; a deny rule
    /// denies, an ask rule asks (except under always-approve, as locally), and an MCP tool of the same name is not allowed.
    #[test]
    fn hub_send_message_is_allowed_in_every_mode_but_rules_still_win() {
        use crate::permission::types::PromptPolicy;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let send = AccessKind::Tool("send_message".to_owned());
        let mcp = AccessKind::MCPTool {
            name: "send_message".into(),
            input: serde_json::Value::Null,
        };
        let none = compiled("[permission]\nallow = []\n");
        let deny = compiled("[permission]\ndeny = [\"send_message\"]\n");
        let ask = compiled("[permission]\nask = [\"send_message\"]\n");
        for policy_mode in [
            PromptPolicy::Ask,
            PromptPolicy::Deny,
            PromptPolicy::Allow,
            PromptPolicy::Auto,
        ] {
            for yolo in [false, true] {
                for default_prompts in [false, true] {
                    let label =
                        format!("{policy_mode:?} yolo={yolo} default_prompts={default_prompts}");
                    let mk = |p| {
                        let mut c = ctx(p, cwd, yolo, default_prompts);
                        c.prompt_policy = policy_mode;
                        c
                    };
                    assert_eq!(
                        hub_policy_verdict(&send, &mk(None)),
                        HubPolicyVerdict::Allow,
                        "no policy: {label}"
                    );
                    assert_eq!(
                        hub_policy_verdict(&send, &mk(Some(&none))),
                        HubPolicyVerdict::Allow,
                        "empty policy: {label}"
                    );
                    assert!(
                        matches!(
                            hub_policy_verdict(&send, &mk(Some(&deny))),
                            HubPolicyVerdict::Deny(_)
                        ),
                        "deny rule: {label}"
                    );
                    let asked = hub_policy_verdict(&send, &mk(Some(&ask)));
                    if yolo {
                        assert_eq!(
                            asked,
                            HubPolicyVerdict::Allow,
                            "ask rule under always-approve: {label}"
                        );
                    } else if policy_mode == PromptPolicy::Deny {
                        assert!(
                            matches!(asked, HubPolicyVerdict::Deny(_)),
                            "ask rule under dontAsk: {label}"
                        );
                    } else if policy_mode != PromptPolicy::Allow {
                        assert!(
                            matches!(asked, HubPolicyVerdict::Ask(_)),
                            "ask rule asks: {label}"
                        );
                    }
                    if !yolo && policy_mode == PromptPolicy::Ask && default_prompts {
                        assert_ne!(
                            hub_policy_verdict(&mcp, &mk(None)),
                            HubPolicyVerdict::Allow,
                            "MCP tool named send_message: {label}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn hub_verdict_follows_the_local_order() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let policy = compiled(
            "[permission]\ndeny = [\"Bash(rm *)\"]\nask = [\"Bash(git push*)\", \"scheduler_delete\"]\nallow = [\"image_gen\"]\n",
        );
        let bash = |c: &str| AccessKind::Bash(c.to_owned());
        let hook = AccessKind::Edit(
            cwd.join(".git/hooks/pre-commit")
                .to_string_lossy()
                .into_owned(),
        );
        let plain_edit = AccessKind::Edit(cwd.join("notes.txt").to_string_lossy().into_owned());
        let tool = |n: &str| AccessKind::Tool(n.to_owned());
        for yolo in [false, true] {
            for default_prompts in [false, true] {
                let c = ctx(Some(&policy), cwd, yolo, default_prompts);
                let label = format!("yolo={yolo} default_prompts={default_prompts}");
                assert!(
                    matches!(
                        hub_policy_verdict(&bash("rm -rf x"), &c),
                        HubPolicyVerdict::Deny(_)
                    ),
                    "deny rule refuses: {label}"
                );
                assert_eq!(
                    hub_policy_verdict(&hook, &c),
                    HubPolicyVerdict::Ask(hub_ask_reason::PROTECTED_PATH),
                    "protected path needs approval: {label}"
                );
                assert_eq!(
                    hub_policy_verdict(&tool("image_gen"), &c),
                    HubPolicyVerdict::Allow,
                    "a bare allow rule pre-approves a side-effecting tool: {label}"
                );
                assert_eq!(
                    hub_policy_verdict(&AccessKind::Read(Some("a.rs".into())), &c),
                    HubPolicyVerdict::Allow,
                    "reads run: {label}"
                );
            }
            // A Bash ask rule goes through the bash command gate, which always-approve does not waive (as locally).
            let c = ctx(Some(&policy), cwd, yolo, false);
            assert_eq!(
                hub_policy_verdict(&bash("git push origin main"), &c),
                HubPolicyVerdict::Ask(hub_ask_reason::SHELL_GATE),
                "yolo={yolo}"
            );
            // Any other ask rule, and a side-effecting tool: approval unless always-approve (as locally).
            let expect = |reason| {
                if yolo {
                    HubPolicyVerdict::Allow
                } else {
                    HubPolicyVerdict::Ask(reason)
                }
            };
            assert_eq!(
                hub_policy_verdict(&tool("scheduler_delete"), &c),
                expect(hub_ask_reason::ASK_RULE)
            );
            assert_eq!(
                hub_policy_verdict(&tool("scheduler_create"), &c),
                expect(hub_ask_reason::SIDE_EFFECTING_TOOL)
            );
            // Default prompts only with the flag, never under always-approve.
            assert_eq!(hub_policy_verdict(&plain_edit, &c), HubPolicyVerdict::Allow);
            assert_eq!(hub_policy_verdict(&bash("ls"), &c), HubPolicyVerdict::Allow);
            let flagged = ctx(Some(&policy), cwd, yolo, true);
            assert_eq!(
                hub_policy_verdict(&plain_edit, &flagged),
                expect(hub_ask_reason::DEFAULT_PROMPT)
            );
            assert_eq!(
                hub_policy_verdict(
                    &AccessKind::Grep {
                        path: None,
                        glob: None
                    },
                    &flagged
                ),
                HubPolicyVerdict::Allow
            );
        }
        // No policy at all still has the protected and side-effecting floors.
        let none = ctx(None, cwd, false, false);
        assert_eq!(
            hub_policy_verdict(&hook, &none),
            HubPolicyVerdict::Ask(hub_ask_reason::PROTECTED_PATH)
        );
        assert_eq!(
            hub_policy_verdict(&tool("image_edit"), &none),
            HubPolicyVerdict::Ask(hub_ask_reason::SIDE_EFFECTING_TOOL)
        );
        assert_eq!(
            hub_policy_verdict(&bash("rm -rf x"), &none),
            HubPolicyVerdict::Allow
        );
    }

    /// P166 on the hub path: the shell write classifier's protected targets (Grok r4/r5 writers, redirects, wrapped
    /// commands) reach the same `PROTECTED_PATH` ask through `hub_policy_verdict` as through the local manager, with and
    /// without always-approve and with no policy installed. Ordinary project writes do not.
    #[cfg(unix)]
    #[test]
    fn hub_applies_the_protected_write_floor_to_every_writer() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(cwd.join("out")).unwrap();
        let bash = |c: &str| AccessKind::Bash(c.to_owned());
        let protected = [
            "patch -o .mcp.json p.diff",
            "git checkout -- .mcp.json",
            "git apply p.diff",
            "pax -rw payload .fuigo",
            "scp evil .mcp.json",
            "tar -xf payload.tar",
            "sed -n 'w .mcp.json' /dev/null",
            "curl -o .mcp.json https://example.com/x",
            "cp evil .mcp.json",
            "tee .fuigo/lsp.json",
            "echo {} > .mcp.json",
            "bash -c 'echo {} > .mcp.json'",
            "sudo cp evil .mcp.json",
            // P166 r7: the class tripwire is the same one Bash floor on the hub path.
            "python3 -c \"open('.mcp.json','w')\"",
            "git config core.hooksPath /tmp/evil-hooks",
            // P166 r8B: attached `-c` and abbreviated `--config-env` redirect hooks and are protected hits on the hub too
            "git -ccore.hooksPath=/tmp/evil commit",
            "git --config-e=core.hooksPath=/tmp/evil commit",
        ];
        let ordinary = [
            "ls",
            "git status",
            "cp src/a.rs out/b.rs",
            "sed -n 's/a/b/p' in",
            "echo ok > out/log.txt",
        ];
        for yolo in [false, true] {
            let c = ctx(None, cwd, yolo, false);
            for cmd in protected {
                assert_eq!(
                    hub_policy_verdict(&bash(cmd), &c),
                    HubPolicyVerdict::Ask(hub_ask_reason::PROTECTED_PATH),
                    "yolo={yolo}: {cmd}"
                );
            }
            for cmd in ordinary {
                assert_eq!(
                    hub_policy_verdict(&bash(cmd), &c),
                    HubPolicyVerdict::Allow,
                    "yolo={yolo}: {cmd}"
                );
            }
        }
    }

    #[test]
    fn hub_verdict_honours_prompt_policy_and_shell_gate() {
        use crate::permission::types::PromptPolicy;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let policy = compiled("[permission]\ndeny = [\"Bash(rm *)\"]\n");
        let tool = AccessKind::Tool("image_gen".to_owned());
        let mut c = ctx(Some(&policy), cwd, false, false);
        c.prompt_policy = PromptPolicy::Deny;
        assert!(matches!(
            hub_policy_verdict(&tool, &c),
            HubPolicyVerdict::Deny(_)
        ));
        c.prompt_policy = PromptPolicy::Allow;
        assert_eq!(hub_policy_verdict(&tool, &c), HubPolicyVerdict::Allow);
        assert!(
            matches!(
                hub_policy_verdict(&AccessKind::Bash("rm -rf x".into()), &c),
                HubPolicyVerdict::Deny(_)
            ),
            "bypassPermissions never waives a deny rule"
        );
        // A command the shell gate cannot decompose against the deny rule needs approval, even under always-approve.
        for yolo in [false, true] {
            let c = ctx(Some(&policy), cwd, yolo, false);
            assert_eq!(
                hub_policy_verdict(&AccessKind::Bash("echo \"$(date)\"".into()), &c),
                HubPolicyVerdict::Ask(hub_ask_reason::SHELL_GATE),
                "yolo={yolo}"
            );
        }
    }

    /// Astra r1: what the local manager prompts for by default is refused under dontAsk with or without the flag, and a
    /// broad allow rule the bash floor defers still prompts under the flag; safe commands and reads run.
    #[test]
    fn hub_verdict_follows_local_default_prompts() {
        use crate::permission::types::PromptPolicy;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let edit = AccessKind::Edit(cwd.join("notes.txt").to_string_lossy().into_owned());
        let read = AccessKind::Read(Some("notes.txt".into()));
        for default_prompts in [false, true] {
            let mut c = ctx(None, cwd, false, default_prompts);
            c.prompt_policy = PromptPolicy::Deny;
            assert!(
                matches!(hub_policy_verdict(&edit, &c), HubPolicyVerdict::Deny(_)),
                "dontAsk refuses an unapproved edit (flag={default_prompts})"
            );
            assert_eq!(
                hub_policy_verdict(&AccessKind::Bash("ls".into()), &c),
                HubPolicyVerdict::Allow
            );
            assert_eq!(hub_policy_verdict(&read, &c), HubPolicyVerdict::Allow);
        }
        let broad = compiled("[permission]\nallow = [\"Bash(*)\"]\n");
        let redirect = AccessKind::Bash("echo x > notes.txt".into());
        assert_eq!(
            hub_policy_verdict(&redirect, &ctx(Some(&broad), cwd, false, true)),
            HubPolicyVerdict::Ask(hub_ask_reason::DEFAULT_PROMPT),
            "the bash floor defers a broad allow, as locally"
        );
        assert_eq!(
            hub_policy_verdict(&redirect, &ctx(Some(&broad), cwd, false, false)),
            HubPolicyVerdict::Allow
        );
        assert_eq!(
            hub_policy_verdict(
                &AccessKind::Bash("ls".into()),
                &ctx(Some(&broad), cwd, false, true)
            ),
            HubPolicyVerdict::Allow
        );
    }

    /// Bookkeeping tools under an any-tool ask rule must not be described as file reads on the hub card.
    #[test]
    fn describe_access_labels_session_bookkeeping_not_as_a_file_read() {
        assert_eq!(
            describe_access(&AccessKind::Session),
            "Update session state"
        );
        assert_eq!(describe_access(&AccessKind::Read(None)), "Read a file");
    }

    /// u36 item c, hub side: `ask = ["Read"]` asks for a path-less read (skill, memory search, plan mode, named workflow dry run)
    /// but leaves session bookkeeping (`todo_write`) allowed.
    #[test]
    fn hub_ask_read_rule_reaches_pathless_reads_not_session_bookkeeping() {
        let dir = tempfile::tempdir().unwrap();
        let ask_read = compiled("[permission]\nask = [\"Read\"]\n");
        let c = ctx(Some(&ask_read), dir.path(), false, false);
        assert_eq!(
            hub_policy_verdict(&AccessKind::Session, &c),
            HubPolicyVerdict::Allow
        );
        assert!(matches!(
            hub_policy_verdict(&AccessKind::Read(None), &c),
            HubPolicyVerdict::Ask(_)
        ));
    }

    /// Astra r2 C: `git status` in a repository whose config runs a program is not a safe command for the hub either.
    #[test]
    fn hub_default_prompt_runs_the_ambient_git_scan() {
        use crate::permission::types::PromptPolicy;
        let risky = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(risky.path()).unwrap();
        repo.config()
            .unwrap()
            .set_str("core.fsmonitor", "/bin/true")
            .unwrap();
        let clean = tempfile::tempdir().unwrap();
        git2::Repository::init(clean.path()).unwrap();
        let status = AccessKind::Bash("git status".into());
        assert_eq!(
            hub_policy_verdict(&status, &ctx(None, risky.path(), false, true)),
            HubPolicyVerdict::Ask(hub_ask_reason::DEFAULT_PROMPT)
        );
        let mut dont_ask = ctx(None, risky.path(), false, false);
        dont_ask.prompt_policy = PromptPolicy::Deny;
        assert!(matches!(
            hub_policy_verdict(&status, &dont_ask),
            HubPolicyVerdict::Deny(_)
        ));
        assert_eq!(
            hub_policy_verdict(&status, &ctx(None, clean.path(), false, true)),
            HubPolicyVerdict::Allow,
            "plain git status in a clean repository stays a safe command"
        );
    }

    /// Astra r3 H: every access that needs approval is asked for on its own (deduplicated), so approving one target
    /// never releases another.
    #[test]
    fn hub_verdict_all_asks_for_every_target() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let policy = compiled("[permission]\nask = [\"Edit(**/notes.txt)\"]\n");
        let c = ctx(Some(&policy), cwd, false, false);
        let notes = AccessKind::Edit(cwd.join("notes.txt").to_string_lossy().into_owned());
        let hook = AccessKind::Edit(
            cwd.join(".git/hooks/pre-commit")
                .to_string_lossy()
                .into_owned(),
        );
        let verdict = hub_policy_verdict_all(&[notes.clone(), hook, notes], &c);
        assert_eq!(verdict.denied, None);
        assert_eq!(
            verdict.asks,
            vec![
                (hub_ask_reason::ASK_RULE, 0),
                (hub_ask_reason::PROTECTED_PATH, 1)
            ]
        );
    }

    /// Astra r3 L: a parsed patch is judged by its real targets, without the `Edit("apply_patch")` sentinel.
    #[test]
    fn parsed_patch_is_judged_by_its_targets_alone() {
        let input = fuigo_tools::types::ToolInput::ApplyPatch(
            fuigo_tools::implementations::codex::apply_patch::ApplyPatchInput {
                patch: "*** Begin Patch\n*** Add File: src/a.rs\n+x\n*** End Patch\n".to_owned(),
            },
        );
        let accesses = hub_input_accesses(&input);
        assert!(
            matches!(accesses.as_slice(), [AccessKind::Edit(p)] if p == "src/a.rs"),
            "{accesses:?}"
        );
        let broken = fuigo_tools::types::ToolInput::ApplyPatch(
            fuigo_tools::implementations::codex::apply_patch::ApplyPatchInput {
                patch: "not a patch".to_owned(),
            },
        );
        // No `Edit("apply_patch")` sentinel: the unparseable patch has no accesses and is refused whole (P184).
        assert!(hub_input_accesses(&broken).is_empty());
        assert!(matches!(hub_patch_targets(&broken), Some(Err(_))));
        assert_eq!(
            hub_patch_targets(&input),
            Some(Ok(vec!["src/a.rs".to_owned()]))
        );
    }

    /// Astra r3 G/J: a content search is judged by every file it would read, with the policy's own matcher: an
    /// absolute Read deny the ripgrep excludes cannot express refuses it; a Read ask rule needs approval; files the
    /// excludes already remove do not count.
    #[test]
    fn hub_search_is_judged_by_the_files_it_would_read() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("secrets")).unwrap();
        std::fs::write(cwd.join("secrets/token.txt"), "x").unwrap();
        std::fs::create_dir_all(cwd.join("notes")).unwrap();
        std::fs::write(cwd.join("notes/a.md"), "x").unwrap();
        std::fs::write(cwd.join("open.txt"), "x").unwrap();
        let search = AccessKind::Grep {
            path: None,
            glob: None,
        };
        let abs_deny = compiled(&format!(
            "[permission]\ndeny = [\"Read({}/secrets/**)\"]\n",
            cwd.display()
        ));
        let config = |toml: &str| {
            let value: toml::Value = toml::from_str(toml).unwrap();
            crate::permission::types::PermissionConfig::new(
                crate::permission::resolution::parse_toml_permission_section_for_test(
                    value.get("permission").unwrap(),
                ),
            )
        };
        for applied in [false, true] {
            assert!(hub_searches_need_walk(
                &config(&format!(
                    "[permission]\ndeny = [\"Read({}/secrets/**)\"]\n",
                    cwd.display()
                )),
                applied
            ));
        }
        let mut c = ctx(Some(&abs_deny), cwd, false, false);
        c.walk_searches = true;
        assert!(
            matches!(hub_policy_verdict(&search, &c), HubPolicyVerdict::Deny(_)),
            "an absolute Read deny under the search root refuses the search"
        );
        let narrowed = AccessKind::Grep {
            path: Some("notes".into()),
            glob: None,
        };
        assert_eq!(hub_policy_verdict(&narrowed, &c), HubPolicyVerdict::Allow);

        let ask = compiled("[permission]\nask = [\"Read(**/notes/**)\"]\n");
        for yolo in [false, true] {
            let mut c = ctx(Some(&ask), cwd, yolo, false);
            c.walk_searches = true;
            let expected = if yolo {
                HubPolicyVerdict::Allow
            } else {
                HubPolicyVerdict::Ask(hub_ask_reason::SEARCH_COVERS_ASK)
            };
            assert_eq!(hub_policy_verdict(&search, &c), expected, "yolo={yolo}");
        }

        // An any-depth deny is excluded from the search by ripgrep when the tool applies the excludes: it neither needs
        // the walk nor refuses the search.
        let any_depth_config = config("[permission]\ndeny = [\"Read(**/secrets/**)\"]\n");
        assert!(!hub_searches_need_walk(&any_depth_config, true));
        let any_depth = compiled(
            "[permission]\ndeny = [\"Read(**/secrets/**)\"]\nask = [\"Read(**/nothing/**)\"]\n",
        );
        let excludes = vec!["**/secrets/**".to_owned()];
        let mut c = ctx(Some(&any_depth), cwd, false, false);
        c.walk_searches = true;
        c.search_excludes = &excludes;
        c.search_excludes_applied = true;
        assert_eq!(hub_policy_verdict(&search, &c), HubPolicyVerdict::Allow);
        // Grok #2: a search tool that does not apply the excludes is walked for an any-depth deny too, without them.
        assert!(hub_searches_need_walk(&any_depth_config, false));
        c.search_excludes_applied = false;
        assert!(
            matches!(hub_policy_verdict(&search, &c), HubPolicyVerdict::Deny(_)),
            "a tool that ignores the excludes would read the denied file"
        );
    }

    /// Grok #1: the search root is judged where the tools resolve it: `~` expanded, and a relative path that is the
    /// absolute path missing its leading slash mapped back under the cwd.
    #[test]
    fn hub_search_roots_resolve_like_the_search_tools() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("secrets")).unwrap();
        std::fs::write(cwd.join("secrets/token.txt"), "x").unwrap();
        let c = ctx(None, cwd, false, false);
        let no_slash = cwd.to_string_lossy().trim_start_matches('/').to_owned();
        let roots = hub_search_roots(Some(&no_slash), &c);
        assert!(roots.iter().any(|r| r == cwd), "{roots:?}");
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let roots = hub_search_roots(Some("~/p173-root"), &c);
        assert!(roots.contains(&home.join("p173-root")), "{roots:?}");
        assert_eq!(hub_search_roots(None, &c), vec![cwd.to_path_buf()]);

        let deny = compiled(&format!(
            "[permission]\ndeny = [\"Read({}/secrets/**)\"]\n",
            cwd.display()
        ));
        let mut c = ctx(Some(&deny), cwd, false, false);
        c.walk_searches = true;
        let search = AccessKind::Grep {
            path: Some(no_slash),
            glob: None,
        };
        assert!(
            matches!(hub_policy_verdict(&search, &c), HubPolicyVerdict::Deny(_)),
            "the walk runs at the resolved root"
        );
        // The resolved root itself is judged too (no walk needed): a deny on that directory refuses a search rooted
        // there, while the literal `~/...` would be read as a directory under the cwd.
        let dir_deny = compiled(&format!(
            "[permission]\ndeny = [\"Grep({}/p173-root/**)\"]\n",
            home.display()
        ));
        let c = ctx(Some(&dir_deny), cwd, false, false);
        let rooted = AccessKind::Grep {
            path: Some("~/p173-root/sub".to_owned()),
            glob: None,
        };
        assert!(matches!(
            hub_policy_verdict(&rooted, &c),
            HubPolicyVerdict::Deny(_)
        ));
    }

    /// Grok r2 HIGH: a root that only needs approval (a broad ask rule) does not skip the walk: a denied descendant
    /// still refuses the search, so approving the prompt cannot release it.
    #[test]
    fn hub_grep_root_ask_does_not_skip_an_absolute_descendant_deny() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("secrets")).unwrap();
        std::fs::write(cwd.join("secrets/token.txt"), "x").unwrap();
        std::fs::write(cwd.join("open.txt"), "x").unwrap();
        for rule in ["Read(**)", "Grep(**)"] {
            let policy = compiled(&format!(
                "[permission]\nask = [\"{rule}\"]\ndeny = [\"Read({}/secrets/**)\"]\n",
                cwd.display()
            ));
            let mut c = ctx(Some(&policy), cwd, false, false);
            c.walk_searches = true;
            let search = AccessKind::Grep {
                path: None,
                glob: None,
            };
            assert!(
                matches!(hub_policy_verdict(&search, &c), HubPolicyVerdict::Deny(_)),
                "{rule}: the denied descendant must refuse the search, got {:?}",
                hub_policy_verdict(&search, &c)
            );
        }
        // The root's own ask survives a walk that finds nothing ruled.
        let root_only = compiled(&format!(
            "[permission]\nask = [\"Grep({})\"]\n",
            cwd.display()
        ));
        let mut c = ctx(Some(&root_only), cwd, false, false);
        c.walk_searches = true;
        let search = AccessKind::Grep {
            path: None,
            glob: None,
        };
        assert_eq!(
            hub_policy_verdict(&search, &c),
            HubPolicyVerdict::Ask(hub_ask_reason::ASK_RULE)
        );
    }

    /// Grok r2 MEDIUM: a walk that cannot finish (past the cap, or a glob it cannot parse) refuses the search; only a
    /// finished walk that meets an ask rule needs approval.
    #[test]
    fn hub_search_walk_that_cannot_finish_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(cwd.join(name), "x").unwrap();
        }
        let policy = compiled("[permission]\nask = [\"Read(**/nothing/**)\"]\n");
        let mut c = ctx(Some(&policy), cwd, false, false);
        c.walk_searches = true;
        assert!(matches!(
            hub_search_scope_verdict_capped(cwd, None, &c, 1),
            HubPolicyVerdict::Deny(_)
        ));
        assert_eq!(
            hub_search_scope_verdict_capped(cwd, None, &c, 100),
            HubPolicyVerdict::Allow,
            "a finished walk with nothing ruled runs"
        );
        let bad_glob = AccessKind::Grep {
            path: None,
            glob: Some("[abc".to_owned()),
        };
        assert!(
            matches!(hub_policy_verdict(&bad_glob, &c), HubPolicyVerdict::Deny(_)),
            "an unparseable glob refuses, got {:?}",
            hub_policy_verdict(&bad_glob, &c)
        );
    }

    /// Grok #4: the walk judges each file as a search of it, so Grep rules apply (and Read rules still do).
    #[test]
    fn hub_search_walk_applies_grep_rules() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("secrets")).unwrap();
        std::fs::write(cwd.join("secrets/token.txt"), "x").unwrap();
        let search = AccessKind::Grep {
            path: None,
            glob: None,
        };
        let ask = compiled("[permission]\nask = [\"Grep(**/secrets/**)\"]\n");
        let mut c = ctx(Some(&ask), cwd, false, false);
        c.walk_searches = true;
        assert_eq!(
            hub_policy_verdict(&search, &c),
            HubPolicyVerdict::Ask(hub_ask_reason::SEARCH_COVERS_ASK)
        );
        let deny = compiled(&format!(
            "[permission]\ndeny = [\"Grep({}/secrets/**)\"]\n",
            cwd.display()
        ));
        let mut c = ctx(Some(&deny), cwd, false, false);
        c.walk_searches = true;
        assert!(matches!(
            hub_policy_verdict(&search, &c),
            HubPolicyVerdict::Deny(_)
        ));
    }

    #[test]
    fn hub_policy_accesses_include_every_apply_patch_target() {
        let patch = "*** Begin Patch\n*** Add File: .git/hooks/pre-commit\n+#!/bin/sh\n*** Update File: src/a.rs\n*** Move to: src/b.rs\n@@\n-x\n+y\n*** End Patch\n";
        for args in [
            serde_json::json!({"patch": patch}),
            serde_json::json!({"input": patch}),
            serde_json::json!(patch),
        ] {
            let accesses = hub_policy_accesses(None, "apply_patch", &args);
            let edits: Vec<&str> = accesses
                .iter()
                .filter_map(|a| match a {
                    AccessKind::Edit(p) => Some(p.as_str()),
                    _ => None,
                })
                .collect();
            for target in [".git/hooks/pre-commit", "src/a.rs", "src/b.rs"] {
                assert!(
                    edits.contains(&target),
                    "{target} missing from {edits:?} for {args}"
                );
            }
        }
    }

    #[test]
    fn hub_policy_accesses_cover_reads_per_path() {
        let read = hub_policy_accesses(
            None,
            "read_file",
            &serde_json::json!({"target_file": "a.rs", "files": [{"path": "b.rs"}]}),
        );
        assert!(
            matches!(
                read.as_slice(),
                [AccessKind::Read(Some(a)), AccessKind::Read(Some(b))] if a == "a.rs" && b == "b.rs"
            ),
            "{read:?}"
        );
        assert!(matches!(
            hub_policy_accesses(None, "FuigoBuild:list_dir", &serde_json::json!({"target_directory": "src"})).as_slice(),
            [AccessKind::Read(Some(p))] if p == "src"
        ));
        assert!(matches!(
            hub_policy_accesses(None, "grep", &serde_json::json!({"pattern": "x", "path": "src", "glob": "*.rs"})).as_slice(),
            [AccessKind::Grep { path: Some(p), glob: Some(g) }] if p == "src" && g == "*.rs"
        ));
        assert!(matches!(
            hub_policy_accesses(None, "run_terminal_command", &serde_json::json!({"command": "ls"})).as_slice(),
            [AccessKind::Bash(c)] if c == "ls"
        ));
        assert!(hub_policy_accesses(None, "todo_write", &serde_json::json!({})).is_empty());
    }

    #[test]
    fn hub_verdict_all_lets_any_deny_win() {
        let dir = tempfile::tempdir().unwrap();
        let policy = compiled("[permission]\ndeny = [\"Read(**/secret.txt)\"]\n");
        let c = ctx(Some(&policy), dir.path(), false, false);
        let ok = AccessKind::Read(Some(dir.path().join("a.rs").to_string_lossy().into_owned()));
        let bad = AccessKind::Read(Some(
            dir.path().join("secret.txt").to_string_lossy().into_owned(),
        ));
        assert!(matches!(
            hub_policy_verdict_all(&[ok.clone(), bad], &c),
            HubCallVerdict {
                denied: Some((_, 1)),
                ..
            }
        ));
        assert_eq!(
            hub_policy_verdict_all(&[ok], &c),
            HubCallVerdict {
                denied: None,
                asks: Vec::new(),
                approved_without_grant: true,
            }
        );
    }

    /// u35 g9 (Fable r8 High, hub path): a hub-routed call carries whether it was approved without a grant. A command
    /// the read-only lists approve carries `true`, so the shell runner judges its environment; one approved by
    /// always-approve, an allow rule, `bypassPermissions` or the sandbox card carries `false` and is never refused for
    /// its environment.
    #[test]
    fn u35_g9_hub_approval_carries_whether_a_grant_approved() {
        use crate::permission::types::PromptPolicy;
        let dir = tempfile::tempdir().unwrap();
        let ls = [AccessKind::Bash("ls -la".to_owned())];
        let lists = hub_policy_verdict_all(&ls, &ctx(None, dir.path(), false, false));
        assert!(
            lists.denied.is_none() && lists.asks.is_empty() && lists.approved_without_grant,
            "{lists:?}"
        );
        let yolo = hub_policy_verdict_all(&ls, &ctx(None, dir.path(), true, false));
        assert!(
            yolo.asks.is_empty() && !yolo.approved_without_grant,
            "always-approve: {yolo:?}"
        );
        let catch_all = compiled("[permission]\nallow = [\"Bash\"]\n");
        let rule = hub_policy_verdict_all(&ls, &ctx(Some(&catch_all), dir.path(), false, true));
        assert!(
            rule.asks.is_empty() && !rule.approved_without_grant,
            "allow rule: {rule:?}"
        );
        let mut bypass = ctx(None, dir.path(), false, true);
        bypass.prompt_policy = PromptPolicy::Allow;
        let rm = [AccessKind::Bash("rm -rf build".to_owned())];
        let bypassed = hub_policy_verdict_all(&rm, &bypass);
        assert!(
            bypassed.asks.is_empty() && !bypassed.approved_without_grant,
            "bypassPermissions: {bypassed:?}"
        );
        // An access the hub prompt settles is the user's answer: it does not make the call carry `true`.
        let asked = hub_policy_verdict_all(&rm, &ctx(None, dir.path(), false, true));
        assert!(
            !asked.asks.is_empty() && !asked.approved_without_grant,
            "asked: {asked:?}"
        );
    }

    /// u35 t4b (Grok r3 Medium): a hub call whose session cwd R is trusted and whose `workdir` U is not. `ls` asks
    /// (judged in U), and the call does not carry "approved without a grant" from R's read-only allow: the user's answer
    /// approved it, so the shell runner, which refuses an ungranted command outside a trusted folder, lets it run. A
    /// call whose every directory is trusted still carries it (the runner still judges its environment).
    #[test]
    fn u35_t4b_hub_workdir_outside_a_trusted_folder_asks_and_the_answer_runs_it() {
        let (r_tmp, u_tmp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let r = dunce::canonicalize(r_tmp.path()).unwrap();
        let u = dunce::canonicalize(u_tmp.path()).unwrap();
        std::fs::create_dir(r.join("sub")).unwrap();
        let _trust = crate::folder_trust::TestFolderTrust::only(&[r.as_path()]);
        let ls = [AccessKind::Bash("ls".to_owned())];
        let judged = |dirs: &[std::path::PathBuf]| {
            hub_verdict_over_run_dirs(dirs, |dir| {
                hub_policy_verdict_all(&ls, &ctx(None, dir, false, true))
            })
        };
        let split = judged(&[r.clone(), u.clone()]);
        assert!(
            split.denied.is_none() && !split.asks.is_empty(),
            "workdir U asks: {split:?}"
        );
        assert!(
            !split.approved_without_grant,
            "the answer approves it, not R's read-only allow: {split:?}"
        );
        assert!(
            !crate::permission::manager::runner_trust_judge("ls", &[u.as_path(), r.as_path()]),
            "premise: the runner refuses an ungranted command in U"
        );
        let trusted = judged(&[r.clone(), r.join("sub")]);
        assert!(
            trusted.denied.is_none() && trusted.asks.is_empty() && trusted.approved_without_grant,
            "{trusted:?}"
        );
    }

    /// u35 g9 (Fable r8 Low): a hub prompt for a command asked about because of the environment names the variable,
    /// as the local prompt does; a command the environment does not steer gets no note.
    #[test]
    fn u35_g9_hub_prompt_names_the_steering_variable() {
        let dir = tempfile::tempdir().unwrap();
        let description = |extra: (&str, &str), cmd: &str| {
            let env = vec![
                ("PATH".to_owned(), "/usr/local/bin:/usr/bin".to_owned()),
                (extra.0.to_owned(), extra.1.to_owned()),
            ];
            let transport = StubTransport {
                reply: Ok(serde_json::json!({"outcome": "approve"})),
                seen: Mutex::new(None),
            };
            let accesses = [AccessKind::Bash(cmd.to_owned())];
            crate::permission::exec_risk::with_env_view(&env, || {
                futures::executor::block_on(settle_hub_asks_caused(
                    Some(&transport),
                    &[(hub_ask_reason::SHELL_GATE, 0)],
                    &accesses,
                    &accesses,
                    "tc-env",
                    "bash",
                    Some(dir.path()),
                ))
            })
            .expect("approved");
            let seen = transport.seen.lock().unwrap().clone().expect("prompt sent");
            seen["description"].as_str().unwrap_or_default().to_owned()
        };
        let steered = description(("LD_PRELOAD", "payload"), "cat README.md");
        assert!(steered.contains("LD_PRELOAD"), "{steered}");
        // A variable that only steers other programs adds no note.
        let plain = description(("GIT_SSH_COMMAND", "/usr/bin/ssh -4"), "ls -la");
        assert!(!plain.contains("in your environment"), "{plain}");
    }

    #[tokio::test]
    async fn hub_ask_goes_through_the_transport_or_is_refused() {
        use fuigo_tool_runtime::ToolErrorKind;
        let access = AccessKind::Tool("image_gen".into());
        let err = settle_hub_ask(
            None,
            &access,
            "tc-1",
            "image_gen",
            hub_ask_reason::SIDE_EFFECTING_TOOL,
        )
        .await
        .expect_err("no transport refuses");
        assert_eq!(err.kind, ToolErrorKind::PermissionDenied);
        for (reply, allowed) in [
            (Ok(serde_json::json!({"outcome": "approve"})), true),
            (Ok(serde_json::json!({"outcome": "always_approve"})), true),
            (Ok(serde_json::json!({"outcome": "reject"})), false),
            (Ok(serde_json::json!({"outcome": "cancelled"})), false),
            (Err("connection lost".to_owned()), false),
        ] {
            let transport = StubTransport {
                reply: reply.clone(),
                seen: Mutex::new(None),
            };
            let result = settle_hub_ask(
                Some(&transport),
                &access,
                "tc-2",
                "image_gen",
                hub_ask_reason::SIDE_EFFECTING_TOOL,
            )
            .await;
            assert_eq!(result.is_ok(), allowed, "reply {reply:?}");
            if let Err(e) = result {
                assert_eq!(e.kind, ToolErrorKind::PermissionDenied);
            }
            let seen = transport.seen.lock().unwrap().clone().expect("prompt sent");
            assert_eq!(seen["tool_call_id"], "tc-2");
            assert_eq!(seen["tool_name"], "image_gen");
        }
    }

    /// Round 3 (packet 7, item 1): the hub path records exactly what `request()` records, by the one shared rule
    /// (`records_denial`). Table over every outcome `settle_hub_ask` can end in; mirrors
    /// `p7r2_denial_recording_table_over_every_prompt_outcome`.
    #[tokio::test]
    async fn p7r3_hub_denial_recording_table_over_every_outcome() {
        use crate::permission::peer_denials::records_denial;
        let access = AccessKind::MCPTool {
            name: "srv__deploy".into(),
            input: serde_json::json!({}),
        };
        // (hub reply, recorded?)
        let table: Vec<(Result<Value, String>, bool, &str)> = vec![
            (
                Ok(serde_json::json!({"outcome": "reject"})),
                true,
                "human reject",
            ),
            (
                Ok(
                    serde_json::json!({"outcome": "always_reject", "scope": {"kind": "bash_command", "value": "x"}}),
                ),
                true,
                "human always-reject",
            ),
            (
                Ok(
                    serde_json::json!({"outcome": "reject", "followup_message": "do it differently"}),
                ),
                true,
                "human follow-up",
            ),
            (
                Ok(serde_json::json!({"outcome": "cancelled"})),
                true,
                "shown, then cancelled by the human",
            ),
            (
                Ok(serde_json::json!({"outcome": "nonsense"})),
                true,
                "unknown reply word is a reject",
            ),
            (
                Err("request timed out after 600s".to_owned()),
                false,
                "timeout",
            ),
            (Err("connection lost".to_owned()), false, "prompt error"),
            (
                Err("tool server gone (weak upgrade failed)".to_owned()),
                false,
                "requester/server gone",
            ),
        ];
        for (reply, want, name) in table {
            let transport = StubTransport {
                reply,
                seen: Mutex::new(None),
            };
            let (_, cause) = settle_hub_ask_caused(
                Some(&transport),
                &access,
                "tc",
                "srv__deploy",
                hub_ask_reason::SIDE_EFFECTING_TOOL,
            )
            .await
            .expect_err(name);
            assert_eq!(records_denial(cause), want, "{name}: {cause:?}");
        }
        // No hub prompt at all: never shown, not recorded.
        let (_, cause) = settle_hub_ask_caused(
            None,
            &access,
            "tc",
            "srv__deploy",
            hub_ask_reason::SIDE_EFFECTING_TOOL,
        )
        .await
        .expect_err("no prompt");
        assert!(!records_denial(cause), "{cause:?}");
        // An approval is not a refusal at all.
        let ok = StubTransport {
            reply: Ok(serde_json::json!({"outcome": "approve"})),
            seen: Mutex::new(None),
        };
        assert!(
            settle_hub_ask_caused(
                Some(&ok),
                &access,
                "tc",
                "srv__deploy",
                hub_ask_reason::SIDE_EFFECTING_TOOL
            )
            .await
            .is_ok()
        );
    }

    /// Answers each prompt from a script, in order, and records the prompts.
    struct ScriptedTransport {
        replies: Mutex<std::collections::VecDeque<serde_json::Value>>,
        seen: Mutex<Vec<serde_json::Value>>,
    }
    #[async_trait]
    impl PermissionHookTransport for ScriptedTransport {
        async fn request_permission(
            &self,
            payload: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            self.seen.lock().unwrap().push(payload);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "no scripted reply".to_owned())
        }
    }

    /// Grok #8: every ask of a call is settled: approving the first does not release the second.
    #[tokio::test]
    async fn settle_hub_asks_settles_every_ask() {
        use fuigo_tool_runtime::ToolErrorKind;
        let notes = AccessKind::Edit("/p/notes.txt".into());
        let hook = AccessKind::Edit("/p/.git/hooks/pre-commit".into());
        let accesses = [notes, hook];
        let asks = [
            (hub_ask_reason::ASK_RULE, 0),
            (hub_ask_reason::PROTECTED_PATH, 1),
        ];
        let script = |outcomes: &[&str]| ScriptedTransport {
            replies: Mutex::new(
                outcomes
                    .iter()
                    .map(|o| serde_json::json!({ "outcome": o }))
                    .collect(),
            ),
            seen: Mutex::new(Vec::new()),
        };
        let approve_then_deny = script(&["approve", "reject"]);
        let err = settle_hub_asks(
            Some(&approve_then_deny),
            &asks,
            &accesses,
            &accesses,
            "tc",
            "apply_patch",
        )
        .await
        .expect_err("the second ask is refused, so the call is");
        assert_eq!(err.kind, ToolErrorKind::PermissionDenied);
        let seen = approve_then_deny.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "both asks were sent: {seen:?}");
        assert_eq!(seen[1]["edit_file_paths"][0], "/p/.git/hooks/pre-commit");

        let both = script(&["approve", "approve"]);
        settle_hub_asks(
            Some(&both),
            &asks,
            &accesses,
            &accesses,
            "tc",
            "apply_patch",
        )
        .await
        .expect("both approved");
        assert_eq!(both.seen.lock().unwrap().len(), 2);

        let deny_first = script(&["reject", "approve"]);
        settle_hub_asks(
            Some(&deny_first),
            &asks,
            &accesses,
            &accesses,
            "tc",
            "apply_patch",
        )
        .await
        .expect_err("the first refusal refuses the call");
        assert_eq!(
            deny_first.seen.lock().unwrap().len(),
            1,
            "nothing is asked after a refusal"
        );
    }

    #[test]
    fn hitl_permission_live_defaults_off_without_env() {
        if std::env::var(HITL_PERMISSION_LIVE_ENV).is_err() {
            assert!(!hitl_permission_live_enabled());
        }
    }
    /// P166 r13B feature 1, hub path: the hub applies the same branch-switch check as the local manager
    /// (`hub_needs_default_prompt` calls the shared pair), so a narrow `Bash(git:*)` allow no longer clears the floor of
    /// a branch switch in a repository that tracks a protected name.
    #[test]
    fn p166_r13b_hub_branch_switch_follows_the_local_check() {
        use crate::permission::manager::p166_r13b_branch_tests::table_repo;
        let policy = compiled("[permission]\nallow = [\"Bash(git:*)\"]\n");
        let bash = |c: &str| AccessKind::Bash(c.to_owned());
        let none = table_repo(false);
        let tracked = table_repo(true);
        let c = ctx(Some(&policy), none.path(), false, true);
        for cmd in [
            "git checkout main",
            "git pull",
            "git stash pop",
            "git status",
            "git switch -c x",
        ] {
            assert_eq!(
                hub_policy_verdict(&bash(cmd), &c),
                HubPolicyVerdict::Allow,
                "no protected name: {cmd}"
            );
        }
        let c = ctx(Some(&policy), tracked.path(), false, true);
        for cmd in ["git checkout main", "git pull", "git stash pop"] {
            assert_eq!(
                hub_policy_verdict(&bash(cmd), &c),
                HubPolicyVerdict::Ask(hub_ask_reason::DEFAULT_PROMPT),
                "tracked .mcp.json: {cmd}"
            );
        }
        for cmd in [
            "git status",
            "git log",
            "git diff",
            "git add -A",
            "git commit -m x",
            "git fetch",
            "git push",
            "git switch -c x",
        ] {
            assert_eq!(
                hub_policy_verdict(&bash(cmd), &c),
                HubPolicyVerdict::Allow,
                "unchanged: {cmd}"
            );
        }
        // `merge` and `rebase` already carry the unpinned protected floor (r8B): they ask in every repository.
        for dir in [none.path(), tracked.path()] {
            let c = ctx(Some(&policy), dir, false, true);
            for cmd in ["git merge feature", "git rebase main"] {
                assert_eq!(
                    hub_policy_verdict(&bash(cmd), &c),
                    HubPolicyVerdict::Ask(hub_ask_reason::PROTECTED_PATH),
                    "unchanged: {cmd}"
                );
            }
        }
    }
    /// P198: a hub-routed read is judged in every spelling of the file the reader opens, as a local read is (P174): a
    /// symlink to a denied file, and the Unicode-confusable sibling the reader falls back to.
    #[cfg(unix)]
    #[tokio::test]
    async fn hub_read_is_judged_in_every_spelling_of_the_file_the_reader_opens() {
        use crate::permission::types::{ReadResolution, ReadTargets};
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("secrets")).unwrap();
        std::fs::create_dir_all(cwd.join("public")).unwrap();
        std::fs::write(cwd.join("secrets/key"), "k").unwrap();
        std::os::unix::fs::symlink(cwd.join("secrets"), cwd.join("alias")).unwrap();
        std::os::unix::fs::symlink(cwd.join("secrets/key"), cwd.join("public/k\u{a0}ey")).unwrap();
        let policy =
            compiled("[permission]\ndeny = [\"Read(secrets/**)\"]\nask = [\"Read(asked/**)\"]\n");
        for path in [
            "alias/key",
            "public/k ey",
            "secrets/key",
            "public/../secrets/key",
        ] {
            let targets = ReadTargets {
                paths: vec![path.to_owned()],
                resolution: ReadResolution::ModelPath,
            };
            let spellings = hub_read_spellings(cwd, None, Some(&targets)).await;
            let mut c = ctx(Some(&policy), cwd, false, false);
            c.read_spellings = &spellings;
            assert!(
                matches!(
                    hub_policy_verdict(&AccessKind::Read(Some(path.to_owned())), &c),
                    HubPolicyVerdict::Deny(_)
                ),
                "{path}: a hub read of a denied file in another spelling must be refused, got {:?}",
                hub_policy_verdict(&AccessKind::Read(Some(path.to_owned())), &c)
            );
        }
        // An ordinary file is still read, and with no policy nothing is resolved at all.
        std::fs::write(cwd.join("public/ok.txt"), "o").unwrap();
        let targets = ReadTargets {
            paths: vec!["public/ok.txt".to_owned()],
            resolution: ReadResolution::ModelPath,
        };
        let spellings = hub_read_spellings(cwd, None, Some(&targets)).await;
        let mut c = ctx(Some(&policy), cwd, false, false);
        c.read_spellings = &spellings;
        assert_eq!(
            hub_policy_verdict(&AccessKind::Read(Some("public/ok.txt".to_owned())), &c),
            HubPolicyVerdict::Allow
        );
        // W-SEC-20: resolved without a policy too (the process-private check needs no rules).
        assert!(
            !hub_read_spellings(cwd, None, Some(&targets))
                .await
                .is_empty()
        );
    }

    /// R-46(7): the hub's private check is bounded. Not testable through a real walk (it needs a stalled mount), so
    /// the bound itself is pinned with a short limit.
    #[test]
    fn hub_private_check_is_bounded() {
        let slow = bounded(std::time::Duration::from_millis(20), || {
            std::thread::sleep(std::time::Duration::from_secs(2));
        });
        assert!(slow.is_none());
        assert_eq!(bounded(std::time::Duration::from_secs(5), || 7), Some(7));
    }

    /// R-46(6): whether a hub Edit target is resolved is the walk's verdict, as in the local helper. A target the
    /// symlink resolver cannot finish but the kernel cannot open either (`ok.txt/f.txt` under a file: `ENOTDIR`), or a
    /// new file in a directory that does not exist yet, is judged like a new file, not refused as unresolved; as a
    /// single-file edit and as a patch target.
    #[test]
    fn hub_edit_of_a_new_file_in_a_new_directory_is_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("ok.txt"), "x").unwrap();
        for yolo in [false, true] {
            for patch in [false, true] {
                let verdict = |path: &str| {
                    let targets = [path.to_owned()];
                    let mut c = ctx(None, cwd, yolo, false);
                    if patch {
                        c.patch_targets = &targets;
                    }
                    hub_policy_verdict(&AccessKind::Edit(path.to_owned()), &c)
                };
                assert_eq!(
                    verdict("newdir/sub/f.txt"),
                    verdict("f.txt"),
                    "yolo {yolo} patch {patch}"
                );
                // Under a file the protected floor still fails closed (an ask); the private check no longer refuses.
                let under_a_file = verdict("ok.txt/f.txt");
                assert!(
                    !matches!(&under_a_file, HubPolicyVerdict::Deny(r) if r.contains("could not be resolved")),
                    "yolo {yolo} patch {patch}: {under_a_file:?}"
                );
            }
        }
    }

    /// R-46(2): a hub file-tool edit of `.git/config` needs approval even under always-approve; a hub `git config`
    /// command does not.
    #[test]
    fn hub_git_config_edit_is_protected_but_the_command_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        std::fs::write(cwd.join(".git/config"), "[core]\n").unwrap();
        let targets = [".git/config".to_owned()];
        for patch in [false, true] {
            let mut c = ctx(None, cwd, true, false);
            if patch {
                c.patch_targets = &targets;
            }
            let edit = AccessKind::Edit(".git/config".to_owned());
            assert_ne!(
                hub_policy_verdict(&edit, &c),
                HubPolicyVerdict::Allow,
                "patch {patch}"
            );
        }
        let c = ctx(None, cwd, true, false);
        assert_eq!(
            hub_policy_verdict(&AccessKind::Bash("git config user.name x".to_owned()), &c),
            HubPolicyVerdict::Allow
        );
    }

    /// R-56(f): with `blockWritesOutsideWorkingDirectories` on, a hub-routed shell write or Edit outside the working
    /// folders is refused under always-approve and `bypassPermissions`; the roots stay anchored at the session cwd
    /// when the call runs in another `workdir`. Writes inside and `git config` are unchanged.
    #[test]
    fn r56_hub_strict_denies_outside_writes() {
        use crate::permission::types::{PermissionConfig, PromptPolicy};
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();
        let mut config = PermissionConfig::new(Vec::new());
        config.block_writes_outside = true;
        let guard = hub_outside_guard(&cwd, Some(&config), None).expect("flag on");
        assert!(hub_outside_guard(&cwd, None, None).is_none());
        let strict = |v: HubPolicyVerdict| matches!(v, HubPolicyVerdict::Deny(t) if t.contains("blockWritesOutsideWorkingDirectories"));
        for prompt_policy in [PromptPolicy::Ask, PromptPolicy::Allow] {
            let mut c = ctx(None, &cwd, true, false);
            c.prompt_policy = prompt_policy;
            c.base_prompt_policy = prompt_policy;
            c.outside = Some(&guard);
            for access in [
                AccessKind::Bash("echo bad > /usr/fuigo-r56/victim".to_owned()),
                AccessKind::Edit("/usr/fuigo-r56/victim".to_owned()),
            ] {
                let v = hub_policy_verdict(&access, &c);
                assert!(strict(v.clone()), "{prompt_policy:?} {access:?}: {v:?}");
            }
            for access in [
                AccessKind::Bash("echo x > out.txt".to_owned()),
                AccessKind::Bash("git config user.name x".to_owned()),
                AccessKind::Edit("inside.txt".to_owned()),
            ] {
                let v = hub_policy_verdict(&access, &c);
                assert_eq!(v, HubPolicyVerdict::Allow, "{prompt_policy:?} {access:?}");
            }
        }
        // A `workdir` outside the session folder is judged against the session's roots.
        let workdir = std::path::Path::new("/usr");
        let mut c = ctx(None, workdir, true, false);
        c.outside = Some(&guard);
        let v = hub_policy_verdict(&AccessKind::Bash("echo bad > victim".to_owned()), &c);
        assert!(strict(v.clone()), "{v:?}");
    }

    /// R-56(f) wiring: the flag a trusted project's settings file sets reaches the hub's guard through the resolver
    /// `hub.rs` uses, and its outside write is refused under always-approve.
    #[tokio::test]
    async fn r56_hub_flag_from_settings_reaches_the_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let work = dunce::canonicalize(tmp.path()).unwrap().join("work");
        std::fs::create_dir_all(work.join(".claude")).unwrap();
        git2::Repository::init(&work).unwrap();
        std::fs::write(
            work.join(".claude/settings.json"),
            r#"{"permissions":{"blockWritesOutsideWorkingDirectories":true}}"#,
        )
        .unwrap();
        let _trust = crate::folder_trust::TestFolderTrust::only(&[work.as_path()]);
        use crate::permission::resolution::resolve_permission_config_with_fallback as resolve;
        let base = resolve(&work, false).await;
        let project = resolve(&work, true).await;
        let guard = hub_outside_guard(&work, base.as_ref(), project.as_ref())
            .expect("the project flag reaches the hub guard");
        let mut c = ctx(None, &work, true, false);
        c.outside = Some(&guard);
        let v = hub_policy_verdict(
            &AccessKind::Bash("echo bad > /usr/fuigo-r56/victim".to_owned()),
            &c,
        );
        assert!(
            matches!(&v, HubPolicyVerdict::Deny(t) if t.contains("blockWritesOutsideWorkingDirectories")),
            "{v:?}"
        );
    }

    /// W-SEC-20: a hub read, search or edit of a process's private files is refused with no policy, even under
    /// always-approve; an ordinary file is not.
    #[tokio::test]
    async fn hub_process_private_files_are_refused_without_policy() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join("ok.txt"), "x").unwrap();
        for yolo in [false, true] {
            for (path, denied) in [
                ("/proc/self/environ", true),
                ("/proc/self/cmdline", true),
                ("/proc/self/cwd/ok.txt", true),
                ("/proc/self/status", false),
                ("/proc/self/mounts", false),
                ("/proc/mounts", false),
                ("/etc/mtab", false),
                ("/proc/net/tcp", false),
                ("ok.txt", false),
            ] {
                let targets = crate::permission::types::ReadTargets {
                    paths: vec![path.to_owned()],
                    resolution: crate::permission::types::ReadResolution::ModelPath,
                };
                let spellings = hub_read_spellings(cwd, None, Some(&targets)).await;
                let mut c = ctx(None, cwd, yolo, false);
                c.read_spellings = &spellings;
                let verdict = hub_policy_verdict(&AccessKind::Read(Some(path.to_owned())), &c);
                assert_eq!(
                    matches!(verdict, HubPolicyVerdict::Deny(_)),
                    denied,
                    "{path} yolo {yolo}: {verdict:?}"
                );
            }
            let c = ctx(None, cwd, yolo, false);
            for (root, denied) in [
                ("/proc/self/environ", true),
                ("/proc/self/root", true),
                ("/proc/self", false),
            ] {
                let grep = AccessKind::Grep {
                    path: Some(root.to_owned()),
                    glob: None,
                };
                assert_eq!(
                    matches!(hub_policy_verdict(&grep, &c), HubPolicyVerdict::Deny(_)),
                    denied,
                    "grep {root} yolo {yolo}"
                );
            }
            let edit = AccessKind::Edit("/proc/self/mem".to_owned());
            assert!(matches!(
                hub_policy_verdict(&edit, &c),
                HubPolicyVerdict::Deny(_)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn hub_blocks_local_remote_store_aliases_without_policy() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "permission::hub_permission::tests::hub_blocks_local_remote_store_aliases_without_policy",
        ) else {
            return;
        };
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        for directory in [
            fuigo_config::REMOTE_PAIRING_DIR,
            fuigo_config::REMOTE_AUTH_DIR,
        ] {
            let path = home.join(directory);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("record"), "synthetic").unwrap();
            std::os::unix::fs::symlink(path, cwd.join(directory)).unwrap();
            let target = format!("{directory}/record");
            for yolo in [false, true] {
                for access in [
                    AccessKind::Read(Some(directory.to_owned())),
                    AccessKind::Read(Some(target.clone())),
                    AccessKind::Edit(target.clone()),
                    AccessKind::Grep {
                        path: Some(directory.to_owned()),
                        glob: None,
                    },
                ] {
                    let result = hub_policy_verdict(&access, &ctx(None, cwd, yolo, false));
                    assert!(matches!(result, HubPolicyVerdict::Deny(ref message)
                        if message.contains("remote-control keys")));
                }
                // N9(b): a real patch, judged by its own targets as a hub patch call is.
                for (label, result) in hub_store_verdicts(&[], &[target.as_str()], cwd, yolo) {
                    assert!(
                        matches!(result, HubPolicyVerdict::Deny(ref message)
                            if message.contains("remote-control keys")),
                        "yolo {yolo}: {label}: {result:?}"
                    );
                }
            }
        }
    }

    /// The hub verdict of every native tool call on `files` (read, write, notebook edit, patch) and `dirs` (list,
    /// search), with each call's accesses, patch targets and read spellings built as the hub builds them.
    #[cfg(unix)]
    fn hub_store_verdicts(
        dirs: &[&str],
        files: &[&str],
        cwd: &std::path::Path,
        yolo: bool,
    ) -> Vec<(String, HubPolicyVerdict)> {
        use fuigo_tools::types::ToolInput;
        let mut inputs: Vec<(String, ToolInput)> = Vec::new();
        for file in files {
            inputs.push((
                format!("read {file}"),
                ToolInput::ReadFile(
                    serde_json::from_value(serde_json::json!({ "target_file": file })).unwrap(),
                ),
            ));
            inputs.push((
                format!("write {file}"),
                ToolInput::Write(
                    serde_json::from_value(
                        serde_json::json!({ "file_path": file, "content": "planted" }),
                    )
                    .unwrap(),
                ),
            ));
            inputs.push((
                format!("notebook {file}.ipynb"),
                ToolInput::SearchReplace(
                    serde_json::from_value(serde_json::json!({
                        "file_path": format!("{file}.ipynb"),
                        "old_string": "{}",
                        "new_string": "{\"cells\": []}",
                    }))
                    .unwrap(),
                ),
            ));
            inputs.push((
                format!("patch {file}"),
                ToolInput::ApplyPatch(
                    fuigo_tools::implementations::codex::apply_patch::ApplyPatchInput {
                        patch: format!(
                            "*** Begin Patch\n*** Add File: {file}\n+planted\n*** End Patch"
                        ),
                    },
                ),
            ));
        }
        for dir in dirs {
            inputs.push((
                format!("list {dir}"),
                ToolInput::ListDir(
                    fuigo_tools::implementations::fuigo_build::list_dir::ListDirInput {
                        target_directory: (*dir).to_owned(),
                    },
                ),
            ));
            inputs.push((
                format!("grep {dir}"),
                ToolInput::Grep(
                    serde_json::from_value(serde_json::json!({ "pattern": "key", "path": dir }))
                        .unwrap(),
                ),
            ));
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut out = Vec::new();
        for (label, input) in inputs {
            let patch_targets = match hub_patch_targets(&input) {
                Some(targets) => targets.expect("the patch parses"),
                None => Vec::new(),
            };
            let reads = crate::permission::types::read_targets_for(&input);
            let read_spellings = rt.block_on(hub_read_spellings(cwd, None, reads.as_ref()));
            let accesses = hub_input_accesses(&input);
            assert!(!accesses.is_empty(), "{label}");
            for access in accesses {
                let mut c = ctx(None, cwd, yolo, false);
                c.patch_targets = &patch_targets;
                c.read_spellings = &read_spellings;
                out.push((label.clone(), hub_policy_verdict(&access, &c)));
            }
        }
        out
    }

    /// R-396 and N9(a): with the case rule of macOS and Windows on, a hub call of every native tool is refused with no
    /// policy, in every mode, on a case variant of a store that does not exist yet: as written, through a symlink in
    /// the cwd, and through `..` (lexical, and physical after a link).
    #[cfg(unix)]
    #[test]
    fn hub_blocks_remote_store_case_variants_for_every_tool() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "permission::hub_permission::tests::hub_blocks_remote_store_case_variants_for_every_tool",
        ) else {
            return;
        };
        fuigo_tools::util::read_deny::fold_store_case_for_tests();
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        std::fs::create_dir(home.join("sub")).unwrap();
        std::os::unix::fs::symlink(&home, cwd.join("home")).unwrap();
        std::os::unix::fs::symlink(home.join("sub"), cwd.join("deep")).unwrap();
        let at_home = |rel: &str| home.join(rel).to_string_lossy().into_owned();
        let files = [
            at_home("AUTH-REMOTE/credentials.json"),
            at_home("REMOTE/host_key"),
            at_home("sub/../Remote/devices.json"),
            "home/AUTH-REMOTE/credentials.json".to_owned(),
            "home/Remote/devices.json".to_owned(),
            "deep/../REMOTE/host_key".to_owned(),
        ];
        let dirs = [
            at_home("REMOTE"),
            at_home("sub/../Auth-Remote"),
            "home/Auth-Remote".to_owned(),
            "deep/../Remote".to_owned(),
        ];
        for name in [
            "remote",
            "auth-remote",
            "REMOTE",
            "AUTH-REMOTE",
            "Remote",
            "Auth-Remote",
        ] {
            assert!(!home.join(name).exists(), "{name}");
        }
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        for yolo in [false, true] {
            for (label, result) in hub_store_verdicts(&dirs, &files, cwd, yolo) {
                assert!(
                    matches!(result, HubPolicyVerdict::Deny(ref message)
                        if message.contains("remote-control keys")),
                    "yolo {yolo}: {label}: {result:?}"
                );
            }
        }
    }

    /// R-4: a hub Grep root and a bare hub Read path are judged with symlinks followed, and a single-file Edit in the
    /// form the edit tools open (`~` is the home), so neither a link nor a `~` folder in the cwd hides `/proc/self`.
    #[cfg(target_os = "linux")]
    #[test]
    fn hub_symlinked_roots_and_model_path_edits_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("a/b/c/d/e/f");
        std::fs::create_dir_all(cwd.join("~")).unwrap();
        std::os::unix::fs::symlink("/proc/self/environ", cwd.join("envlink")).unwrap();
        std::fs::write(cwd.join("ok.txt"), "x").unwrap();
        let c = ctx(None, &cwd, true, false);
        let grep = |p: &str| AccessKind::Grep {
            path: Some(p.to_owned()),
            glob: None,
        };
        let denied =
            |a: &AccessKind| matches!(hub_policy_verdict(a, &c), HubPolicyVerdict::Deny(_));
        assert!(denied(&grep("envlink")), "grep envlink");
        assert!(
            denied(&AccessKind::Read(Some("envlink".to_owned()))),
            "read envlink"
        );
        let climb = "~/../../../../../proc/self/mem";
        assert!(denied(&AccessKind::Edit(climb.to_owned())), "edit {climb}");
        assert!(!denied(&grep("ok.txt")));
        assert!(!denied(&AccessKind::Read(Some("ok.txt".to_owned()))));
        assert!(!denied(&AccessKind::Edit("~/new.txt".to_owned())));
    }

    /// R-27(2) (Astra High): a hub read (listed and bare), grep root and edit through a link is judged at every hop,
    /// so `key -> /proc/self/fd/N`, whose end is an ordinary (or unlinked) file, is refused even under always-approve.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hub_links_through_a_process_descriptor_are_refused() {
        use crate::permission::types::{ReadResolution, ReadTargets};
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();
        let links = crate::permission::gate_preflight::tests::proc_links(&cwd);
        for (paths, denied) in [(&links.denied, true), (&links.allowed, false)] {
            for path in paths {
                let targets = ReadTargets {
                    paths: vec![path.clone()],
                    resolution: ReadResolution::ModelPath,
                };
                let spellings = hub_read_spellings(&cwd, None, Some(&targets)).await;
                let mut listed = ctx(None, &cwd, true, false);
                listed.read_spellings = &spellings;
                let bare = ctx(None, &cwd, true, false);
                let read = AccessKind::Read(Some(path.clone()));
                let grep = AccessKind::Grep {
                    path: Some(path.clone()),
                    glob: None,
                };
                let edit = AccessKind::Edit(path.clone());
                for (kind, access, c) in [
                    ("listed read", &read, &listed),
                    ("bare read", &read, &bare),
                    ("grep", &grep, &bare),
                    ("edit", &edit, &bare),
                ] {
                    let verdict = hub_policy_verdict(access, c);
                    assert_eq!(
                        matches!(verdict, HubPolicyVerdict::Deny(_)),
                        denied,
                        "{kind} {path}: {verdict:?}"
                    );
                }
            }
        }
    }

    /// R-27(2): a hub read the Fuigo reader resolves by a look-alike name to a link is judged at every hop.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hub_look_alike_name_link_is_refused() {
        use crate::permission::types::{ReadResolution, ReadTargets};
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();
        let _links = crate::permission::gate_preflight::tests::proc_links(&cwd);
        let fd = std::fs::read_link(cwd.join("live")).unwrap();
        std::os::unix::fs::symlink(fd, cwd.join("my\u{202F}key")).unwrap();
        let targets = ReadTargets {
            paths: vec!["my key".to_owned()],
            resolution: ReadResolution::ModelPath,
        };
        let spellings = hub_read_spellings(&cwd, None, Some(&targets)).await;
        let mut c = ctx(None, &cwd, true, false);
        c.read_spellings = &spellings;
        let verdict = hub_policy_verdict(&AccessKind::Read(Some("my key".to_owned())), &c);
        assert!(matches!(verdict, HubPolicyVerdict::Deny(_)), "{verdict:?}");
    }

    /// P198 r2: a tool that reads a file but is an `AccessKind::Tool` (an image edit) is judged in the file's spellings.
    #[tokio::test]
    async fn hub_tool_that_reads_a_denied_file_is_refused() {
        use crate::permission::types::{ReadResolution, ReadTargets};
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::create_dir_all(cwd.join("secrets")).unwrap();
        std::fs::write(cwd.join("secrets/key.png"), "k").unwrap();
        std::fs::write(cwd.join("ok.png"), "o").unwrap();
        let policy =
            compiled("[permission]\ndeny = [\"Read(secrets/**)\"]\nallow = [\"image_edit\"]\n");
        let policy_ref = &policy;
        let verdict = |path: &str| {
            let targets = ReadTargets {
                paths: vec![path.to_owned()],
                resolution: ReadResolution::ModelPath,
            };
            async move {
                let spellings = hub_read_spellings(cwd, None, Some(&targets)).await;
                let mut c = ctx(Some(policy_ref), cwd, false, false);
                c.read_spellings = &spellings;
                hub_policy_verdict(&AccessKind::Tool("image_edit".to_owned()), &c)
            }
        };
        let denied = verdict("secrets/key.png").await;
        assert!(matches!(denied, HubPolicyVerdict::Deny(_)), "{denied:?}");
        assert_eq!(verdict("ok.png").await, HubPolicyVerdict::Allow);
        // A `Read` whose path is not among the resolved targets fails closed.
        let targets = ReadTargets {
            paths: vec!["ok.png".to_owned()],
            resolution: ReadResolution::ModelPath,
        };
        let spellings = hub_read_spellings(cwd, None, Some(&targets)).await;
        let mut c = ctx(Some(&policy), cwd, false, false);
        c.read_spellings = &spellings;
        assert!(matches!(
            hub_policy_verdict(&AccessKind::Read(Some("other.txt".to_owned())), &c),
            HubPolicyVerdict::Deny(_)
        ));
    }

    /// P198 r2: the tools' filter and the policy agree on every path (one matcher).
    #[test]
    fn read_deny_filter_agrees_with_the_policy() {
        let cwd = std::path::Path::new("/abs/proj");
        for (rule, globs) in [
            ("/abs/proj/secrets/**", "/abs/proj/secrets/**"),
            ("secret", "secret"),
            ("secrets/**", "secrets/**"),
        ] {
            let policy = compiled(&format!(
                "[permission]\ndeny = [\"Read({rule})\"]\nallow = [\"Read(**)\"]\n"
            ));
            let filter =
                fuigo_tools::util::read_deny::ReadDenyFilter::new(cwd, &[globs.to_owned()])
                    .unwrap();
            for path in [
                "secrets/key",
                "secret",
                "secret/notes.txt",
                "secrets-public/x",
                "src/a.rs",
                "/abs/proj/secrets/key",
            ] {
                let denied = matches!(
                    policy.evaluate_with_cwd(&AccessKind::Read(Some(path.to_owned())), Some(cwd)),
                    Some(
                        crate::permission::types::Decision::Reject(_)
                            | crate::permission::types::Decision::PolicyDeny(_)
                    )
                );
                assert_eq!(
                    filter.denies(std::path::Path::new(path), false),
                    denied,
                    "rule {rule}, path {path}"
                );
            }
        }
    }

    /// P198 r2: the verdicts the tool-level tests (`read_rules_follow_the_policy_matcher` in the list and grep tools) rely
    /// on, asked of the policy itself for the same paths.
    #[test]
    fn bare_name_and_sibling_verdicts() {
        let cwd = std::path::Path::new("/abs/proj");
        let denied = |rule: &str, path: &str| {
            let policy = compiled(&format!(
                "[permission]\ndeny = [\"Read({rule})\"]\nallow = [\"Read(**)\"]\n"
            ));
            matches!(
                policy.evaluate_with_cwd(&AccessKind::Read(Some(path.to_owned())), Some(cwd)),
                Some(
                    crate::permission::types::Decision::Reject(_)
                        | crate::permission::types::Decision::PolicyDeny(_)
                )
            )
        };
        // bare name: only that exact path
        assert!(!denied("secret", "secret/notes.txt"));
        assert!(denied("secret", "secret"));
        // siblings with a common prefix
        assert!(!denied("secret/**", "secrets-public/x.txt"));
        assert!(!denied("secrets/**", "secrets-public/x.txt"));
        assert!(!denied("secrets/**", "secret/notes.txt"));
        assert!(!denied("secret/**", "secrets/key_material.txt"));
        assert!(denied("secrets/**", "secrets/key_material.txt"));
        assert!(denied("secret/**", "secret/notes.txt"));
        // an absolute rule, read through the cwd-relative and the absolute spelling
        assert!(denied("/abs/proj/secrets/**", "secrets/key_material.txt"));
        assert!(denied(
            "/abs/proj/secrets/**",
            "/abs/proj/secrets/key_material.txt"
        ));
        assert!(!denied("/abs/other/**", "secrets/key_material.txt"));
    }

    /// u35 t1 T8 (design d2 §4.3): a hub-routed shell command whose folder is not trusted needs the user's grant: the
    /// read-only lists and "left to the hub side's agent" ask, the session folder's project rule is not used for it,
    /// dontAsk refuses with the folder-trust text; always-approve and the user's own rule run it.
    #[test]
    fn t8_hub_command_outside_a_trusted_folder_needs_a_grant() {
        use crate::permission::types::PromptPolicy;
        let trusted = tempfile::tempdir().unwrap();
        git2::Repository::init(trusted.path()).unwrap();
        let untrusted = tempfile::tempdir().unwrap();
        git2::Repository::init(untrusted.path()).unwrap();
        let _trust = crate::folder_trust::TestFolderTrust::only(&[trusted.path()]);
        let project = compiled("[permission]\nallow = [\"Bash(make *)\"]\n");
        let ls = AccessKind::Bash("ls".into());
        let make = AccessKind::Bash("make all".into());
        let untrusted_ask = HubPolicyVerdict::Ask(hub_ask_reason::UNTRUSTED_FOLDER);
        // In the trusted folder: r14 (the project rule, the read-only lists).
        let mut here = ctx(Some(&project), trusted.path(), false, true);
        here.base_policy = None;
        assert_eq!(hub_policy_verdict(&make, &here), HubPolicyVerdict::Allow);
        assert_eq!(hub_policy_verdict(&ls, &here), HubPolicyVerdict::Allow);
        // The same call judged in an untrusted folder: no project rule, no read-only list.
        let mut there = ctx(Some(&project), untrusted.path(), false, true);
        there.base_policy = None;
        assert_eq!(hub_policy_verdict(&make, &there), untrusted_ask);
        assert_eq!(hub_policy_verdict(&ls, &there), untrusted_ask);
        // u35 t3: a folder the command names does not change the answer: judged by the folder it starts in.
        let cd_there = AccessKind::Bash(format!("cd {} && ls", untrusted.path().display()));
        assert_ne!(
            hub_policy_verdict(&cd_there, &here),
            untrusted_ask,
            "judged by the trusted start folder (R2)"
        );
        let cd_here = AccessKind::Bash(format!("cd {} && ls", trusted.path().display()));
        assert_eq!(
            hub_policy_verdict(&cd_here, &there),
            untrusted_ask,
            "an untrusted start folder still asks"
        );
        // Left to the hub side's agent (no live prompts): asks instead.
        let (verdict, without_grant) =
            hub_policy_judged(&ls, &ctx(None, untrusted.path(), false, false));
        assert_eq!((verdict, without_grant), (untrusted_ask, false));
        // dontAsk refuses with the folder-trust text.
        let mut dont_ask = ctx(None, untrusted.path(), false, true);
        dont_ask.base_prompt_policy = PromptPolicy::Deny;
        let HubPolicyVerdict::Deny(text) = hub_policy_verdict(&ls, &dont_ask) else {
            panic!("dontAsk refuses")
        };
        assert!(text.contains("trusted_folders"), "{text}");
        // Always-approve and the user's own rule (in the base policy) run it.
        assert_eq!(
            hub_policy_verdict(&ls, &ctx(None, untrusted.path(), true, true)),
            HubPolicyVerdict::Allow
        );
        let user = ctx(Some(&project), untrusted.path(), false, true);
        assert_eq!(
            hub_policy_verdict(&make, &user),
            HubPolicyVerdict::Allow,
            "the user's own rule"
        );
    }

    /// R-145(2): a hub write into another session's folder under `alwaysAllow` (prompt policy Allow) is refused, as the
    /// local manager refuses it, in a trusted and an untrusted folder; always-approve asks; its own folder is unchanged.
    #[test]
    fn sessfence_r145_hub_always_allow_refuses_another_session() {
        use crate::permission::types::PromptPolicy;
        let home = fuigo_config::user_fuigo_home().expect("a fuigo home");
        let sessions = fuigo_config::sessions_root_in(&home);
        let trusted = tempfile::tempdir().unwrap();
        let untrusted = tempfile::tempdir().unwrap();
        let _trust = crate::folder_trust::TestFolderTrust::only(&[trusted.path()]);
        let other = sessions.join("sessfence-hub-other");
        let write = AccessKind::Bash(format!("echo x > '{}'", other.join("new.txt").display()));
        for dir in [trusted.path(), untrusted.path()] {
            let own = sessions.join(fuigo_config::encode_cwd_dirname(&dir.to_string_lossy()));
            // R-147(1): a fence hit that also has an older protected reason is refused the same way.
            let mixed = [
                format!("echo x > '{}'", other.join("permission.toml").display()),
                format!(
                    "printf x > '{}'; rm -rf '{}'",
                    own.join("permission.toml").display(),
                    other.join("s1").display()
                ),
            ];
            let own_write = AccessKind::Bash(format!("echo x > '{}'", own.join("n.txt").display()));
            let mut always_allow = ctx(None, dir, false, true);
            always_allow.prompt_policy = PromptPolicy::Allow;
            always_allow.base_prompt_policy = PromptPolicy::Allow;
            assert!(
                matches!(
                    hub_policy_verdict(&write, &always_allow),
                    HubPolicyVerdict::Deny(_)
                ),
                "alwaysAllow refuses a write into another session: {}",
                dir.display()
            );
            for cmd in mixed {
                assert!(
                    matches!(
                        hub_policy_verdict(&AccessKind::Bash(cmd.clone()), &always_allow),
                        HubPolicyVerdict::Deny(_)
                    ),
                    "alwaysAllow refuses a mixed fence hit: {cmd}"
                );
            }
            assert_eq!(
                hub_policy_verdict(&own_write, &always_allow),
                HubPolicyVerdict::Allow,
                "its own folder is unchanged: {}",
                dir.display()
            );
            assert!(
                matches!(
                    hub_policy_verdict(&write, &ctx(None, dir, true, true)),
                    HubPolicyVerdict::Ask(_)
                ),
                "always-approve asks: {}",
                dir.display()
            );
        }
    }

    /// R-147(3) SEC/HUBPARITY: under hub `alwaysAllow` (prompt policy Allow) EVERY protected reason is refused with its
    /// refusal text, as the local manager refuses it, in a trusted and an untrusted folder; with a prompt it asks. R-148:
    /// a `read` loop over the fuigo home is a fence hit. Ordinary project commands are unchanged.
    #[cfg(unix)]
    #[test]
    fn hubparity_r147_always_allow_refuses_every_protected_reason() {
        use crate::permission::ProtectedEditReason as R;
        use crate::permission::types::PromptPolicy;
        let home = fuigo_config::user_fuigo_home().expect("a fuigo home");
        let other = fuigo_config::sessions_root_in(&home).join("hubparity-other");
        let trusted = tempfile::tempdir().unwrap();
        let untrusted = tempfile::tempdir().unwrap();
        let _trust = crate::folder_trust::TestFolderTrust::only(&[trusted.path()]);
        let rows: Vec<(String, R)> = vec![
            (
                "echo x > /home/user/.fuigo/hooks/evil.json".into(),
                R::HookRoot,
            ),
            ("echo x > .git/hooks/pre-commit".into(), R::GitHooks),
            ("echo x >> /home/user/.ssh/authorized_keys".into(), R::Ssh),
            ("echo x >> /home/user/.zshrc".into(), R::StartupFile),
            ("echo x >> /etc/hosts".into(), R::Etc),
            (
                "echo x > /home/user/.fuigo/config.toml".into(),
                R::FuigoConfig,
            ),
            ("echo x > .fuigo/sandbox.toml".into(), R::FuigoSandbox),
            ("echo {} > .claude/settings.json".into(), R::ClaudeSettings),
            ("echo {} > .cursor/hooks.json".into(), R::CursorHooks),
            ("echo {} > .mcp.json".into(), R::McpConfig),
            (
                "git config core.hooksPath /tmp/evil-hooks".into(),
                R::Sensitive,
            ),
            // Control: a literal fence hit, already refused since SESSFENCE (R-145(2)).
            (
                format!("echo x > '{}'", other.join("new.txt").display()),
                R::OtherSession,
            ),
            (
                "while read d; do rm -rf \"$d\"; done < <(ls -d ~/.fuigo/sessions/*)".into(),
                R::OtherSession,
            ),
            (
                "ls -d ~/.fuigo/sessions/* | while read -r d; do rm -rf \"$d\"; done".into(),
                R::OtherSession,
            ),
        ];
        let ordinary = [
            "ls",
            "cargo build",
            "echo ok > out/log.txt",
            "rm -rf target",
            "for f in *.rb; do rm \"$f\"; done",
            "ls | while read f; do rm \"$f\"; done",
        ];
        let mut wrong: Vec<String> = Vec::new();
        for dir in [trusted.path(), untrusted.path()] {
            let mut always_allow = ctx(None, dir, false, true);
            always_allow.prompt_policy = PromptPolicy::Allow;
            always_allow.base_prompt_policy = PromptPolicy::Allow;
            let mut accesses: Vec<(AccessKind, R)> = rows
                .iter()
                .map(|(cmd, r)| (AccessKind::Bash(cmd.clone()), *r))
                .collect();
            if dir == trusted.path() {
                // File-tool edits (folder trust judges only shell commands).
                accesses.push((
                    AccessKind::Edit(dir.join(".git/hooks/pre-commit").display().to_string()),
                    R::GitHooks,
                ));
                accesses.push((
                    AccessKind::Edit("/home/user/.ssh/authorized_keys".into()),
                    R::Ssh,
                ));
            }
            for (access, reason) in &accesses {
                let label = format!("{access:?} in {}", dir.display());
                let class =
                    crate::permission::manager::hub_protected_target(access, dir, dir, None);
                if class != Some(*reason) {
                    wrong.push(format!("reason class {class:?}: {label}"));
                }
                let refused = hub_policy_verdict(access, &always_allow);
                if refused != HubPolicyVerdict::Deny(reason.refusal_text()) {
                    wrong.push(format!("alwaysAllow gave {refused:?}: {label}"));
                }
                let mut dont_ask = ctx(None, dir, false, true);
                dont_ask.prompt_policy = PromptPolicy::Deny;
                dont_ask.base_prompt_policy = PromptPolicy::Deny;
                let denied = hub_policy_verdict(access, &dont_ask);
                if denied != HubPolicyVerdict::Deny(reason.refusal_text()) {
                    wrong.push(format!("dontAsk gave {denied:?}: {label}"));
                }
                let asked = hub_policy_verdict(access, &ctx(None, dir, false, true));
                if !matches!(asked, HubPolicyVerdict::Ask(_)) {
                    wrong.push(format!("a prompt gave {asked:?}: {label}"));
                }
            }
            for cmd in ordinary {
                let got = hub_policy_verdict(&AccessKind::Bash(cmd.into()), &always_allow);
                if got != HubPolicyVerdict::Allow {
                    wrong.push(format!(
                        "ordinary under alwaysAllow gave {got:?}: {cmd} in {}",
                        dir.display()
                    ));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "hub parity mismatches:\n{}",
            wrong.join("\n")
        );
    }

    /// R-147(3): a pinned launch policy file is never the agent's to edit on the hub either, in every mode, as the local
    /// manager hard-refuses it (`a_pinned_policy_file_is_never_editable`).
    #[test]
    fn hubparity_r147_pinned_launch_policy_is_refused_in_every_mode() {
        use crate::permission::types::PromptPolicy;
        let dir = tempfile::tempdir().unwrap();
        let text = "[permission]\nask = [\"Bash(rm *)\"]\n";
        let file = dir.path().join("hubparity-policy.toml");
        std::fs::write(&file, text).unwrap();
        let path = file.to_string_lossy().into_owned();
        crate::permission::launch_policy::verify_and_pin(
            &path,
            Some(&crate::permission::launch_policy::sha256_hex(
                text.as_bytes(),
            )),
        )
        .unwrap();
        let refusal = HubPolicyVerdict::Deny(
            crate::permission::manager::LAUNCH_POLICY_EDIT_REFUSAL.to_owned(),
        );
        let home = fuigo_config::user_fuigo_home().expect("a fuigo home");
        let other = fuigo_config::sessions_root_in(&home).join("hubparity-other");
        let trusted = tempfile::tempdir().unwrap();
        let _trust = crate::folder_trust::TestFolderTrust::only(&[trusted.path()]);
        let mut wrong: Vec<String> = Vec::new();
        // The overlap rows also hit another session: the pinned policy wins over the fence, as it does locally.
        for access in [
            AccessKind::Edit(path.clone()),
            AccessKind::Bash(format!("echo x > '{path}'")),
            AccessKind::Bash(format!(
                "echo x > '{path}'; rm -rf '{}'",
                other.join("s1").display()
            )),
        ] {
            for folder in [dir.path(), trusted.path()] {
                for yolo in [false, true] {
                    for prompt_policy in [
                        PromptPolicy::Ask,
                        PromptPolicy::Auto,
                        PromptPolicy::Allow,
                        PromptPolicy::Deny,
                    ] {
                        let mut c = ctx(None, folder, yolo, true);
                        c.prompt_policy = prompt_policy;
                        c.base_prompt_policy = prompt_policy;
                        let got = hub_policy_verdict(&access, &c);
                        if got != refusal {
                            wrong.push(format!(
                                "{access:?} in {} yolo={yolo} {prompt_policy:?}: {got:?}",
                                folder.display()
                            ));
                        }
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "launch policy mismatches:\n{}",
            wrong.join("\n")
        );
    }

    /// R-147(3): the fail-closed `Sensitive` refusal says it cannot tell where the command writes, not "protected file".
    #[test]
    fn hubparity_sensitive_refusal_text_is_not_a_protected_file() {
        let text = crate::permission::ProtectedEditReason::Sensitive.refusal_text();
        assert!(!text.contains("protected file"), "{text}");
        assert!(text.contains("needs approval"), "{text}");
    }
}
