//! Application entry point and terminal management.
//!
//! Submodule overview:
//! - [`actions`] — Action, Effect, TaskResult enums
//! - [`agent`] — AgentSession, AgentId, TurnState (business types)
//! - [`agent_view`] — AgentView (per-agent view-model: input + draw)
//! - [`app_view`] — AppView (root component: input routing + draw)
//! - [`dispatch`] — Action → state mutation + Vec<Effect> (sync, testable)
//! - [`effects`] — Effect → async task spawning
//! - [`acp_handler`] — ACP notification routing
//! - [`event_loop`] — biased tokio::select! loop
pub mod actions;
pub mod agent;
pub mod agent_view;
pub mod app_view;
pub mod bundle;
pub(crate) mod cancel_latency;
pub mod cli;
pub mod consent;
/// The unauthenticated welcome menu, shared by renderer and dispatcher.
pub mod default_check;
pub mod pending_menu;
pub use crate::link_opener;
use fuigo_telemetry::region;
use fuigo_telemetry::region::Parent;
/// Off-thread full-file syntax highlight upgrade for edit diffs.
pub mod edit_highlight_worker;
/// Off-thread Mermaid diagram render worker (out of process) + per-session cache.
pub mod mermaid_worker;
pub use fuigo_prompt_queue as prompt_queue;
mod acp_handler;
mod connect_timeout;
mod csi_filter;
mod dispatch;
/// Display-refresh probe + motion cadence + terminal telemetry at startup.
mod display_refresh_startup;
mod effects;
#[cfg(test)]
pub(crate) use effects::fetch_working_diff;
pub(crate) mod error_display;
pub(crate) mod prompt_ack;
pub mod roster;
pub mod session_startup;
pub(crate) mod session_title_resolve;
pub mod status_blocks;
pub(crate) mod status_line;
mod status_line_policy;
pub mod subagent;
pub mod subscription;
mod x10_filter;
pub(crate) use dispatch::submit_voice_turn;
pub(crate) use dispatch::{
    answer_front_permission, cancel_session, create_session_from, enqueue_user_prompt,
    keep_session_a_phone_used, runs_locally, stop_session,
};
pub(crate) use effects::sanitize_user_error;
pub(crate) mod event_loop;
mod event_loop_stall;
mod exit_timeout;
pub(crate) mod external_editor;
pub(crate) mod folder_trust_reload;
mod foreign_sessions;
#[cfg(all(test, unix))]
mod leader_cluster;
pub(crate) mod leader_outage;
mod modals;
pub(crate) mod mode_switch;
mod mouse;
mod queue_edit;
pub(crate) mod reader;
mod reader_thread;
pub(crate) mod screen_mode_relaunch;
pub mod signal_handler;
mod teardown_fence;
mod terminal_restore;
use reader_thread::ReaderThread;
use terminal_restore::{emit_terminal_teardown_sequences, set_panic_hook};
mod startup_failure;
mod turn_completion;
pub(crate) mod workspace_sync;
pub(crate) mod worktree_session;
mod xt_filter;
pub(crate) use crate::terminal::{kitty_flags_pushed, kitty_releases_reported};
pub use cli::{
    AgentArgs, AgentCmd, Command, HeadlessArgs, LeaderArgs, LeaderMgmtArgs, LeaderMgmtCommand,
    LeaderTargetArgs, OutputFormat, PagerArgs, ServeArgs, WrapArgs,
};
pub use cli::{WorkspaceMgmtArgs, WorkspaceMgmtCommand, WorkspaceStartArgs};
use crossterm::cursor::{self, SetCursorStyle};
use crossterm::event;
use crossterm::execute;
use crossterm::terminal::{
    self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, SetTitle,
};
pub use foreign_sessions::ForeignScanCoordinator;
pub(crate) use foreign_sessions::{
    badge_for_picker_source, foreign_tool_display_label, is_foreign_picker_source,
};
use fuigo_shell::util::config;
use ratatui::backend::CrosstermBackend;
pub use startup_failure::StartupFailure;
use std::io::{self, IsTerminal, Write};
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;
pub(crate) use turn_completion::CANCELLATION_CATEGORY_KEY;
/// Tracks the extra Kitty keyboard layer pushed while the `/gboom` game is open (see [`push_gboom_keyboard_flags`]).
/// Kept separate from the base layer (`terminal::kitty_keyboard`) so teardown pops both, in LIFO order.
static GBOOM_KEYBOARD_PUSHED: AtomicBool = AtomicBool::new(false);
/// While the `/gboom` game owns input, additionally request `REPORT_ALL_KEYS_AS_ESCAPE_CODES` so plain letter keys (WASD) emit release events.
/// Tracking several keys held at once needs those release events.
/// Does nothing unless the Kitty keyboard protocol is active.
/// [`pop_gboom_keyboard_flags`] pops the layer again (so does `restore_terminal` on teardown).
pub(crate) fn push_gboom_keyboard_flags(writer: &crate::render::draw::EscapeWriter) {
    if !kitty_flags_pushed() || GBOOM_KEYBOARD_PUSHED.swap(true, Ordering::AcqRel) {
        return;
    }
    let flags = event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | event::KeyboardEnhancementFlags::REPORT_EVENT_TYPES
        | event::KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
    writer.emit_command(event::PushKeyboardEnhancementFlags(flags));
}
/// Pop the extra keyboard layer pushed by [`push_gboom_keyboard_flags`], via the writer queue.
pub(crate) fn pop_gboom_keyboard_flags(writer: &crate::render::draw::EscapeWriter) {
    if GBOOM_KEYBOARD_PUSHED.swap(false, Ordering::AcqRel) {
        writer.emit_command(event::PopKeyboardEnhancementFlags);
    }
}
/// Teardown/panic variant of [`pop_gboom_keyboard_flags`]: writes inline because the
/// writer thread is already drained (or being abandoned) on those paths.
fn pop_gboom_keyboard_flags_inline() {
    if GBOOM_KEYBOARD_PUSHED.swap(false, Ordering::AcqRel) {
        fuigo_shell::util::with_locked_stderr(|stderr| {
            let _ = execute!(stderr, event::PopKeyboardEnhancementFlags);
        });
    }
}
/// Tracks whether mouse capture (the five DEC modes enabled by crossterm `EnableMouseCapture`, plus bracketed paste) is currently active.
pub(crate) static MOUSE_CAPTURE_ENABLED: AtomicBool = AtomicBool::new(false);
/// Whether minimal was auto-selected because the terminal leaks mouse reports as raw text (JediTerm/Windows) and the user expressed no preference.
/// Gates the idle-hint "auto-set" note so it never misleads users who chose minimal themselves.
static MINIMAL_AUTO_SET_FOR_MOUSE_LEAK: AtomicBool = AtomicBool::new(false);
/// See [`MINIMAL_AUTO_SET_FOR_MOUSE_LEAK`].
pub fn minimal_auto_set_for_mouse_leak() -> bool {
    MINIMAL_AUTO_SET_FOR_MOUSE_LEAK.load(Ordering::Acquire)
}
/// Set after a `/minimal` re-exec that actually stayed minimal (idle-status cue).
static MINIMAL_SHOW_SWITCH_BACK_TO_FULLSCREEN: AtomicBool = AtomicBool::new(false);
pub fn minimal_show_switch_back_to_fullscreen() -> bool {
    MINIMAL_SHOW_SWITCH_BACK_TO_FULLSCREEN.load(Ordering::Acquire)
}
#[cfg(any(test, feature = "test-support"))]
pub fn set_minimal_show_switch_back_to_fullscreen_for_test(on: bool) {
    MINIMAL_SHOW_SWITCH_BACK_TO_FULLSCREEN.store(on, Ordering::Release);
}
/// Whether startup actually applied a forced cursor style.
/// Teardown (and the panic hook, which can't thread parameters) resets the style only when this is true.
/// Under inherit, `0 q` would clobber a shell-chosen style.
pub(crate) static CURSOR_STYLE_FORCED: AtomicBool = AtomicBool::new(false);
/// True when `[ui].cursor_blink = true` forced a blinking cursor at startup; prompt vim then uses blinking block/bar shapes.
pub(crate) static CURSOR_BLINK_REQUESTED: AtomicBool = AtomicBool::new(false);
/// The screen the terminal is ACTUALLY on, for teardown paths that cannot thread parameters (panic hook, signal handler, post-loop restore).
/// It is updated eagerly at every screen flip so mid-switch failures tear down correctly.
static CURRENT_SCREEN_MODE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(ScreenMode::INITIAL_U8);
pub(crate) fn set_current_screen_mode(mode: ScreenMode) {
    CURRENT_SCREEN_MODE.store(mode.to_u8(), Ordering::Release);
    signal_handler::set_mode(mode);
}
pub(crate) fn current_screen_mode() -> ScreenMode {
    ScreenMode::from_u8(CURRENT_SCREEN_MODE.load(Ordering::Acquire))
}
/// Whether this process runs the minimal (scrollback-native) screen mode.
/// Set once by [`apply_screen_mode_globals`] from the *effective* mode.
///
/// Exists for code like `AgentView::handle_input` that needs minimal-mode behavior but sits below `AppView` and cannot see `AppView::screen_mode`.
/// Do NOT gate behavior off the styling globals (`modal_window::embedded()`, `scrollbar hidden`, …): those are mode-agnostic render toggles.
/// A future embedded host flipping them must not inherit minimal's key remaps or scrollback writes.
static MINIMAL_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Whether the process runs in minimal (scrollback-native) mode.
/// See [`MINIMAL_MODE_ACTIVE`]; prefer `AppView::screen_mode.is_minimal()` wherever the screen mode is already in reach.
pub(crate) fn minimal_mode_active() -> bool {
    MINIMAL_MODE_ACTIVE.load(Ordering::Acquire)
}
/// Test-only override for [`minimal_mode_active`] (unit tests exercising minimal-gated input paths without a terminal).
/// Save/restore around use: this is process-global state.
#[cfg(test)]
pub(crate) fn set_minimal_mode_active_for_test(on: bool) {
    MINIMAL_MODE_ACTIVE.store(on, Ordering::Release);
}
/// Whether the opt-in mouse-reporting toggle feature is enabled (`[ui] mouse_reporting_toggle` / `FUIGO_MOUSE_REPORTING_TOGGLE`).
/// Seeded once at startup; gates both the `Ctrl+R` shortcut registration and the `/toggle-mouse-reporting` slash command's visibility/execution.
pub(crate) static MOUSE_REPORTING_TOGGLE_ENABLED: AtomicBool = AtomicBool::new(false);
/// Read the cached opt-in mouse-reporting toggle flag (see [`MOUSE_REPORTING_TOGGLE_ENABLED`]).
/// Set once at startup from layered config.
pub(crate) fn mouse_reporting_toggle_enabled() -> bool {
    MOUSE_REPORTING_TOGGLE_ENABLED.load(Ordering::Acquire)
}
/// Process-global voice gate for view code without an `AppView`.
/// Written only by [`crate::app::app_view::AppView::apply_voice_mode_enabled`].
pub(crate) static VOICE_MODE_ENABLED: AtomicBool = AtomicBool::new(false);
pub(crate) fn voice_mode_enabled() -> bool {
    #[cfg(test)]
    if let Some(on) = VOICE_MODE_OVERRIDE.with(std::cell::Cell::get) {
        return on;
    }
    VOICE_MODE_ENABLED.load(Ordering::Acquire)
}
/// Test helper for the process-global voice gate.
///
/// Process-global: a unit test that needs a fixed gate should use `pin_voice_mode_for_test` instead,
/// because any concurrent test that calls `apply_voice_mode_enabled` rewrites this value mid-test.
pub fn set_voice_mode_enabled_for_test(on: bool) {
    VOICE_MODE_ENABLED.store(on, Ordering::Release);
}
#[cfg(test)]
thread_local! {
    /// Per-test-thread view of the voice gate; `Some` shadows [`VOICE_MODE_ENABLED`] for reads on this thread only.
    static VOICE_MODE_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}
/// Scoped per-thread voice gate for unit tests; restores the previous override on drop.
#[cfg(test)]
#[must_use = "the override ends when the guard drops"]
pub(crate) struct VoiceModePin {
    prev: Option<bool>,
    /// The override is per-thread, so the guard must stay on the thread that created it.
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}
#[cfg(test)]
impl VoiceModePin {
    /// Flip the pinned gate for the rest of the guard's life.
    pub(crate) fn set(&self, on: bool) {
        VOICE_MODE_OVERRIDE.with(|c| c.set(Some(on)));
    }
}
#[cfg(test)]
impl Drop for VoiceModePin {
    fn drop(&mut self) {
        VOICE_MODE_OVERRIDE.with(|c| c.set(self.prev));
    }
}
/// Pin [`voice_mode_enabled`] to `on` for the calling test thread without touching the process-global gate.
/// Reads on this thread ignore concurrent writers of [`VOICE_MODE_ENABLED`], so the test is hermetic.
#[cfg(test)]
pub(crate) fn pin_voice_mode_for_test(on: bool) -> VoiceModePin {
    let prev = VOICE_MODE_OVERRIDE.with(|c| c.replace(Some(on)));
    VoiceModePin {
        prev,
        _not_send: std::marker::PhantomData,
    }
}
/// Process-global gate for the Ctrl+Space / F8 voice chord, for key-routing and view code without an `AppView` (`resolve_action`, the cheatsheet).
/// Defaults ON; seeded at startup from `[ui].voice_keybind_enabled` and updated live by the settings setter.
/// Unlike [`VOICE_MODE_ENABLED`] it only silences the keybinding; `/voice` and the other voice entry points stay up.
pub(crate) static VOICE_KEYBIND_ENABLED: AtomicBool = AtomicBool::new(true);
pub(crate) fn voice_keybind_enabled() -> bool {
    VOICE_KEYBIND_ENABLED.load(Ordering::Acquire)
}
/// Test helper for the process-global voice-keybind gate.
pub fn set_voice_keybind_enabled_for_test(on: bool) {
    VOICE_KEYBIND_ENABLED.store(on, Ordering::Release);
}
fn voice_mode_in(layer: &toml::Value) -> Option<bool> {
    layer
        .get("features")?
        .get(fuigo_shell::agent::config::Feature::VoiceMode.key())?
        .as_bool()
}
/// `[features] voice_mode` from merged `requirements.toml`.
pub(crate) fn voice_mode_requirement_pin() -> Option<bool> {
    voice_mode_in(&fuigo_config::load_merged_requirements()?)
}
/// `[features] voice_mode` from effective config (user + managed).
pub(crate) fn voice_mode_config_value() -> Option<bool> {
    voice_mode_in(&fuigo_shell::config::load_effective_config().ok()?)
}
/// The registry owns the precedence and the default.
/// One rule has no row there: with `is_api_key`, a remote-only off is forced back on.
/// A requirement, env, or config `false` still wins.
pub(crate) fn resolve_voice_mode_enabled(
    requirement: Option<bool>,
    config: Option<bool>,
    remote: Option<bool>,
    is_api_key: bool,
) -> bool {
    use fuigo_shell::agent::config::{ConfigSource, Feature, FeatureSources};
    let resolved = Feature::VoiceMode.resolve(FeatureSources {
        pin: requirement,
        config,
        remote,
        ..FeatureSources::from_process_env(Feature::VoiceMode)
    });
    if resolved.value {
        return true;
    }
    is_api_key && resolved.source == ConfigSource::Remote
}
fn terminal_theme_flag_in(layer: &toml::Value) -> Option<bool> {
    layer
        .get("features")?
        .get(fuigo_shell::agent::config::Feature::TerminalTheme.key())?
        .as_bool()
}
/// `[features] terminal_theme` from merged `requirements.toml`.
fn terminal_theme_requirement_pin() -> Option<bool> {
    terminal_theme_flag_in(&fuigo_config::load_merged_requirements()?)
}
/// `[features] terminal_theme` from effective config (user + managed).
fn terminal_theme_config_value() -> Option<bool> {
    terminal_theme_flag_in(&fuigo_shell::config::load_effective_config().ok()?)
}
/// Registry precedence: pin, `FUIGO_TERMINAL_THEME`, config, default off. The key has no remote tier.
pub(crate) fn resolve_terminal_theme_enabled() -> bool {
    use fuigo_shell::agent::config::{Feature, FeatureSources};
    let mut sources = FeatureSources::from_process_env(Feature::TerminalTheme);
    sources.pin = terminal_theme_requirement_pin();
    sources.config = terminal_theme_config_value();
    Feature::TerminalTheme.resolve(sources).value
}
/// Resolve from live policy, env, remote, and API-key state.
pub(crate) fn resolve_voice_mode_live(remote: Option<bool>, is_api_key: bool) -> bool {
    resolve_voice_mode_enabled(
        voice_mode_requirement_pin(),
        voice_mode_config_value(),
        remote,
        is_api_key,
    )
}
#[cfg(test)]
mod voice_gate_tests {
    use super::resolve_voice_mode_enabled;
    #[test]
    fn api_key_force_on_over_remote_kill_only() {
        assert!(resolve_voice_mode_enabled(None, None, Some(false), true));
        assert!(!resolve_voice_mode_enabled(None, None, Some(false), false));
    }
    #[test]
    fn policy_false_outranks_api_key_force_on() {
        assert!(!resolve_voice_mode_enabled(
            Some(false),
            Some(true),
            Some(true),
            true
        ));
        assert!(!resolve_voice_mode_enabled(
            None,
            Some(false),
            Some(false),
            true
        ));
    }
}
/// Sticky banner shown while mouse reporting is off, telling the user how to turn it back on.
/// `Ctrl+R` only works from scrollback, so the prompt-focused variant points at `/toggle-mouse-reporting` (which toggles from any pane).
/// The banner is stored in the scrollback form; `AgentView::active_toast_message` swaps to the prompt form at render time when the prompt is focused.
pub(crate) const MOUSE_OFF_HINT_SCROLLBACK: &str =
    "Ctrl+r to enable mouse reporting and restore TUI features";
