use super::*;
use crate::session::image_normalize::{ImageCompressionInfo, NormalizeResult, normalize_images};
use agent_client_protocol::Client as _;
use anyhow::{Context, Result, bail, ensure};
use fuigo_screen::desktop::{Access, Pictures};
use fuigo_screen::install::{self, Installation, Running};
use fuigo_screen::lock::{ScreenLock, Taken};
use fuigo_screen::session::Session;
use fuigo_screen::{desktop, web};
use fuigo_telemetry::enums::PermissionMode;
use fuigo_tools::types::output::MCPOutput;
use fuigo_tools::util::mcp_truncate::{McpTruncateContext, truncate_tool_output};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

// A panicked prompt task sends no completion, leaving both the task slot and the screen occupied.
pub(super) async fn guard_turn(turn: impl Future<Output = PromptTurnResult>) -> PromptTurnResult {
    use futures::FutureExt as _;
    std::panic::AssertUnwindSafe(turn)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| {
            Err(crate::acp_error::internal_error(
                "Turn interrupted. Last screen action uncertain.",
            ))
        })
}

pub(crate) struct Screen {
    tools: Vec<Value>,
    disabled: Vec<String>,
    instructions: String,
    task: TokioMutex<Task>,
    cancel: RefCell<CancellationToken>,
    correction: RefCell<CancellationToken>,
    pub(super) followup: Cell<Option<String>>,
    pub(super) commands: Option<mpsc::WeakUnboundedSender<SessionCommand>>,
}

fn local_client(client: ClientType, origin: Option<&crate::http::OriginClientInfo>) -> bool {
    matches!(client, ClientType::FuigoPager | ClientType::FuigoTUI)
        || origin.is_some_and(|o| o.product == "fuigo-shell")
}

pub(crate) fn check_driver_updates(
    client: ClientType,
    origin: Option<&crate::http::OriginClientInfo>,
    fetch: impl Fn(install::Release) + Send + 'static,
) {
    static CHECK: std::sync::Once = std::sync::Once::new();
    if local_client(client, origin) {
        CHECK.call_once(|| {
            let _ = std::thread::Builder::new().spawn(move || {
                for release in [install::desktop(), install::browser()] {
                    if matches!(release.status(), Ok(install::Status::Outdated)) {
                        fetch(release);
                    }
                }
            });
        });
    }
}

impl Screen {
    pub(super) fn configured(
        caps: &crate::session::notifications::SessionClientCaps,
        client: ClientType,
        origin: Option<&crate::http::OriginClientInfo>,
        hints: &crate::session::StartupHints,
        config: &crate::tools::ShellToolsetConfig,
    ) -> Option<Self> {
        let control = caps.screen.lock();
        let eligible = control.leader
            || control.host_owns_screen == Some(true)
            || local_client(client, origin);
        if hints.is_subagent || hints.hook_agent || !eligible {
            return None;
        }
        Self::from_config(config)
    }

    /// Keeps the tools that the agent's own list, `--tools` and `--disallowed-tools` allow; `None` when none is left.
    pub(super) fn limited_to(mut self, agent: &fuigo_agent::AgentDefinition) -> Option<Self> {
        self.tools.retain(|t| {
            t["name"]
                .as_str()
                .is_some_and(|name| agent.hosted_tool_allowed(name))
        });
        (!self.tools.is_empty()).then_some(self)
    }

    pub(super) fn begin_turn(&self) {
        if self.cancel.borrow().is_cancelled() {
            self.cancel.replace(CancellationToken::new());
            self.resume_after_correction();
        }
    }

    pub(super) async fn begin_step(&self) {
        let mut task = self.task.lock().await;
        task.counted = false;
        task.refreshed = false;
    }

    pub(super) fn resume_after_correction(&self) {
        if self.correction.borrow().is_cancelled() {
            self.correction.replace(CancellationToken::new());
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.task.try_lock().is_err()
    }

    pub(super) fn correct(&self) {
        self.correction.borrow().cancel();
    }

    fn from_config(config: &crate::tools::ShellToolsetConfig) -> Option<Self> {
        if !config.screen {
            return None;
        }
        // Pinned MCP descriptors let the first call precede both download and discovery.
        let mut catalog: Value = serde_json::from_str(include_str!("screen.json")).ok()?;
        let mut field = desktop::consequence();
        field["description"] =
            json!("'none' or Sends/Pays/Publishes/Shares/Deletes/Runs + details.");
        let tools =
            catalog["tools"]
                .as_array_mut()?
                .drain(..)
                .filter_map(|mut t| {
                    if t["name"] != "apps" && t["name"] != "computer" {
                        return web::expose(t, &field);
                    }
                    let schema = &mut t["inputSchema"];
                    schema["properties"]["consequence"] = field.clone();
                    schema["required"] = json!(["consequence"]);
                    if cfg!(target_os = "macos") && t["name"] == "computer" {
                        t["inputSchema"]["properties"]["actions"]["items"]["properties"]["hover"]
                            ["description"] =
                            json!("Requires foreground input. For tooltips use wait_ms:2000.");
                        // Enter opens the name in a window of its own that takes no input from us.
                        t["description"] = json!(format!(
                            "{} In Finder rename with set on the item's name, never with Enter.",
                            t["description"].as_str().unwrap_or_default()
                        ));
                    }
                    // Typing "a.txt" while extensions are hidden creates "a.txt.txt", and the window still shows "a.txt".
                    if cfg!(windows) && t["name"] == "computer" {
                        t["description"] = json!(format!(
                            "{} File Explorer may hide file extensions. If existing files show none, type new names without one.",
                            t["description"].as_str().unwrap_or_default()
                        ));
                    }
                    Some(t)
                })
                .collect();
        Some(Self {
            disabled: config.disabled.clone(),
            tools,
            instructions: catalog["instructions"].as_str()?.into(),
            task: TokioMutex::default(),
            cancel: RefCell::default(),
            correction: RefCell::default(),
            followup: Cell::default(),
            commands: None,
        })
    }

    pub(super) fn has(&self, name: &str) -> bool {
        let unsupported =
            cfg!(all(windows, target_arch = "aarch64")) && name.starts_with("agent_browser_");
        !unsupported
            && !self.disabled.iter().any(|tool| tool == name)
            && self.tools.iter().any(|t| t["name"] == name)
    }

    pub(super) fn offer(&self, tools: &mut Vec<ToolSpec>) {
        let task = self.task.try_lock().ok();
        if task
            .as_ref()
            .is_some_and(|t| matches!(t.continuation, Some(None | Some(false))))
        {
            return;
        }
        let browser_denied = task
            .as_ref()
            .is_some_and(|t| matches!(t.browser_approval, Some(None | Some(false))));
        // Switching to discovery order after startup invalidates the provider's cached prefix.
        for t in &self.tools {
            let Some(name) = t["name"].as_str().filter(|name| self.has(name)) else {
                continue;
            };
            if browser_denied && name.starts_with("agent_browser_") {
                continue;
            }
            tools.push(
                ToolDefinition::function(name, t["description"].as_str(), t["inputSchema"].clone())
                    .into(),
            );
        }
    }

    pub(super) fn prepare_request(&self, request: &mut ConversationRequest) {
        let results: Vec<_> = request
            .items
            .iter_mut()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(r) if r.screen.is_some() => Some(r),
                _ => None,
            })
            .collect();
        let mut remove = desktop::pictures_to_remove(results.iter().map(|r| r.images.len()).sum());
        for r in results {
            if remove == 0 {
                break;
            }
            let n = remove.min(r.images.len());
            r.images.drain(..n);
            remove -= n;
        }
        if request.tools.iter().any(|t| self.has(&t.name)) {
            let mut instructions = desktop::CONSEQUENCE.to_owned();
            if request.tools.iter().any(|t| t.name == "computer") {
                instructions.push('\n');
                instructions.push_str(desktop::WORK);
            }
            if request
                .tools
                .iter()
                .any(|t| t.name.starts_with("agent_browser_"))
            {
                instructions.push('\n');
                instructions.push_str(&self.instructions);
            }
            if let Some(ConversationItem::System(head)) = request.items.first_mut() {
                head.content = format!("{}\n{instructions}", head.content).into();
            } else {
                request
                    .items
                    .insert(0, ConversationItem::system(instructions));
            }
        }
    }
}

