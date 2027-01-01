pub mod config;
pub mod focus;
pub mod hooks;
pub mod progress;
pub mod protocol;
pub mod sleep;
pub mod status;
pub mod title;
pub mod tmux;

use std::time::{Duration, Instant};

/// Ghostty resets the OSC 9;4 progress indicator after ~15 s of silence.
/// Re-send the sequence at this interval to keep it alive.
const PROGRESS_KEEPALIVE: Duration = Duration::from_secs(5);

pub use config::{
    NotificationCondition, NotificationConfig, NotificationEventKind, NotificationHook,
    NotificationMethod, TitleConfig, TitleItem,
};
pub use title::TitleState;

pub struct NotificationEvent {
    pub kind: NotificationEventKind,
    pub title: String,
    pub body: String,
    pub session_id: Option<String>,
}

/// The configured hooks that fire for `kind`. An empty `events` list means every event; `only_unfocused` waits for the
/// user to be away.
fn matching_hooks<'a>(
    hooks: &'a [NotificationHook],
    kind: &NotificationEventKind,
    focused: bool,
) -> Vec<&'a NotificationHook> {
    hooks
        .iter()
        .filter(|h| {
            (h.events.is_empty() || h.events.contains(kind)) && !(h.only_unfocused && focused)
        })
        .collect()
}

pub struct NotificationService {
    config: NotificationConfig,
    pub focus_tracker: focus::FocusTracker,
    pub sleep_inhibitor: sleep::SleepInhibitor,
    title_manager: title::TitleManager,
    protocol: protocol::NotificationProtocol,
    terminal_ctx: &'static crate::terminal::TerminalContext,
    /// Whether the OSC 9;4 progress indicator is currently active.
    progress_active: bool,
    /// Last time the progress bar escape was emitted (keep-alive clock).
    progress_last_sent: Option<Instant>,
    /// The last OSC 7501 state reported; `None` until the first turn.
    status_sent: Option<status::ProgramStatus>,
    /// Whether we have already fired an `ApprovalRequired` terminal notification for the current batch of queued permissions.
    /// Set to `true` after the first notification; cleared via [`clear_permission_notification`] when the queue drains to empty.
    permission_notified: bool,
    /// The last key pressed in this terminal, in unix seconds: phone pushes wait while it is under 60 s old (REM/R5).
    last_key_unix: u64,
    /// Out-of-band escape queue for notification/title/progress escapes;
    /// see [`EscapeWriter`](crate::render::draw::EscapeWriter).
    escape_writer: crate::render::draw::EscapeWriter,
}

impl NotificationService {
    pub fn new(
        config: NotificationConfig,
        escape_writer: crate::render::draw::EscapeWriter,
    ) -> Self {
        let terminal_ctx = crate::terminal::terminal_context();
        let protocol = resolve_protocol(config.method, terminal_ctx);
        let focus_tracker = focus::FocusTracker::new(
            config.idle_threshold_secs,
            config.session_recap_threshold_secs,
        );
        let sleep_inhibitor = sleep::SleepInhibitor::new(config.sleep_prevention);
        let title_manager = title::TitleManager::new(&config.title);
        Self {
            config,
            focus_tracker,
            sleep_inhibitor,
            title_manager,
            protocol,
            terminal_ctx,
            progress_active: false,
            progress_last_sent: None,
            status_sent: None,
            permission_notified: false,
            last_key_unix: 0,
            escape_writer,
        }
    }

    pub fn config(&self) -> &NotificationConfig {
        &self.config
    }

    pub fn protocol(&self) -> protocol::NotificationProtocol {
        self.protocol
    }

    fn is_event_enabled(&self, kind: &NotificationEventKind) -> bool {
        self.config.events.contains(kind)
    }

    fn should_emit_terminal(&self) -> bool {
        match self.config.condition {
            NotificationCondition::Always => true,
            NotificationCondition::Unfocused => self.focus_tracker.should_notify(),
            NotificationCondition::Never => false,
        }
    }