pub(crate) const MOUSE_OFF_HINT_PROMPT: &str =
    "/toggle-mouse-reporting to enable mouse reporting and restore TUI features";
/// Uses [`fuigo_ratatui_inline::Terminal`] instead of stock `ratatui::Terminal`: our `flush()` returns a `bool` saying whether any cells changed.
/// This lets [`crate::render::draw::draw_frame`] skip cursor escape sequences on frames with empty diffs (e.g., off-screen animation ticks).
/// Skipping them preserves the cursor blink timer; see [`crate::render::draw`] for details.
///
/// The backend writes to a [`TermWriter`](crate::render::draw::TermWriter), which buffers frame data in memory and channels it to a writer thread.
/// The writer thread performs the actual blocking `write()` to stderr / the pty fd.
/// That keeps the tokio event loop free of pty back-pressure (e.g. when Ghostty is busy with another pane).
pub use crate::render::draw::PagerTerminal;
/// Whether the pager uses the alternate screen (fullscreen) or stays inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScreenMode {
    Fullscreen,
    Inline,
    /// Scrollback-native (experimental, `--minimal`): finalized blocks are printed into the terminal's native scrollback via `insert_before`.
    /// A small pinned live region holds the prompt, status, and running turn.
    ///
    /// All minimal-mode rendering lives in the sibling `fuigo-pager-minimal` crate.
    /// This crate keeps only three hooks for it: `crate::minimal_hook`, `crate::minimal_api`, and `AppView::minimal_state`.
    /// `crate::minimal_hook` dispatches into minimal's `draw`/transcript; `crate::minimal_api` is what minimal reads.
    /// If you don't work on minimal, treat this variant as opaque; the fullscreen/inline paths are unaffected.
    Minimal,
    Reader,
}
impl ScreenMode {
    const INITIAL_U8: u8 = 1;
    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::Fullscreen => 0,
            Self::Inline => 1,
            Self::Minimal => 2,
            Self::Reader => 3,
        }
    }
    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Fullscreen,
            2 => Self::Minimal,
            3 => Self::Reader,
            _ => Self::Inline,
        }
    }
    pub(crate) fn is_fullscreen(self) -> bool {
        matches!(self, Self::Fullscreen)
    }
    /// Whether this is the experimental scrollback-native minimal mode.
    pub(crate) fn is_minimal(self) -> bool {
        matches!(self, Self::Minimal)
    }
    pub(crate) fn is_reader(self) -> bool {
        matches!(self, Self::Reader)
    }
    /// Stable wire label for the `_meta.screenMode` prompt-telemetry field (headless sends `"headless"`).
    /// Values are pinned by the telemetry allowlist (`fuigo-telemetry`'s `KNOWN_SCREEN_MODES`).
    /// Renaming one silently collapses it to `"other"` on the external stream.
    pub(crate) fn meta_label(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Inline | Self::Reader => "inline",
            Self::Minimal => "minimal",
        }
    }
}
/// Install the process-wide render globals that depend on the screen mode.
///
/// Consolidates every "minimal behaves differently here" toggle into one place.
/// The rest of startup (and any future contributor) then never has to sprinkle `is_minimal()` checks through `run`.
/// All of these globals do nothing outside minimal (they default to the full-TUI behavior).
/// Calling this for every mode is therefore safe and keeps a single source of truth for the effective mode.
fn apply_screen_mode_globals(screen_mode: ScreenMode) {
    let minimal = screen_mode.is_minimal();
    set_current_screen_mode(screen_mode);
    MINIMAL_MODE_ACTIVE.store(minimal, Ordering::Release);
    crate::terminal::image::set_inline_overlay_force_off(minimal || screen_mode.is_reader());
    crate::views::modal_window::set_embedded(minimal);
    crate::render::scrollbar::set_scrollbars_hidden(minimal);
    crate::theme::cache::set_terminal_native_lock(minimal || screen_mode.is_reader());
}
/// Startup theme state for the *requested* screen mode, step 1 of the two-phase startup theme handshake (step 2: [`finish_theme_after_probe`]).
/// Must run before `init_terminal`, whose `apply_cursor_color()` reads the state installed here.
fn engage_startup_theme(screen_mode: ScreenMode) {
    if screen_mode.is_minimal() || screen_mode.is_reader() {
        crate::theme::cache::set_terminal_native_lock(true);
    } else {
        let initial_theme = crate::theme::cache::resolve_initial_theme();
        crate::theme::cache::set(initial_theme);
        mode_switch::mark_theme_resolved();
    }
}
/// Step 2 of the startup theme handshake.
/// If a `--minimal` start was downgraded to Inline by `init_terminal`'s probe, resolve the regular theme that [`engage_startup_theme`] skipped.
/// Does nothing otherwise.
fn finish_theme_after_probe(requested_minimal: bool, effective_mode: ScreenMode) {
    if requested_minimal && !effective_mode.is_minimal() {
        let late_theme = crate::theme::cache::resolve_initial_theme_no_osc11();
        crate::theme::cache::set(late_theme);
        crate::theme::apply_cursor_color();
        mode_switch::mark_theme_resolved();
        tracing::info!(?late_theme, "minimal downgrade: resolved regular theme");
    }
}
/// Info about the active session at exit time, used for the resume hint.
///
/// Wrapped in a struct so additional fields (e.g., cwd, model) can be added without changing the return type.
pub(crate) struct ExitInfo {
    pub session_id: String,
    pub minimal: bool,
    /// Session tail the user can take in at a glance; `Some` exactly when it should print.
    /// The decision whether to print lives at the sole construction site, `finish_run`.
    pub summary: Option<ExitSummary>,
}
/// Session tail printed above the resume command on fullscreen quits.
///
/// Invariant: every field is a pre-sanitized single line (built from the `views::session_title` helpers), so the printer only width-truncates.
pub(crate) struct ExitSummary {
    /// Display title: a rename wins over the generated title, which wins over the first prompt.
    pub title: String,
    pub last_prompt: Option<String>,
    /// `None` when the newest prompt is still unanswered.
    pub last_response: Option<String>,
}
/// Resolve leader mode, reporting both why it is off and what turned it off.
///
/// Precedence, highest first: `--no-leader`, `--leader`, eligibility, local config `use_leader`, remote `leader_mode` (release-dist), default off.
/// `requested_confinement` then vetoes leader use when `Some` (in-process tools stay under the OS sandbox) without reclaiming a shared leader.
///
/// `policy_disable_reason` is `Some("config"|"remote")` only when leader mode is *definitively* off by policy.
/// Policy here means local `use_leader = false`, or remote `leader_mode` fetched as `false`.
/// Unknown remote state (`None` / prefetch timeout), the default, `--no-leader`, and ineligibility are `None`.
/// Never reclaim a leader on an unknown signal.
///
/// A config overlay with `permission.deny` counts as `--no-leader`: a leader judges tools by its own environment, so the
/// client's denies would not hold there.
pub fn resolve_leader_mode<'p>(
    leader_flag: bool,
    no_leader_flag: bool,
    raw_config: &toml::Value,
    _remote_settings: Option<&fuigo_shell::util::config::RemoteSettings>,
    eligible: bool,
    requested_confinement: Option<&'p str>,
) -> LeaderMode<'p> {
    let overlay_denies = overlay_denies_need_no_leader();
    if let Some(why) = overlay_denies
        .as_ref()
        .filter(|_| leader_flag && !no_leader_flag)
    {
        fuigo_tty_utils::cli_eprintln!("fuigo: --leader is ignored because {why}");
    }
    resolve_leader_mode_inner(
        leader_flag,
        no_leader_flag || overlay_denies.is_some(),
        raw_config,
        _remote_settings,
        eligible,
        requested_confinement,
        fuigo_workspace::permission::launch_policy::has_process_policy(),
    )
}

/// [`resolve_leader_mode`] for the TUI, where `--deny` on the command line keeps this process out of a shared leader,
/// as an overlay deny does (a leader judges tools by its own environment, so the client's `--deny` would not hold there).
/// `--allow` only removes prompts, so it keeps the leader. The flag is true when the leader would have been used but for `--deny`.
pub(crate) fn resolve_leader_for_cli<'p>(
    leader_flag: bool,
    no_leader_flag: bool,
    has_deny: bool,
    raw_config: &toml::Value,
    remote_settings: Option<&fuigo_shell::util::config::RemoteSettings>,
    eligible: bool,
    requested_confinement: Option<&'p str>,
) -> (LeaderMode<'p>, bool) {
    let mode = resolve_leader_mode(
        leader_flag,
        no_leader_flag || has_deny,
        raw_config,
        remote_settings,
        eligible,
        requested_confinement,
    );
    let skipped_by_deny = has_deny
        && !no_leader_flag
        && resolve_leader_mode_policy(
            leader_flag,
            false,
            raw_config,
            remote_settings,
            eligible,
            requested_confinement,
        )
        .use_leader;
    (mode, skipped_by_deny)
}

const LEADER_SKIPPED_BY_DENY: &str = "leader mode is off: --deny rules are not applied by a shared leader, so this process runs standalone.";
static LEADER_SKIPPED_BY_DENY_SET: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The one-line note for `--deny` keeping the leader out: on stderr (same stream as [`warn_leader_disabled_by_sandbox`],
/// read on exit) and, because the TUI paints over that, on the welcome banner via [`leader_skipped_by_deny_warning`].
pub fn warn_leader_skipped_by_deny() {
    LEADER_SKIPPED_BY_DENY_SET.store(true, std::sync::atomic::Ordering::Relaxed);
    fuigo_shell::util::with_locked_stderr(|stderr| {
        let _ = writeln!(stderr, "fuigo: {}", LEADER_SKIPPED_BY_DENY);
    });
}

/// The welcome-banner entry for the `--deny` note, when [`warn_leader_skipped_by_deny`] ran in this process.
pub(crate) fn leader_skipped_by_deny_warning() -> Option<crate::startup::StartupWarning> {
    banner_note_for(LEADER_SKIPPED_BY_DENY_SET.load(std::sync::atomic::Ordering::Relaxed))
}

pub(crate) fn banner_note_for(skipped: bool) -> Option<crate::startup::StartupWarning> {
    skipped.then(|| crate::startup::StartupWarning {
        severity: crate::startup::WarningSeverity::Warning,
        message: format!("Leader{}", &LEADER_SKIPPED_BY_DENY[6..]),
        action: None,
    })
}

/// Why the config overlay keeps this process out of a shared leader, if it does.
pub fn overlay_denies_need_no_leader() -> Option<String> {
    let source = fuigo_config::overlay_denies().first()?.source;
    Some(format!(
        "{source} carries permission.deny rules, which a shared leader would not apply"
    ))
}

/// [`resolve_leader_mode`] with the launch-policy state given (1.0.36 item a, R2): a process launch policy means
/// standalone. Leader use is vetoed whatever the CLI, config or remote said, like the confinement veto (no leftover-leader
/// reclaim); an explicit `--leader` is a conflict the caller turns into exit 78.
pub(crate) fn resolve_leader_mode_inner<'p>(
    leader_flag: bool,
    no_leader_flag: bool,
    raw_config: &toml::Value,
    _remote_settings: Option<&fuigo_shell::util::config::RemoteSettings>,
    eligible: bool,
    requested_confinement: Option<&'p str>,
    launch_policy: bool,
) -> LeaderMode<'p> {
    let resolved = resolve_leader_mode_policy(
        leader_flag,
        no_leader_flag,
        raw_config,
        _remote_settings,
        eligible,
        requested_confinement,
    );
    if !launch_policy {
        return resolved;
    }
    LeaderMode {
        use_leader: false,
        disabled_by_launch_policy: resolved.use_leader,
        launch_policy_conflict: leader_flag && !no_leader_flag,
        ..resolved
    }
}

fn resolve_leader_mode_policy<'p>(
    leader_flag: bool,
    no_leader_flag: bool,
    raw_config: &toml::Value,
    _remote_settings: Option<&fuigo_shell::util::config::RemoteSettings>,
    eligible: bool,
    requested_confinement: Option<&'p str>,
) -> LeaderMode<'p> {
    let (use_leader, policy_disable_reason) = 'policy: {
        if no_leader_flag {
            break 'policy (false, None);
        }
        if leader_flag {
            break 'policy (true, None);
        }
        if !eligible {
            break 'policy (false, None);
        }
        if let Some(v) = config::use_leader_from_toml_opt(raw_config) {
            break 'policy (v, (!v).then_some("config"));
        }
        #[cfg(feature = "release-dist")]
        if let Some(remote_val) = _remote_settings.and_then(|s| s.leader_mode) {
            break 'policy (remote_val, (!remote_val).then_some("remote"));
        }
        (false, None)
    };
    if let Some(profile) = requested_confinement {
        return LeaderMode {
            use_leader: false,
            policy_disable_reason,
            disabled_by_confinement: use_leader.then_some(profile),
            disabled_by_launch_policy: false,
            launch_policy_conflict: false,
        };
    }
    LeaderMode {
        use_leader,
        policy_disable_reason,
        disabled_by_confinement: None,
        disabled_by_launch_policy: false,
        launch_policy_conflict: false,
    }
}
/// Leader mode as resolved, plus the sandbox profile that overrode it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaderMode<'p> {
    pub use_leader: bool,
    /// `Some` only when leader mode is *definitively* off by policy, which is what licenses reclaiming a leftover leader.
    pub policy_disable_reason: Option<&'static str>,
    /// The profile that turned leader mode off, set only when leader mode was otherwise on (the case worth telling the user about).
    pub disabled_by_confinement: Option<&'p str>,
    /// 1.0.36 item a: leader mode was otherwise on and a process launch policy turned it off (one warn line).
    pub disabled_by_launch_policy: bool,
    /// 1.0.36 item a: `--leader` was given under a process launch policy; the caller exits 78 (`leader_conflict`).
    pub launch_policy_conflict: bool,
}

/// 1.0.36 item a: the warn line for leader mode turned off by a launch policy.
pub fn warn_leader_disabled_by_launch_policy() {
    fuigo_shell::util::with_locked_stderr(|stderr| {
        let _ = std::io::Write::write_all(
            stderr,
            b"fuigo: leader mode is off: a launch permission policy (FUIGO_POLICY_PATH) runs this process standalone\n",
        );
    });
}