impl SessionActor {
    pub(super) async fn normalize_screen_images(
        &self,
        images: Vec<acp::ImageContent>,
    ) -> NormalizeResult {
        // Replay and tooltip images precede the live frame. Extraction can omit a frame.
        let Some(screen) = self.local_screen() else {
            return normalize_images(images, false).await;
        };
        let task = screen.task.lock().await;
        let live = task
            .target
            .view
            .zip(task.photos[0].last.as_ref())
            .and_then(|(view, data)| {
                images
                    .iter()
                    .rposition(|img| img.data == *data)
                    .map(|i| (view, i + 1))
            });
        drop(task);
        let result = normalize_images(images, false).await;
        if let Some((view, index)) = live
            && let Some(info) = result.compressed.iter().find(|info| info.index == index)
            && (info.original_width, info.original_height)
                != (info.compressed_width, info.compressed_height)
        {
            let mut task = screen.task.lock().await;
            if task.target.view == Some(view) {
                task.target.resize = Some(*info);
            }
        }
        result
    }

    pub(super) fn host_controls_screen(&self) -> bool {
        self.screen_client_gate().1
    }

    fn screen_client_gate(&self) -> (bool, bool) {
        let control = self.notifications.client_caps.screen.lock();
        let hosted = control.host_owns_screen.unwrap_or_else(|| {
            self.initial_client_mcp_servers
                .borrow()
                .servers()
                .iter()
                .any(|s| matches!(mcp_server_name(s), "browser" | "computer"))
        });
        (control.detached, hosted)
    }

    pub(super) fn local_screen(&self) -> Option<&Screen> {
        let screen = self.screen.as_ref()?;
        let (detached, hosted) = self.screen_client_gate();
        if screen.cancel.borrow().is_cancelled()
            || detached
            || hosted
            || self.permissions.is_peer_influenced()
            || self.peer_admission.gate().turn_tools_sealed()
            || self.plan_mode.lock().is_active()
            || self.forked_tool_override.is_some()
        {
            return None;
        }
        Some(screen)
    }
}

#[derive(Default)]
struct Task {
    browser_approval: Option<Option<bool>>,
    continuation: Option<Option<bool>>,
    front: Option<bool>,
    in_front: bool,
    turns: usize,
    counted: bool,
    recheck: bool,
    refreshed: bool,
    downloads: [Option<Option<bool>>; 2],
    uncertain: bool,
    browser_uncertain: bool,
    desktop: Option<Session>,
    desktop_driver: Option<Running>,
    lock: Option<ScreenLock>,
    web: Option<web::Web>,
    web_driver: Option<Running>,
    target: Target,
    desktop_target: Arc<TokioMutex<desktop::Target>>,
    photos: [Photos; 2],
    source: usize,
}

#[derive(Default)]
struct Photos {
    name: String,
    last: Option<String>,
    first: bool,
    asked: bool,
}