    /// Fire a one-shot terminal notification (bell/OSC popup).
    ///
    /// These escape sequences deliberately bypass the frame pipeline and write directly to stderr.
    /// Unlike per-tick title/progress updates, notifications are rare, one-shot events (turn complete, agent error) that must reach the terminal now.
    /// Deferring them to the next draw frame would add up to 16ms latency, and the sequences are short enough not to garble interleaved frame data.
    ///
    /// For `ApprovalRequired` events, the caller must check [`should_suppress_permission_notification`] first.
    /// Call [`mark_permission_notified`] after a successful emit to avoid repeated bells during concurrent permission requests.
    pub fn notify(&self, event: NotificationEvent) {
        self.run_matching_hooks(&event);
        if !self.is_event_enabled(&event.kind) {
            return;
        }
        let protocol = if crate::app::current_screen_mode().is_reader() {
            if self.config.method != NotificationMethod::Bel {
                return;
            }
            protocol::NotificationProtocol::Bel
        } else {
            self.protocol
        };
        if self.should_emit_terminal() {
            protocol::emit_notification(
                protocol,
                &event.title,
                &event.body,
                self.terminal_ctx,
                &self.escape_writer,
            );
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::NotificationEmitted {
                protocol: self.protocol.as_str(),
                event_kind: event.kind.as_str(),
                was_focused: self.focus_tracker.is_focused(),
            });
        }
    }

    /// Run the user's `[[ui.notifications.hooks]]` for this event, in a trusted folder only (a hook command may come
    /// from a project config).
    fn run_matching_hooks(&self, event: &NotificationEvent) {
        if self.config.hooks.is_empty() {
            return;
        }
        let trusted = std::env::current_dir()
            .map(|dir| fuigo_tty_utils::repo_exec_allowed(&dir))
            .unwrap_or(false);
        if !trusted {
            return;
        }
        for hook in matching_hooks(
            &self.config.hooks,
            &event.kind,
            self.focus_tracker.is_focused(),
        ) {
            hooks::run_hook(hook, event);
        }
    }

    /// Flush the tab title and progress bar to the idle state through the writer queue.
    /// Call before `notify()` so Ghostty's notification popup picks up the updated (non-spinning) title instead of a stale "Responding" subtitle.
    pub fn flush_idle_state(&mut self, state: &title::TitleState<'_>) {
        if crate::app::current_screen_mode().is_reader() {
            return;
        }
        let mut buf = String::new();

        if self.config.title.enabled
            && let Some(esc) = self.title_manager.update(state)
        {
            buf.push_str(&esc);
        }

        if !state.is_busy {
            self.clear_progress_into(&mut buf);
        }
        self.report_status_into(state, &mut buf);

        self.escape_writer.emit(buf);
    }

    /// Build escape sequences to set the title and progress bar to idle without writing to stderr.
    /// The caller can route these through the frame pipeline (`pending_notification_escapes`) so they go through the writer thread.
    /// They are then ordered correctly relative to previous frames that may still carry the busy title.
    pub fn build_idle_escapes(&mut self, state: &title::TitleState<'_>) -> Option<String> {
        if crate::app::current_screen_mode().is_reader() {
            return None;
        }
        let mut buf = String::new();

        if self.config.title.enabled
            && let Some(esc) = self.title_manager.update(state)
        {
            buf.push_str(&esc);
        }

        if !state.is_busy {
            self.clear_progress_into(&mut buf);
        }
        self.report_status_into(state, &mut buf);

        if buf.is_empty() { None } else { Some(buf) }
    }

    /// Advance the tab title and progress bar state.
    ///
    /// Returns escape sequences to emit (title and progress) as a single `String`, or `None` if nothing changed.
    /// The caller should route these bytes through the frame pipeline's `post_flush_escapes`.
    pub fn on_tick(&mut self, state: &title::TitleState<'_>) -> Option<String> {
        if crate::app::current_screen_mode().is_reader() {
            return None;
        }
        let mut buf = String::new();

        if self.config.title.enabled
            && let Some(title_esc) = self.title_manager.update(state)
        {
            buf.push_str(&title_esc);
        }

        // Drive OSC 9;4 tab progress bar
        // Ghostty resets the indicator after ~15 s of silence, so we re-send it as a keep-alive
        if self.config.progress_bar {
            let should_be_active = state.is_busy;
            if should_be_active {
                let needs_emit = !self.progress_active
                    || self
                        .progress_last_sent
                        .is_none_or(|t| t.elapsed() >= PROGRESS_KEEPALIVE);
                if needs_emit {
                    if let Some(esc) = progress::build_progress_escape(
                        progress::ProgressState::Indeterminate,
                        self.terminal_ctx,
                    ) {
                        buf.push_str(&esc);
                    }
                    self.progress_active = true;
                    self.progress_last_sent = Some(Instant::now());
                }
            } else {
                self.clear_progress_into(&mut buf);
            }
        }
        self.report_status_into(state, &mut buf);

        if buf.is_empty() { None } else { Some(buf) }
    }

    pub fn shutdown(&mut self) {
        if crate::app::current_screen_mode().is_reader() {
            return;
        }
        // Reset the tab title back to "fuigo" so it doesn't linger on the last activity label after exit
        let mut buf = self.title_manager.reset();
        self.clear_progress_into(&mut buf);
        if self.status_sent.take().is_some()
            && let Some(esc) =
                status::build_status_escape(status::ProgramStatus::Clear, self.terminal_ctx)
        {
            buf.push_str(&esc);
        }
        self.escape_writer.emit(buf);
    }

    /// Report the OSC 7501 state when it changed. Nothing is sent before the first turn.
    fn report_status_into(&mut self, state: &title::TitleState<'_>, buf: &mut String) {
        if !self.config.progress_bar {
            return;
        }
        let status = if state.has_pending_permissions {
            status::ProgramStatus::Blocked
        } else if state.is_busy {
            status::ProgramStatus::Working
        } else if self.status_sent.is_some() {
            status::ProgramStatus::Done
        } else {
            return;
        };
        if self.status_sent.replace(status) == Some(status) {
            return;
        }
        if let Some(esc) = status::build_status_escape(status, self.terminal_ctx) {
            buf.push_str(&esc);
        }
    }

    /// Returns `true` if a terminal notification for `ApprovalRequired` has already been emitted and should not be repeated.
    pub fn should_suppress_permission_notification(&self) -> bool {
        self.permission_notified
    }

    /// Record that an `ApprovalRequired` notification has been emitted.
    pub fn mark_permission_notified(&mut self) {
        self.permission_notified = true;
    }

    /// A key was pressed in this terminal.
    pub fn note_key(&mut self) {
        self.last_key_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
    }

    pub fn last_key_unix(&self) -> u64 {
        self.last_key_unix
    }

    /// Reset the permission notification flag.
    /// Call this when the permission queue drains to empty.
    pub fn clear_permission_notification(&mut self) {
        self.permission_notified = false;
    }

    fn clear_progress_into(&mut self, buf: &mut String) {
        if !self.progress_active {
            return;
        }
        if let Some(esc) =
            progress::build_progress_escape(progress::ProgressState::Clear, self.terminal_ctx)
        {
            buf.push_str(&esc);
        }
        self.progress_active = false;
        self.progress_last_sent = None;
    }

    /// Whether the OSC 9;4 progress indicator is currently considered active.
    /// Test-only: production callers drive progress exclusively via [`Self::on_tick`] / [`Self::build_idle_escapes`] / [`Self::flush_idle_state`].
    #[cfg(test)]
    pub(crate) fn is_progress_active(&self) -> bool {
        self.progress_active
    }

    /// Test-only: production callers pass the live writer from
    /// [`TermWriter::escape_writer`](crate::render::draw::TermWriter::escape_writer).
    #[cfg(test)]
    fn new_for_test(config: NotificationConfig) -> Self {
        let terminal_ctx = crate::terminal::terminal_context();
        let focus_tracker = focus::FocusTracker::new(
            config.idle_threshold_secs,
            config.session_recap_threshold_secs,
        );
        let sleep_inhibitor = sleep::SleepInhibitor::new(config.sleep_prevention);
        let title_manager = title::TitleManager::new(&config.title);
        Self {
            config,
            focus_tracker,
            sleep_inhibitor,
            title_manager,
            protocol: protocol::NotificationProtocol::None,
            terminal_ctx,
            progress_active: false,
            progress_last_sent: None,
            status_sent: None,
            permission_notified: false,
            last_key_unix: 0,
            escape_writer: crate::render::draw::EscapeWriter::disconnected(),
        }
    }
}