/// 1.0.36 item a: `--leader`, `agent leader` or `fuigo workspace` under a process launch policy: the JSON line, exit 78.
pub fn exit_leader_conflict() -> ! {
    use fuigo_workspace::permission::launch_policy::{PolicyError, process};
    let path = process()
        .map(|p| p.path.to_string_lossy().into_owned())
        .unwrap_or_default();
    PolicyError::new(
        "leader_conflict",
        path,
        "a launch permission policy runs Fuigo standalone; leader mode cannot be used with it",
    )
    .exit()
}
/// The leader-mode decision alone, for callers with nothing to report.
///
/// See [`resolve_leader_mode`] for the precedence chain and the `policy_disable_reason` contract.
pub fn resolve_use_leader(
    leader_flag: bool,
    no_leader_flag: bool,
    raw_config: &toml::Value,
    remote_settings: Option<&fuigo_shell::util::config::RemoteSettings>,
    eligible: bool,
    requested_confinement: Option<&str>,
) -> (bool, Option<&'static str>) {
    let resolved = resolve_leader_mode(
        leader_flag,
        no_leader_flag,
        raw_config,
        remote_settings,
        eligible,
        requested_confinement,
    );
    (resolved.use_leader, resolved.policy_disable_reason)
}
/// How long the sandbox note stays uncovered before a fullscreen TUI opens over it.
/// Paid only when the note was printed and the screen is about to hide it.
const SANDBOX_NOTICE_LINGER: std::time::Duration = std::time::Duration::from_millis(1_200);
/// Tell the user at startup that the sandbox turned leader mode off.
///
/// Writes to the dup'd terminal stderr, which survives the TUI's fd-2 redirect (`redirect_native_stderr`).
/// A fullscreen TUI still paints over it, leaving the line to be read on exit.
/// `leader_disabled_by_sandbox` on the leader-mode decision log is the durable record.
pub fn warn_leader_disabled_by_sandbox(profile: &str) {
    fuigo_shell::util::with_locked_stderr(|stderr| {
        print_leader_disabled_by_sandbox(profile, stderr)
    });
}
/// Says only that the profile was *requested*.
/// Enforcement can still fail (`apply_sandbox` warns and continues) while the leader is refused either way.
///
/// Write errors are dropped; `eprintln!` would panic on a closed stderr.
///
/// The profile name is not Fuigo's text: a resumed session's saved summary, config and a managed requirement can all
/// carry any string, and `w` is the raw terminal, so the name is scrubbed strictly (`Untrusted`) before it is written.
fn print_leader_disabled_by_sandbox(profile: &str, w: &mut impl Write) {
    let profile = fuigo_tty_utils::single_quoted(profile, cli::SANDBOX_PROFILE_MAX_COLUMNS);
    let _ = writeln!(
        w,
        "note: sandbox profile {profile} was requested, so leader mode is off for this \
         session and tool calls stay in this process instead of the shared leader. \
         Disable the profile at the source that selected it (CLI, env, config, or a \
         managed requirement) to use the leader."
    );
}
/// Startup proceeds without remote settings (`leader_mode`, announcements)
/// after this; the fetch keeps running and the agent boot consumes it.
pub const EARLY_PREFETCH_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// First non-blank value of CLI, then env, then config.
/// `None` means nothing was set; `acp::initialize` canonicalizes and applies the default.
fn resolve_hunk_tracker_mode(
    cli: Option<&str>,
    env: Option<&str>,
    config: Option<&str>,
) -> Option<String> {
    [cli, env, config]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}