fn blocks(reply: &Value) -> &[Value] {
    reply["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

impl Photos {
    async fn opened(&mut self, actor: &SessionActor, name: &str) {
        if self.first {
            self.save(actor, "first", None).await;
        }
        self.name = name
            .chars()
            .filter(|c| c.is_alphanumeric() || "-_.".contains(*c))
            .take(40)
            .collect();
        self.first = true;
        self.last = None;
    }

    async fn save(&self, actor: &SessionActor, moment: &str, data: Option<&str>) {
        use crate::session::persistence::SCREEN_PHOTOS;
        use base64::Engine as _;
        let Some(writer) = &actor.rebuild_spec.session_writer else {
            actor.tell_config_notice("No screen photos. This session has no local storage.".into());
            return;
        };
        let image = data
            .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
            .and_then(|bytes| {
                let format = image::guess_format(&bytes).ok()?;
                let ext = match format {
                    image::ImageFormat::Jpeg => "jpg",
                    image::ImageFormat::Png => "png",
                    _ => return None,
                };
                fuigo_tools::util::image_validate::format_structurally_complete(format, &bytes)
                    .then_some((ext, bytes))
            });
        let (ext, bytes) = image.unwrap_or_else(|| {
            let reason = format!("No picture for {moment}. The driver supplied no usable image.");
            // Before the first look there is no picture yet, which is not worth a notice.
            if data.is_some() || self.last.is_some() {
                actor.tell_config_notice(reason.clone());
            }
            ("txt", reason.into_bytes())
        });
        let name = if self.name.is_empty() {
            "Screen"
        } else {
            self.name.as_str()
        };
        let file = format!(
            "{SCREEN_PHOTOS}/{}-{name}-{moment}.{ext}",
            uuid::Uuid::now_v7()
        );
        if writer.dir().join("images").is_symlink()
            || writer.dir().join(SCREEN_PHOTOS).is_symlink()
            || writer.replace_atomic(file, bytes).await.is_err()
        {
            actor.tell_config_notice("Could not save the screen photo in this session.".into());
        } else if ext != "txt" {
            actor.tell_config_notice(format!(
                "Screen photos are in {}",
                writer.dir().join(SCREEN_PHOTOS).display()
            ));
        }
    }

    async fn view(&mut self, actor: &SessionActor, result: &Value, held: &[Value]) {
        let data = held
            .iter()
            .chain(blocks(result))
            .filter(|b| b["type"] == "image")
            .filter_map(|b| b["data"].as_str())
            .next_back();
        if let Some(data) = data {
            self.last = Some(data.to_owned());
            if std::mem::take(&mut self.first) {
                self.save(actor, "first", Some(data)).await;
            }
        }
        if std::mem::take(&mut self.asked) {
            self.save(actor, "after", data).await;
        }
    }
}

#[derive(Default)]
struct Target {
    pid: Option<u64>,
    app: Option<String>,
    windows: Value,
    window: String,
    window_id: Option<u64>,
    view: Option<u64>,
    resize: Option<ImageCompressionInfo>,
}

impl Target {
    fn prepare_input(&self, args: &mut Value) -> Result<()> {
        ensure!(
            self.view.is_some() || args["actions"].as_array().is_none_or(Vec::is_empty),
            "No actions sent. Observe with {{}} before acting."
        );
        let (Some(info), Some(view)) = (self.resize, self.view) else {
            return Ok(());
        };
        if args["view"] != view {
            return Ok(());
        }
        let scale = |v: &mut Value, axis: usize, scroll: bool| -> Result<()> {
            let (src, dst) = if axis == 0 {
                (info.compressed_width, info.original_width)
            } else {
                (info.compressed_height, info.original_height)
            };
            let n = match v.as_str() {
                Some(s) if scroll && s.bytes().all(|c| c.is_ascii_digit()) => s.parse().ok(),
                _ => v.as_u64(),
            };
            let n = n
                .filter(|n| *n < u64::from(src))
                .context("Point outside the picture")?;
            *v = json!(n * u64::from(dst) / u64::from(src));
            Ok(())
        };
        let Some(actions) = args.get_mut("actions").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        for step in actions {
            for (name, value) in step.as_object_mut().into_iter().flatten() {
                // The driver accepts both named fields and shorthand arrays.
                let point = match name.as_str() {
                    "scroll" if value.is_object() => {
                        scale(value.get_mut("x").context("Missing scroll x")?, 0, true)?;
                        scale(value.get_mut("y").context("Missing scroll y")?, 1, true)?;
                        continue;
                    }
                    "type" | "set" if value.is_array() => value.get_mut(0),
                    "type" | "set" | "click" | "double_click" | "right_click" | "drag"
                    | "hover" | "scroll" => Some(value),
                    _ => continue,
                };
                let Some(point) = point else { continue };
                let point = if point.is_object() {
                    point.get_mut("point")
                } else {
                    Some(point)
                };
                if let Some(coords) = point.and_then(Value::as_array_mut) {
                    let end = if name == "drag" { 4 } else { 2 };
                    for (i, v) in coords.iter_mut().take(end).enumerate() {
                        scale(v, i % 2, name == "scroll")?;
                    }
                }
            }
        }
        Ok(())
    }

    fn same_window(&self, other: &Self) -> bool {
        self.pid.is_some()
            && self.pid == other.pid
            && self.app == other.app
            && self.window_id.is_some()
            && self.window_id == other.window_id
    }

    async fn reselect(
        &mut self,
        desktop: &desktop::Desktop,
        pid: u64,
        access: &Access<'_>,
        look: bool,
        pictures: Pictures,
    ) -> Result<desktop::Reply> {
        let mut fresh = Access {
            task_yes: true,
            ..*access
        };
        let mut call = async |name: &str, args, pictures| {
            desktop
                .call(name, args, &mut fresh, async |_| None, pictures)
                .await
        };
        let select = json!({"select":pid,"consequence":"none"});
        let window = self.window_id.filter(|_| self.pid == Some(pid));
        let selected = call("apps", select, Pictures::TextOnly).await?;
        *self = Self::default();
        self.observe(&selected.result);
        if !look || selected.paused || selected.result["isError"] == true {
            return Ok(selected);
        }
        let mut observe = json!({"consequence":"none"});
        if let Some(window) = window {
            observe["window"] = json!(window);
        }
        let reply = call("computer", observe, pictures).await?;
        self.observe(&reply.result);
        Ok(reply)
    }

    fn observe(&mut self, reply: &Value) {
        for text in blocks(reply).iter().filter_map(|b| b["text"].as_str()) {
            if let Some((app, pid)) = text
                .strip_prefix("Selected ")
                .and_then(|s| s.strip_suffix("). Observe it with computer({})."))
                .and_then(|s| s.rsplit_once(" (pid "))
            {
                *self = Self {
                    pid: pid.parse().ok(),
                    app: Some(app.into()),
                    ..Self::default()
                };
            }
            if let Some(windows) = text.strip_prefix("Windows: ") {
                self.windows = serde_json::from_str(windows).unwrap_or_default();
            }
        }
        if let Some(id) = reply["_meta"]["ai.cua/live"]["window"].as_u64() {
            self.view = reply["_meta"]["ai.cua/live"]["view"].as_u64();
            self.resize = None;
            self.window_id = Some(id);
            let id = id.to_string();
            self.window = self.windows[id.as_str()]["title"]
                .as_str()
                .unwrap_or(&id)
                .to_owned();
        }
    }
}

const MENU_NEEDS_FRONT: &str = "Nothing was done. Menus and right-clicks need this app in front. Select it with apps and focus:true, look again, then repeat the step. If the front was refused, use other controls or say what is missing.";

/// macOS refuses an app's menus behind other windows, and a context menu opened there can't be used or closed.
fn opens_menu(args: &Value) -> bool {
    args["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|step| step.get("menu").is_some() || step.get("right_click").is_some())
}

fn approved(answer: Option<bool>) -> Result<()> {
    match answer {
        Some(true) => Ok(()),
        Some(false) => bail!("No"),
        None => bail!("No answer"),
    }
}

#[cfg(any(test, target_os = "macos"))]
fn permission_notice(access: bool, capture: bool) -> Option<String> {
    let missing = match (access, capture) {
        (false, false) => "Accessibility and Screen Recording",
        (false, true) => "Accessibility",
        (true, false) => "Screen Recording",
        (true, true) => return None,
    };
    Some(format!(
        "Allow {missing} for the terminal app that started Fuigo in System Settings → Privacy & Security. Reopen the terminal if asked."
    ))
}

#[cfg(target_os = "macos")]
fn check_mac_permissions(actor: &SessionActor) {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    // SAFETY: These are the same prompt-free checks as /computer.
    let (access, capture) =
        unsafe { (AXIsProcessTrusted() != 0, CGPreflightScreenCaptureAccess()) };
    if let Some(notice) = permission_notice(access, capture) {
        actor.tell_config_notice(notice);
    }
}

impl SessionActor {
    fn pause_screen(&self, reason: &str) {
        let Some(screen) = &self.screen else { return };
        self.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice {
            message: format!("{reason} Screen control paused. Type to resume."),
        });
        screen.cancel.borrow().cancel();
        if let Some(tx) = screen.commands.as_ref().and_then(|tx| tx.upgrade()) {
            let _ = tx.send(SessionCommand::Cancel(crate::session::CancelOptions {
                trigger: Some(crate::session::CancelTrigger::Client(
                    "screen_paused".into(),
                )),
                ..Default::default()
            }));
        }
    }

    fn check_desktop_reply(&self, reply: &desktop::Reply) -> Result<()> {
        if reply.paused {
            self.pause_screen("You are using this window.");
            bail!("Screen control paused");
        }
        Ok(())
    }

    fn screen_pictures(&self) -> Pictures {
        if self.is_cursor_harness() {
            Pictures::TextOnly
        } else {
            Pictures::Automatic
        }
    }

    async fn screen_access<'a>(
        &self,
        call: &PreparedToolCall,
        provider: &'a str,
    ) -> Result<Access<'a>> {
        use fuigo_workspace::permission::types::EffectivePermissionMode as Mode;
        let kind = AccessKind::MCPTool {
            name: call.tool_name.clone(),
            input: call.parsed_args.clone(),
        };
        let forced = match self
            .permissions
            .configured_restriction(kind, self.session_info.cwd_path(), false)
            .await
        {
            Some(Decision::Reject(reason) | Decision::PolicyDeny(reason)) => bail!(reason),
            Some(Decision::Ask) => true,
            _ => false,
        };
        ensure!(self.local_screen().is_some(), "Screen control unavailable");
        let mode = self.permissions.effective_mode();
        let always = matches!(
            mode,
            Mode::Yolo | Mode::AlwaysAllow | Mode::AllowAll | Mode::BypassPermissions
        );
        Ok(Access {
            task_yes: false,
            mode: PermissionMode::from_yolo(always && !forced),
            can_ask: !self.attach_non_interactive.get() && mode != Mode::DontAsk,
            provider,
            app: "Browser",
            window: "unknown page",
            control: None,
        })
    }

    async fn screen_question(
        &self,
        id: &acp::ToolCallId,
        photos: &mut Photos,
        title: String,
    ) -> Result<Option<bool>> {
        use crate::session::pending_interaction::{PendingInteractionGuard, PendingKind};
        use agent_client_protocol::{PermissionOption, PermissionOptionKind as Kind};
        use fuigo_workspace::permission::types::EffectivePermissionMode;
        let screen = self.local_screen().context("Screen control unavailable")?;
        let correction = screen.correction.borrow().clone();
        let can_ask = || {
            !self.attach_non_interactive.get()
                && self.permissions.effective_mode() != EffectivePermissionMode::DontAsk
        };
        if !can_ask() {
            return Ok(None);
        }
        photos.save(self, "before", photos.last.as_deref()).await;
        photos.asked = true;
        let _pending = PendingInteractionGuard::new(
            self.pending_interactions.clone(),
            self.notifications.gateway.clone(),
            self.session_info.id.clone(),
            id.to_string(),
            PendingKind::Permission,
            Some("Screen access".into()),
        );
        let update = acp::ToolCallUpdate::new(
            id.clone(),
            acp::ToolCallUpdateFields::new().title(Some(title)),
        );
        let request = acp::RequestPermissionRequest::new(
            self.session_info.id.clone(),
            update,
            vec![
                PermissionOption::new("allow-once", "Yes".to_owned(), Kind::AllowOnce),
                PermissionOption::new("reject-once", "No".to_owned(), Kind::RejectOnce),
            ],
        )
        .meta(json!({"fuigo/screen":true}).as_object().cloned());
        let gateway = self.notifications.gateway.clone().with_tracing(false);
        let reply = tokio::select! {
            biased;
            _ = correction.cancelled() => bail!("No answer"),
            reply = gateway.request_permission(request) => reply,
        };
        let Ok(reply) = reply else { return Ok(None) };
        let acp::RequestPermissionOutcome::Selected(choice) = reply.outcome else {
            return Ok(None);
        };
        Ok(match choice.option_id.0.as_ref() {
            "allow-once" if self.local_screen().is_some() && can_ask() => Some(true),
            "reject-once" => {
                if let Some(message) = reply
                    .meta
                    .as_ref()
                    .and_then(|m| m.get("followup_message"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    screen.followup.set(Some(message.to_owned()));
                }
                Some(false)
            }
            _ => None,
        })
    }

    async fn launch_driver<D>(
        &self,
        install: Installation,
        start: impl AsyncFn(&Path) -> Result<D>,
    ) -> Result<(D, Running)> {
        match start(install.path()).await {
            Ok(driver) => Ok((driver, install.confirm()?)),
            Err(error) => {
                if self
                    .screen
                    .as_ref()
                    .is_some_and(|s| s.cancel.borrow().is_cancelled())
                {
                    return Err(error);
                }
                let (previous, notice) = install
                    .rollback(install::launch_error(&error))
                    .map_err(|_| error)?;
                self.tell_config_notice(notice.clone());
                let driver = previous.context(notice)?;
                Ok((start(driver.path()).await?, driver))
            }
        }
    }
}

fn site(address: &Value) -> Option<String> {
    let url = url::Url::parse(address.as_str()?).ok()?;
    url.host_str().map(String::from)
}

async fn current_site(web: &web::Web, limit: Duration) -> Result<Option<String>> {
    let name = "agent_browser_get_url";
    if !web.tools().iter().any(|t| t["name"] == name) {
        return Ok(None);
    }
    let args = json!({"consequence":"none"});
    let reply = tokio::time::timeout(limit, web.call(name, args, |_| async { Ok(()) }))
        .await
        .map_err(|_| {
            web.stop();
            anyhow::anyhow!("Browser address uncertain. The requested step did not run.")
        })??;
    if reply["isError"] == true {
        return Ok(None);
    }
    Ok(site(&reply["structuredContent"]["response"]["data"]["url"]))
}

const BROWSERS: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
];