fn resolve_protocol(
    method: NotificationMethod,
    ctx: &crate::terminal::TerminalContext,
) -> protocol::NotificationProtocol {
    match method {
        NotificationMethod::Auto => protocol::select_protocol(ctx),
        NotificationMethod::Osc9 => protocol::NotificationProtocol::Osc9,
        NotificationMethod::Osc99 => protocol::NotificationProtocol::Osc99,
        NotificationMethod::Osc777 => protocol::NotificationProtocol::Osc777,
        NotificationMethod::Bel => protocol::NotificationProtocol::Bel,
        NotificationMethod::None => protocol::NotificationProtocol::None,
    }
}

/// Load `NotificationConfig` from a raw TOML config value.
///
/// Looks for `[ui.notifications]`; falls back to defaults if absent or malformed.
pub fn load_notification_config(raw_config: &toml::Value) -> NotificationConfig {
    raw_config
        .get("ui")
        .and_then(|ui| ui.get("notifications"))
        .and_then(|n| toml::to_string(n).ok())
        .and_then(|s| toml::from_str(&s).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{TerminalContext, TerminalName};

    fn hook(events: Vec<NotificationEventKind>, only_unfocused: bool) -> NotificationHook {
        NotificationHook {
            command: "true".into(),
            events,
            only_unfocused,
            timeout_secs: 10,
        }
    }

    /// `[[ui.notifications.hooks]]` entries fire for their events; `only_unfocused` waits for the user to be away.
    #[test]
    fn hooks_match_by_event_and_focus() {
        let hooks = vec![
            hook(vec![NotificationEventKind::TurnComplete], true),
            hook(vec![], false),
        ];
        let kind = NotificationEventKind::TurnComplete;
        assert_eq!(matching_hooks(&hooks, &kind, true).len(), 1);
        assert_eq!(matching_hooks(&hooks, &kind, false).len(), 2);
        let other = NotificationEventKind::ApprovalRequired;
        assert_eq!(matching_hooks(&hooks, &other, false).len(), 1);
    }

    /// `notify` is where hooks run: the dead `run_hook` has a caller.
    #[test]
    fn notify_calls_the_matching_hooks() {
        let src = include_str!("mod.rs");
        let body = &src[src.find("pub fn notify(").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains("run_matching_hooks"));
    }

    /// Shutdown's title reset and progress clear ride the writer queue; nothing is written
    /// inline under the stderr lock (that deadlocks when the terminal stops reading).
    #[test]
    fn shutdown_resets_the_title_through_the_writer_queue() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut svc = NotificationService::new_for_test(NotificationConfig::default());
        svc.escape_writer =
            crate::render::draw::EscapeWriter::new(tx, crate::render::draw::WriterSync::new());
        svc.shutdown();
        let payload = rx.try_recv().expect("shutdown escapes queued");
        let text = String::from_utf8_lossy(payload.data()).into_owned();
        assert!(
            text.contains("fuigo"),
            "the title reset must be on the queue, got {text:?}"
        );
        assert!(rx.try_recv().is_err(), "one payload per shutdown");
    }

    #[test]
    fn resolve_protocol_auto_delegates_to_select() {
        let ctx = TerminalContext {
            brand: TerminalName::Kitty,
            ..Default::default()
        };
        assert_eq!(
            resolve_protocol(NotificationMethod::Auto, &ctx),
            protocol::NotificationProtocol::Osc99,
        );
    }

    #[test]
    fn resolve_protocol_explicit_overrides_auto_detection() {
        let ctx = TerminalContext {
            brand: TerminalName::Kitty,
            ..Default::default()
        };
        assert_eq!(
            resolve_protocol(NotificationMethod::Bel, &ctx),
            protocol::NotificationProtocol::Bel,
        );
    }

    #[test]
    fn resolve_protocol_all_explicit_methods() {
        let ctx = TerminalContext::default();
        let cases = [
            (
                NotificationMethod::Osc9,
                protocol::NotificationProtocol::Osc9,
            ),
            (
                NotificationMethod::Osc99,
                protocol::NotificationProtocol::Osc99,
            ),
            (
                NotificationMethod::Osc777,
                protocol::NotificationProtocol::Osc777,
            ),
            (NotificationMethod::Bel, protocol::NotificationProtocol::Bel),
            (
                NotificationMethod::None,
                protocol::NotificationProtocol::None,
            ),
        ];
        for (method, expected) in cases {
            assert_eq!(
                resolve_protocol(method, &ctx),
                expected,
                "mismatch for {method:?}"
            );
        }
    }

    #[test]
    fn is_event_enabled_filters_absent_kinds() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            events: vec![NotificationEventKind::TurnComplete],
            condition: NotificationCondition::Always,
            ..Default::default()
        });
        assert!(!svc.is_event_enabled(&NotificationEventKind::SessionReady));
        assert!(!svc.is_event_enabled(&NotificationEventKind::AgentError));
    }

    #[test]
    fn is_event_enabled_allows_present_kinds() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            events: vec![
                NotificationEventKind::TurnComplete,
                NotificationEventKind::AgentError,
            ],
            condition: NotificationCondition::Always,
            ..Default::default()
        });
        assert!(svc.is_event_enabled(&NotificationEventKind::TurnComplete));
        assert!(svc.is_event_enabled(&NotificationEventKind::AgentError));
    }

    #[test]
    fn should_emit_terminal_never_blocks() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            condition: NotificationCondition::Never,
            ..Default::default()
        });
        assert!(!svc.should_emit_terminal());
    }

    #[test]
    fn should_emit_terminal_always_fires_when_focused() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            condition: NotificationCondition::Always,
            ..Default::default()
        });
        assert!(svc.focus_tracker.is_focused());
        assert!(svc.should_emit_terminal());
    }

    #[test]
    fn should_emit_terminal_unfocused_blocks_when_focused() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            condition: NotificationCondition::Unfocused,
            idle_threshold_secs: 0,
            ..Default::default()
        });
        assert!(svc.focus_tracker.is_focused());
        assert!(!svc.should_emit_terminal());
    }

    #[test]
    fn should_emit_terminal_unfocused_fires_when_idle() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            condition: NotificationCondition::Unfocused,
            idle_threshold_secs: 0,
            ..Default::default()
        });
        svc.focus_tracker.on_focus_lost();
        assert!(svc.should_emit_terminal());
    }

    #[test]
    fn should_emit_terminal_unfocused_respects_idle_threshold() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            condition: NotificationCondition::Unfocused,
            idle_threshold_secs: 60,
            ..Default::default()
        });
        svc.focus_tracker.on_focus_lost();
        assert!(!svc.should_emit_terminal());
    }

    #[test]
    fn should_emit_terminal_refocus_stops_notifications() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            condition: NotificationCondition::Unfocused,
            idle_threshold_secs: 0,
            ..Default::default()
        });
        svc.focus_tracker.on_focus_lost();
        assert!(svc.should_emit_terminal());
        svc.focus_tracker.on_focus_gained();
        assert!(!svc.should_emit_terminal());
    }

    #[test]
    fn notify_no_panic_with_none_protocol() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            events: vec![NotificationEventKind::TurnComplete],
            condition: NotificationCondition::Always,
            ..Default::default()
        });
        svc.notify(NotificationEvent {
            kind: NotificationEventKind::TurnComplete,
            title: "Fuigo".into(),
            body: "Turn complete".into(),
            session_id: Some("test-session".into()),
        });
    }

    #[test]
    fn notify_skips_filtered_event() {
        let svc = NotificationService::new_for_test(NotificationConfig {
            events: vec![NotificationEventKind::TurnComplete],
            condition: NotificationCondition::Always,
            ..Default::default()
        });
        svc.notify(NotificationEvent {
            kind: NotificationEventKind::SessionReady,
            title: "Fuigo".into(),
            body: "Session ready".into(),
            session_id: None,
        });
    }

    #[test]
    fn load_parses_valid_ui_notifications() {
        let raw: toml::Value = toml::from_str(
            r#"
            [ui.notifications]
            method = "osc99"
            condition = "always"
            idle_threshold_secs = 15
            "#,
        )
        .unwrap();

        let config = load_notification_config(&raw);
        assert_eq!(config.method, NotificationMethod::Osc99);
        assert_eq!(config.condition, NotificationCondition::Always);
        assert_eq!(config.idle_threshold_secs, 15);
    }

    #[test]
    fn load_returns_defaults_when_ui_key_missing() {
        let raw: toml::Value = toml::from_str("[other]\nkey = 1\n").unwrap();
        assert_eq!(
            load_notification_config(&raw),
            NotificationConfig::default()
        );
    }

    #[test]
    fn load_returns_defaults_when_notifications_key_missing() {
        let raw: toml::Value = toml::from_str("[ui]\ntheme = \"dark\"\n").unwrap();
        assert_eq!(
            load_notification_config(&raw),
            NotificationConfig::default()
        );
    }

    #[test]
    fn load_returns_defaults_for_malformed_notifications() {
        let raw: toml::Value = toml::from_str("[ui]\nnotifications = \"not-a-table\"\n").unwrap();
        assert_eq!(
            load_notification_config(&raw),
            NotificationConfig::default()
        );
    }

    #[test]
    fn load_returns_defaults_for_empty_config() {
        let raw: toml::Value = toml::from_str("").unwrap();
        assert_eq!(
            load_notification_config(&raw),
            NotificationConfig::default()
        );
    }

    // --- Progress bar (OSC 9;4) tests ---

    fn make_title_state(is_busy: bool) -> title::TitleState<'static> {
        title::TitleState {
            session_name: None,
            model: None,
            activity: None,
            has_pending_permissions: false,
            cwd: None,
            turn_elapsed: None,
            is_busy,
            focused: true,
        }
    }

    #[test]
    fn progress_activates_when_busy_without_activity() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });
        assert!(!svc.is_progress_active());
        svc.on_tick(&make_title_state(true));
        assert!(svc.is_progress_active());
    }

    #[test]
    fn progress_clears_when_idle_after_busy() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });
        svc.on_tick(&make_title_state(true));
        assert!(svc.is_progress_active());

        svc.on_tick(&make_title_state(false));
        assert!(!svc.is_progress_active());
    }

    #[test]
    fn progress_deduplicates_repeated_busy_ticks() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });
        // Multiple busy ticks should not change the flag after the first.
        svc.on_tick(&make_title_state(true));
        assert!(svc.is_progress_active());
        svc.on_tick(&make_title_state(true));
        assert!(svc.is_progress_active());
    }

    #[test]
    fn progress_deduplicates_repeated_idle_ticks() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });
        // Multiple idle ticks: progress_active stays false.
        svc.on_tick(&make_title_state(false));
        assert!(!svc.is_progress_active());
        svc.on_tick(&make_title_state(false));
        assert!(!svc.is_progress_active());
    }

    #[test]
    fn progress_keepalive_re_emits_after_interval() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });

        // Activate the progress bar.
        let _result = svc.on_tick(&make_title_state(true));
        assert!(svc.is_progress_active());
        // First tick should produce output (the indeterminate sequence).
        // (build_progress_escape returns None for unsupported brands, but the flag still flips; the test verifies the timing logic.)
        let first_sent = svc.progress_last_sent;
        assert!(first_sent.is_some());

        // Immediately following ticks should NOT refresh (interval not elapsed).
        let _result = svc.on_tick(&make_title_state(true));
        assert_eq!(svc.progress_last_sent, first_sent);

        // Simulate the keep-alive interval elapsing.
        svc.progress_last_sent =
            Some(Instant::now() - PROGRESS_KEEPALIVE - std::time::Duration::from_millis(1));
        svc.on_tick(&make_title_state(true));
        assert!(svc.progress_last_sent.unwrap() > first_sent.unwrap());
    }

    #[test]
    fn progress_keepalive_clears_timestamp_on_idle() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });
        svc.on_tick(&make_title_state(true));
        assert!(svc.progress_last_sent.is_some());

        svc.on_tick(&make_title_state(false));
        assert!(!svc.is_progress_active());
        assert!(svc.progress_last_sent.is_none());
    }

    #[test]
    fn progress_disabled_when_config_off() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: false,
            ..Default::default()
        });
        svc.on_tick(&make_title_state(true));
        assert!(!svc.is_progress_active());
    }

    #[test]
    fn shutdown_clears_active_progress() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });
        svc.on_tick(&make_title_state(true));
        assert!(svc.is_progress_active());

        svc.shutdown();
        assert!(!svc.is_progress_active());
    }

    #[test]
    fn flush_idle_state_clears_progress_and_title() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });

        // Activate progress bar.
        svc.on_tick(&make_title_state(true));
        assert!(svc.is_progress_active());
        assert!(svc.progress_last_sent.is_some());

        // Flushing with is_busy=false should clear both.
        svc.flush_idle_state(&make_title_state(false));
        assert!(!svc.is_progress_active());
        assert!(svc.progress_last_sent.is_none());
    }

    #[test]
    fn flush_idle_state_noop_when_already_idle() {
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });
        // Never activated: flush should not panic or change state
        svc.flush_idle_state(&make_title_state(false));
        assert!(!svc.is_progress_active());
    }

    // --- Permission notification rate-limiting tests ---

    #[test]
    fn permission_suppression_lifecycle() {
        let mut svc = NotificationService::new_for_test(NotificationConfig::default());

        // Initially not suppressed: first permission should fire
        assert!(!svc.should_suppress_permission_notification());

        // After marking, subsequent notifications are suppressed.
        svc.mark_permission_notified();
        assert!(svc.should_suppress_permission_notification());

        // Clearing (queue drained) allows the next batch to fire.
        svc.clear_permission_notification();
        assert!(!svc.should_suppress_permission_notification());
    }

    #[test]
    fn notify_with_suppression_still_allows_non_permission_events() {
        // Even when permission notifications are suppressed, other event kinds (e.g. TurnComplete) must still fire through notify().
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            events: vec![
                NotificationEventKind::TurnComplete,
                NotificationEventKind::ApprovalRequired,
            ],
            condition: NotificationCondition::Always,
            ..Default::default()
        });
        svc.mark_permission_notified();

        // TurnComplete should not panic: suppression is only a flag the *caller* checks before calling notify(), not enforced inside notify() itself
        // This verifies the protocol=None path doesn't crash regardless of suppression state
        svc.notify(NotificationEvent {
            kind: NotificationEventKind::TurnComplete,
            title: "Fuigo".into(),
            body: "Done".into(),
            session_id: None,
        });
    }

    // --- Program status (OSC 7501) tests ---

    /// The OSC 7501 reports in `escapes`, in order.
    fn reports(escapes: Option<String>) -> Vec<String> {
        escapes
            .unwrap_or_default()
            .split("\x1b]7501;")
            .skip(1)
            .map(|rest| rest.split('\x07').next().unwrap_or_default().to_owned())
            .collect()
    }

    /// W-TUI-107: a turn start, a card and a turn end each report once, and quitting clears the record.
    #[test]
    fn status_reports_each_state_change_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut svc = NotificationService::new_for_test(NotificationConfig {
            progress_bar: true,
            ..Default::default()
        });
        svc.escape_writer =
            crate::render::draw::EscapeWriter::new(tx, crate::render::draw::WriterSync::new());
        svc.terminal_ctx = Box::leak(Box::new(TerminalContext {
            brand: TerminalName::Ghostty,
            ..Default::default()
        }));
        let card = title::TitleState {
            has_pending_permissions: true,
            ..make_title_state(true)
        };
        assert!(reports(svc.on_tick(&make_title_state(false))).is_empty());
        for (state, want) in [
            (make_title_state(true), "state=working:app=fuigo"),
            (card, "state=blocked:kind=permission:app=fuigo"),
            (make_title_state(true), "state=working:app=fuigo"),
        ] {
            assert_eq!(reports(svc.on_tick(&state)), [want]);
            assert!(reports(svc.on_tick(&state)).is_empty(), "only on change");
        }
        // The turn-end path builds its escapes before the next tick; the tick must not repeat them
        let end = make_title_state(false);
        assert_eq!(
            reports(svc.build_idle_escapes(&end)),
            ["state=done:app=fuigo"]
        );
        assert!(reports(svc.on_tick(&end)).is_empty());
        svc.shutdown();
        let payload = rx.try_recv().expect("shutdown escapes queued");
        let text = String::from_utf8_lossy(payload.data()).into_owned();
        assert_eq!(reports(Some(text)), ["state=clear"]);
    }

    /// W-TUI-107: the OSC 9;4 gate applies, and tmux gets the passthrough envelope.
    #[test]
    fn status_is_gated_and_wrapped_like_progress() {
        use crate::terminal::MultiplexerKind;
        let mut ctx = TerminalContext {
            brand: TerminalName::AppleTerminal,
            ..Default::default()
        };
        let build = |ctx: &_| status::build_status_escape(status::ProgramStatus::Working, ctx);
        assert_eq!(build(&ctx), None);
        ctx.brand = TerminalName::Ghostty;
        ctx.multiplexer = MultiplexerKind::Tmux;
        ctx.tmux_version = Some("tmux 3.4".into());
        assert_eq!(
            build(&ctx).as_deref(),
            Some("\x1bPtmux;\x1b\x1b]7501;state=working:app=fuigo\x07\x1b\\")
        );
    }
}