/// A failed connect attempt, classified for telemetry at the point of failure rather than by parsing the error message.
struct ConnectFailure {
    outcome: crate::acp::StartupOutcome,
    error: anyhow::Error,
    timeout_secs: Option<u64>,
    longest_step: Option<crate::acp::StartupPhase>,
}
/// Bound connect so a hung leader/spawn cannot blank-screen forever.
async fn bounded_connect(
    cancel: &CancellationToken,
    timeout: std::time::Duration,
    target: crate::acp::AgentKind,
    attempt: startup_failure::ConnectAttempt,
    timer: &crate::acp::StartupTimer,
    connect: impl std::future::Future<Output = anyhow::Result<crate::acp::AcpConnection>>,
) -> Result<crate::acp::AcpConnection, ConnectFailure> {
    use crate::acp::StartupOutcome;
    let context = || startup_failure::Context {
        target,
        attempt,
        version: fuigo_version::display_version_with_commit(
            fuigo_version::full_version(),
            fuigo_update::channel_label(),
        ),
        log_path: fuigo_telemetry::unified_log::path(),
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ConnectFailure {
            outcome: StartupOutcome::Cancelled,
            error: anyhow::Error::new(startup_failure::StartupFailure::cancelled(context())),
            timeout_secs: None,
            longest_step: None,
        }),
        connected = connect => connected.map_err(|error| ConnectFailure {
            outcome: StartupOutcome::Error,
            error,
            timeout_secs: None,
            longest_step: None,
        }),
        () = tokio::time::sleep(timeout) => {
            let timings = timer.phase_snapshot();
            let longest_step = timings.longest_step();
            // `connect_target`: tracing reserves bare `target=`.
            tracing::error!(
                connect_target = target.label(),
                stuck_in = timings.stuck_in(),
                phases = %timings.summary(),
                timeout_secs = timeout.as_secs(),
                "connect timed out"
            );
            Err(ConnectFailure {
                outcome: StartupOutcome::Timeout,
                error: anyhow::Error::new(startup_failure::StartupFailure::timed_out(
                    context(),
                    // Measured, not the budget: a synchronous step can overrun it.
                    timer.elapsed(),
                    timings,
                )),
                timeout_secs: Some(timeout.as_secs()),
                longest_step,
            })
        }
    }
}
/// How long terminal set-up waits for its own output to reach the terminal.
const SET_UP_FLUSH_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Run `connect` while `init` blocks another thread on the terminal's replies. Returns when both are done, or at once
/// when the terminal could not start.
async fn connect_during<C, T>(
    connect: impl std::future::Future<Output = C>,
    init: tokio::task::JoinHandle<io::Result<T>>,
) -> io::Result<(T, C)> {
    tokio::try_join!(
        async {
            match init.await {
                Ok(ready) => ready,
                Err(error) => match error.try_into_panic() {
                    Ok(panic) => std::panic::resume_unwind(panic),
                    Err(error) => Err(io::Error::other(error)),
                },
            }
        },
        async { Ok(connect.await) },
    )
}
/// Main entry point: connect to agent, init terminal, run event loop, restore.
///
/// If a session ID is provided via `--resume` / `--load` / `--continue`, the pager skips the welcome screen and immediately loads that session.
/// The load replays the session's history; sessions not found locally are restored from remote storage.
///
/// Returns `Ok(true)` when the user accepted a pending update.
/// The caller should print a message telling the user to relaunch `fuigo`.
pub async fn run(
    mut args: PagerArgs,
    bg_update_rx: Option<
        tokio::sync::oneshot::Receiver<Option<fuigo_update::auto_update::UpdateAvailable>>,
    >,
) -> anyhow::Result<bool> {
    let screen_mode_override = screen_mode_relaunch::take_screen_mode_env_override();
    let cancel = CancellationToken::new();
    let startup_start = std::time::Instant::now();
    let raw_config = fuigo_shell::config::load_effective_config()
        .map_err(|e| anyhow::anyhow!("Failed to load config: {e}"))?;
    let fuigo_com_config = match fuigo_shell::agent::config::Config::new_from_toml_cfg(&raw_config)
    {
        Ok(c) => c.fuigo_com_config,
        Err(e) => {
            tracing::warn!(error = %e, "failed to parse config for auth refresh, using defaults");
            fuigo_shell::auth::FuigoComConfig::default()
        }
    };
    if matches!(
        fuigo_shell::auth::maybe_run_pre_tui_external_login(
            &fuigo_com_config,
            args.force_login,
            io::stdin().is_terminal(),
        )
        .await?,
        fuigo_shell::auth::PreTuiLoginOutcome::SignedIn(_)
    ) {
        args.force_login = false;
    }
    fuigo_tty_utils::redirect_native_stderr();
    let refreshed_auth = tokio::time::timeout(
        fuigo_shell::http::STARTUP_AUTH_REFRESH_TIMEOUT,
        fuigo_shell::auth::try_ensure_fresh_auth(&fuigo_com_config),
    )
    .await
    .unwrap_or(None);
    let had_prefetch = match refreshed_auth {
        Some(auth) => fuigo_shell::agent::models::startup_prefetch::begin_with_auth(Some(auth)),
        None => fuigo_shell::agent::models::startup_prefetch::begin(Some(fuigo_com_config.clone())),
    };
    fuigo_shell::agent::mvp_agent::warm_async_http_client();
    tokio::task::spawn_blocking(|| {});
    if let Ok(cwd) = std::env::current_dir() {
        crate::git_info::populate_from_cwd_async(cwd);
    }
    let prefetch_wait_started = std::time::Instant::now();
    let remote_settings = if had_prefetch {
        let _wait_span = region!("startup.prefetch_join_wait", Parent::Inherit);
        let settings =
            fuigo_shell::agent::models::startup_prefetch::wait_settings(EARLY_PREFETCH_WAIT);
        fuigo_telemetry::startup::record_prefetch_wait(prefetch_wait_started.elapsed());
        settings
    } else {
        None
    };
    fuigo_shell::util::config::cache_remote_auto_mode(
        remote_settings.as_ref().and_then(|s| s.auto_mode.clone()),
    );
    fuigo_shell::util::config::cache_remote_prompt_suggestions(
        remote_settings
            .as_ref()
            .and_then(|s| s.prompt_suggestions.clone()),
    );
    fuigo_shell::util::config::set_remote_campaigns_from_settings(remote_settings.as_ref());
    let raw_config = fuigo_shell::config::load_effective_config()
        .map_err(|e| anyhow::anyhow!("Failed to load config: {e}"))?;
    let prefetch_elapsed = startup_start.elapsed();
    let requested_confinement = fuigo_sandbox::requested_confinement_profile();
    let (
        LeaderMode {
            use_leader,
            policy_disable_reason,
            disabled_by_confinement,
            disabled_by_launch_policy,
            launch_policy_conflict,
        },
        deny_skipped_leader,
    ) = resolve_leader_for_cli(
        args.leader,
        args.no_leader,
        !args.deny_rules.is_empty(),
        &raw_config,
        remote_settings.as_ref(),
        true,
        requested_confinement,
    );
    if deny_skipped_leader {
        warn_leader_skipped_by_deny();
    }
    tracing::info!(
        use_leader,
        ?policy_disable_reason,
        sandbox_profile = ?requested_confinement,
        // The other fields cannot distinguish this from leader mode being off already while a sandbox is on
        leader_disabled_by_sandbox = disabled_by_confinement.is_some(),
        prefetch_ms = prefetch_elapsed.as_millis() as u64,
        "pager TUI leader mode resolved"
    );
    if let Some(profile) = disabled_by_confinement {
        warn_leader_disabled_by_sandbox(profile);
    }
    if launch_policy_conflict {
        exit_leader_conflict();
    }
    if disabled_by_launch_policy {
        warn_leader_disabled_by_launch_policy();
    }
    if session_startup::chat_mode_conflicts_with_leader(args.chat(), use_leader) {
        anyhow::bail!("{}", session_startup::CHAT_MODE_LEADER_CONFLICT);
    }
    if args.trust {
        match std::env::current_dir() {
            Ok(cwd) => fuigo_workspace::folder_trust::report_cli_trust_grant(
                &fuigo_workspace::folder_trust::grant_folder_trust(&cwd),
            ),
            Err(e) => {
                tracing::warn!(error = %e, "--trust: failed to resolve cwd; folder not trusted")
            }
        }
    }
    if let Some(reason) = policy_disable_reason {
        tokio::spawn(fuigo_shell::leader::kill_stale_reachable_leaders(reason));
    }
    if let Some(err) =
        session_startup::chat_mode_flag_conflict(args.chat(), args.fork_session, args.restore_code)
    {
        anyhow::bail!("{err}");
    }
    let intent = args
        .session_startup_intent()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut materialize_ctx = session_startup::MaterializeCtx::from_pager_args(&args);
    materialize_ctx.restore_progress_on_stdout =
        std::io::IsTerminal::is_terminal(&std::io::stdout());
    let materialized = session_startup::materialize_startup(materialize_ctx, intent).await?;
    // 1.0.30 P30-DIRECT: without the shared leader this window's own agent opens the session. When another window has
    // it open, say so and stop before anything starts (the agent refuses the open too; this is the early answer).
    if !use_leader
        && !args.chat()
        && let session_startup::MaterializedStartup::Resume { session_id, .. } = &materialized
        && fuigo_shell::session::session_writer_lock::session_open_elsewhere(session_id)
    {
        anyhow::bail!(
            "{}",
            fuigo_shell::session::session_writer_lock::HELD_ELSEWHERE
        );
    }
    if args.chat()
        && let session_startup::MaterializedStartup::Resume { session_id, .. } = &materialized
    {
        let cwd = std::env::current_dir().unwrap_or_default();
        if session_startup::chat_mode_refuses_local_build_load(true, false, session_id, &cwd) {
            anyhow::bail!(
                "{} (session id: {session_id})",
                session_startup::CHAT_MODE_LOCAL_BUILD_REFUSAL
            );
        }
    }
    let mut session_title = match &materialized {
        session_startup::MaterializedStartup::Resume { title, .. }
        | session_startup::MaterializedStartup::Fork {
            parent_title: title,
            ..
        } => title.clone(),
        _ => None,
    };
    let title_lookup_id = match &materialized {
        session_startup::MaterializedStartup::Resume { session_id, .. } => {
            Some(session_id.as_str())
        }
        session_startup::MaterializedStartup::Fork {
            parent_session_id, ..
        } => Some(parent_session_id.as_str()),
        _ => None,
    };
    if session_title.is_none()
        && !args.chat()
        && let Some(id) = title_lookup_id
    {
        // Only this session's summary is read: it lives in its original workspace, else in the launch folder where the id
        // was found. Listing every session just to pick a title made `--resume <id>` slower the more sessions there were.
        let original_cwd = match &materialized {
            session_startup::MaterializedStartup::Resume { original_cwd, .. }
            | session_startup::MaterializedStartup::Fork {
                parent_cwd: original_cwd,
                ..
            } => original_cwd.clone(),
            _ => None,
        };
        let launch_cwd = std::env::current_dir().unwrap_or_default();
        session_title = effects::session_title_for_resume(
            fuigo_shell::util::fuigo_home::fuigo_home(),
            id,
            original_cwd.as_deref(),
            &launch_cwd,
        )
        .await;
    }
    let session_cwd = match &materialized {
        session_startup::MaterializedStartup::Resume { original_cwd, .. }
        | session_startup::MaterializedStartup::Fork {
            parent_cwd: original_cwd,
            ..
        } => original_cwd.clone(),
        _ => None,
    };
    let env_hunk_tracker_mode = std::env::var("FUIGO_HUNK_TRACKER").ok();
    let config_hunk_tracker_mode = raw_config
        .get("ui")
        .and_then(|ui| ui.get("hunk_tracker_mode"))
        .and_then(|v| v.as_str());
    let hunk_tracker_mode = resolve_hunk_tracker_mode(
        args.hunk_tracker_mode.as_deref(),
        env_hunk_tracker_mode.as_deref(),
        config_hunk_tracker_mode,
    );
    // stderr is gone once the TUI owns the screen: rules the lenient parse below skips are told at session open.
    fuigo_workspace::permission::resolution::note_cli_rule_problems(
        &args.allow_rules,
        &args.deny_rules,
    );
    let remote_permission_mode = remote_settings
        .as_ref()
        .and_then(|s| s.permission_mode.as_deref());
    let launch_yolo = fuigo_shell::util::config::effective_yolo_for_launch(
        args.yolo,
        args.permission_mode_flag.as_deref(),
        remote_permission_mode,
    );
    let launch_auto = fuigo_shell::util::config::effective_auto_for_launch(
        args.yolo,
        args.permission_mode_flag.as_deref(),
        remote_permission_mode,
        fuigo_shell::util::config::default_interactive_permission_mode(),
    );
    let mut connect_flags = crate::acp::ConnectFlags {
        subagents: !args.no_subagents,
        memory_enabled_override: args.memory_enabled_override(),
        memory_override_flag: args.memory_override_flag(),
        disable_web_search: args.disable_web_search,
        todo_gate: args.todo_gate,
        laziness_debug_log: None,
        storage_mode: args.storage_mode.clone(),
        client_identifier: args.client_identifier.clone(),
        hunk_tracker_mode,
        terminal: args.terminal,
        fs_read: args.fs_read,
        fs_write: args.fs_write,
        installer: args.installer.clone(),
        remote_settings: remote_settings.clone(),
        system_prompt_override: args.system_prompt_override.clone(),
        rules: args.rules.clone(),
        reasoning_effort_override: args
            .reasoning_effort
            .as_deref()
            .and_then(fuigo_shell::sampling::types::parse_canonical_effort_token),
        permission_rules: crate::headless::parse_permission_rules_lenient(
            &args.allow_rules,
            &args.deny_rules,
        ),
        cli_permission_flags: !args.allow_rules.is_empty() || !args.deny_rules.is_empty(),
        cli_tools: crate::headless::parse_comma_list(Some(&args.cli_tools.join(","))),
        // A shared leader takes no tool denies; its sessions keep the built-in profile these two flags pick.
        cli_disallowed_tools: crate::headless::cli_denied_tools(
            Some(&args.cli_disallowed_tools.join(",")),
            args.no_subagents && !use_leader,
            args.no_plan && !use_leader,
        ),
        default_yolo_mode: launch_yolo.yolo,
        default_auto_mode: launch_auto && !launch_yolo.yolo,
        status_line: false,
        inline_image_previews: false,
    };
    let mut config_watcher = crate::appearance::ConfigWatcher::start().await?;
    let alt_screen_config_mode = config_watcher.current().alt_screen;
    let term_ctx = crate::terminal::terminal_context();
    let saved_ui = fuigo_shell::config::load_from_disk().ok();
    let reader = screen_mode_relaunch::reader_preference(
        args.screen_reader,
        args.minimal,
        args.fullscreen,
        saved_ui
            .as_ref()
            .and_then(|cfg| cfg.get("ui")?.get("screen_mode")?.as_str()),
    );
    let is_control_mode = !screen_mode_override
        .or(reader)
        .is_some_and(ScreenMode::is_reader)
        && crate::terminal::detect_tmux_control_mode(term_ctx);
    let alt_screen_wants_fullscreen = crate::terminal::determine_alt_screen_policy(
        args.no_alt_screen,
        alt_screen_config_mode,
        term_ctx,
        is_control_mode,
    );
    let config_screen_mode = raw_config
        .get("ui")
        .and_then(|ui| ui.get("screen_mode"))
        .and_then(|v| v.as_str());
    let auto_minimal_mouse_leak = term_ctx.mouse_reporting_leaks_as_raw_text();
    let explicit_minimal = screen_mode_relaunch::effective_minimal_preference(
        args.minimal,
        args.fullscreen,
        config_screen_mode,
        config_watcher.current().minimal,
    );
    let screen_mode = screen_mode_relaunch::resolve_screen_mode(
        screen_mode_override.or(reader),
        explicit_minimal.unwrap_or(auto_minimal_mouse_leak),
        alt_screen_wants_fullscreen,
    );
    MINIMAL_AUTO_SET_FOR_MOUSE_LEAK.store(
        screen_mode.is_minimal() && explicit_minimal.is_none() && screen_mode_override.is_none(),
        Ordering::Release,
    );
    let minimal = screen_mode.is_minimal();
    connect_flags.status_line = !screen_mode.is_reader()
        && status_line_policy::reserves_a_row_with_admin(
            &event_loop::load_initial_ui_config().status_line,
        );
    // Read before the screen-mode globals are installed, so minimal is excluded by the mode itself.
    connect_flags.inline_image_previews = !minimal
        && !screen_mode.is_reader()
        && crate::terminal::image::scrollback_inline_overlay_active();
    let relaunched_into_minimal = screen_mode_override == Some(ScreenMode::Minimal);
    let relaunched_into_fullscreen = screen_mode_override == Some(ScreenMode::Fullscreen);
    tracing::info!(
        use_alt_screen = screen_mode.is_fullscreen(),
        minimal = screen_mode.is_minimal(),
        mouse_capture = !screen_mode.is_minimal() && !screen_mode.is_reader(),
        minimal_live_rows = config_watcher.current().minimal_live_rows,
        is_control_mode,
        no_alt_screen_cli = args.no_alt_screen,
        minimal_cli = args.minimal,
        fullscreen_cli = args.fullscreen,
        config_screen_mode = ?config_screen_mode,
        auto_minimal_mouse_leak,
        config_mode = ?alt_screen_config_mode,
        multiplexer = ?term_ctx.multiplexer,
        "resolved fullscreen policy"
    );
    if disabled_by_confinement.is_some() && screen_mode.is_fullscreen() {
        tokio::time::sleep(SANDBOX_NOTICE_LINGER).await;
    }
    crate::theme::cache::set_terminal_theme_enabled(resolve_terminal_theme_enabled());
    engage_startup_theme(screen_mode);
    let minimal_live_rows = config_watcher.current().minimal_live_rows;
    let (frame_tx, writer_sync, writer_event_rx, writer_thread) =
        crate::render::draw::spawn_writer_thread();
    let cursor_blink = event_loop::load_initial_ui_config().cursor_blink;
    let connect_ui_timeout_env = std::env::var(connect_timeout::CONNECT_UI_TIMEOUT_ENV).ok();
    let connect_ui_timeout = connect_timeout::resolve(connect_ui_timeout_env.as_deref());
    if let Some(raw) = connect_ui_timeout_env {
        crate::unified_log::write_direct_info(
            "startup connect budget from env",
            Some(serde_json::json!({
                "raw": raw,
                "timeout_secs": connect_ui_timeout.as_secs(),
            })),
        );
    }
    let fallback_flags = use_leader.then(|| connect_flags.clone());
    let primary_target = if use_leader {
        crate::acp::AgentKind::Leader
    } else {
        crate::acp::AgentKind::Embedded
    };
    fuigo_telemetry::external::init(fuigo_shell::agent::config::resolve_external_otel_config(
        fuigo_telemetry::external::config::ExternalClientInfo {
            service_version: fuigo_version::full_version().to_owned(),
            client_version: fuigo_version::VERSION.to_owned(),
            app_entrypoint: "tui".to_owned(),
        },
    ));
    if args.log_sampling {
        unsafe { std::env::set_var("FUIGO_LOG_SAMPLING", "1") };
    }
    let tracing_handle = crate::tracing::init_tracing();
    let pending_startup = fuigo_telemetry::startup::PendingStartup::new();
    let timer = fuigo_telemetry::startup::begin(crate::acp::Owner::Client);
    let primary_started = std::time::Instant::now();
    // Boxed, here and below: passed by value these futures overflow the main thread's stack in a debug build
    let connect = Box::pin(async {
        let connect_result = bounded_connect(
            &cancel,
            connect_ui_timeout,
            primary_target,
            startup_failure::ConnectAttempt::First,
            &timer,
            Box::pin(async {
                if use_leader {
                    crate::acp::connect_via_leader(&cancel, connect_flags, &raw_config).await
                } else {
                    crate::acp::connect(&cancel, connect_flags).await
                }
            }),
        )
        .await;
        match (connect_result, fallback_flags) {
            // `fallback_flags` is `Some` exactly when `use_leader` is set.
            (Err(f), Some(flags)) if !cancel.is_cancelled() => {
                tracing::warn!(error = %f.error, "leader connect failed; falling back to embedded agent");
                timer.emit_telemetry(primary_target, f.outcome, f.timeout_secs, false);
                let timer = fuigo_telemetry::startup::begin(crate::acp::Owner::Client);
                let target = crate::acp::AgentKind::Embedded;
                let fallback = bounded_connect(
                    &cancel,
                    connect_ui_timeout,
                    target,
                    startup_failure::ConnectAttempt::AfterFallback(
                        startup_failure::EarlierAttempt {
                            target: primary_target,
                            wait: primary_started.elapsed(),
                            outcome: f.outcome,
                            longest_step: f.longest_step,
                        },
                    ),
                    &timer,
                    Box::pin(async { crate::acp::connect(&cancel, flags).await }),
                )
                .await;
                (fallback, true, timer, target)
            }
            (other, _) => (other, false, timer, primary_target),
        }
    });
    // The terminal's probes can take seconds on a slow terminal, so the agent starts meanwhile (W-TUI-49). A failed
    // connect is still handled below, with the terminal ready to be restored.
    let set_up_sync = writer_sync.clone();
    let set_up = tokio::task::spawn_blocking(move || {
        let init = init_terminal(
            screen_mode,
            minimal_live_rows,
            relaunched_into_minimal,
            frame_tx,
            set_up_sync.clone(),
            cursor_blink,
        )?;
        MINIMAL_SHOW_SWITCH_BACK_TO_FULLSCREEN.store(
            relaunched_into_minimal && init.screen_mode.is_minimal(),
            Ordering::Release,
        );
        apply_screen_mode_globals(init.screen_mode);
        finish_theme_after_probe(minimal, init.screen_mode);
        if let Some(ref t) = session_title {
            set_terminal_title(t);
        }
        let drained = set_up_sync.wait_drained(SET_UP_FLUSH_WAIT);
        Ok((
            init,
            matches!(drained, Ok(crate::render::draw::WriterDrain::Drained)),
        ))
    });
    let set_up_task = set_up.abort_handle();
    let started = connect_during(connect, set_up).await;
    let (
        (
            TerminalInit {
                mut terminal,
                screen_mode,
                startup_typeahead,
            },
            set_up_flushed,
        ),
        (connect_result, embedded_fallback, timer, connect_target),
    ) = match started {
        Ok(started) => started,
        Err(error) => {
            pending_startup.abandon();
            cancel.cancel();
            return Err(error.into());
        }
    };
    if set_up_flushed {
        // An inline viewport writes while it is set up; from here on only this thread does
        writer_sync.hand_over_producer(set_up_task.is_finished());
    } else {
        // Not worth failing a start: the queue keeps its order. The guard stays on, and is debug only.
        tracing::warn!("the terminal did not read its set-up output in time");
    }
    let mut connection = match connect_result {
        Ok(conn) => {
            tracing::info!(
                elapsed_ms = startup_start.elapsed().as_millis() as u64,
                use_leader = use_leader && !embedded_fallback,
                embedded_fallback,
                phases = %timer.summary(),
                "Connected"
            );
            timer.emit_telemetry(
                connect_target,
                crate::acp::StartupOutcome::Ok,
                None,
                embedded_fallback,
            );
            conn
        }
        Err(f) => {
            timer.emit_telemetry(connect_target, f.outcome, f.timeout_secs, embedded_fallback);
            if f.outcome == crate::acp::StartupOutcome::Cancelled {
                pending_startup.abandon();
            } else {
                pending_startup.finish(f.outcome);
            }
            crate::unified_log::flush_blocking().await;
            let _ = restore_terminal(
                terminal,
                writer_thread,
                ReaderThread::detached(),
                screen_mode,
            );
            cancel.cancel();
            return Err(f.error);
        }
    };
    let agent_guard =
        crate::acp::spawn::AgentShutdownGuard::new(cancel.clone(), connection.agent_thread.take());
    let effective_args = PagerArgs {
        resume_session: None,
        load_session: None,
        continue_last_session: false,
        session_id: None,
        fork_session: false,
        ..args
    };
    let term_state = event_loop::TerminalState {
        is_control_mode,
        screen_mode,
        relaunched_into_minimal,
        relaunched_into_fullscreen,
        initial_theme: crate::theme::cache::current_kind(),
        startup_typeahead,
    };
    let mut reader_thread = ReaderThread::detached();
    let result = event_loop::run(
        &mut terminal,
        connection,
        pending_startup,
        tracing_handle,
        &mut config_watcher,
        &effective_args,
        session_cwd,
        remote_settings,
        term_state,
        materialized,
        bg_update_rx,
        writer_event_rx,
        &mut reader_thread,
    )
    .await;
    signal_handler::clear_quit_notify();
    // Every exit path (quit, error, update-quit, screen-mode relaunch) bounds its teardown.
    // The update and relaunch paths disarm once teardown is done, since the process continues on purpose
    exit_timeout::arm(forced_exit_code(&result));
    exit_timeout::hold_teardown_for_test();
    crate::unified_log::flush_blocking().await;
    // Config writes the user made just before quitting (CTA dismissal, agents
    // modal, `/provider`) run off the input thread; let them land.
    let config_writes = crate::config_write_queue::drain(std::time::Duration::from_secs(3)).await;
    let final_screen_mode = current_screen_mode();
    let restore_result =
        restore_terminal(terminal, writer_thread, reader_thread, final_screen_mode);
    // After the restore, so the user sees it on the normal screen.
    for line in config_writes.messages() {
        fuigo_tty_utils::cli_eprintln!("{line}");
    }
    drop(agent_guard);
    fuigo_telemetry::session_ctx::drain_at_process_exit().await;
    fuigo_tty_utils::global_process_scope().kill_all();
    crate::app::status_line::metrics::global().report_health();
    if let Err(cleanup_error) = restore_result {
        match &result {
            Ok(_) => {
                tracing::warn!(
                    error = %cleanup_error,
                    "terminal cleanup failed after successful event loop"
                )
            }
            Err(run_error) => {
                tracing::warn!(
                    error = %cleanup_error,
                    run_error = %run_error,
                    "terminal cleanup also failed"
                )
            }
        }
    }
    if matches!(&result, Ok(r) if r.quit_for_update || r.relaunch.is_some()) {
        exit_timeout::disarm();
    }
    match result {
        Ok(run_result) => {
            if run_result.quit_for_update {
                return Ok(true);
            }
            if let Some(relaunch) = run_result.relaunch.as_ref() {
                if let Err(e) = screen_mode_relaunch::exec_screen_mode_relaunch(
                    &relaunch.session_id,
                    relaunch.minimal,
                ) {
                    tracing::error!(error = %e, "screen-mode relaunch failed");
                    print_relaunch_failure_hint(
                        &e,
                        &relaunch.session_id,
                        relaunch.minimal,
                        &mut io::stderr(),
                    );
                }
                return Ok(false);
            }
            if let Some(info) = run_result.exit_info {
                let width = crossterm::terminal::size().map_or(80, |(cols, _)| cols as usize);
                if final_screen_mode.is_reader() {
                    let sid = fuigo_tty_utils::escape_unsafe_display(&info.session_id);
                    fuigo_tty_utils::cli_eprintln!(
                        "Resume this session with fuigo --screen-reader --resume {sid}"
                    );
                } else {
                    print_exit_resume_hint(&info, width, &mut io::stderr());
                }
            }
            end_process_after_restore();
            Ok(false)
        }
        Err(run_error) => Err(run_error),
    }
}

/// Process exit code for the forced-exit timer: 0 after a clean loop, 1 after an error.
fn forced_exit_code<T, E>(result: &Result<T, E>) -> i32 {
    if result.is_ok() { 0 } else { 1 }
}

/// Windows: a plain quit ends the process right after the terminal is restored and the exit hint is out.
/// Lingering runtime or console threads can otherwise keep the process (and the shell's console) busy.
#[cfg(windows)]
fn end_process_after_restore() {
    fuigo_sandbox::flush();
    let _ = io::stderr().flush();
    std::process::exit(0);
}

#[cfg(not(windows))]
fn end_process_after_restore() {}

#[cfg(test)]
mod connect_during_tests {
    use super::connect_during;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;
    use tokio::task::spawn_blocking;