#[cfg(any(windows, target_os = "macos"))]
fn browser_in(root: PathBuf) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let paths = BROWSERS.iter().filter_map(|path| {
        path.strip_prefix("/Applications/")
            .map(|app| root.join("Applications").join(app))
    });
    #[cfg(windows)]
    let paths = [
        root.join(r"Google\Chrome\Application\chrome.exe"),
        root.join(r"Microsoft\Edge\Application\msedge.exe"),
    ];
    paths.into_iter().find(|p| p.is_absolute() && p.is_file())
}

pub(crate) fn chrome() -> Result<PathBuf> {
    #[cfg(windows)]
    if let Some(path) = [
        "ProgramFiles",
        "ProgramW6432",
        "ProgramFiles(x86)",
        "LOCALAPPDATA",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .find_map(|dir| browser_in(dir.into()))
    {
        return Ok(path);
    }
    let browser = BROWSERS
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_absolute() && p.is_file());
    #[cfg(target_os = "macos")]
    let browser = browser.or_else(|| fuigo_dirs::home_dir().and_then(browser_in));
    browser.context("Install Chrome or Chromium in a standard location and try again.")
}

#[cfg(all(test, any(windows, target_os = "macos")))]
#[test]
fn finds_a_browser_installed_for_one_user() {
    let home = tempfile::tempdir().unwrap();
    #[cfg(target_os = "macos")]
    let browser = home
        .path()
        .join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
    #[cfg(windows)]
    let browser = home.path().join(r"Microsoft\Edge\Application\msedge.exe");
    std::fs::create_dir_all(browser.parent().unwrap()).unwrap();
    std::fs::write(&browser, b"browser").unwrap();
    assert_eq!(browser_in(home.path().into()), Some(browser));
}

impl Task {
    async fn discard_dead_browser(&mut self) -> Result<()> {
        if let Some(web) = &self.web
            && !web.alive()
        {
            let closed = web.close().await;
            self.web = None;
            self.web_driver = None;
            if closed.is_err() {
                self.browser_uncertain = true;
                bail!(
                    "Browser shutdown unconfirmed. Last action uncertain. Check before retrying."
                );
            }
        }
        Ok(())
    }

    async fn confirm_input(
        &mut self,
        actor: &SessionActor,
        id: &acp::ToolCallId,
        access: &Access<'_>,
    ) -> Result<()> {
        if access.mode.is_always_approve() {
            self.refreshed = true;
            return Ok(());
        }
        ensure!(
            access.can_ask,
            "Nobody is available to confirm that the mouse buttons and keys are free."
        );
        let question =
            "The last desktop action may not have ended. Are the mouse buttons and keys free?";
        let photos = &mut self.photos[0];
        approved(actor.screen_question(id, photos, question.into()).await?)?;
        self.uncertain = false;
        Ok(())
    }

    async fn take_screen_lock(
        &mut self,
        actor: &SessionActor,
        id: &acp::ToolCallId,
        access: &Access<'_>,
    ) -> Result<ScreenLock> {
        let mut lock = ScreenLock::take();
        if matches!(lock, Err(Taken::Unfinished)) {
            self.confirm_input(actor, id, access).await?;
            lock = ScreenLock::take_confirmed();
        }
        lock.map_err(|error| {
            let reason = match error {
                Taken::Held { by } => format!(
                    "Screen held by {}.",
                    by.as_deref().unwrap_or("another program")
                ),
                Taken::Refused(reason) => reason,
                Taken::Unfinished => "Last desktop action uncertain.".into(),
            };
            actor.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice {
                message: reason.clone(),
            });
            if self.recheck {
                actor.pause_screen("Could not regain the desktop.");
            }
            anyhow::anyhow!(reason)
        })
    }

    async fn stop_desktop(
        &mut self,
        starting: &Cell<bool>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        starting.set(true);
        let stopped = self.desktop.take().unwrap().close().await;
        starting.set(false);
        if !stopped.free {
            self.lock = None;
            self.uncertain = true;
            bail!("Last action uncertain. Check the screen.");
        }
        ensure!(!cancel.is_cancelled(), "Cancelled");
        Ok(())
    }

    async fn restart(
        &mut self,
        actor: &SessionActor,
        pid: Option<u64>,
        access: &Access<'_>,
        starting: &Cell<bool>,
        cancel: &CancellationToken,
    ) -> Result<Option<Value>> {
        let screen = actor.local_screen().context("Screen control unavailable")?;
        let driver = self
            .desktop_driver
            .as_ref()
            .context("Missing desktop driver")?;
        let dir = self
            .lock
            .as_ref()
            .context("Missing screen lock")?
            .scratch_dir();
        starting.set(true);
        let session =
            Session::start_cancellable(driver.path(), dir, self.in_front, cancel.clone()).await;
        starting.set(false);
        let session = session
            .inspect_err(|_| self.lock = None)
            .context("Could not restart desktop. Last action uncertain.")?;
        let session = self
            .desktop
            .insert(session.with_target(&self.desktop_target));
        self.refreshed = true;
        let Some(pid) = pid else { return Ok(None) };
        let fresh = self
            .target
            .reselect(
                session.desktop(),
                pid,
                access,
                screen.has("computer"),
                actor.screen_pictures(),
            )
            .await
            .context("Could not refresh desktop. Last action uncertain.")?;
        actor.check_desktop_reply(&fresh)?;
        self.photos[0].view(actor, &fresh.result, &fresh.held).await;
        Ok(Some(fresh.result))
    }

    async fn check_turn(
        &mut self,
        actor: &SessionActor,
        id: &acp::ToolCallId,
        access: &Access<'_>,
        starting: &Cell<bool>,
        cancel: &CancellationToken,
    ) -> Result<Option<Value>> {
        if let Some(answer) = self.continuation {
            approved(answer)?;
        }
        if std::mem::replace(&mut self.counted, true) {
            ensure!(!self.recheck, "Skipped. Check the previous window first.");
            return Ok(None);
        }
        let ask = self.turns == 120 && access.can_ask && !access.mode.is_always_approve();
        if !ask && !self.recheck {
            self.turns += 1;
            return Ok(None);
        }
        if self.desktop.is_some() {
            self.stop_desktop(starting, cancel).await?;
            self.lock = None;
        }
        if ask {
            let question = format!(
                "Continue screen control for this task after 120 turns? Screen content goes to {}.",
                access.provider
            );
            let answer = actor
                .screen_question(id, &mut self.photos[self.source], question)
                .await?;
            self.turns += 1;
            self.continuation = Some(answer);
            approved(answer)?;
            self.recheck = self.desktop_driver.is_some();
        }
        if !self.recheck {
            return Ok(None);
        }
        ensure!(!cancel.is_cancelled(), "Cancelled");
        self.lock = Some(self.take_screen_lock(actor, id, access).await?);
        let previous = std::mem::take(&mut self.target);
        let resumed = self
            .restart(actor, previous.pid, access, starting, cancel)
            .await
            .inspect_err(|_| {
                if !cancel.is_cancelled() {
                    actor.pause_screen("Could not check the previous window.");
                }
            })?;
        let Some(mut view) = resumed else {
            self.recheck = false;
            return Ok(None);
        };
        if !previous.same_window(&self.target) || view["isError"] == true {
            self.confirm_window(actor, id, previous).await?;
        }
        self.recheck = false;
        view["isError"] = json!(true);
        view["content"].as_array_mut().context("Missing fresh view")?.insert(
            0, json!({"type":"text","text":"Screen resumed. The requested action did not run. Check this fresh view."}),
        );
        Ok(Some(view))
    }

    async fn confirm_window(
        &mut self,
        actor: &SessionActor,
        id: &acp::ToolCallId,
        previous: Target,
    ) -> Result<()> {
        let question = format!(
            "The previous window could not be verified. Continue with {} · {}?",
            self.target.app.as_deref().unwrap_or("Desktop"),
            self.target.window
        );
        let answer = actor
            .screen_question(id, &mut self.photos[0], question)
            .await
            .inspect_err(|_| self.target = previous)?;
        self.continuation = Some(answer);
        approved(answer)
    }

    fn front_allowed(&self, access: &Access<'_>) -> bool {
        self.front
            .unwrap_or_else(|| access.mode.is_always_approve() || !access.can_ask)
    }

    async fn lend_front(
        &mut self,
        actor: &SessionActor,
        id: &acp::ToolCallId,
        access: &Access<'_>,
        app: &str,
    ) -> Result<()> {
        if self.front.is_none() && !self.front_allowed(access) {
            self.target.view = None;
            let question = format!(
                "Let Fuigo bring {app} to the front and use your pointer and keyboard?\nThis lasts for the rest of the task in every app you allow. What you type can mix with its input. Fuigo can touch and show what lies over the window."
            );
            self.front = Some(
                actor
                    .screen_question(id, &mut self.photos[0], question)
                    .await?
                    == Some(true),
            );
        }
        ensure!(self.front_allowed(access), "Stay behind or stop.");
        Ok(())
    }

    async fn authorize<'a>(
        &mut self,
        actor: &SessionActor,
        call: &PreparedToolCall,
        provider: &'a str,
    ) -> Result<Access<'a>> {
        let mut access = actor.screen_access(call, provider).await?;
        let browser = call.tool_name.starts_with("agent_browser_");
        if !access.mode.is_always_approve()
            && (!access.can_ask || browser && self.browser_approval.is_none())
        {
            let id = &call.tool_call_id;
            match desktop::permission(&access, "none") {
                desktop::Decision::Ask(_) => {
                    let card = format!(
                        "Use the clean browser for this task? Screen content goes to {provider}."
                    );
                    let photos = &mut self.photos[1];
                    self.browser_approval = Some(actor.screen_question(id, photos, card).await?);
                }
                desktop::Decision::Refuse(reason) => {
                    let update = acp::ToolCallUpdate::new(
                        id.clone(),
                        acp::ToolCallUpdateFields::new().title(Some("Screen access".into())),
                    );
                    let kind = AccessKind::MCPTool {
                        name: call.tool_name.clone(),
                        input: call.parsed_args.clone(),
                    };
                    let mut request = PermissionRequest::new(kind, update);
                    request.session_id = Some(actor.session_id_string());
                    use fuigo_workspace::permission::types::{PromptHook, PromptHookAnswer};
                    let refuse = move || -> futures::future::LocalBoxFuture<'static, Option<PromptHookAnswer>> {
                        Box::pin(async move { Some(PromptHookAnswer::Deny(reason.to_owned())) })
                    };
                    request.prompt_hook = Some(PromptHook(Arc::new(refuse)));
                    let resolution = actor.permissions.request(request).await;
                    ensure!(
                        resolution.decision == Decision::Allow
                            && !resolution.approved_without_grant(),
                        reason
                    );
                }
                desktop::Decision::Go => {}
            }
        }
        if browser && let Some(answer) = self.browser_approval {
            approved(answer)?;
        }
        access.task_yes = true;
        Ok(access)
    }

    async fn run(
        &mut self,
        actor: &SessionActor,
        call: &PreparedToolCall,
        cancel: &CancellationToken,
        correction: &CancellationToken,
        starting: &Cell<bool>,
    ) -> Result<Value> {
        const CORRECTED: &str = "Skipped after a user correction.";
        if crate::util::config::follow_up_steer_enabled().await {
            actor.promote_queued_as_interjections().await;
        }
        ensure!(!correction.is_cancelled(), CORRECTED);
        ensure!(
            !self.refreshed,
            "Skipped. Check the fresh view before continuing."
        );
        let id = &call.tool_call_id;
        let name = call.tool_name.as_str();
        let mut args = call.parsed_args.clone();
        let words = match &args["consequence"] {
            Value::Null if name.starts_with("agent_browser_") && !web::can_act(name) => "none",
            given => given.as_str().unwrap_or_default(),
        };
        desktop::check_consequence(words)?;
        let config = actor.chat_state_handle.get_sampling_config().await;
        let config = config.context("Missing model configuration")?;
        let provider = url::Url::parse(&config.base_url)?;
        let provider = provider.host_str().context("Missing model provider")?;
        let web_tool = name.strip_prefix("agent_browser_");
        let access = actor.screen_access(call, provider).await?;
        if web_tool.is_some()
            && let Some(answer) = self.browser_approval
        {
            approved(answer)?;
        }
        let shown = std::mem::replace(&mut self.source, usize::from(web_tool.is_some()));
        if self.in_front && !self.front_allowed(&access) {
            self.in_front = false;
            self.target = Target::default();
            if self.desktop.is_some() {
                self.stop_desktop(starting, cancel).await?;
                self.restart(actor, None, &access, starting, cancel).await?;
                self.refreshed = false;
            }
        }
        let resumed = self
            .check_turn(actor, id, &access, starting, cancel)
            .await?;
        if let Some(view) = resumed {
            return Ok(view);
        }
        ensure!(!correction.is_cancelled(), CORRECTED);
        let (missing, release) = if web_tool.is_some() {
            self.discard_dead_browser().await?;
            (self.web.is_none(), install::browser())
        } else {
            if let Some(dead) = self.desktop.take_if(|session| session.exited()) {
                starting.set(true);
                self.uncertain |= !dead.close().await.certain;
                starting.set(false);
                self.lock = None;
                self.desktop_driver = None;
                ensure!(!cancel.is_cancelled(), "Cancelled");
            }
            (self.desktop.is_none(), install::desktop())
        };
        let chrome = (missing && web_tool.is_some())
            .then(chrome)
            .transpose()
            // Without a browser the desktop view stays the last one.
            .inspect_err(|_| self.source = shown)?;
        if missing && release.status()? == install::Status::Missing {
            ensure!(
                access.can_ask,
                "Install the driver in an interactive session first."
            );
            let download = &mut self.downloads[self.source];
            if download.is_none() {
                let question = release.download_question()?;
                let photos = &mut self.photos[self.source];
                *download = Some(actor.screen_question(id, photos, question).await?);
            }
            approved((*download).flatten())?;
        }
        if missing {
            ensure!(!correction.is_cancelled(), CORRECTED);
            self.authorize(actor, call, provider).await?;
            ensure!(!correction.is_cancelled(), CORRECTED);
            let stop = cancel.clone();
            let install =
                tokio::task::spawn_blocking(move || release.fetch_cancellable(stop)).await??;
            ensure!(!cancel.is_cancelled(), "Cancelled");
            ensure!(!correction.is_cancelled(), CORRECTED);
            if let Some(browser) = chrome {
                starting.set(true);
                let (web, driver) = actor
                    .launch_driver(install, async |path| {
                        web::Web::start(path, &browser, desktop::consequence(), cancel.clone())
                            .await
                    })
                    .await?;
                self.web_driver = Some(driver);
                self.web = Some(web);
            } else {
                let access = actor.screen_access(call, provider).await?;
                let lock = self.take_screen_lock(actor, id, &access).await?;
                ensure!(
                    !self.refreshed,
                    "Last desktop action uncertain. Look at the screen first."
                );
                actor.local_screen().context("Screen control unavailable")?;
                self.target = Target::default();
                starting.set(true);
                #[cfg(target_os = "macos")]
                check_mac_permissions(actor);
                let front = self.in_front;
                let (session, driver) = actor
                    .launch_driver(install, async |path| {
                        Session::start_cancellable(path, lock.scratch_dir(), front, cancel.clone())
                            .await
                    })
                    .await?;
                self.desktop_driver = Some(driver);
                self.lock = Some(lock);
                self.desktop = Some(session.with_target(&self.desktop_target));
            }
        }
        starting.set(false);
        ensure!(!cancel.is_cancelled(), "Cancelled");
        let mut access = self.authorize(actor, call, provider).await?;
        ensure!(!cancel.is_cancelled(), "Cancelled");
        ensure!(!correction.is_cancelled(), CORRECTED);
        if let Some(tool) = web_tool {
            let web = self.web.as_ref().unwrap();
            let url = site(&args["url"]).unwrap_or_default();
            access.control = call.parsed_args["selector"].as_str();
            let photos = &mut self.photos[1];
            let limit = Duration::from_millis(args["timeoutMs"].as_u64().unwrap_or(120_000));
            let admitted = &CancellationToken::new();
            let previous_uncertainty = self.browser_uncertain;
            let browser_uncertain = &mut self.browser_uncertain;
            let run = web.call(name, args, |words| async move {
                let page = if words != "none"
                    && access.can_ask
                    && !access.mode.is_always_approve()
                    && actor
                        .local_screen()
                        .is_some_and(|s| s.has("agent_browser_get_url"))
                {
                    current_site(web, limit).await?
                } else {
                    None
                };
                let access = Access {
                    window: page.as_deref().unwrap_or("unknown page"),
                    ..access
                };
                match desktop::permission(&access, &words) {
                    desktop::Decision::Ask(card) => {
                        approved(actor.screen_question(id, photos, card).await?)?
                    }
                    desktop::Decision::Refuse(reason) => bail!(reason),
                    desktop::Decision::Go => {}
                }
                // Cancellation can drop this future after dispatch, before any result is returned.
                *browser_uncertain = true;
                admitted.cancel();
                Ok(())
            });
            let result = tokio::select! {
                biased;
                _ = correction.cancelled() => {
                    ensure!(admitted.is_cancelled(), "No answer");
                    bail!("Browser action uncertain. It may still be running. Check before retrying.");
                }
                result = run => result,
                _ = async { admitted.cancelled().await; sleep(limit).await } => {
                    web.stop();
                    Err(anyhow::anyhow!("Browser action uncertain. Check before retrying."))
                }
            };
            if result.is_ok() {
                self.browser_uncertain = previous_uncertainty;
            }
            self.discard_dead_browser().await?;
            let reply = result?;
            let photos = &mut self.photos[1];
            let navigation = matches!(
                tool,
                "open" | "tab_new" | "tab_switch" | "back" | "forward" | "tab_close"
            );
            if navigation && reply["isError"] != true {
                photos.opened(actor, &url).await;
            }
            photos.view(actor, &reply, &[]).await;
            return Ok(reply);
        }
        let selection = name == "apps"
            && (!call.parsed_args["select"].is_null() || !call.parsed_args["launch"].is_null());
        if selection && args["focus"] == true && !self.in_front {
            if self.front.is_some() {
                self.target.view = None;
                bail!("Stay behind or stop.");
            }
            let photos = &mut self.photos[0];
            let app = self
                .desktop
                .as_ref()
                .unwrap()
                .desktop()
                .approve_focus(&args, &access, async |card| {
                    actor
                        .screen_question(id, photos, card)
                        .await
                        .unwrap_or(None)
                })
                .await
                .inspect_err(|_| self.target.view = None)?;
            if let Some(app) = app {
                self.lend_front(actor, id, &access, &app).await?;
                ensure!(!correction.is_cancelled(), CORRECTED);
                self.stop_desktop(starting, cancel).await?;
                self.target = Target::default();
                self.in_front = true;
                self.restart(actor, None, &access, starting, cancel).await?;
                self.refreshed = false;
            }
        }
        if selection {
            self.target.view = None;
        }
        let session = self.desktop.as_ref().unwrap();
        if name == "computer" {
            if cfg!(target_os = "macos") && !self.in_front && opens_menu(&args) {
                bail!(MENU_NEEDS_FRONT);
            }
            self.target.prepare_input(&mut args)?;
        }
        let control = call.parsed_args["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .flat_map(|action| action.values())
            .find_map(|target| target["name"].as_str());
        let mut action = Access {
            app: self.target.app.as_deref().unwrap_or("Desktop"),
            window: &self.target.window,
            control,
            ..access
        };
        let photos = &mut self.photos[0];
        let asking = Cell::new(false);
        let result = tokio::select! {
            biased;
            _ = correction.cancelled() => None,
            result = session.desktop().call(name, args, &mut action,
                async |card| {
                    asking.set(true);
                    let answer = actor.screen_question(id, photos, card).await.unwrap_or(None);
                    asking.set(false);
                    answer
                }, actor.screen_pictures()) => Some(result?),
        };
        ensure!(!asking.get(), "No answer");
        let corrected = result.is_none();
        let mut reply = Value::Null;
        if let Some(result) = result {
            actor.check_desktop_reply(&result)?;
            reply = result.result;
            let unseen = self.target.view.is_none();
            self.target.observe(&reply);
            // View numbers restart with each driver, so an action planned before this view could still match it.
            self.refreshed |= unseen && self.target.view.is_some();
            if selection && reply["isError"] != true {
                photos
                    .opened(actor, self.target.app.as_deref().unwrap_or("Desktop"))
                    .await;
            }
            photos.view(actor, &reply, &result.held).await;
        }
        if corrected {
            self.stop_desktop(starting, cancel).await?;
            reply = self.restart(actor, self.target.pid, &access, starting, cancel).await?
                .context("User correction. Last action uncertain. Select a program and check the screen.")?;
            let notice =
                "User correction. Last action uncertain. Check the fresh view before continuing.";
            reply["isError"] = json!(true);
            reply["content"]
                .as_array_mut()
                .context("Missing view. Last action uncertain.")?
                .insert(0, json!({"type":"text","text":notice}));
        }
        Ok(reply)
    }
}