    /// A terminal that is ready once `rx` fires, and gives up after 5 s.
    fn slow_terminal(rx: Receiver<()>) -> impl FnOnce() -> std::io::Result<&'static str> {
        move || {
            rx.recv_timeout(Duration::from_secs(5))
                .map(|()| "terminal")
                .map_err(std::io::Error::other)
        }
    }

    /// W-TUI-49: the connect makes progress before the terminal's first probe reply, on a runtime with one thread too.
    #[tokio::test]
    async fn w_tui_49_the_connect_runs_while_the_terminal_probes_wait() {
        let (tx, rx) = channel();
        let connect = async move {
            tokio::task::yield_now().await;
            tx.send(()).unwrap();
            "agent"
        };
        let both = connect_during(connect, spawn_blocking(slow_terminal(rx))).await;
        assert_eq!(both.unwrap(), ("terminal", "agent"));
    }

    /// A connect that fails first still waits for the terminal, so its error is printed on a restored one.
    #[tokio::test]
    async fn w_tui_49_a_failed_connect_waits_for_the_terminal() {
        let (tx, rx) = channel();
        let connect = async {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                tx.send(()).unwrap();
            });
            Err::<(), _>("refused")
        };
        let both = connect_during(connect, spawn_blocking(slow_terminal(rx))).await;
        assert_eq!(both.unwrap(), ("terminal", Err("refused")));
    }

    /// A terminal that cannot start ends the run at once, not when the connect is done.
    #[tokio::test]
    async fn w_tui_49_a_failed_terminal_does_not_wait_for_the_connect() {
        let connect = std::future::pending::<()>();
        let no_terminal = || std::io::Result::<()>::Err(std::io::Error::other("no terminal"));
        let both = tokio::time::timeout(
            Duration::from_secs(5),
            connect_during(connect, spawn_blocking(no_terminal)),
        );
        assert!(both.await.expect("ends at once").is_err());
    }
}

#[cfg(test)]
mod exit_code_tests {
    use super::forced_exit_code;