impl Screen {
    pub(super) async fn call(
        &self,
        actor: &SessionActor,
        call: &PreparedToolCall,
    ) -> ToolRunResult {
        let cancel = self.cancel.borrow().clone();
        let mut task = self.task.lock().await;
        self.followup.set(None);
        {
            let mut screen = actor.notifications.client_caps.screen.lock();
            if screen.detached {
                cancel.cancel();
            } else {
                screen.active = Some(cancel.clone());
            }
        }
        let starting = Cell::new(false);
        let reply = {
            let correction = self.correction.borrow().clone();
            let run = task.run(actor, call, &cancel, &correction, &starting);
            tokio::pin!(run);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // Wait for driver cleanup before releasing the lock.
                    if starting.get() {
                        let _ = run.await;
                    }
                    None
                }
                reply = &mut run => (!cancel.is_cancelled()).then_some(reply),
            }
        };
        if starting.get() && cancel.is_cancelled() {
            task.uncertain = true;
        }
        #[cfg(target_os = "macos")]
        if task.source == 0
            && task.desktop.is_some()
            && reply
                .as_ref()
                .is_some_and(|r| r.as_ref().map_or(true, |v| v["isError"] == true))
        {
            check_mac_permissions(actor);
        }
        if let Some(stopped) = task.desktop.take_if(|session| session.is_stopped()) {
            task.uncertain |= !stopped.close().await.certain;
            task.lock = None;
            task.desktop_driver = None;
            task.refreshed = true;
        }
        let source = task.source;
        if reply.is_some() && std::mem::take(&mut task.photos[source].asked) {
            task.photos[source].save(actor, "after", None).await;
        }
        if matches!(task.continuation, Some(None | Some(false)))
            && (task.desktop_driver.is_some() || task.desktop.is_some() || task.web.is_some())
        {
            let continuation = task.continuation;
            actor
                .close_screen_task(std::future::ready(std::mem::take(&mut *task)), false)
                .await;
            task.continuation = continuation;
        } else if matches!(task.browser_approval, Some(None | Some(false))) {
            if task.web.is_some() {
                let browser = Task {
                    web: task.web.take(),
                    web_driver: task.web_driver.take(),
                    browser_uncertain: std::mem::take(&mut task.browser_uncertain),
                    photos: [Photos::default(), std::mem::take(&mut task.photos[1])],
                    source: 1,
                    ..Task::default()
                };
                actor
                    .close_screen_task(std::future::ready(browser), false)
                    .await;
            }
            task.source = 0;
        }
        if task.desktop.is_none() && task.web.is_none() && task.browser_approval != Some(Some(true))
        {
            actor.notifications.client_caps.screen.lock().active = None;
        }
        drop(task);
        let reply = match reply {
            Some(reply) => reply,
            None if actor.notifications.client_caps.screen.lock().detached => Err(anyhow::anyhow!(
                "Screen disconnected. Last action uncertain."
            )),
            None if actor.host_controls_screen() => Err(anyhow::anyhow!(
                "Screen handed to host. Last action uncertain."
            )),
            None => return std::future::pending().await,
        };
        let screen_content = reply.is_ok();
        let (failed, text) = match reply {
            Err(error) => (true, error.to_string()),
            Ok(reply) => {
                let text = blocks(&reply)
                    .iter()
                    .filter_map(|block| {
                        if block["type"] == "image" {
                            return Some(format!(
                                "data:{};base64,{}",
                                block["mimeType"].as_str()?,
                                block["data"].as_str()?
                            ));
                        }
                        block["text"].as_str().map(String::from)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (reply["isError"] == true, text)
            }
        };
        let output = if failed {
            MCPOutput::errored
        } else {
            MCPOutput::okay_output
        };
        let mut output = output(call.tool_name.clone(), "screen".into(), text);
        output.screen_content = screen_content;
        let output = ToolsToolOutput::MCP(output);
        let cap = McpTruncateContext::from_resources(
            &actor.tool_bridge_handle().toolset().resources,
            &call.call_id,
            &call.tool_name,
        )
        .await;
        let output = truncate_tool_output(output, &cap).await;
        ToolRunResult {
            prompt_text: output.to_prompt_format(),
            output,
            effective_tool_name: None,
        }
    }
}

impl SessionActor {
    pub(super) async fn finish_screen(&self, cancelled: bool) {
        let Some(screen) = &self.screen else { return };
        self.notifications.client_caps.screen.lock().active = None;
        screen.cancel.borrow().cancel();
        self.close_screen_task(
            async { std::mem::take(&mut *screen.task.lock().await) },
            cancelled,
        )
        .await;
    }

    async fn close_screen_task(&self, task: impl Future<Output = Task>, cancelled: bool) {
        let finish = async {
            let mut task = task.await;
            let uncertain = task.uncertain || task.browser_uncertain;
            let photos = &task.photos[task.source];
            if task.desktop.is_none()
                && task.web.is_none()
                && photos.last.is_none()
                && !task.photos.iter().any(|view| view.first)
            {
                return uncertain.then_some(false);
            }
            if let Some(web) = &task.web {
                web.stop();
            }
            let (desktop, browser) = tokio::join!(
                async {
                    if let Some(session) = task.desktop.take() {
                        let _lock = task.lock.take();
                        session.close().await.certain
                    } else {
                        true
                    }
                },
                async {
                    match task.web.as_ref() {
                        Some(web) => web.close().await.is_ok(),
                        None => true,
                    }
                }
            );
            for view in &task.photos {
                if view.first {
                    view.save(self, "first", None).await;
                }
            }
            photos.save(self, "last", photos.last.as_deref()).await;
            Some(desktop && browser && !uncertain)
        };
        tokio::pin!(finish);
        let certain = tokio::select! {
            result = &mut finish => result,
            _ = sleep(Duration::from_secs(1)) => {
                self.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice { message: "Stopping".into() });
                finish.await
            }
        };
        let message = match certain {
            Some(true) if cancelled => "Stopped",
            Some(false) => "Last action uncertain. Check the screen before continuing.",
            _ => return,
        };
        self.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice {
            message: message.into(),
        });
    }
}

#[cfg(test)]
#[path = "screen_tests.rs"]
#[allow(
    clippy::disallowed_methods,
    reason = "Fake drivers and their state live in temporary folders, not in a session folder"
)]
mod tests;