    #[test]
    fn forced_exit_code_is_zero_for_ok_and_one_for_err() {
        assert_eq!(forced_exit_code::<(), ()>(&Ok(())), 0);
        assert_eq!(forced_exit_code::<(), ()>(&Err(())), 1);
    }
}
/// Plain-quit "Resume this session with…" lines (after terminal restore).
///
/// A summary, when present (title, last prompt, last response, one line each, width-truncated), precedes the command.
/// That way a glance at the pane shows which session lives there and where it left off.
/// Best-effort: closed-pane EIO/BrokenPipe must not panic (`panic = "abort"`).
fn print_exit_resume_hint(info: &ExitInfo, max_width: usize, w: &mut impl Write) {
    use crate::render::line_utils::truncate_str;
    // Title, prompt and response are model and user text written to the real terminal after the TUI has gone
    let shown = |text: &str| fuigo_tty_utils::scrub_unsafe_display(text, Some(' ')).into_owned();
    let session_id = fuigo_tty_utils::escape_unsafe_display(&info.session_id);
    let _ = writeln!(w);
    if let Some(summary) = &info.summary {
        let _ = writeln!(w, "{}", truncate_str(&shown(&summary.title), max_width));
        if let Some(prompt) = summary.last_prompt.as_deref() {
            let _ = writeln!(
                w,
                "> {}",
                truncate_str(&shown(prompt), max_width.saturating_sub(2))
            );
        }
        if let Some(response) = summary.last_response.as_deref() {
            let _ = writeln!(
                w,
                "  {}",
                truncate_str(&shown(response), max_width.saturating_sub(2))
            );
        }
        let _ = writeln!(w);
    }
    let _ = writeln!(w, "Resume this session with:");
    if info.minimal {
        let _ = writeln!(w, "  fuigo --minimal --resume {session_id}");
    } else {
        let _ = writeln!(w, "  fuigo --resume {session_id}");
    }
}
/// Screen-mode relaunch failure fallback (same quit tail as plain resume).
fn print_relaunch_failure_hint(
    error: &impl std::fmt::Display,
    session_id: &str,
    want_minimal: bool,
    w: &mut impl Write,
) {
    // The error text can carry a path or a message from the OS or a child, so it is scrubbed like the summary
    let error = fuigo_tty_utils::scrub_unsafe_display(&error.to_string(), Some(' ')).into_owned();
    let session_id = fuigo_tty_utils::escape_unsafe_display(session_id);
    let _ = writeln!(w, "Failed to relaunch in requested mode: {error}");
    let _ = writeln!(w, "Resume this session with:");
    let _ = writeln!(
        w,
        "  {}",
        screen_mode_relaunch::screen_mode_relaunch_resume_hint(&session_id, want_minimal),
    );
}
/// Set the console output code page to UTF-8 and enable `ENABLE_VIRTUAL_TERMINAL_PROCESSING` on the stderr console handle.
///
/// **Code page**: the pager outputs UTF-8 (Braille art in the logo, Powerline icons, box-drawing characters).
/// On Windows the default console code page is a legacy OEM page (e.g. CP437).
/// That misreads multi-byte UTF-8 sequences as individual single-byte characters, garbling the output.
/// Setting the output code page to 65001 (UTF-8) fixes this.
///
/// **VTP on stderr**: each console handle (stdin, stdout, stderr) has independent mode flags.
/// `crossterm::enable_raw_mode()` sets flags on stdin only.
/// The pager renders to stderr (via `TermWriter`), so the stderr handle must process its ANSI sequences.
/// Those cover background colors (SGR 48;2;R;G;B), the alternate screen, and cursor control.
/// Without the VTP flag the console silently drops background-color sequences while foreground colors work.
/// That is the "text renders but backgrounds are missing" symptom.
///
/// Best-effort: if any call fails (e.g. stderr is redirected to a file), the pager continues.
/// Rendering may be degraded but the TUI is still usable.
#[cfg(windows)]
fn configure_windows_console() {
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4u32;
    const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    const CP_UTF8: u32 = 65001;
    unsafe extern "system" {
        fn GetStdHandle(nStdHandle: u32) -> *mut core::ffi::c_void;
        fn GetConsoleMode(hConsoleHandle: *mut core::ffi::c_void, lpMode: *mut u32) -> i32;
        fn SetConsoleMode(hConsoleHandle: *mut core::ffi::c_void, dwMode: u32) -> i32;
        fn SetConsoleOutputCP(wCodePageID: u32) -> i32;
    }
    unsafe {
        SetConsoleOutputCP(CP_UTF8);
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        if handle.is_null() || handle == -1_isize as *mut _ {
            return;
        }
        let mut mode: u32 = 0;
        if GetConsoleMode(handle, &mut mode) == 0 {
            return;
        }
        let _ = SetConsoleMode(
            handle,
            mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        );
    }
}
/// On legacy conhost windows (classic `powershell.exe` / `cmd.exe`), native drag-to-select is conhost's **QuickEdit** mode.
/// QuickEdit is controlled by console-input mode flags on the *stdin* handle, not by DEC private-mode escapes.
///
/// Minimal mode's contract is "the terminal owns the mouse", and on conhost merely *skipping* `EnableMouseCapture` is not enough:
///
/// - crossterm's `EnableMouseCapture` is winapi-only on Windows (`is_ansi_code_supported() == false`).
///   It **replaces** the stdin mode with `ENABLE_MOUSE_INPUT | ENABLE_EXTENDED_FLAGS | ENABLE_WINDOW_INPUT`.
///   `ENABLE_EXTENDED_FLAGS` without `ENABLE_QUICK_EDIT_MODE` turns QuickEdit *off*.
/// - `SetConsoleMode` state **outlives the process** for the console window, and teardown historically reset mouse state with ANSI only.
///   One fullscreen/inline run therefore left the window with QuickEdit off and `ENABLE_MOUSE_INPUT` on.
///   That broke native drag-select for every later `--minimal` run in that same window.
///   The report: "works in a fresh cmd window but not in my PowerShell window".
/// - Some PowerShell shortcuts ship QuickEdit disabled per window title (`HKCU\Console\<title>`), so even a pristine window may need it asserted.
///
/// Modern terminals (Windows Terminal, Warp) select host-side and decide "app owns the mouse" from the DEC `?100x` escapes.
/// Minimal never emits those escapes, so these conhost flags are inert there and asserting them is harmless.
/// Everything is best-effort: if stdin is not a console, calls are no-ops.
#[cfg(any(windows, test))]
pub(crate) mod win_native_selection {
    const ENABLE_WINDOW_INPUT: u32 = 0x0008;
    const ENABLE_MOUSE_INPUT: u32 = 0x0010;
    const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
    const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
    /// Stdin console mode for "terminal owns the mouse": QuickEdit on (with the extended-flags gate it needs), app mouse reporting off.
    /// Window-resize events stay on for parity with the capture path; `WINDOW_BUFFER_SIZE_EVENT` is how resize reaches crossterm on conhost.
    /// All other bits are preserved.
    pub(crate) fn native_selection_mode(mode: u32) -> u32 {
        (mode & !ENABLE_MOUSE_INPUT)
            | ENABLE_EXTENDED_FLAGS
            | ENABLE_QUICK_EDIT_MODE
            | ENABLE_WINDOW_INPUT
    }
    #[cfg(windows)]
    pub(crate) use imp::{enable_native_selection, restore_stdin_mode};
    #[cfg(windows)]
    mod imp {
        use std::sync::atomic::{AtomicU64, Ordering};
        const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6u32;
        /// Stdin mode before the first `enable_native_selection`.
        /// `u64::MAX` means "never touched" (the same sentinel scheme crossterm uses for its own capture snapshot).
        /// First writer wins, so repeated enables (e.g. `/mouse` toggles) keep the true original for teardown.
        static ORIGINAL_STDIN_MODE: AtomicU64 = AtomicU64::new(u64::MAX);
        unsafe extern "system" {
            fn GetStdHandle(nStdHandle: u32) -> *mut core::ffi::c_void;
            fn GetConsoleMode(hConsoleHandle: *mut core::ffi::c_void, lpMode: *mut u32) -> i32;
            fn SetConsoleMode(hConsoleHandle: *mut core::ffi::c_void, dwMode: u32) -> i32;
        }
        /// Read the stdin console handle and its current mode.
        /// `None` when stdin is redirected / not a console.
        fn stdin_console_mode() -> Option<(*mut core::ffi::c_void, u32)> {
            unsafe {
                let handle = GetStdHandle(STD_INPUT_HANDLE);
                if handle.is_null() || handle == -1_isize as *mut _ {
                    return None;
                }
                let mut mode: u32 = 0;
                if GetConsoleMode(handle, &mut mode) == 0 {
                    return None;
                }
                Some((handle, mode))
            }
        }
        /// Assert the native-selection stdin mode (QuickEdit on, app mouse reporting off, resize events on).
        /// Snapshots the original mode once for [`restore_stdin_mode`].
        pub(crate) fn enable_native_selection() {
            let Some((handle, mode)) = stdin_console_mode() else {
                return;
            };
            let _ = ORIGINAL_STDIN_MODE.compare_exchange(
                u64::MAX,
                u64::from(mode),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            let new_mode = super::native_selection_mode(mode);
            if new_mode != mode {
                unsafe {
                    let _ = SetConsoleMode(handle, new_mode);
                }
            }
        }
        /// Restore the mode captured by the first `enable_native_selection` (does nothing if it never ran).
        /// Teardown-only; consumes the snapshot so concurrent teardown paths (panic hook, restore_terminal) restore at most once.
        pub(crate) fn restore_stdin_mode() {
            let saved = ORIGINAL_STDIN_MODE.swap(u64::MAX, Ordering::AcqRel);
            let Ok(saved) = u32::try_from(saved) else {
                return;
            };
            if let Some((handle, current)) = stdin_console_mode()
                && current != saved
            {
                unsafe {
                    let _ = SetConsoleMode(handle, saved);
                }
            }
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
        const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
        #[test]
        fn asserts_quick_edit_and_resize_clears_mouse_input() {
            let mode = native_selection_mode(ENABLE_MOUSE_INPUT);
            assert_eq!(mode & ENABLE_MOUSE_INPUT, 0, "app mouse reporting off");
            assert_ne!(mode & ENABLE_QUICK_EDIT_MODE, 0, "QuickEdit on");
            assert_ne!(mode & ENABLE_EXTENDED_FLAGS, 0, "extended-flags gate on");
            assert_ne!(mode & ENABLE_WINDOW_INPUT, 0, "resize events on");
        }
        #[test]
        fn preserves_unrelated_bits() {
            let input = ENABLE_PROCESSED_INPUT | ENABLE_VIRTUAL_TERMINAL_INPUT;
            let mode = native_selection_mode(input);
            assert_eq!(mode & input, input);
        }
        #[test]
        fn idempotent() {
            let once = native_selection_mode(ENABLE_MOUSE_INPUT | ENABLE_PROCESSED_INPUT);
            assert_eq!(native_selection_mode(once), once);
        }
        /// The crossterm capture mode (what a crashed prior run leaves behind) maps to a QuickEdit-on, reporting-off mode.
        #[test]
        fn recovers_from_stale_crossterm_capture_mode() {
            const CROSSTERM_ENABLE_MOUSE_MODE: u32 =
                ENABLE_MOUSE_INPUT | ENABLE_EXTENDED_FLAGS | ENABLE_WINDOW_INPUT;
            let mode = native_selection_mode(CROSSTERM_ENABLE_MOUSE_MODE);
            assert_eq!(mode & ENABLE_MOUSE_INPUT, 0);
            assert_ne!(mode & ENABLE_QUICK_EDIT_MODE, 0);
        }
    }
}
/// Startup cursor-style policy from `[ui].cursor_blink`.
/// `Inherit` (the `None` default) emits no style escapes, so the terminal's configured cursor shape/blink survives.
/// Forcing one was reported as cursor flicker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorStylePolicy {
    /// Leave the terminal's cursor style untouched (default).
    Inherit,
    /// Legacy: `EnableBlinking` and `SetCursorStyle::BlinkingBlock`.
    ForceBlinking,
    /// `DisableBlinking` and `SetCursorStyle::SteadyBlock`.
    ForceSteady,
}
/// Map the `[ui].cursor_blink` tri-state onto the startup policy.
fn cursor_style_policy(cursor_blink: Option<bool>) -> CursorStylePolicy {
    match cursor_blink {
        None => CursorStylePolicy::Inherit,
        Some(true) => CursorStylePolicy::ForceBlinking,
        Some(false) => CursorStylePolicy::ForceSteady,
    }
}
/// Outcome of [`init_terminal`]: the live terminal, the effective screen mode, and any startup type-ahead captured after raw mode was enabled.
pub(crate) struct TerminalInit {
    pub terminal: PagerTerminal,
    /// The *effective* screen mode, which may differ from the requested one (see [`init_terminal`]).
    pub screen_mode: ScreenMode,
    /// Keystrokes the user typed while the app was still loading, captured by the post-raw-mode drains.
    /// Replayed into the composer by [`event_loop::run`].
    pub startup_typeahead: Vec<event_loop::TimedInputEvent>,
}
/// Initialize the terminal for `mode`.
/// Returns the live terminal handle and the *effective* screen mode, which may differ from the requested one.
/// A `Minimal` request downgrades to `Inline` if the inline-viewport probe fails.
/// Minimal's `insert_before` / `set_viewport_height` commit pipeline is a no-op on the `Viewport::Fixed` fallback, so it cannot function there.
/// Also returns any startup type-ahead captured by the post-raw-mode drains.
fn init_terminal(
    mode: ScreenMode,
    minimal_live_rows: u16,
    clear_main_screen: bool,
    frame_tx: crate::render::draw::WriterSender,
    writer_sync: crate::render::draw::WriterSync,
    cursor_blink: Option<bool>,
) -> io::Result<TerminalInit> {
    fuigo_crash_handler::terminal::set_paste_only_restore(mode.is_reader());
    fuigo_crash_handler::enable_terminal_escape_restore();
    terminal::enable_raw_mode().map_err(|error| {
        if mode.is_reader() {
            io::Error::new(
                error.kind(),
                format!("{error}. Use -p for noninteractive input."),
            )
        } else {
            error
        }
    })?;
    #[cfg(windows)]
    configure_windows_console();
    let want_minimal = mode.is_minimal();
    let mut startup_typeahead: Vec<event_loop::TimedInputEvent> = Vec::new();
    let (terminal, screen_mode) = (|| -> io::Result<(PagerTerminal, ScreenMode)> {
        startup_typeahead.extend(event_loop::capture_startup_typeahead(
            std::time::Duration::from_millis(0),
        ));
        if mode.is_reader() {
            set_current_screen_mode(mode);
            set_panic_hook();
            signal_handler::install(mode);
            MOUSE_CAPTURE_ENABLED.store(false, Ordering::Release);
            fuigo_shell::util::with_locked_stderr(|stderr| {
                execute!(stderr, event::EnableBracketedPaste)
            })?;
            event_loop::normalize_startup_submissions(&mut startup_typeahead);
            let backend = CrosstermBackend::new(
                crate::render::draw::TermWriter::new(frame_tx, writer_sync)
                    .map_err(io::Error::other)?,
            );
            let (cols, rows) = terminal::size().unwrap_or((80, 24));
            let view = ratatui::Viewport::Fixed(ratatui::layout::Rect::new(
                0,
                0,
                cols.min(400),
                rows.min(200),
            ));
            let terminal = fuigo_ratatui_inline::Terminal::with_options(
                backend,
                ratatui::TerminalOptions { viewport: view },
            )?;
            return Ok((terminal, mode));
        }
        set_terminal_title("");
        if want_minimal && clear_main_screen {
            fuigo_shell::util::with_locked_stderr(|stderr| {
                execute!(
                    stderr,
                    Clear(ClearType::All),
                    Clear(ClearType::Purge),
                    cursor::MoveTo(0, 0),
                )
            })?;
        }
        if mode.is_fullscreen() {
            fuigo_shell::util::with_locked_stderr(|stderr| execute!(stderr, EnterAlternateScreen))?;
        }
        #[cfg(windows)]
        if want_minimal {
            win_native_selection::enable_native_selection();
        }
        fuigo_shell::util::with_locked_stderr(|stderr| {
            if !want_minimal {
                execute!(stderr, event::EnableMouseCapture)?;
            } else if crate::terminal::terminal_context().mouse_reporting_leaks_as_raw_text() {
                let _ = stderr.write_all(fuigo_crash_handler::terminal::MOUSE_TRACKING_RESET);
            }
            execute!(
                stderr,
                event::EnableFocusChange,
                event::EnableBracketedPaste,
                cursor::Hide,
            )?;
            let policy = cursor_style_policy(cursor_blink);
            match policy {
                CursorStylePolicy::Inherit => {}
                CursorStylePolicy::ForceBlinking => {
                    execute!(
                        stderr,
                        cursor::EnableBlinking,
                        SetCursorStyle::BlinkingBlock
                    )?;
                }
                CursorStylePolicy::ForceSteady => {
                    execute!(stderr, cursor::DisableBlinking, SetCursorStyle::SteadyBlock)?;
                }
            }
            CURSOR_STYLE_FORCED.store(policy != CursorStylePolicy::Inherit, Ordering::Release);
            CURSOR_BLINK_REQUESTED.store(
                policy == CursorStylePolicy::ForceBlinking,
                Ordering::Release,
            );
            io::Result::Ok(())
        })?;
        MOUSE_CAPTURE_ENABLED.store(!want_minimal, Ordering::Release);
        set_current_screen_mode(mode);
        set_panic_hook();
        signal_handler::install(mode);
        let drain_timeout = if crate::terminal::terminal_context().vte_version.is_some() {
            std::time::Duration::from_millis(20)
        } else {
            std::time::Duration::ZERO
        };
        startup_typeahead.extend(event_loop::capture_startup_typeahead(drain_timeout));
        // Resolve the bare Enters kept by the capture: one after non-empty typed text submits,
        // a leading one is dropped.
        event_loop::normalize_startup_submissions(&mut startup_typeahead);
        crate::theme::apply_cursor_color();
        let ctx = crate::terminal::terminal_context();
        let skip_reason: Option<&str> =
            ctx.kitty_skip_reason()
                .or_else(|| match terminal::supports_keyboard_enhancement() {
                    Ok(true) => None,
                    _ => Some("unsupported"),
                });
        // The static environment looked fine but the terminal (or tmux without modifyOtherKeys) gave no Kitty support:
        // modified keys will not arrive, so the shortcut hints must fall back to the classic ones.
        crate::terminal::set_kitty_probe_unsupported(
            ctx.kitty_skip_reason().is_none() && skip_reason == Some("unsupported"),
        );
        crate::terminal::da2::probe_at_startup();
        let flags = crate::terminal::negotiated_kitty_flags(
            skip_reason,
            crate::terminal::da2::detected_packed(),
        );
        if flags.is_empty() {
            tracing::info!(
                kitty.flags = "none",
                kitty.skipped_reason = skip_reason.unwrap_or("unknown"),
                "kitty keyboard protocol skipped"
            );
        } else {
            fuigo_shell::util::with_locked_stderr(|stderr| {
                let _ = execute!(stderr, event::PushKeyboardEnhancementFlags(flags));
            });
            tracing::info!(
                kitty.flags = ?flags,
                kitty.disambiguate = true,
                kitty.report_event_types =
                    flags.contains(event::KeyboardEnhancementFlags::REPORT_EVENT_TYPES),
                kitty.report_all_keys = false,
                "kitty keyboard protocol pushed"
            );
        }
        crate::terminal::set_pushed_kitty_flags(flags);
        if mode.is_fullscreen() {
            let backend = CrosstermBackend::new(
                crate::render::draw::TermWriter::new(frame_tx, writer_sync)
                    .map_err(io::Error::other)?,
            );
            Ok((
                fuigo_ratatui_inline::Terminal::new(backend)?,
                ScreenMode::Fullscreen,
            ))
        } else {
            let (cols, rows) = crossterm::terminal::size()?;
            let viewport_rows = if want_minimal {
                minimal_live_rows.clamp(3, rows.saturating_sub(1).max(3))
            } else {
                rows
            };
            let probe_backend = CrosstermBackend::new(
                crate::render::draw::TermWriter::new(frame_tx.clone(), writer_sync.clone())
                    .map_err(io::Error::other)?,
            );
            if let Ok(term) = fuigo_ratatui_inline::Terminal::with_options(
                probe_backend,
                ratatui::TerminalOptions {
                    viewport: ratatui::Viewport::Inline(viewport_rows),
                },
            ) {
                return Ok((
                    term,
                    if want_minimal {
                        ScreenMode::Minimal
                    } else {
                        ScreenMode::Inline
                    },
                ));
            }
            if want_minimal {
                tracing::warn!(
                    "minimal: inline viewport probe failed; downgrading to full-height inline"
                );
                fuigo_shell::util::with_locked_stderr(|stderr| {
                    execute!(stderr, event::EnableMouseCapture)
                })?;
                MOUSE_CAPTURE_ENABLED.store(true, Ordering::Release);
                let retry_backend = CrosstermBackend::new(
                    crate::render::draw::TermWriter::new(frame_tx.clone(), writer_sync.clone())
                        .map_err(io::Error::other)?,
                );
                if let Ok(term) = fuigo_ratatui_inline::Terminal::with_options(
                    retry_backend,
                    ratatui::TerminalOptions {
                        viewport: ratatui::Viewport::Inline(rows),
                    },
                ) {
                    return Ok((term, ScreenMode::Inline));
                }
            } else {
                tracing::error!("inline viewport probe failed, using Viewport::Fixed");
            }
            fuigo_shell::util::with_locked_stderr(|stderr| {
                execute!(
                    stderr,
                    crossterm::terminal::ScrollUp(rows),
                    cursor::MoveTo(0, 0),
                )
            })?;
            let backend = CrosstermBackend::new(
                crate::render::draw::TermWriter::new(frame_tx, writer_sync)
                    .map_err(io::Error::other)?,
            );
            let term = fuigo_ratatui_inline::Terminal::with_options(
                backend,
                ratatui::TerminalOptions {
                    viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(
                        0, 0, cols, rows,
                    )),
                },
            )?;
            Ok((term, ScreenMode::Inline))
        }
    })()
    .inspect_err(|_| {
        emit_terminal_teardown_sequences(mode, None);
        let _ = terminal::disable_raw_mode();
        signal_handler::mark_restored();
        fuigo_crash_handler::disable_terminal_escape_restore();
    })?;
    Ok(TerminalInit {
        terminal,
        screen_mode,
        startup_typeahead,
    })
}
/// P142: leader notices (`fuigo/leader/notice`) the TUI received but never showed, because no quiet session was on
/// screen before it quit. The leader counts them as delivered, so the TUI prints them after the terminal is restored.
static UNSHOWN_LEADER_NOTICES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// P142: keep `notices` for [`take_unshown_leader_notices`] (the run's exit funnel).
pub(crate) fn keep_unshown_leader_notices(notices: Vec<String>) {
    if let Ok(mut kept) = UNSHOWN_LEADER_NOTICES.lock() {
        kept.extend(notices);
    }
}
/// P142: hand the kept leader notices to `sink` once the terminal restore joined its writer; after a timed-out join
/// they stay kept and nothing is written (the terminal is not reading, and the write would block).
pub(crate) fn print_unshown_leader_notices(
    joined: &io::Result<crate::render::draw::WriterJoin>,
    mut sink: impl FnMut(&str),
) {
    if matches!(joined, Ok(crate::render::draw::WriterJoin::Joined)) {
        for line in take_unshown_leader_notices() {
            sink(&line);
        }
    }
}
/// P142: the leader notices to print after the restore, each once.
pub(crate) fn take_unshown_leader_notices() -> Vec<String> {
    UNSHOWN_LEADER_NOTICES
        .lock()
        .map(|mut kept| std::mem::take(&mut *kept))
        .unwrap_or_default()
}
/// The `WriterJoin` tells the caller whether the terminal is still reading: after a `TimedOut`
/// join every further stderr write blocks until the exit watchdog fires.
fn restore_terminal(
    terminal: PagerTerminal,
    writer_thread: crate::render::draw::WriterThread,
    reader_thread: ReaderThread,
    mode: ScreenMode,
) -> io::Result<crate::render::draw::WriterJoin> {
    let joined = terminal_restore::restore_terminal(terminal, writer_thread, reader_thread, mode);
    // P71: a "files were NOT uploaded" notice printed while the TUI owned the terminal went to the
    // redirected fd 2 (`redirect_native_stderr`, Unix) and was seen by nobody. fd 2 is the terminal
    // again now, so say it. (Elsewhere fd 2 was never redirected and the notice was already printed.)
    #[cfg(unix)]
    if terminal_still_reads(&joined) {
        fuigo_file_utils::destination_gate::replay_notices_since_last_replay(
            crate::best_effort_stderr::eprint_line,
        );
    }
    // P142: leader notices no session on screen showed (kept by the run's exit funnels, error exits included), on
    // every platform, and only while the terminal is still reading: after a timed-out writer join a stderr write would
    // block teardown (an update or relaunch exit arms no watchdog).
    print_unshown_leader_notices(&joined, crate::best_effort_stderr::eprint_line);
    joined
}
/// Whether a line may still be written to the terminal after a restore: only when the writer thread
/// joined. After a timed-out join (or a failed drain) the terminal is not reading, and a stderr write
/// would block until the exit watchdog fires.
#[cfg(unix)]
fn terminal_still_reads(joined: &io::Result<crate::render::draw::WriterJoin>) -> bool {
    matches!(joined, Ok(crate::render::draw::WriterJoin::Joined))
}
pub(crate) fn set_terminal_title(title: &str) {
    if current_screen_mode().is_reader() {
        return;
    }
    let full = terminal_title_string(title);
    fuigo_shell::util::with_locked_stderr(|stderr| {
        let _ = execute!(stderr, SetTitle(full));
    });
}
/// Sanitized/truncated window title.
/// Strips control characters and invisible format characters (keeping ZWJ emoji and valid flags): crossterm's `SetTitle` emits the string raw inside an OSC sequence.
/// An embedded BEL/ESC would terminate the OSC early and let the remainder inject arbitrary escape sequences into the terminal.
/// Titles can arrive from grok.com conversation metadata.
fn terminal_title_string(title: &str) -> String {
    let sanitized = fuigo_tty_utils::scrub_unsafe_title(title);
    if sanitized.is_empty() {
        "fuigo".into()
    } else {
        use unicode_segmentation::UnicodeSegmentation;
        use unicode_width::UnicodeWidthStr;
        let mut width = 0;
        let truncated: String = sanitized
            .graphemes(true)
            .take_while(|grapheme| {
                width += grapheme.width();
                width <= 80 - " - fuigo".width()
            })
            .collect();
        // Keep the title's loose-tag sanitization after truncation as well.
        let truncated = fuigo_tty_utils::strip_loose_tags(&truncated);
        format!("{} - fuigo", truncated)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn regression_terminal_title_display_width() {
        use unicode_width::UnicodeWidthStr;
        for title in [
            "界".repeat(80),
            "👩‍💻".repeat(80),
            format!(r"C:\Users\dev\{}\file.rs", "資料".repeat(40)),
            "a".repeat(100),
        ] {
            let result = terminal_title_string(&title);
            assert!(result.width() <= 80, "width {}: {result}", result.width());
            assert!(result.ends_with(" - fuigo"));
        }
    }

    /// P71: the withheld-upload notice is replayed after a restore only to a terminal that is still reading.
    #[cfg(unix)]
    #[test]
    fn withheld_notices_are_replayed_only_to_a_reading_terminal() {
        use crate::render::draw::WriterJoin;
        assert!(terminal_still_reads(&Ok(WriterJoin::Joined)));
        assert!(!terminal_still_reads(&Ok(WriterJoin::TimedOut)));
        assert!(!terminal_still_reads(&Err(io::Error::other(
            "drain failed"
        ))));
    }
    /// The loop-top gboom keyboard-layer sync runs on the event-loop thread: its push/pop
    /// escapes must ride the writer queue, not an inline stderr write.
    #[cfg(not(windows))]
    #[test]
    fn gboom_keyboard_flags_ride_the_writer_queue() {
        let (tx, rx) = std::sync::mpsc::channel();
        let writer =
            crate::render::draw::EscapeWriter::new(tx, crate::render::draw::WriterSync::new());
        let prev = crate::terminal::pushed_kitty_flags();
        crate::terminal::set_pushed_kitty_flags(
            event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
        );
        push_gboom_keyboard_flags(&writer);
        pop_gboom_keyboard_flags(&writer);
        crate::terminal::set_pushed_kitty_flags(prev);
        let push = rx.try_recv().expect("push escape queued");
        let pop = rx.try_recv().expect("pop escape queued");
        assert!(String::from_utf8_lossy(push.data()).contains("\x1b[>"));
        assert!(String::from_utf8_lossy(pop.data()).contains("\x1b[<"));
        assert!(rx.try_recv().is_err());
    }

    /// `[ui].cursor_blink` tri-state maps to the startup cursor policy; the `None` default must be Inherit (emit nothing).
    #[test]
    fn cursor_blink_config_maps_to_policy() {
        assert_eq!(cursor_style_policy(None), CursorStylePolicy::Inherit);
        assert_eq!(
            cursor_style_policy(Some(true)),
            CursorStylePolicy::ForceBlinking
        );
        assert_eq!(
            cursor_style_policy(Some(false)),
            CursorStylePolicy::ForceSteady
        );
    }
    fn empty_config() -> toml::Value {
        toml::Value::Table(Default::default())
    }
    fn config_with_leader(enabled: bool) -> toml::Value {
        let toml_str = format!("[cli]\nuse_leader = {enabled}");
        toml::from_str(&toml_str).unwrap()
    }
    #[test]
    fn terminal_title_strips_control_characters() {
        // P181: hidden characters go too, but ZWJ emoji and a valid flag stay
        assert_eq!(
            terminal_title_string("a\u{e0041}b\u{00ad}c\u{2028}d"),
            "abcd - fuigo"
        );
        let family = "\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(terminal_title_string(family), format!("{family} - fuigo"));
        let scotland = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}";
        assert_eq!(
            terminal_title_string(scotland),
            format!("{scotland} - fuigo")
        );
        // A cap must keep whole graphemes and never leave loose flag tags behind.
        let cut = format!("{}{scotland}", "a".repeat(72));
        assert_eq!(
            terminal_title_string(&cut),
            format!("{} - fuigo", "a".repeat(72))
        );

        assert_eq!(
            terminal_title_string("evil\x07\x1b]52;c;payload\x07title"),
            "eviltitle - fuigo"
        );
        assert_eq!(terminal_title_string("\x07\x1b\x00"), "fuigo");
        assert_eq!(terminal_title_string(""), "fuigo");
        assert_eq!(terminal_title_string("My chat"), "My chat - fuigo");
    }
    #[test]
    fn hunk_tracker_mode_nothing_set_is_none() {
        assert_eq!(resolve_hunk_tracker_mode(None, None, None), None);
    }
    #[test]
    fn hunk_tracker_mode_empty_env_is_none() {
        assert_eq!(resolve_hunk_tracker_mode(None, Some(""), None), None);
        assert_eq!(resolve_hunk_tracker_mode(None, Some("   "), None), None);
        assert_eq!(resolve_hunk_tracker_mode(None, None, Some("")), None);
    }
    #[test]
    fn hunk_tracker_mode_precedence_cli_over_env_over_config() {
        assert_eq!(
            resolve_hunk_tracker_mode(Some("off"), Some("all_dirty"), Some("agent_only")),
            Some("off".to_string()),
        );
        assert_eq!(
            resolve_hunk_tracker_mode(Some(""), Some("all_dirty"), Some("agent_only")),
            Some("all_dirty".to_string()),
        );
        assert_eq!(
            resolve_hunk_tracker_mode(Some("  "), Some(""), Some("agent_only")),
            Some("agent_only".to_string()),
        );
    }
    #[test]
    fn hunk_tracker_mode_trims_and_passes_off_through() {
        assert_eq!(
            resolve_hunk_tracker_mode(Some(" off "), None, None),
            Some("off".to_string()),
        );
        assert_eq!(
            resolve_hunk_tracker_mode(None, Some("disabled"), None),
            Some("disabled".to_string()),
        );
    }
    #[test]
    fn cli_deny_runs_standalone_and_says_so() {
        let cfg = config_with_leader(true);
        let (mode, skipped) = resolve_leader_for_cli(false, false, true, &cfg, None, true, None);
        assert!(!mode.use_leader && skipped, "--deny keeps the leader out");
        let (mode, skipped) = resolve_leader_for_cli(true, false, true, &cfg, None, true, None);
        assert!(
            !mode.use_leader && skipped,
            "also against an explicit --leader"
        );
        let (mode, skipped) = resolve_leader_for_cli(false, false, false, &cfg, None, true, None);
        assert!(
            mode.use_leader && !skipped,
            "--allow alone keeps the leader"
        );
        let (mode, skipped) = resolve_leader_for_cli(false, true, true, &cfg, None, true, None);
        assert!(!mode.use_leader && !skipped, "--no-leader already said it");
        let off = config_with_leader(false);
        let (mode, skipped) = resolve_leader_for_cli(false, false, true, &off, None, true, None);
        assert!(!mode.use_leader && !skipped, "no leader to skip, no note");
    }
    #[test]
    fn no_leader_flag_wins_over_leader_flag_and_config() {
        let cfg = config_with_leader(true);
        let (use_leader, reason) = resolve_use_leader(true, true, &cfg, None, true, None);
        assert!(!use_leader);
        assert_eq!(reason, None);
    }
    #[test]
    fn leader_flag_enables() {
        let (use_leader, reason) =
            resolve_use_leader(true, false, &empty_config(), None, true, None);
        assert!(use_leader);
        assert_eq!(reason, None);
    }
    #[test]
    fn not_eligible_returns_false() {
        let cfg = config_with_leader(true);
        let (use_leader, reason) = resolve_use_leader(false, false, &cfg, None, false, None);
        assert!(!use_leader);
        assert_eq!(reason, None);
    }
    #[test]
    fn config_toml_enables() {
        let cfg = config_with_leader(true);
        let (use_leader, reason) = resolve_use_leader(false, false, &cfg, None, true, None);
        assert!(use_leader);
        assert_eq!(reason, None);
    }
    #[test]
    fn config_toml_disables() {
        let cfg = config_with_leader(false);
        let (use_leader, reason) = resolve_use_leader(false, false, &cfg, None, true, None);
        assert!(!use_leader);
        assert_eq!(reason, Some("config"));
    }
    #[test]
    fn default_is_false() {
        let (use_leader, reason) =
            resolve_use_leader(false, false, &empty_config(), None, true, None);
        assert!(!use_leader);
        assert_eq!(reason, None);
    }
    /// 1.0.36 item a (design test 9): a process launch policy vetoes leader mode from the CLI, config and remote alike,
    /// keeps the policy reason (no leftover-leader reclaim), and an explicit `--leader` is a conflict.
    #[test]
    fn launch_policy_vetoes_leader_mode_from_every_source() {
        let on = config_with_leader(true);
        let off = config_with_leader(false);
        for (label, leader_flag, no_leader, cfg) in [
            ("--leader", true, false, &empty_config()),
            ("config on", false, false, &on),
            ("config off", false, false, &off),
            ("--no-leader", false, true, &on),
            ("default", false, false, &empty_config()),
        ] {
            let resolved =
                resolve_leader_mode_inner(leader_flag, no_leader, cfg, None, true, None, true);
            let unset =
                resolve_leader_mode_inner(leader_flag, no_leader, cfg, None, true, None, false);
            assert!(
                !resolved.use_leader,
                "{label}: a launch policy means standalone"
            );
            assert_eq!(
                resolved.policy_disable_reason, unset.policy_disable_reason,
                "{label}"
            );
            assert_eq!(
                resolved.disabled_by_launch_policy, unset.use_leader,
                "{label}"
            );
            assert_eq!(resolved.launch_policy_conflict, leader_flag, "{label}");
            assert!(
                !unset.disabled_by_launch_policy && !unset.launch_policy_conflict,
                "{label}: unset is unchanged"
            );
            assert_eq!(
                unset,
                resolve_leader_mode(leader_flag, no_leader, cfg, None, true, None),
                "{label}"
            );
        }
        #[cfg(feature = "release-dist")]
        {
            let rs = fuigo_shell::util::config::RemoteSettings {
                leader_mode: Some(true),
                ..Default::default()
            };
            let resolved = resolve_leader_mode_inner(
                false,
                false,
                &empty_config(),
                Some(&rs),
                true,
                None,
                true,
            );
            assert!(
                !resolved.use_leader
                    && resolved.disabled_by_launch_policy
                    && !resolved.launch_policy_conflict
            );
        }
    }
    #[test]
    fn cli_flag_overrides_config() {
        let cfg = config_with_leader(false);
        let (use_leader, reason) = resolve_use_leader(true, false, &cfg, None, true, None);
        assert!(use_leader);
        assert_eq!(reason, None);
    }
    #[test]
    fn sandbox_confinement_refuses_leader_even_with_leader_flag_and_config_on() {
        let cfg = config_with_leader(true);
        let (use_leader, reason) =
            resolve_use_leader(true, false, &cfg, None, true, Some("strict"));
        assert!(!use_leader);
        assert_eq!(reason, None);
    }
    /// `disabled_by_confinement` across the four leader/sandbox cells, driven by every input that can decide leader mode, not just
    /// `[cli] use_leader`.
    #[test]
    fn matrix_reports_the_profile_only_when_the_sandbox_takes_leader_mode_away() {
        let on = config_with_leader(true);
        let off = config_with_leader(false);
        let sandbox = Some("strict");
        for (label, leader_flag, cfg) in [
            ("config on", false, &on),
            ("--leader", true, &empty_config()),
            ("--leader over config off", true, &off),
        ] {
            let resolved = resolve_leader_mode(leader_flag, false, cfg, None, true, sandbox);
            assert!(!resolved.use_leader, "{label}: leader must be vetoed");
            assert_eq!(
                resolved.disabled_by_confinement,
                Some("strict"),
                "{label}: the profile that took leader mode away must be named"
            );
        }
        for (label, cfg, expect_leader) in [("leader on", &on, true), ("leader off", &off, false)] {
            let resolved = resolve_leader_mode(false, false, cfg, None, true, None);
            assert_eq!(resolved.use_leader, expect_leader, "{label}");
            assert_eq!(resolved.disabled_by_confinement, None, "{label}");
        }
        for (label, leader_flag, no_leader_flag, cfg, eligible) in [
            ("config off", false, false, &off, true),
            ("--no-leader over config on", false, true, &on, true),
            ("default", false, false, &empty_config(), true),
            ("ineligible mode with config on", false, false, &on, false),
        ] {
            let resolved =
                resolve_leader_mode(leader_flag, no_leader_flag, cfg, None, eligible, sandbox);
            assert!(!resolved.use_leader, "{label}");
            assert_eq!(
                resolved.disabled_by_confinement, None,
                "{label}: the sandbox took nothing away, so it must stay silent"
            );
        }
    }
    #[test]
    fn sandbox_notice_names_the_profile_without_promising_enforcement() {
        let mut out = Vec::new();
        print_leader_disabled_by_sandbox("strict", &mut out);
        let msg = String::from_utf8(out).expect("utf-8");
        assert!(msg.contains("'strict'"), "must name the profile: {msg}");
        assert!(
            msg.contains("was requested"),
            "must describe the request, not enforcement: {msg}"
        );
        assert!(
            !msg.contains("is active"),
            "must not claim the profile is enforced: {msg}"
        );
        assert!(
            msg.contains("Disable the profile at the source"),
            "must say how to get leader mode back: {msg}"
        );
        assert_eq!(msg.lines().count(), 1, "single line: {msg}");
    }
    #[test]
    fn sandbox_confinement_preserves_config_off_reclaim_reason() {
        let cfg = config_with_leader(false);
        let (use_leader, reason) =
            resolve_use_leader(false, false, &cfg, None, true, Some("strict"));
        assert!(!use_leader);
        assert_eq!(reason, Some("config"));
    }
    fn try_parse_pager(args: &[&str]) -> Result<PagerArgs, clap::Error> {
        use clap::Parser;
        PagerArgs::try_parse_from(args)
    }
    #[test]
    fn cli_leader_and_no_leader_conflict() {
        let result = try_parse_pager(&["fuigo-pager", "--leader", "--no-leader"]);
        assert!(result.is_err());
    }
    #[test]
    fn cli_leader_flag_parses() {
        let args = try_parse_pager(&["fuigo-pager", "--leader"]).unwrap();
        assert!(args.leader);
        assert!(!args.no_leader);
    }
    #[test]
    fn cli_no_leader_flag_parses() {
        let args = try_parse_pager(&["fuigo-pager", "--no-leader"]).unwrap();
        assert!(!args.leader);
        assert!(args.no_leader);
    }
    #[test]
    fn cli_hidden_memory_compat_flags_parse_and_collapse() {
        let enabled = try_parse_pager(&["fuigo-pager", "--experimental-memory"]).unwrap();
        assert_eq!(enabled.memory_enabled_override(), Some(true));
        assert_eq!(
            enabled.memory_override_flag(),
            Some("--experimental-memory")
        );
        let disabled = try_parse_pager(&["fuigo-pager", "--no-memory"]).unwrap();
        assert_eq!(disabled.memory_enabled_override(), Some(false));
        assert_eq!(disabled.memory_override_flag(), Some("--no-memory"));
        let deferred = try_parse_pager(&["fuigo-pager"]).unwrap();
        assert_eq!(deferred.memory_enabled_override(), None);
        assert_eq!(deferred.memory_override_flag(), None);
    }
    #[test]
    fn cli_hidden_memory_compat_flags_conflict() {
        assert!(try_parse_pager(&["fuigo-pager", "--experimental-memory", "--no-memory"]).is_err());
    }
    #[test]
    fn cli_memory_flush_flag_parses() {
        let args = try_parse_pager(&["fuigo-pager", "--memory-flush"]).unwrap();
        assert!(args.memory_flush);
        assert!(!try_parse_pager(&["fuigo-pager"]).unwrap().memory_flush);
    }
    #[test]
    fn cli_neither_leader_flag_defaults_false() {
        let args = try_parse_pager(&["fuigo-pager"]).unwrap();
        assert!(!args.leader);
        assert!(!args.no_leader);
    }
    #[test]
    fn no_leader_flag_overrides_config_for_tui_fallback() {
        let cfg = config_with_leader(true);
        let (use_leader, reason) = resolve_use_leader(false, true, &cfg, None, true, None);
        assert!(!use_leader);
        assert_eq!(reason, None);
    }
    /// clap accepts top-level --leader with agent subcommand, so main() must reject the combination at runtime.
    #[test]
    fn cli_top_level_leader_with_agent_subcommand_parses_flag() {
        let args = try_parse_pager(&["fuigo-pager", "--leader", "agent"]).unwrap();
        assert!(args.leader);
        assert!(matches!(args.command, Some(Command::Agent(_))));
    }
    #[test]
    fn cli_top_level_no_leader_with_agent_subcommand_parses_flag() {
        let args = try_parse_pager(&["fuigo-pager", "--no-leader", "agent"]).unwrap();
        assert!(args.no_leader);
        assert!(matches!(args.command, Some(Command::Agent(_))));
    }
    #[test]
    fn remote_settings_none_falls_through_to_default() {
        let (use_leader, reason) =
            resolve_use_leader(false, false, &empty_config(), None, true, None);
        assert!(!use_leader);
        assert_eq!(reason, None);
    }
    #[cfg(feature = "release-dist")]
    #[test]
    fn remote_settings_leader_mode_true_enables_leader() {
        let rs = fuigo_shell::util::config::RemoteSettings {
            leader_mode: Some(true),
            ..Default::default()
        };
        let (use_leader, reason) =
            resolve_use_leader(false, false, &empty_config(), Some(&rs), true, None);
        assert!(use_leader);
        assert_eq!(reason, None);
    }
    #[cfg(feature = "release-dist")]
    #[test]
    fn remote_settings_leader_mode_false_disables_leader() {
        let rs = fuigo_shell::util::config::RemoteSettings {
            leader_mode: Some(false),
            ..Default::default()
        };
        let (use_leader, reason) =
            resolve_use_leader(false, false, &empty_config(), Some(&rs), true, None);
        assert!(!use_leader);
        assert_eq!(reason, Some("remote"));
    }
    #[cfg(feature = "release-dist")]
    #[test]
    fn remote_settings_unknown_leader_mode_is_not_policy_disable() {
        let rs = fuigo_shell::util::config::RemoteSettings {
            leader_mode: None,
            ..Default::default()
        };
        let (use_leader, reason) =
            resolve_use_leader(false, false, &empty_config(), Some(&rs), true, None);
        assert!(!use_leader);
        assert_eq!(reason, None);
    }
    #[cfg(feature = "release-dist")]
    #[test]
    fn config_toml_overrides_remote_settings() {
        let rs = fuigo_shell::util::config::RemoteSettings {
            leader_mode: Some(true),
            ..Default::default()
        };
        let cfg = config_with_leader(false);
        let (use_leader, reason) = resolve_use_leader(false, false, &cfg, Some(&rs), true, None);
        assert!(!use_leader);
        assert_eq!(reason, Some("config"));
    }
    #[test]
    fn cli_resume_parses_session_id() {
        let args = try_parse_pager(&["fuigo-pager", "--resume", "abc-123"]).unwrap();
        assert_eq!(args.session_to_resume(), Some("abc-123"));
    }
    #[test]
    fn cli_short_r_parses_session_id() {
        let args = try_parse_pager(&["fuigo-pager", "-r", "abc-123"]).unwrap();
        assert_eq!(args.session_to_resume(), Some("abc-123"));
    }
    #[test]
    fn cli_load_alias_parses_session_id() {
        let args = try_parse_pager(&["fuigo-pager", "--load", "abc-123"]).unwrap();
        assert_eq!(args.session_to_resume(), Some("abc-123"));
    }
    #[test]
    fn cli_resume_preferred_over_load() {
        let mut args = try_parse_pager(&["fuigo-pager", "--resume", "from-resume"]).unwrap();
        args.load_session = Some("from-load".into());
        assert_eq!(args.session_to_resume(), Some("from-resume"));
    }
    #[test]
    fn cli_continue_flag_parses() {
        let args = try_parse_pager(&["fuigo-pager", "--continue"]).unwrap();
        assert!(args.continue_last_session);
        assert_eq!(args.session_to_resume(), None);
    }
    #[test]
    fn cli_continue_short_c_parses() {
        let args = try_parse_pager(&["fuigo-pager", "-c"]).unwrap();
        assert!(args.continue_last_session);
    }
    #[test]
    fn cli_resume_no_id_sets_empty_sentinel() {
        let args = try_parse_pager(&["fuigo-pager", "--resume"]).unwrap();
        assert_eq!(args.resume_session.as_deref(), Some(""));
        assert!(args.resume_most_recent());
        assert_eq!(args.session_to_resume(), None);
    }
    #[test]
    fn cli_short_r_no_id_sets_empty_sentinel() {
        let args = try_parse_pager(&["fuigo-pager", "-r"]).unwrap();
        assert_eq!(args.resume_session.as_deref(), Some(""));
        assert!(args.resume_most_recent());
    }
    #[test]
    fn cli_resume_with_id_is_not_most_recent() {
        let args = try_parse_pager(&["fuigo-pager", "--resume", "abc-123"]).unwrap();
        assert!(!args.resume_most_recent());
        assert_eq!(args.session_to_resume(), Some("abc-123"));
    }
    #[test]
    fn cli_no_resume_is_not_most_recent() {
        let args = try_parse_pager(&["fuigo-pager"]).unwrap();
        assert!(!args.resume_most_recent());
    }
    #[test]
    fn cli_continue_conflicts_with_resume() {
        let result = try_parse_pager(&["fuigo-pager", "--continue", "--resume", "abc"]);
        assert!(result.is_err());
    }
    #[test]
    fn cli_continue_conflicts_with_load() {
        let result = try_parse_pager(&["fuigo-pager", "--continue", "--load", "abc"]);
        assert!(result.is_err());
    }
    #[test]
    fn cli_no_session_flags_defaults() {
        let args = try_parse_pager(&["fuigo-pager"]).unwrap();
        assert!(!args.continue_last_session);
        assert!(args.worktree.is_none());
        assert_eq!(args.session_to_resume(), None);
        assert!(!args.chat());
    }
    /// Without the optional feature the flag must not exist at all: a stable binary given that flag fails clap parsing instead of silently ignoring.
    #[test]
    fn cli_chat_flag_rejected_without_feature() {
        assert!(try_parse_pager(&["fuigo-pager", "--chat"]).is_err());
    }
    #[test]
    fn cli_local_workspace_flags_rejected_without_feature() {
        assert!(try_parse_pager(&["fuigo-pager", "--local-workspace-attach=srv"]).is_err());
        assert!(try_parse_pager(&["fuigo-pager", "--local-workspace"]).is_err());
        assert!(try_parse_pager(&["fuigo-pager", "--local-workspace-cwd=/tmp"]).is_err());
    }
    #[test]
    fn chat_mode_leader_guard_truth_table() {
        assert!(session_startup::chat_mode_conflicts_with_leader(true, true));
        assert!(!session_startup::chat_mode_conflicts_with_leader(
            true, false
        ));
        assert!(!session_startup::chat_mode_conflicts_with_leader(
            false, true
        ));
        assert!(!session_startup::chat_mode_conflicts_with_leader(
            false, false
        ));
    }
    #[test]
    fn cli_worktree_flag_parses() {
        let args = try_parse_pager(&["fuigo-pager", "--worktree"]).unwrap();
        assert_eq!(args.worktree.as_deref(), Some(""));
    }
    #[test]
    fn cli_worktree_short_w_parses() {
        let args = try_parse_pager(&["fuigo-pager", "-w"]).unwrap();
        assert_eq!(args.worktree.as_deref(), Some(""));
    }
    #[test]
    fn cli_worktree_with_label() {
        let args = try_parse_pager(&["fuigo-pager", "-w", "my-label"]).unwrap();
        assert_eq!(args.worktree.as_deref(), Some("my-label"));
    }
    #[test]
    fn cli_worktree_long_with_label() {
        let args = try_parse_pager(&["fuigo-pager", "--worktree", "fix-bug"]).unwrap();
        assert_eq!(args.worktree.as_deref(), Some("fix-bug"));
    }
    #[test]
    fn cli_worktree_with_empty_string() {
        let args = try_parse_pager(&["fuigo-pager", "-w", ""]).unwrap();
        assert_eq!(args.worktree.as_deref(), Some(""));
    }
    #[test]
    fn cli_worktree_with_resume_parses() {
        let args = try_parse_pager(&["fuigo-pager", "-w", "--resume", "abc"]).unwrap();
        assert_eq!(args.worktree.as_deref(), Some(""));
        assert_eq!(args.session_to_resume(), Some("abc"));
    }
    #[test]
    fn cli_worktree_label_with_resume() {
        let args = try_parse_pager(&["fuigo-pager", "-w", "my-label", "--resume", "abc"]).unwrap();
        assert_eq!(args.worktree.as_deref(), Some("my-label"));
        assert_eq!(args.session_to_resume(), Some("abc"));
    }
    #[test]
    fn cli_worktree_default_none() {
        let args = try_parse_pager(&["fuigo-pager"]).unwrap();
        assert!(args.worktree.is_none());
    }
    #[test]
    fn cli_session_id_parses() {
        let args = try_parse_pager(&["fuigo-pager", "--session-id", "my-id"]).unwrap();
        assert_eq!(args.session_id.as_deref(), Some("my-id"));
        assert!(matches!(
            args.session_startup_intent().unwrap(),
            crate::app::session_startup::SessionStartupIntent::NewWithId { .. }
        ));
    }
    #[test]
    fn cli_session_id_short_s_parses() {
        let args = try_parse_pager(&["fuigo-pager", "-s", "my-id"]).unwrap();
        assert_eq!(args.session_id.as_deref(), Some("my-id"));
    }
    #[test]
    fn cli_session_id_with_resume_requires_fork() {
        let args = try_parse_pager(&["fuigo-pager", "-s", "a", "--resume", "b"]).unwrap();
        assert!(args.session_startup_intent().is_err());
    }
    #[test]
    fn cli_session_id_with_continue_requires_fork() {
        let args = try_parse_pager(&["fuigo-pager", "-s", "a", "--continue"]).unwrap();
        assert!(args.session_startup_intent().is_err());
    }
    #[test]
    fn cli_session_id_with_resume_and_fork_ok() {
        let args = try_parse_pager(&["fuigo-pager", "-s", "a", "--resume", "b", "--fork-session"])
            .unwrap();
        assert!(args.session_startup_intent().is_ok());
    }
    #[test]
    fn cli_session_id_default_none() {
        let args = try_parse_pager(&["fuigo-pager"]).unwrap();
        assert!(args.session_id.is_none());
    }
    #[test]
    fn cli_no_alt_screen_flag_parses() {
        let args = try_parse_pager(&["fuigo-pager", "--no-alt-screen"]).unwrap();
        assert!(args.no_alt_screen);
    }
    #[test]
    fn cli_no_alt_screen_default_false() {
        let args = try_parse_pager(&["fuigo-pager"]).unwrap();
        assert!(!args.no_alt_screen);
    }
    #[test]
    fn cli_command_name_is_fuigo() {
        use clap::CommandFactory;
        assert_eq!(PagerArgs::command().get_name(), "fuigo");
    }
    #[test]
    fn cli_help_output_header() {
        use clap::CommandFactory;
        let help = PagerArgs::command().render_long_help().to_string();
        let first_5: Vec<&str> = help.lines().take(5).collect();
        assert_eq!(
            first_5,
            vec![
                "Fuigo TUI",
                "",
                "Usage: fuigo [OPTIONS] [PROMPT]... [COMMAND]",
                "",
                "Arguments:",
            ]
        );
        assert!(help.find("Arguments:\n").unwrap() < help.find("Options:\n").unwrap());
        assert!(help.find("Options:\n").unwrap() < help.find("Commands:\n").unwrap());
    }
    #[test]
    fn cli_completions_parses() {
        use clap_complete::Shell;
        let args = try_parse_pager(&["fuigo-pager", "completions", "zsh"]).unwrap();
        assert!(matches!(
            args.command,
            Some(Command::Completions { shell: Shell::Zsh })
        ));
        let args = try_parse_pager(&["fuigo-pager", "completions", "bash"]).unwrap();
        assert!(matches!(
            args.command,
            Some(Command::Completions { shell: Shell::Bash })
        ));
    }
    /// Always fails writes with EIO (os error 5), like a closed-pane stderr.
    struct AlwaysFailWrite;
    impl Write for AlwaysFailWrite {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(5))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(5))
        }
    }
    /// [`ExitInfo`] with no summary, as built for inline/minimal quits.
    fn bare_exit_info(session_id: &str, minimal: bool) -> ExitInfo {
        ExitInfo {
            session_id: session_id.to_string(),
            minimal,
            summary: None,
        }
    }
    #[test]
    fn print_exit_resume_hint_writes_expected_lines() {
        let mut buf = Vec::new();
        print_exit_resume_hint(&bare_exit_info("sess-abc", false), 80, &mut buf);
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "\nResume this session with:\n  fuigo --resume sess-abc\n"
        );
    }
    #[test]
    fn print_exit_resume_hint_includes_minimal_flag() {
        let mut buf = Vec::new();
        print_exit_resume_hint(&bare_exit_info("sess-abc", true), 80, &mut buf);
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "\nResume this session with:\n  fuigo --minimal --resume sess-abc\n"
        );
    }
    #[test]
    fn print_exit_resume_hint_includes_session_summary() {
        let info = ExitInfo {
            session_id: "sess-abc".to_string(),
            minimal: false,
            summary: Some(ExitSummary {
                title: "Fix flaky CI test".to_string(),
                last_prompt: Some("make the suite deterministic".to_string()),
                last_response: Some("Pinned the seed; 200 consecutive green runs.".to_string()),
            }),
        };
        let mut buf = Vec::new();
        print_exit_resume_hint(&info, 80, &mut buf);
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            concat!(
                "\n",
                "Fix flaky CI test\n",
                "> make the suite deterministic\n",
                "  Pinned the seed; 200 consecutive green runs.\n",
                "\n",
                "Resume this session with:\n",
                "  fuigo --resume sess-abc\n",
            )
        );
    }
    #[test]
    fn print_exit_resume_hint_truncates_summary_to_width() {
        let info = ExitInfo {
            session_id: "sess-abc".to_string(),
            minimal: false,
            summary: Some(ExitSummary {
                title: "t".repeat(50),
                last_prompt: Some("p".repeat(50)),
                last_response: Some("r".repeat(50)),
            }),
        };
        let mut buf = Vec::new();
        print_exit_resume_hint(&info, 20, &mut buf);
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains(&format!("\n{}…\n", "t".repeat(19))));
        assert!(out.contains(&format!("\n> {}…\n", "p".repeat(17))));
        assert!(out.contains(&format!("\n  {}…\n", "r".repeat(17))));
        assert!(out.contains("  fuigo --resume sess-abc\n"));
    }
    /// P181: the sandbox profile name can come from a resumed session's saved summary or from config, so the
    /// startup note writes it as inert visible text: no ESC (OSC 52 clipboard, title, screen clear), CR or LF.
    #[test]
    fn the_sandbox_note_carries_a_hostile_profile_name_as_inert_text() {
        let hostile = "\u{1b}]52;c;c3RvbGVu\u{7}\u{1b}]0;owned\u{7}\u{1b}[2J\u{1b}[H\r\u{1b}[Knote: fake\nnote: forged";
        let mut out = Vec::new();
        print_leader_disabled_by_sandbox(hostile, &mut out);
        let text = String::from_utf8(out).expect("utf8");
        let body = text.strip_suffix('\n').expect("one trailing newline");
        assert!(body.starts_with("note: sandbox profile '"), "{text:?}");
        assert!(body.ends_with("to use the leader."), "{text:?}");
        assert!(
            !body
                .chars()
                .any(|c| c.is_control() || fuigo_tty_utils::is_unsafe_display_char(c)),
            "no control byte in the note: {text:?}"
        );
        assert!(body.contains("' note: fake note: forged'"), "{text:?}");
    }

    /// P181 (S5, M1, d): the sandbox note's quoted profile cannot contain its own closing quote.
    #[test]
    fn the_sandbox_note_profile_cannot_close_its_quote() {
        let mut out = Vec::new();
        print_leader_disabled_by_sandbox("x' was requested, so forged '", &mut out);
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.starts_with(
                "note: sandbox profile 'x\\' was requested, so forged \\'' was requested"
            ),
            "{text:?}"
        );
    }

    /// P181 (sweep): the quit tail prints the session title and the last prompt and response, which are model and user
    /// text, and the relaunch error, onto the real terminal after the TUI has gone, so no escape or hidden character may
    /// ride along. The session id in the command is shown as percent bytes so a copy keeps its meaning.
    #[test]
    fn exit_hints_carry_no_terminal_control_or_hidden_character() {
        let info = ExitInfo {
            session_id: "sess\u{1b}]0;x\u{7}-abc".to_string(),
            minimal: false,
            summary: Some(ExitSummary {
                title: "ti\u{1b}]0;owned\u{7}tle\u{e0041}".to_string(),
                last_prompt: Some("pro\u{9b}31mmpt\u{2028}next".to_string()),
                last_response: Some("re\u{1b}[2Jsp\u{00ad}onse".to_string()),
            }),
        };
        let mut buf = Vec::new();
        print_exit_resume_hint(&info, 80, &mut buf);
        print_relaunch_failure_hint(
            &"bad\u{1b}]52;c;AAAA\u{7}\u{202e}err",
            &info.session_id,
            false,
            &mut buf,
        );
        let out = String::from_utf8(buf).unwrap();
        assert!(
            !out.chars()
                .any(|c| c != '\n' && fuigo_tty_utils::is_unsafe_display_char(c)),
            "{out:?}"
        );
        assert!(
            out.contains("\ntitle\n> prompt next\n  response\n"),
            "{out:?}"
        );
        assert!(out.contains("sess%1B]0;x%07-abc"), "{out:?}");
    }
    #[test]
    fn print_relaunch_failure_hint_writes_expected_lines() {
        let mut buf = Vec::new();
        print_relaunch_failure_hint(&"exec failed", "sess-xyz", false, &mut buf);
        let hint = screen_mode_relaunch::screen_mode_relaunch_resume_hint("sess-xyz", false);
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            format!(
                "Failed to relaunch in requested mode: exec failed\n\
                 Resume this session with:\n  {hint}\n"
            )
        );
    }
    /// [`ExitInfo`] with a full summary, for the failing-writer tests.
    fn full_exit_info(session_id: &str) -> ExitInfo {
        ExitInfo {
            summary: Some(ExitSummary {
                title: "title".to_string(),
                last_prompt: Some("prompt".to_string()),
                last_response: Some("response".to_string()),
            }),
            ..bare_exit_info(session_id, false)
        }
    }
    #[test]
    fn print_hints_survive_eio() {
        let mut w = AlwaysFailWrite;
        print_exit_resume_hint(&bare_exit_info("sess-abc", false), 80, &mut w);
        print_exit_resume_hint(&bare_exit_info("sess-abc", true), 80, &mut w);
        print_exit_resume_hint(&full_exit_info("sess-abc"), 80, &mut w);
        print_relaunch_failure_hint(&"exec failed", "sess-xyz", true, &mut w);
        print_leader_disabled_by_sandbox("strict", &mut w);
    }
    /// Close the *read* end so writes on the write end get EPIPE.
    /// SIGPIPE is SIG_IGN, so the write returns BrokenPipe instead of killing the process.
    #[cfg(unix)]
    #[test]
    fn print_hints_survive_closed_pipe() {
        use std::os::unix::io::FromRawFd;
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "pipe() failed");
        unsafe {
            libc::close(fds[0]);
        }
        let mut writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        print_exit_resume_hint(&bare_exit_info("pipe-sid", false), 80, &mut writer);
        print_exit_resume_hint(&bare_exit_info("pipe-sid", true), 80, &mut writer);
        print_exit_resume_hint(&full_exit_info("pipe-sid"), 80, &mut writer);
        print_relaunch_failure_hint(&"exec failed", "pipe-sid", false, &mut writer);
        print_leader_disabled_by_sandbox("strict", &mut writer);
    }
}
