//! Welcome screen: the first thing users see.
//!
//! Layout (top to bottom):
//! - Top margin row (always preserved)
//! - Top bar: repo_root:branch (left), version (right)
//! - Vertically centered content: logo, gap, menu, gap, prompt
//! - Bottom margin

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Padding, Paragraph, Widget, Wrap};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::app::app_view::{AuthMode, AuthState, SessionPickerEntry, TrustState};
use crate::app::consent::ConsentState;
use crate::startup::StartupWarning;
use crate::theme::Theme;
use crate::views::prompt_widget::{PromptFlag, PromptInfo, PromptWidget};
mod consent;
mod hero_box;
pub(crate) mod logo;
mod menu;
mod prompt;
mod toast;
mod top_bar;
mod wind_mark;
pub(crate) mod wind_mark_data;
mod wind_spin;

use menu::render_menu;
pub(crate) use toast::{paint_welcome_toast, wrap_toast_lines};
pub(crate) use top_bar::location_line_at;
use top_bar::render_top_bar;
pub(crate) use wind_spin::{mark_frame, note_visible, set_focused, snap_to_rest, spin_pending};

/// True for VS Code and xterm.js embeds (VS Code-family IDEs and Zed) where quit is `Ctrl+D` (canonical: [`TerminalName::is_vscode_family`]).
fn welcome_in_vscode_family() -> bool {
    crate::terminal::terminal_context().brand.is_vscode_family()
}

/// Build the quit hint spans used in Authenticating sub-screens.
fn quit_hint_spans(theme: &Theme) -> Vec<Span<'static>> {
    let key = if welcome_in_vscode_family() {
        "ctrl+d"
    } else {
        "ctrl+q"
    };
    vec![
        Span::styled(
            key,
            Style::default()
                .fg(theme.accent_user)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  quit", Style::default().fg(theme.gray)),
    ]
}

/// Style for a clickable welcome block: bright primary while `hovered`, else `base`.
/// Shared by the announcement and changelog renderers.
pub(super) fn hover_style(theme: &Theme, hovered: bool, base: Style) -> Style {
    if hovered {
        // Brighten to the primary fg; on the terminal palette the base fgs and text_primary are all
        // `Reset`, so bold carries the cue instead.
        if theme.is_bandless() {
            Style::default()
                .fg(theme.text_primary)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text_primary)
        }
    } else {
        base
    }
}

/// Takes the version badge's row on screens with no shortcuts bar.
pub(super) fn render_pending_hint(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    pending: &crate::views::shortcuts_bar::PendingHint,
) {
    let key_style = Style::default()
        .fg(theme.text_primary)
        .add_modifier(Modifier::BOLD);
    let action_style = Style::default().fg(theme.gray);
    let line = Line::from(vec![
        Span::styled(format!("  {}", pending.shortcut.display()), key_style),
        Span::styled(":", action_style),
        Span::styled(format!("press again to {}", pending.label), action_style),
    ]);
    buf.set_line(area.x, area.y, &line, area.width);
}

/// Horizontal margin (left and right) in normal mode.
const H_MARGIN: u16 = 2;
/// Horizontal margin in compact mode.
const H_MARGIN_COMPACT: u16 = 1;

/// Minimum width for the menu and changelog sections so they don't resize when the import row toggles.
/// Derivation: "[ " (2) + import-claude label (22) + gap (4) + "ctrl+i  [x]" (11) + " ]" (2) = 41.
/// The extra 10 columns leave breathing room.
const MENU_MIN_WIDTH: u16 = 51;

/// Whether the welcome prompt is currently focused (accepting text input).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WelcomePromptFocus {
    #[default]
    Unfocused,
    Focused,
}

/// Result of rendering the welcome screen.
#[derive(Default)]
pub struct WelcomeRenderResult {
    /// Cursor position (if the prompt wants a visible cursor).
    pub cursor_pos: Option<(u16, u16)>,
    /// Terminal image/cursor escapes paired with their ownership transition.
    pub post_flush_escapes: Option<crate::terminal::overlay::PostFlush>,
    /// Hit-test rects for each menu item (for click/hover).
    pub menu_rects: Vec<Rect>,
    /// This frame displayed the folder question and at least one answer row.
    pub trust_painted: bool,
    /// Hit-test rect for the prompt input area (for click to start session).
    pub prompt_rect: Option<Rect>,
    /// Hit-test rect for the import-claude banner (for click to open import modal).
    pub import_banner_rect: Option<Rect>,
    /// Hit areas from the session picker (for mouse hit-testing).
    pub session_picker_hit_areas: Option<crate::views::picker::PickerHitAreas>,
    /// Hit-test rect for the auth copy line (click-to-copy during Authenticating).
    pub auth_url_rect: Option<Rect>,
    /// Hit-test rect for the "show full URL" fallback link.
    pub auth_fallback_rect: Option<Rect>,
    /// Hit-test rect for the "[Refresh]" button on the paywall tier line.
    pub refresh_rect: Option<Rect>,
    /// Hit-test rects for the inline links, tagged with their index, one per row a link wraps to.
    pub consent_link_rects: Vec<(usize, Rect)>,
    /// `None` when this frame did not paint the notice.
    pub consent_legibility: Option<crate::app::consent::ConsentLegibility>,
    /// Whether a "Changelog" menu action was rendered (above Quit).
    /// The input handler uses it to map the extra menu row to the release-notes action once markdown is available.
    pub changelog_action_present: bool,
    /// Hit-test rect for the clickable changelog info block (opens release notes).
    pub changelog_cta_rect: Option<Rect>,
    /// Whether the announcement overflowed (the "expandable" signal).
    pub announcement_truncated: bool,
    /// Hit-test rect for the full announcement block (click anywhere to toggle).
    pub announcement_rect: Option<Rect>,
    /// Hit-test rect for the promo upgrade CTA `[label]` button (click to open).
    pub upgrade_cta_rect: Option<Rect>,
    pub privacy_banner_opt_in_rect: Option<Rect>,
    pub privacy_banner_opt_out_rect: Option<Rect>,
    pub privacy_banner_terms_rect: Option<Rect>,
    pub privacy_banner_policy_rect: Option<Rect>,
}

use hero_box::HERO_BOX_MIN_WIDTH;

/// Prompt input height (shared across hero and stacked layout paths).
const PROMPT_HEIGHT: u16 = 3;
/// Gap between prompt and version line.
const VERSION_GAP: u16 = 1;

/// Computed areas for the welcome screen vertical layout.
pub(super) struct WelcomeLayout {
    pub(super) error: Rect,
    pub(super) menu: Rect,
    /// Stacked info slot below the menu (narrow layout only): it shows either the announcement or the changelog (the announcement takes priority).
    /// Zero in the hero box layout, which uses `hero_info` instead.
    pub(super) changelog: Rect,
    pub(super) tip: Rect,
    pub(super) prompt: Rect,
    pub(super) version: Rect,
    // Hero box sub-rects (all zero when hero box is inactive).
    /// Mark slot above the text column; zero when no mask fits.
    pub(super) hero_mark: Rect,
    /// The text column of the hero layout (version, tagline, info slot, menu); zero when the hero layout is inactive.
    pub(super) hero_box: Rect,
    pub(super) hero_version: Rect,
    pub(super) hero_subtitle: Rect,
    /// In-box info slot: it shows either the announcement or the changelog (the announcement takes priority).
    pub(super) hero_info: Rect,
    pub(super) hero_menu: Rect,
}

/// Inputs to [`WelcomeLayout::compute`] / [`WelcomeLayout::compute_stacked`].
///
/// Bundled (and `Default`-able) so call sites name each field; in particular the two distinct compaction flags can't be silently transposed.
#[derive(Default)]
struct WelcomeLayoutInput<'a> {
    content_area: Rect,
    /// Error/warning row height; 0 when there's nothing to show.
    error_height: u16,
    menu_height: u16,
    tip_height: u16,
    /// Desired changelog height (collapsed to 0 if the terminal is too short).
    changelog_height: u16,
    /// Vertical compaction (session picker visible): skip the logo and the info slot.
    compact: bool,
    /// Horizontal-inset compaction (appearance setting) for the stacked slot.
    prompt_compact: bool,
    announcement: Option<&'a fuigo_announcements::RemoteAnnouncement>,
    /// Whether a long announcement is expanded inline (vs. collapsed to 2 lines).
    expanded: bool,
    /// Whether the info slot reserves a promo upgrade CTA (spacer and button).
    has_upgrade_cta: bool,
    /// Rows reserved for the prompt box.
    /// `None` keeps the default; the blocking screens that paint no prompt pass 0 to give the rows back to their message.
    prompt_height: Option<u16>,
}

/// Cap for the composer rows the welcome layout reserves: half the screen, and never more than the
/// column can give up once the logo is hidden, but never less than the default box.
fn prompt_max_height(input: &WelcomeLayoutInput<'_>) -> u16 {
    let content_height = input.content_area.height;
    // The stacked info slot (announcement or changelog) keeps its rows: the draft pushes the logo out, never the announcement
    let info = match input.announcement {
        Some(ann) => {
            let avail = input
                .content_area
                .width
                .saturating_sub(prompt::prompt_inset(input.prompt_compact) * 2);
            let width = stacked_info_width(avail, content_height, MENU_MIN_WIDTH);
            hero_box::announcement_desired_rows(ann, width, input.expanded, input.has_upgrade_cta)
                .min(stacked_info_budget(
                    input.content_area,
                    input.error_height,
                    input.menu_height,
                    input.tip_height,
                    input.compact,
                ))
        }
        None => input.changelog_height,
    };
    let info_gap = if info > 0 { 1u16 } else { 0 };
    let gap_after_logo = if input.error_height > 0 { 1u16 } else { 0 };
    // Logo hidden: its gap row, the error slot, the menu, the info slot and the one-row flex gap stay
    let fixed_above = 1 + gap_after_logo + input.error_height;
    let column_fit = content_height.saturating_sub(
        fixed_above
            + input.menu_height
            + info_gap
            + info
            + 1
            + WelcomeLayout::fixed_below_with_prompt(input.tip_height, 0),
    );
    (content_height / 2).min(column_fit).max(PROMPT_HEIGHT)
}

impl WelcomeLayout {
    /// Whether the hero box (side-by-side logo and menu inside a border) is active.
    pub(super) fn has_hero_box(&self) -> bool {
        self.hero_box.width > 0 && self.hero_box.height > 0
    }

    pub(super) fn fixed_below(tip_height: u16) -> u16 {
        Self::fixed_below_with_prompt(tip_height, PROMPT_HEIGHT)
    }

    pub(super) fn fixed_below_with_prompt(tip_height: u16, prompt_height: u16) -> u16 {
        let tip_gap = if tip_height > 0 { 1u16 } else { 0 };
        tip_height + tip_gap + prompt_height + VERSION_GAP + 1
    }

    pub(super) fn effective_changelog(
        content_height: u16,
        fixed_above: u16,
        content_slot: u16,
        fixed_below: u16,
        requested: u16,
    ) -> (u16, u16) {
        let gap = if requested > 0 { 1u16 } else { 0 };
        let min_without = fixed_above + content_slot + 1 + fixed_below;
        if requested > 0 && content_height >= min_without + gap + requested {
            (requested, 1)
        } else {
            (0, 0)
        }
    }

    /// Compute the welcome screen layout, allowing the wide hero-box variant.
    fn compute(input: WelcomeLayoutInput<'_>) -> Self {
        Self::compute_inner(input, true)
    }

    /// Compute the welcome screen layout, forced to the stacked variant.
    ///
    /// The blocked screens (login, ZDR gate) render through `render_welcome_blocked`.
    /// That renderer only paints the stacked `logo`/`menu` rects (and never an announcement).
    /// The hero-box layout zeroes those, so the blocked path must stay stacked regardless of terminal size.
    fn compute_stacked(input: WelcomeLayoutInput<'_>) -> Self {
        Self::compute_inner(input, false)
    }

    /// Compute the welcome screen layout.
    ///
    /// Picks hero vs stacked, then measures the info slot (announcement, else changelog) at that layout's slot width before placing rects.
    /// Width depends only on content size, so the two phases cannot disagree.
    /// `allow_hero_box` gates the wide variant; stacked-only callers pass `false`.
    fn compute_inner(input: WelcomeLayoutInput<'_>, allow_hero_box: bool) -> Self {
        let WelcomeLayoutInput {
            content_area,
            error_height,
            menu_height,
            tip_height,
            changelog_height,
            compact,
            prompt_compact,
            announcement,
            expanded,
            has_upgrade_cta,
            prompt_height,
        } = input;
        let zero = Rect::default();
        // Pick hero vs stacked first, independent of the announcement's height
        // The changelog isn't clamped so it must fit as-is, but an announcement clamps to fit, so with one present the box only needs to fit empty
        let gate_info = if announcement.is_some() {
            0
        } else {
            changelog_height
        };
        let hero_prompt_height = prompt_height.unwrap_or(PROMPT_HEIGHT);
        let use_hero_box = allow_hero_box
            && !compact
            && content_area.width >= HERO_BOX_MIN_WIDTH
            && menu_height > 0
            && content_area.height
                >= hero_box::min_content_height_with_prompt(
                    error_height,
                    menu_height,
                    tip_height,
                    gate_info,
                    hero_prompt_height,
                );

        if use_hero_box {
            // The hero box measures and clamps the announcement itself
            return hero_box::compute_hero_box(
                content_area,
                error_height,
                menu_height,
                tip_height,
                changelog_height,
                announcement,
                expanded,
                has_upgrade_cta,
                hero_prompt_height,
            );
        }

        // Stacked info slot: the announcement clamped to the column budget, else the changelog
        // Measure at the centered menu width inside the inset
        let info_height = match announcement {
            Some(ann) => {
                let avail = content_area
                    .width
                    .saturating_sub(prompt::prompt_inset(prompt_compact) * 2);
                let width = stacked_info_width(avail, content_area.height, MENU_MIN_WIDTH);
                hero_box::announcement_desired_rows(ann, width, expanded, has_upgrade_cta).min(
                    stacked_info_budget(
                        content_area,
                        error_height,
                        menu_height,
                        tip_height,
                        compact,
                    ),
                )
            }
            None => changelog_height,
        };

        // The stacked layout draws no wordmark: the Wind mark behind it is the only mark
        let logo_rows = 0u16;

        let gap_after_logo = if error_height > 0 { 1 } else { 0 };
        let tip_gap = if tip_height > 0 { 1u16 } else { 0 };
        let prompt_height = prompt_height.unwrap_or(PROMPT_HEIGHT);
        let fixed_below = Self::fixed_below_with_prompt(tip_height, prompt_height);
        let fixed_above = logo_rows + 1 + gap_after_logo + error_height; // +1 for gap after logo
        // The stacked info slot below the menu holds whichever block is shown (announcement or changelog), matching the hero box's single-slot rule
        let (eff_changelog_height, _) = if !compact {
            Self::effective_changelog(
                content_area.height,
                fixed_above,
                menu_height,
                fixed_below,
                info_height,
            )
        } else {
            (0, 0)
        };
        let eff_changelog_gap = if eff_changelog_height > 0 { 1u16 } else { 0 };
        // Compute top_pad using the *default* menu height (4 items, 7 rows) so the logo position stays constant regardless of picker/focus state
        let top_pad = if compact {
            0
        } else {
            let default_menu_height = 4u16;
            let remaining = content_area.height.saturating_sub(fixed_above);
            remaining
                .saturating_sub(default_menu_height)
                .saturating_sub(eff_changelog_gap + eff_changelog_height)
                .saturating_sub(fixed_below)
                / 3
        };
        let logo_gap = 1u16;
        let flex_gap = 1u16;
        let [
            _,
            _,
            _,
            _,
            error,
            menu,
            _,
            changelog,
            _,
            tip,
            _,
            prompt,
            _,
            version,
        ] = Layout::vertical([
            Constraint::Length(top_pad),
            Constraint::Length(logo_rows),
            Constraint::Length(logo_gap), // gap after logo
            Constraint::Length(gap_after_logo),
            Constraint::Length(error_height),
            Constraint::Length(menu_height),
            Constraint::Length(eff_changelog_gap),
            Constraint::Length(eff_changelog_height),
            Constraint::Min(flex_gap),
            Constraint::Length(tip_height),
            Constraint::Length(tip_gap),
            Constraint::Length(prompt_height),
            Constraint::Length(VERSION_GAP),
            Constraint::Length(1), // version
        ])
        .areas(content_area);
        Self {
            error,
            menu,
            changelog,
            tip,
            prompt,
            version,
            hero_mark: zero,
            hero_box: zero,
            hero_version: zero,
            hero_subtitle: zero,
            hero_info: zero,
            hero_menu: zero,
        }
    }
}

/// Controls what the version badge renders.
pub(super) enum VersionBadgeMode<'a> {
    /// Full badge: team | tier | api_key | **Fuigo** VERSION+channel (right-aligned).
    Full { subscription_tier: Option<&'a str> },
    /// Hero footer: team | api_key | channel (right-aligned, gray).
    HeroFooter,
    /// Hero inline: **Fuigo**  VERSION (left-aligned).
    HeroInline,
}

pub(super) fn render_version_badge(
    version_rect: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    team_name: Option<&str>,
    h_margin: u16,
    credential: Option<&str>,
    mode: VersionBadgeMode<'_>,
) {
    let version_area = Rect {
        width: version_rect.width.saturating_sub(h_margin),
        ..version_rect
    };
    const SEP: &str = "  \u{2502}  ";
    let sep = Span::styled(
        SEP,
        Style::default().fg(theme.gray).add_modifier(Modifier::DIM),
    );
    let mut spans = Vec::new();

    let (show_team, show_tier, show_api_key, align) = match &mode {
        VersionBadgeMode::Full { .. } => (true, true, true, Alignment::Right),
        VersionBadgeMode::HeroFooter => (true, false, true, Alignment::Right),
        VersionBadgeMode::HeroInline => (false, false, false, Alignment::Left),
    };

    if show_team && let Some(team) = team_name {
        spans.push(Span::styled(team, Style::default().fg(theme.gray)));
        spans.push(sep.clone());
    }
    if show_tier
        && let VersionBadgeMode::Full {
            subscription_tier: Some(tier),
        } = &mode
    {
        spans.push(Span::styled(
            format!("Tier: {tier}"),
            Style::default().fg(theme.gray),
        ));
        spans.push(sep.clone());
    }
    // Names the credential in use ("Grok subscription", "Flux Router key"), never a generic "API key".
    if show_api_key && let Some(credential) = credential {
        spans.push(Span::styled(
            format!("Logged in with {credential}"),
            Style::default().fg(theme.gray),
        ));
        spans.push(sep);
    }

    let channel = fuigo_update::channel_label();
    match &mode {
        VersionBadgeMode::Full { .. } => {
            spans.push(Span::styled(
                "Fuigo  ",
                Style::default()
                    .fg(theme.accent_user)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                format!("{}{}", fuigo_version::VERSION, channel),
                Style::default().fg(theme.gray),
            ));
        }
        VersionBadgeMode::HeroFooter => {
            if !channel.is_empty() {
                spans.push(Span::styled(
                    channel.trim(),
                    Style::default().fg(theme.gray),
                ));
            }
        }
        VersionBadgeMode::HeroInline => {
            spans.push(Span::styled(
                "Fuigo  ",
                Style::default()
                    .fg(theme.accent_user)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                fuigo_version::VERSION,
                Style::default().fg(theme.gray),
            ));
        }
    }

    // Only alpha and beta builds print a channel, so on stable the spans can end on a separator.
    if spans.last().is_some_and(|s| s.content == SEP) {
        spans.pop();
    }

    let version_line = Line::from(spans).alignment(align);
    Paragraph::new(version_line).render(version_area, buf);
}

/// Render the prompt box and version line (shared across welcome states).
///
/// When `skip_version` is true the version badge is not rendered (it was
/// already drawn inside the hero box).
#[allow(clippy::too_many_arguments)]
fn render_prompt_and_version(
    layout: &WelcomeLayout,
    content_width: u16,
    buf: &mut Buffer,
    theme: &Theme,
    focus: WelcomePromptFocus,
    prompt: &mut PromptWidget,
    info: &PromptInfo<'_>,
    tip: Option<&str>,
    team_name: Option<&str>,
    h_margin: u16,
    compact: bool,
    pending_hint: Option<crate::views::shortcuts_bar::PendingHint>,
    credential: Option<&str>,
    skip_version: bool,
) -> (
    Option<(u16, u16)>,
    Option<crate::terminal::overlay::PostFlush>,
) {
    let [_, prompt_centered, _] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(content_width),
        Constraint::Min(0),
    ])
    .flex(Flex::Center)
    .areas(layout.prompt);

    if let Some(tip_text) = tip
        && layout.tip.height > 0
    {
        let [_, tip_centered, _] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(content_width),
            Constraint::Min(0),
        ])
        .flex(Flex::Center)
        .areas(layout.tip);
        let inset = prompt::prompt_inset(compact);
        let tip_inset = Rect {
            x: tip_centered.x + inset,
            y: tip_centered.y,
            width: tip_centered.width.saturating_sub(inset * 2),
            height: tip_centered.height,
        };
        crate::tips::render::render_tip(tip_inset, buf, tip_text, crate::tips::render::HINT_INSET);
    }
    let prompt_result =
        prompt::render_prompt(prompt_centered, buf, focus, prompt, info, 2, 2, compact);

    if let Some(pending) = &pending_hint {
        render_pending_hint(layout.version, buf, theme, pending);
    } else if !skip_version {
        render_version_badge(
            layout.version,
            buf,
            theme,
            team_name,
            h_margin,
            credential,
            VersionBadgeMode::Full {
                subscription_tier: None,
            },
        );
    } else {
        render_version_badge(
            layout.version,
            buf,
            theme,
            team_name,
            h_margin,
            credential,
            VersionBadgeMode::HeroFooter,
        );
    }

    prompt_result
}

/// All display state for rendering the welcome screen.
pub struct WelcomeRenderParams<'a> {
    pub prompt_focus: WelcomePromptFocus,
    pub auth_state: &'a AuthState,
    /// Folder-trust state.
    /// When `Pending` (auth done, access granted), the welcome screen renders the trust question instead of the normal prompt.
    pub trust_state: &'a TrustState,
    pub consent_state: &'a crate::app::consent::ConsentState,
    pub consent_hover_link: Option<usize>,
    /// The sign-in picker rows as the dispatcher will run them (`pending_menu::menu_entries`).
    /// Labels carry only masked keys (last four characters).
    pub menu_entries: &'a [crate::app::pending_menu::MenuEntry],
    /// The picker is the `/login` modal.
    pub picker_modal: bool,
    /// A neutral line under the heading: the result of the last picker action.
    pub sign_in_notice: Option<&'a str>,
    pub auth_code_input: &'a str,
    pub auth_code_cursor_byte: usize,
    pub clipboard_delivery: Option<crate::clipboard::ClipboardDelivery>,
    pub show_raw_url: bool,
    pub announcement: Option<&'a fuigo_announcements::RemoteAnnouncement>,
    pub tip: Option<&'a str>,
    pub model_name: &'a str,
    pub flags: &'a [PromptFlag<'a>],
    pub selected: Option<usize>,
    pub team_name: Option<&'a str>,
    pub has_access: bool,
    pub has_claude_import: bool,
    pub mouse_pos: Option<(u16, u16)>,
    pub is_zdr_blocked: bool,
    pub session_picker: Option<&'a [SessionPickerEntry]>,
    pub session_picker_loading: bool,
    pub session_picker_lanes: &'a crate::views::session_picker::SessionPickerLanes,
    pub compact: bool,
    pub pending_hint: Option<crate::views::shortcuts_bar::PendingHint>,
    pub startup_warnings: &'a [StartupWarning],
    pub pending_update_version: Option<&'a str>,
    /// With `pending_update_version`: the package manager's command to run instead of the ctrl+u restart.
    pub pending_update_command: Option<&'a str>,
    /// Recent foreign session offered on ctrl+u, suppressed by a pending update.
    pub foreign_resume_hint: Option<&'a fuigo_foreign_sessions::RecentForeignSession>,
    /// The credential in use, named ("Grok subscription", "Flux Router key"); `None` hides the footer note.
    pub credential: Option<&'a str>,
    pub session_picker_content_results:
        Option<&'a [fuigo_shell::extensions::session_search::SearchSessionHit]>,
    pub session_picker_content_loading: bool,
    /// The query the picker entries were server-fetched with (see [`crate::views::session_picker::effective_filter_query`]).
    pub session_picker_entries_query: Option<&'a str>,
    pub welcome_tick: u64,
    pub gate: Option<&'a fuigo_shell::auth::GateInfo>,
    pub subscription_tier: Option<&'a str>,
    pub session_picker_grouped: bool,
    /// Source filter for the session picker.
    pub session_picker_source_filter: crate::views::session_picker::SourceFilter,
    pub session_picker_pending_delete: bool,
    /// Process-wide `--chat`: the picker lists backend conversations only, so the source filter and local deep search are hidden.
    pub chat_mode: bool,
    /// Live working directory (tracks `Effect::SetWorkingDir`), used to pin the current repo's session group to the top of the picker.
    pub cwd: &'a std::path::Path,
    /// App-level credit balance for showing the usage warning on the welcome screen.
    pub credit_balance: Option<&'a crate::views::credit_bar::CreditBalance>,
    /// Auto top-up rule paired with `credit_balance` for the welcome warning.
    pub auto_topup: Option<&'a crate::views::credit_bar::AutoTopupInfo>,
    /// Whether the consumer billing UI applies (false for team / API-key, which get no credit warning).
    pub usage_visible: bool,
    /// Cached changelog bullets for the welcome screen (up to 3).
    pub changelog_bullets: &'a [String],
    /// Whether full release notes markdown is available (controls the CTA hint).
    pub changelog_has_full_notes: bool,
    /// Whether a long managed-config announcement is expanded inline (vs the default 2-line collapsed view with a trailing `…`).
    pub welcome_announcement_expanded: bool,
    /// Promo upgrade CTA `[label]` to paint below the hero announcement: `Some` drives both the reserved row height and the `[label]` button.
    /// `None` means no CTA on the welcome screen.
    pub upgrade_cta: Option<&'a str>,
    /// Non-blocking welcome privacy banner above the prompt.
    pub privacy_banner: bool,
}

/// Whether the faint background mark belongs behind this welcome state: only the idle, signed-in screen,
/// not login, consent, trust, access-gate or session-picker states.
/// It also steps aside the moment the user types: `prompt_empty` is false as soon as the input holds a character,
/// and the mark returns (settled, no gust replay) if they clear it again.
fn wind_mark_wanted(p: &WelcomeRenderParams<'_>, prompt_empty: bool) -> bool {
    prompt_empty
        && matches!(p.auth_state, AuthState::Done)
        && p.has_access
        && !p.is_zdr_blocked
        && !matches!(p.consent_state, ConsentState::Pending { .. })
        && !matches!(p.trust_state, TrustState::Pending { .. })
        && p.session_picker.is_none()
        && !p.session_picker_loading
}

/// Width of the stacked column (menu, info slot) when its content asks for less.
const STACKED_COLUMN_WIDTH: u16 = 45;

/// Render the welcome screen.
pub fn render_welcome(
    area: Rect,
    buf: &mut Buffer,
    params: &WelcomeRenderParams<'_>,
    prompt: &mut PromptWidget,
    session_picker_state: &mut crate::views::picker::PickerState,
) -> WelcomeRenderResult {
    let theme = Theme::current();
    let h_margin = if params.compact {
        H_MARGIN_COMPACT
    } else {
        H_MARGIN
    };
    let v_margin = 1u16;

    buf.set_style(area, Style::default().bg(theme.bg_base));

    // Announcements only render inside the hero box. Top bar is always 1 row.
    let [_, top_bar_area, content_area, _] = Layout::vertical([
        Constraint::Length(v_margin),
        Constraint::Length(1),
        Constraint::Min(10),
        Constraint::Length(v_margin),
    ])
    .areas(area);

    let top_bar_inner = Rect {
        x: top_bar_area.x + h_margin,
        y: top_bar_area.y,
        width: top_bar_area.width.saturating_sub(h_margin * 2),
        height: 1,
    };
    render_top_bar(top_bar_inner, buf, &theme, None);

    let mut result = match params.auth_state {
        AuthState::Pending { error } => {
            // One picker for first run and `/login`. The rows and their labels come from
            // `pending_menu::menu_entries`, the same list the key and click handlers index into, so
            // the row a user sees is the row that runs. Flux Router leads and is the default.
            use crate::app::pending_menu::{PendingMenuRow, row_shortcut};
            let rows: Vec<PendingMenuRow> = params.menu_entries.iter().map(|e| e.row).collect();
            let shortcuts: Vec<String> = (0..rows.len()).map(|i| row_shortcut(&rows, i)).collect();
            let menu: Vec<(&str, &str)> = params
                .menu_entries
                .iter()
                .enumerate()
                .map(|(i, entry)| (shortcuts[i].as_str(), entry.label.as_str()))
                .collect();
            // No error means first run or the modal, not a failure: say what is being asked in
            // the neutral colour rather than leaving the screen unexplained.
            const CHOOSE: &str = fuigo_shell::auth::provider_status::CHOOSE_LINE;
            let msg = Some(match (error.as_deref(), params.sign_in_notice) {
                (Some(e), _) => (e, theme.accent_error),
                (None, Some(note)) => (note, theme.gray),
                (None, None) => (CHOOSE, theme.gray),
            });
            let info = PromptInfo {
                model_name: params.model_name,
                flags: params.flags,
                multiline: false,
                usage_warning: None,
                usage_warning_critical: false,
            };
            let (menu_rects, post_flush_escapes) = render_welcome_blocked(
                content_area,
                buf,
                msg,
                &menu,
                params.selected,
                Some((prompt, &info)),
                h_margin,
                params.compact,
            );
            WelcomeRenderResult {
                cursor_pos: None,
                post_flush_escapes,
                menu_rects,
                ..Default::default()
            }
        }
        AuthState::Authenticating { auth_url, mode, .. } => {
            let llc = 0;
            let (url_rect, fallback_rect) = render_welcome_authenticating(
                content_area,
                buf,
                &theme,
                llc,
                auth_url.as_deref(),
                *mode,
                params.auth_code_input,
                params.auth_code_cursor_byte,
                params.clipboard_delivery,
                params.show_raw_url,
            );
            WelcomeRenderResult {
                auth_url_rect: url_rect,
                auth_fallback_rect: fallback_rect,
                ..Default::default()
            }
        }
        AuthState::Done if params.is_zdr_blocked => {
            let menu = [("l", "Switch account"), ("q", "Quit")];
            let (menu_rects, post_flush_escapes) = render_welcome_blocked(
                content_area,
                buf,
                Some((
                    "Fuigo is not yet available for this account.",
                    theme.gray_bright,
                )),
                &menu,
                params.selected,
                None,
                h_margin,
                params.compact,
            );
            WelcomeRenderResult {
                post_flush_escapes,
                menu_rects,
                ..Default::default()
            }
        }
        // Folder-trust question: shown after auth, before any session is created, when the cwd has untrusted repo-local config
        // Mirrors the Pending login screen
        // Skipped under ZDR/access gates (the ZDR arm above and the !has_access arm below) since those already block sessions
        // The `if let` destructure makes the `Pending`-only render structurally exhaustive (no `unreachable!`)
        AuthState::Done if params.has_access => {
            // Consent is account-level, so it resolves before the workspace-level trust question.
            if let ConsentState::Pending { notice, .. } = params.consent_state {
                consent::render_consent(
                    content_area,
                    buf,
                    &theme,
                    notice,
                    params.selected,
                    params.consent_hover_link,
                    params.pending_hint,
                    h_margin,
                    params.compact,
                )
            } else if let TrustState::Pending {
                workspace, upgrade, ..
            } = params.trust_state
            {
                render_welcome_trust(
                    content_area,
                    buf,
                    &theme,
                    workspace,
                    *upgrade,
                    params.selected,
                    h_margin,
                    params.compact,
                )
            } else {
                render_welcome_done(
                    content_area,
                    buf,
                    &theme,
                    params,
                    prompt,
                    session_picker_state,
                    h_margin,
                )
            }
        }
        AuthState::Done => render_welcome_done(
            content_area,
            buf,
            &theme,
            params,
            prompt,
            session_picker_state,
            h_margin,
        ),
    };
    if result.post_flush_escapes.is_none() {
        result.post_flush_escapes = crate::terminal::overlay::clear().map(Into::into);
    }
    result
}

/// Most rows the blocked screens give their message; a longer one is cut here rather than pushing the menu off the screen.
const MAX_BLOCKED_MESSAGE_ROWS: u16 = 5;

/// Render a blocked welcome screen: logo, optional message, menu, version.
///
/// Used for both the login screen (Pending) and the ZDR gate. The layout is:
///   Logo
///   {message}
///   Menu items
///   {prompt}      (optional)
///   Version badge
#[allow(clippy::too_many_arguments)]
fn render_welcome_blocked(
    content_area: Rect,
    buf: &mut Buffer,
    message: Option<(&str, ratatui::style::Color)>,
    menu_items: &[(&str, &str)],
    selected: Option<usize>,
    prompt: Option<(&mut PromptWidget, &PromptInfo<'_>)>,
    h_margin: u16,
    compact: bool,
) -> (Vec<Rect>, Option<crate::terminal::overlay::PostFlush>) {
    let theme = Theme::current();

    // The message wraps to the width it is painted at, so a long error stays whole on a narrow terminal
    // The slot is the wrapped rows plus the blank row below them
    let message_rows: Vec<Line<'static>> = message
        .map(|(text, color)| {
            let text = Line::from(Span::styled(text.to_owned(), Style::default().fg(color)));
            crate::render::wrapping::word_wrap_lines(
                std::iter::once(text),
                usize::from(content_area.width.max(1)),
            )
        })
        .unwrap_or_default();
    let msg_height = if message.is_some() {
        (message_rows.len() as u16).clamp(1, MAX_BLOCKED_MESSAGE_ROWS) + 1
    } else {
        0u16
    };
    let menu_height = menu_items.len() as u16;
    let mut layout_input = WelcomeLayoutInput {
        content_area,
        error_height: msg_height,
        menu_height,
        compact,
        prompt_compact: compact,
        ..Default::default()
    };
    // The login screen paints the home draft (logout keeps it), so it measures the box the same way home does
    if let Some((prompt_widget, _)) = prompt.as_ref() {
        layout_input.prompt_height = Some(prompt::desired_prompt_height(
            prompt_widget,
            content_area.width,
            compact,
            prompt_max_height(&layout_input),
        ));
    }
    // Force the stacked layout: this renderer only paints the stacked logo/menu rects, which the hero-box layout would leave empty
    let layout = WelcomeLayout::compute_stacked(layout_input);

    if message.is_some() {
        let lines: Vec<Line<'static>> = message_rows
            .into_iter()
            .take(usize::from(MAX_BLOCKED_MESSAGE_ROWS))
            .map(|line| line.alignment(Alignment::Center))
            .collect();
        Paragraph::new(lines).render(layout.error, buf);
    }

    // Inset the menu the same as the input bar / post-auth menu
    // The actions keep side spacing instead of touching the window edge on narrow terminals
    let menu_area = inset_horizontal(layout.menu, prompt::prompt_inset(compact));
    let menu_rects = render_menu(menu_area, buf, &theme, menu_items, selected, None, 0);

    let post_flush_escapes = if let Some((prompt_widget, info)) = prompt {
        let [_, prompt_centered, _] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(content_area.width),
            Constraint::Min(0),
        ])
        .flex(Flex::Center)
        .areas(layout.prompt);
        prompt::render_prompt(
            prompt_centered,
            buf,
            WelcomePromptFocus::Unfocused,
            prompt_widget,
            info,
            2,
            2,
            compact,
        )
        .1
    } else {
        None
    };

    render_version_badge(
        layout.version,
        buf,
        &theme,
        None,
        h_margin,
        None,
        VersionBadgeMode::Full {
            subscription_tier: None,
        },
    );
    (menu_rects, post_flush_escapes)
}

/// The folder path as the trust question shows it: unsafe characters (bidi overrides, controls,
/// invisible fillers) are made visible as their percent-encoded bytes, and a path wider than
/// `max_cols` keeps its tail behind a leading ellipsis, so the last component the user is
/// approving is always on screen.
fn trust_path_label(path: &std::path::Path, max_cols: usize) -> String {
    let text = fuigo_tty_utils::escape_unsafe_display(&path.display().to_string()).into_owned();
    if max_cols == 0 || UnicodeWidthStr::width(text.as_str()) <= max_cols {
        return text;
    }
    let mut tail: Vec<char> = Vec::new();
    let mut cols = 1; // the ellipsis
    for c in text.chars().rev() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if cols + w > max_cols {
            break;
        }
        cols += w;
        tail.push(c);
    }
    tail.reverse();
    format!("\u{2026}{}", tail.into_iter().collect::<String>())
}

/// Render the folder-trust question.
/// Mirrors [`render_welcome_blocked`]'s stacked layout (logo, message, menu, version badge).
/// Here the message is a multi-line block showing the workspace path and the warning that Fuigo may run or modify contents in this directory.
/// The y/N answer is handled by the welcome input interceptor, so this only paints; `menu_rects` are returned for parity with the other welcome arms.
fn render_welcome_trust(
    content_area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    workspace: &std::path::Path,
    upgrade: bool,
    selected: Option<usize>,
    h_margin: u16,
    compact: bool,
) -> WelcomeRenderResult {
    // u35 t1 (design d2 §5.1, §5.2): one question per folder (its repository), for its settings and its commands.
    let menu_items = [
        ("y", "Yes, trust this folder"),
        ("n", "No: don't load its settings, ask before every command"),
        ("q", "Quit"),
    ];
    let centered = |text: &str, color| {
        Line::from(Span::styled(text.to_owned(), Style::default().fg(color)))
            .alignment(Alignment::Center)
    };
    let mut lines = Vec::new();
    if upgrade {
        // Two short lines each, so nothing clips at narrow or compact widths.
        lines.push(centered(
            "Fuigo's folder trust now also covers shell commands.",
            theme.gray,
        ));
        lines.push(centered(
            "You trusted this folder's settings before; trust now means its",
            theme.gray,
        ));
        lines.push(centered(
            "settings load AND commands run here without asking each time.",
            theme.gray,
        ));
        lines.push(Line::default());
    }
    let question_row = lines.len() as u16;
    lines.push(centered(
        "Do you trust the files in this folder?",
        theme.gray_bright,
    ));
    lines.push(centered(
        &trust_path_label(workspace, usize::from(content_area.width.saturating_sub(4))),
        theme.accent_user,
    ));
    lines.push(centered(
        "(one question per repository; covers its worktrees and submodules)",
        theme.gray,
    ));
    lines.push(Line::default());
    if !upgrade {
        lines.push(centered(
            "Trusting it lets Fuigo use this folder's own settings (MCP and LSP",
            theme.gray,
        ));
        lines.push(centered(
            "servers, hooks, .envrc, permission rules, instructions, skills) and",
            theme.gray,
        ));
        lines.push(centered(
            "run shell commands here without asking each time. A folder's files",
            theme.gray,
        ));
        lines.push(centered(
            "can make those run code, so trust only folders whose contents you",
            theme.gray,
        ));
        lines.push(centered(
            "would run yourself. Reading, searching and editing work either way.",
            theme.gray,
        ));
    }
    // Spacer between the text and the menu.
    lines.push(Line::default());

    let msg_height = lines.len() as u16;
    let menu_height = menu_items.len() as u16;
    let layout = WelcomeLayout::compute_stacked(WelcomeLayoutInput {
        content_area,
        error_height: msg_height,
        menu_height,
        prompt_height: Some(0),
        compact,
        prompt_compact: compact,
        ..Default::default()
    });

    Paragraph::new(lines).render(layout.error, buf);

    let menu_area = inset_horizontal(layout.menu, prompt::prompt_inset(compact));
    let menu_rects = render_menu(menu_area, buf, theme, &menu_items, selected, None, 0);

    render_version_badge(
        layout.version,
        buf,
        theme,
        None,
        h_margin,
        None,
        VersionBadgeMode::Full {
            subscription_tier: None,
        },
    );

    // Keyboard answers need the question row, even when no menu rows fit. In the
    // upgrade variant the preamble alone is insufficient. The app stamps this
    // paint proof only after the writer flushes the frame.
    let question_y = layout.error.y.saturating_add(question_row);
    let drawn_area = layout
        .error
        .intersection(content_area)
        .intersection(*buf.area());
    WelcomeRenderResult {
        trust_painted: drawn_area.width > 0
            && question_y >= drawn_area.y
            && question_y < drawn_area.bottom(),
        menu_rects,
        ..Default::default()
    }
}

/// Header text shared by Loopback and Command auth modes.
const AUTH_HEADER: &str = "A browser window will open for authentication.";
/// Header text for the device-flow auth mode.
const DEVICE_AUTH_HEADER: &str = "Approve in your browser to finish signing in.";
/// Caption beneath the device code.
const DEVICE_CODE_CAPTION: &str = "Make sure your browser shows this code.";

/// Extract `user_code` from a device verification URL (`None` if absent or malformed).
/// It is shown on-screen so the user can confirm it matches the browser before approving (anti-phishing).
fn extract_user_code(url: &str) -> Option<&str> {
    let code = url
        .split('?')
        .nth(1)?
        .split('&')
        .find_map(|kv| kv.strip_prefix("user_code="))?;
    let valid = !code.is_empty() && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    valid.then_some(code)
}
/// Clickable copy prompt shared by Loopback and Command auth modes.
const AUTH_COPY_PREFIX: &str = "If it doesn't open, click ";
const AUTH_COPY_HERE: &str = "here";
const AUTH_COPY_SUFFIX: &str = " to copy.";

/// Build the "click here to copy" line with "here" underlined in accent color.
fn auth_copy_line(theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(AUTH_COPY_PREFIX, Style::default().fg(theme.gray_bright)),
        Span::styled(
            AUTH_COPY_HERE,
            Style::default()
                .fg(theme.accent_user)
                .add_modifier(Modifier::UNDERLINED),
        ),
        Span::styled(AUTH_COPY_SUFFIX, Style::default().fg(theme.gray_bright)),
    ])
    .alignment(Alignment::Center)
}

/// Number of physical rows the header and the blank row occupy before the copy line.
fn auth_copy_preceding_rows(header: &str, inner_width: u16) -> u16 {
    let header_rows = (header.len() as u16).div_ceil(inner_width);
    header_rows + 1 // header + blank
}

/// Number of physical rows the copy line occupies when wrapped.
fn auth_copy_line_rows(inner_width: u16) -> u16 {
    let copy_len = AUTH_COPY_PREFIX.len() + AUTH_COPY_HERE.len() + AUTH_COPY_SUFFIX.len();
    (copy_len as u16).div_ceil(inner_width)
}

const AUTH_FALLBACK_TEXT: &str = "Copying not working? Click here to show full URL.";

/// Build the fallback "show full URL" link line.
fn auth_fallback_line(theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        AUTH_FALLBACK_TEXT,
        Style::default()
            .fg(theme.gray)
            .add_modifier(Modifier::UNDERLINED),
    ))
    .alignment(Alignment::Center)
}

/// Push the shared copy-prompt block, stable feedback slot, and raw-URL fallback.
fn push_auth_copy_block(
    lines: &mut Vec<Line<'static>>,
    theme: &Theme,
    clipboard_delivery: Option<crate::clipboard::ClipboardDelivery>,
) {
    lines.push(Line::default());
    lines.push(auth_copy_line(theme));
    lines.push(Line::default());
    lines.push(match clipboard_delivery {
        Some(crate::clipboard::ClipboardDelivery::Confirmed) => {
            Line::from(Span::styled("copied!", Style::default().fg(theme.gray)))
                .alignment(Alignment::Center)
        }
        Some(crate::clipboard::ClipboardDelivery::Unverified) => Line::from(Span::styled(
            "copy sent: verify paste",
            Style::default().fg(theme.gray),
        ))
        .alignment(Alignment::Center),
        Some(crate::clipboard::ClipboardDelivery::Failed) => {
            Line::from(Span::styled("copy failed", Style::default().fg(theme.gray)))
                .alignment(Alignment::Center)
        }
        None => Line::default(),
    });
    lines.push(Line::default());
    lines.push(auth_fallback_line(theme));
}

/// Rows occupied by [`push_auth_copy_block`].
fn auth_copy_block_rows(inner_width: u16) -> u16 {
    auth_copy_line_rows(inner_width) + 5
}

/// Click hit-rects for the copy line and fallback link. `header`'s wrapped row count sets the copy line's vertical offset.
fn auth_hit_rects(
    msg_area: Rect,
    h_pad: u16,
    inner_width: u16,
    header: &str,
    preceding_extra: u16,
) -> (Option<Rect>, Option<Rect>) {
    let preceding = auth_copy_preceding_rows(header, inner_width) + preceding_extra;
    let copy_rows = auth_copy_line_rows(inner_width);
    let copy_rect = Rect {
        x: msg_area.x + h_pad,
        y: msg_area.y + preceding,
        width: inner_width,
        height: copy_rows,
    };
    // The fallback line is after: copy_rows + blank + copied_slot + blank
    let fallback_y = msg_area.y + preceding + copy_rows + 3;
    let fb_rect = Rect {
        x: msg_area.x + h_pad,
        y: fallback_y,
        width: inner_width,
        height: 1,
    };
    (Some(copy_rect), Some(fb_rect))
}

/// The sign-in URL as painted: controls, tag characters, soft hyphens and other invisible format characters show as
/// their percent-encoded bytes (`%C2%AD`). The URL is painted cell by cell and copied by hand, so deleting a character
/// would change what the copy means and hiding one would let it ride along unseen.
fn auth_url_display(url: &str) -> std::borrow::Cow<'_, str> {
    fuigo_tty_utils::escape_unsafe_display(url)
}

/// Render the "raw URL" mode: shows the full URL with mouse capture disabled so the user can select and copy it natively.
fn render_raw_url_mode(
    content_area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    top_pad: u16,
    logo_line_count: u16,
    auth_url: Option<&str>,
) -> (Option<Rect>, Option<Rect>) {
    // Use full terminal width for the URL so the terminal wraps it naturally without inserting spaces (important for copy-paste)
    let full_width = content_area.width.max(1);
    let url_lines = auth_url
        .map(|u| (u.len() as u16).div_ceil(full_width))
        .unwrap_or(0);
    let msg_height = 1 + 1 + url_lines; // hint + blank + URL
    let [_, _, _, msg_area, _, hint_area, _] = Layout::vertical([
        Constraint::Length(top_pad),
        Constraint::Length(logo_line_count),
        Constraint::Length(2),
        Constraint::Length(msg_height),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(content_area);

    // Render hint above the URL.
    let hint = Line::from(Span::styled(
        "Select the URL below with your mouse and copy manually.",
        Style::default().fg(theme.gray),
    ))
    .alignment(Alignment::Center);
    Paragraph::new(hint).render(
        Rect {
            height: 1,
            ..msg_area
        },
        buf,
    );

    // Write the URL directly to the buffer character-by-character so the terminal wraps naturally at the screen edge
    // Ratatui's Paragraph wrap inserts spaces at break points which corrupts the URL on copy
    //
    // When the URL fits on a single line, center it to match the rest of the screen
    // When it's longer, keep it flush-left at the full terminal width so the natural wrap preserves copy-paste
    // Centering a wrapped URL would inject leading spaces into the selection
    if let Some(url) = auth_url {
        let url_style = Style::default().fg(theme.accent_user);
        let url_y = msg_area.y + 2; // after hint + blank
        // Control characters are shown as percent bytes to prevent terminal escape injection, so measure the URL as painted
        let url = auth_url_display(url);
        let url_len = url.chars().count() as u16;
        let x_offset = if url_len <= full_width {
            (full_width - url_len) / 2
        } else {
            0
        };
        let buf_area = buf.area();
        let buf_max_col = buf_area.x + buf_area.width;
        let buf_max_row = buf_area.y + buf_area.height;
        for (i, ch) in url.chars().enumerate() {
            let col = msg_area.x + x_offset + (i as u16) % full_width;
            let row = url_y + (i as u16) / full_width;
            if row >= msg_area.y + msg_area.height {
                break;
            }
            // Guard against OOB access during resize races.
            if col >= buf_max_col || row >= buf_max_row {
                continue;
            }
            buf[(col, row)].set_char(ch).set_style(url_style);
        }
    }

    let hint_spans = vec![
        Span::styled(
            "ctrl+q",
            Style::default()
                .fg(theme.accent_user)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  go back", Style::default().fg(theme.gray)),
    ];
    let hints = Line::from(hint_spans).alignment(Alignment::Center);
    Paragraph::new(hints).render(hint_area, buf);

    (None, None) // no click rects; mouse capture is disabled
}

/// Which "browser opened, now waiting" arm to render; owns the header, waiting caption, and (for `Device`) the device-code derivation.
#[derive(Clone, Copy)]
enum BrowserStatusKind {
    /// External auth provider opened its own browser.
    Command,
    /// RFC 8628 device flow; also shows the device code.
    Device,
}

/// Render a "browser opened, now waiting" auth arm (Command and Device).
///
/// Shared status layout: logo, then a centered block, then quit hints.
/// The block holds the header, an optional device code and caption, optional copy/fallback links (when there's a URL), and the waiting caption.
#[allow(clippy::too_many_arguments)]
fn render_browser_status_arm(
    content_area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    top_pad: u16,
    logo_line_count: u16,
    auth_url: Option<&str>,
    show_raw_url: bool,
    clipboard_delivery: Option<crate::clipboard::ClipboardDelivery>,
    kind: BrowserStatusKind,
) -> (Option<Rect>, Option<Rect>) {
    let h_pad: u16 = content_area.width / 6;
    let inner_width = content_area.width.saturating_sub(h_pad * 2).max(1);

    if show_raw_url {
        return render_raw_url_mode(content_area, buf, theme, top_pad, logo_line_count, auth_url);
    }

    // Device also parses the user code from the verification URL.
    let (header, waiting_text, user_code) = match kind {
        BrowserStatusKind::Command => (AUTH_HEADER, "Waiting for login to complete...", None),
        BrowserStatusKind::Device => (
            DEVICE_AUTH_HEADER,
            "Waiting for approval...",
            auth_url.and_then(extract_user_code),
        ),
    };

    let header_rows = (header.len() as u16).div_ceil(inner_width);
    let code_extra = if user_code.is_some() {
        let caption_rows = (DEVICE_CODE_CAPTION.len() as u16).div_ceil(inner_width);
        1 + 1 + 1 + caption_rows // blank + code + blank + caption
    } else {
        0
    };
    let copy_extra = if auth_url.is_some() {
        auth_copy_block_rows(inner_width)
    } else {
        0
    };
    let msg_height = header_rows + code_extra + copy_extra + 1 + 1; // blank + waiting

    let [_, _, _, msg_area, _, hint_area, _] = Layout::vertical([
        Constraint::Length(top_pad),
        Constraint::Length(logo_line_count),
        Constraint::Length(2),          // gap
        Constraint::Length(msg_height), // status message
        Constraint::Min(1),             // gap
        Constraint::Length(1),          // hints
        Constraint::Min(0),
    ])
    .areas(content_area);

    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(header, Style::default().fg(theme.gray_bright)))
            .alignment(Alignment::Center),
    ];
    if let Some(code) = user_code {
        lines.push(Line::default());
        lines.push(
            Line::from(Span::styled(
                code.to_owned(),
                Style::default()
                    .fg(theme.text_primary)
                    .add_modifier(Modifier::BOLD),
            ))
            .alignment(Alignment::Center),
        );
        lines.push(Line::default());
        lines.push(
            Line::from(Span::styled(
                DEVICE_CODE_CAPTION,
                Style::default().fg(theme.gray),
            ))
            .alignment(Alignment::Center),
        );
    }
    if auth_url.is_some() {
        push_auth_copy_block(&mut lines, theme, clipboard_delivery);
    }
    lines.push(Line::default());
    lines.push(
        Line::from(Span::styled(waiting_text, Style::default().fg(theme.gray)))
            .alignment(Alignment::Center),
    );
    Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(Block::default().padding(Padding::horizontal(h_pad)))
        .render(msg_area, buf);

    let (click_rect, fallback_rect) = if auth_url.is_some() {
        auth_hit_rects(msg_area, h_pad, inner_width, header, code_extra)
    } else {
        (None, None)
    };

    let hints = Line::from(quit_hint_spans(theme)).alignment(Alignment::Center);
    Paragraph::new(hints).render(hint_area, buf);

    (click_rect, fallback_rect)
}

/// Render the welcome screen during authentication (Authenticating state).
#[allow(clippy::too_many_arguments)]
fn render_welcome_authenticating(
    content_area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    logo_line_count: u16,
    auth_url: Option<&str>,
    mode: AuthMode,
    auth_code_input: &str,
    auth_code_cursor_byte: usize,
    clipboard_delivery: Option<crate::clipboard::ClipboardDelivery>,
    show_raw_url: bool,
) -> (Option<Rect>, Option<Rect>) {
    let top_pad = content_area.height.saturating_sub(logo_line_count) / 10;

    match mode {
        // API key entry. Deliberately quieter than the OAuth arms: there is no
        // URL to copy, no browser handoff and nothing to wait for, so the screen
        // is just a heading, the masked box and where to get a key.
        AuthMode::ApiKey => {
            // The Flux browser sign-in shows its URL above the same box.
            let url_lines: u16 = match auth_url {
                Some(url) => {
                    let width = usize::from(content_area.width.max(1));
                    u16::try_from(url.chars().count().div_ceil(width))
                        .unwrap_or(4)
                        .min(4)
                        + 1
                }
                None => 0,
            };
            let [_, _, _, msg_area, _, prompt_area, _, hint_area, _] = Layout::vertical([
                Constraint::Length(top_pad),
                Constraint::Length(logo_line_count),
                Constraint::Length(1),             // gap
                Constraint::Length(2 + url_lines), // heading + provenance (+ the sign-in URL)
                Constraint::Length(2),             // gap
                Constraint::Length(3),             // prompt box: border, field, border
                Constraint::Length(1),             // gap
                Constraint::Length(1),             // hints
                Constraint::Min(0),
            ])
            .areas(content_area);

            let lines = match auth_url {
                Some(url) => vec![
                    Line::from(Span::styled(
                        "Approve in the browser, or paste a key here. If the browser shows an error, paste a key instead.",
                        Style::default().fg(theme.gray_bright),
                    ))
                    .alignment(Alignment::Center),
                    Line::from(""),
                    Line::from(Span::styled(
                        url.to_string(),
                        Style::default().fg(theme.accent_user),
                    )),
                ],
                None => vec![
                    Line::from(Span::styled(
                        "Paste your Flux Router API key",
                        Style::default().fg(theme.gray_bright),
                    ))
                    .alignment(Alignment::Center),
                    Line::from(vec![
                        Span::styled(
                            "One key, every model. Get one at  ",
                            Style::default().fg(theme.gray),
                        ),
                        Span::styled("fluxrouter.ai", Style::default().fg(theme.accent_user)),
                    ])
                    .alignment(Alignment::Center),
                ],
            };
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .render(msg_area, buf);

            // A key is ~51 chars; 56 columns shows one whole without scrolling,
            // and stops the box from spanning a wide terminal edge to edge.
            let box_width = content_area.width.saturating_sub(4).clamp(24, 56);
            let [_, prompt_centered, _] = Layout::horizontal([
                Constraint::Min(0),
                Constraint::Length(box_width),
                Constraint::Min(0),
            ])
            .flex(Flex::Center)
            .areas(prompt_area);
            render_auth_input_box(
                prompt_centered,
                buf,
                theme,
                auth_code_input,
                auth_code_cursor_byte,
                "sk-flux-...",
            );

            let mut hint_spans = vec![
                Span::styled(
                    "enter",
                    Style::default()
                        .fg(theme.accent_user)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  connect    ", Style::default().fg(theme.gray)),
                Span::styled(
                    "esc",
                    Style::default()
                        .fg(theme.accent_user)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  back    ", Style::default().fg(theme.gray)),
            ];
            hint_spans.extend(quit_hint_spans(theme));
            Paragraph::new(Line::from(hint_spans).alignment(Alignment::Center))
                .render(hint_area, buf);

            (None, None)
        }

        AuthMode::Loopback => {
            // Manual token paste: show copy prompt and input box
            let h_pad: u16 = content_area.width / 6;
            let inner_width = content_area.width.saturating_sub(h_pad * 2).max(1);

            if show_raw_url {
                return render_raw_url_mode(
                    content_area,
                    buf,
                    theme,
                    top_pad,
                    logo_line_count,
                    auth_url,
                );
            }

            let msg_height = if auth_url.is_some() {
                let header_rows = (AUTH_HEADER.len() as u16).div_ceil(inner_width);
                header_rows + auth_copy_block_rows(inner_width)
            } else {
                1u16
            };
            let [_, _, _, msg_area, _, prompt_area, _, hint_area, _] = Layout::vertical([
                Constraint::Length(top_pad),
                Constraint::Length(logo_line_count),
                Constraint::Length(1),          // gap
                Constraint::Length(msg_height), // instruction + copy prompt
                Constraint::Min(1),             // gap
                Constraint::Length(5),          // prompt box
                Constraint::Length(1),          // gap
                Constraint::Length(1),          // hints
                Constraint::Min(0),
            ])
            .areas(content_area);

            // Instruction text
            let mut lines: Vec<Line> = Vec::new();
            if auth_url.is_some() {
                lines.push(
                    Line::from(Span::styled(
                        AUTH_HEADER,
                        Style::default().fg(theme.gray_bright),
                    ))
                    .alignment(Alignment::Center),
                );
                push_auth_copy_block(&mut lines, theme, clipboard_delivery);
            } else {
                lines.push(
                    Line::from(Span::styled(
                        "Waiting for auth URL...",
                        Style::default().fg(theme.gray),
                    ))
                    .alignment(Alignment::Center),
                );
            }
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(Block::default().padding(Padding::horizontal(h_pad)))
                .render(msg_area, buf);

            let (click_rect, fallback_rect) = if auth_url.is_some() {
                auth_hit_rects(msg_area, h_pad, inner_width, AUTH_HEADER, 0)
            } else {
                (None, None)
            };

            // Prompt box with token input
            let prompt_width = content_area.width;
            let [_, prompt_centered, _] = Layout::horizontal([
                Constraint::Min(0),
                Constraint::Length(prompt_width),
                Constraint::Min(0),
            ])
            .flex(Flex::Center)
            .areas(prompt_area);
            render_auth_input_box(
                prompt_centered,
                buf,
                theme,
                auth_code_input,
                auth_code_cursor_byte,
                "Paste your token here...",
            );

            // Hints
            let mut hint_spans = vec![
                Span::styled(
                    "enter",
                    Style::default()
                        .fg(theme.accent_user)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  submit    ", Style::default().fg(theme.gray)),
            ];
            hint_spans.extend(quit_hint_spans(theme));
            let hints = Line::from(hint_spans).alignment(Alignment::Center);
            Paragraph::new(hints).render(hint_area, buf);

            (click_rect, fallback_rect)
        }

        AuthMode::Command => render_browser_status_arm(
            content_area,
            buf,
            theme,
            top_pad,
            logo_line_count,
            auth_url,
            show_raw_url,
            clipboard_delivery,
            BrowserStatusKind::Command,
        ),

        AuthMode::Device => render_browser_status_arm(
            content_area,
            buf,
            theme,
            top_pad,
            logo_line_count,
            auth_url,
            show_raw_url,
            clipboard_delivery,
            BrowserStatusKind::Device,
        ),

        AuthMode::Pending => {
            // Connecting: status text
            let [_, _, _, msg_area, _, hint_area, _] = Layout::vertical([
                Constraint::Length(top_pad),
                Constraint::Length(logo_line_count),
                Constraint::Length(2),
                Constraint::Length(2),
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(content_area);

            let msg = Line::from(Span::styled(
                "Connecting...",
                Style::default().fg(theme.gray_bright),
            ))
            .alignment(Alignment::Center);
            Paragraph::new(msg).render(msg_area, buf);

            let hints = Line::from(quit_hint_spans(theme)).alignment(Alignment::Center);
            Paragraph::new(hints).render(hint_area, buf);

            (None, None)
        }
    }
}

/// Shrink a rect by `inset` columns on the left and right (clamped at 0).
fn inset_horizontal(rect: Rect, inset: u16) -> Rect {
    Rect {
        x: rect.x + inset,
        width: rect.width.saturating_sub(inset * 2),
        ..rect
    }
}

/// Render the changelog section (header and bullets), centered to the menu width.
/// When `clickable` (full notes exist) the whole block opens the notes on click and brightens while hovered; returns that clickable rect.
#[allow(clippy::too_many_arguments)]
fn render_changelog_section(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    bullets: &[String],
    min_width_hint: u16,
    content_height: u16,
    clickable: bool,
    mouse_pos: Option<(u16, u16)>,
) -> Option<Rect> {
    let menu_width = STACKED_COLUMN_WIDTH.max(30).max(min_width_hint);
    let [_, centered, _] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(menu_width),
        Constraint::Min(0),
    ])
    .flex(Flex::Center)
    .areas(area);

    if centered.width < 20 || centered.height == 0 {
        return None;
    }

    let hovered =
        clickable && mouse_pos.is_some_and(|(mx, my)| centered.contains(Position::new(mx, my)));

    let header_style = hover_style(
        theme,
        hovered,
        Style::default()
            .fg(theme.gray_bright)
            .add_modifier(Modifier::DIM),
    );
    let title = "Changelog";
    buf.set_span(
        centered.x,
        centered.y,
        &Span::styled(title, header_style),
        centered.width,
    );

    let bullet_style = hover_style(theme, hovered, Style::default().fg(theme.gray_bright));
    let max_text_width = centered.width.saturating_sub(2) as usize; // The "• " prefix is 2 cols
    for (i, bullet) in bullets.iter().enumerate() {
        let row = centered.y + 2 + i as u16;
        if row >= centered.y + centered.height {
            break;
        }
        let truncated = crate::render::line_utils::truncate_str(bullet, max_text_width);
        let text = format!("\u{2022} {truncated}");
        buf.set_span(
            centered.x,
            row,
            &Span::styled(text, bullet_style),
            centered.width,
        );
    }

    clickable.then_some(centered)
}

/// Wrap width of the stacked info slot, centered at the menu width inside the inset.
/// Both `compute`'s height measurement and `render_announcement_section` go through here, so the widths cannot drift.
fn stacked_info_width(avail_width: u16, _content_height: u16, min_width_hint: u16) -> u16 {
    STACKED_COLUMN_WIDTH
        .max(30)
        .max(min_width_hint)
        .min(avail_width)
}

/// Largest info-slot height the stacked column can allocate, mirroring [`WelcomeLayout::effective_changelog`].
/// Compact never shows the slot.
fn stacked_info_budget(
    content_area: Rect,
    error_height: u16,
    menu_height: u16,
    tip_height: u16,
    compact: bool,
) -> u16 {
    if compact {
        return 0;
    }
    let logo_rows = 0u16;
    let gap_after_logo = if error_height > 0 { 1u16 } else { 0 };
    let fixed_above = logo_rows + 1 + gap_after_logo + error_height;
    let fixed_below = WelcomeLayout::fixed_below(tip_height);
    // +1 info-slot gap, +1 min flex gap above the tip.
    content_area
        .height
        .saturating_sub(fixed_above + menu_height + 1 + fixed_below + 1)
}

/// Render the announcement in the stacked info slot, centered to the menu width.
/// Returns `(block_rect, truncated)`: the clickable block and the overflow flag.
#[allow(clippy::too_many_arguments)]
fn render_announcement_section(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    announcement: &fuigo_announcements::RemoteAnnouncement,
    min_width_hint: u16,
    content_height: u16,
    expanded: bool,
    mouse_pos: Option<(u16, u16)>,
    upgrade_cta: Option<&str>,
) -> (Option<Rect>, bool, Option<Rect>) {
    // Same width the height pre-pass reserved for (see `stacked_info_width`).
    let menu_width = stacked_info_width(area.width, content_height, min_width_hint);
    let [_, centered, _] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(menu_width),
        Constraint::Min(0),
    ])
    .flex(Flex::Center)
    .areas(area);

    if centered.width < 20 || centered.height == 0 {
        return (None, false, None);
    }

    // Mirror the hero: reserve the CTA rows at the bottom, draw the text into what's left, then place the `[label]` button right after the drawn text
    let (text_area, truncated, cta_rect) = hero_box::render_announcement_with_upgrade_cta(
        buf,
        theme,
        centered,
        announcement,
        expanded,
        mouse_pos,
        upgrade_cta,
    );
    (Some(text_area), truncated, cta_rect)
}

/// Render the normal welcome screen (Done state, already authenticated).
fn render_welcome_done(
    content_area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    p: &WelcomeRenderParams<'_>,
    prompt: &mut PromptWidget,
    session_picker_state: &mut crate::views::picker::PickerState,
    h_margin: u16,
) -> WelcomeRenderResult {
    let show_picker = p.session_picker.is_some() || p.session_picker_loading;
    // Only use compact layout when the session picker is visible; it needs the logo/centering space for its list
    // Plain compact mode keeps the normal welcome layout
    let welcome_compact = show_picker;

    let in_vscode_family = welcome_in_vscode_family();
    let (key_l, key_q) = ("ctrl+l", if in_vscode_family { "ctrl+d" } else { "ctrl+q" });

    // Heights that don't depend on the menu, computed first so the menu builder can probe the layout to decide whether to add a Changelog row
    // Startup-warning rows: the same rows `render_startup_warnings` draws, +1 for buffer spacing.
    let hint_height = match banner_rows(p.startup_warnings, content_area) {
        rows if rows.is_empty() => 0u16,
        rows => rows.len() as u16 + 1,
    };
    let has_update_tip = p.pending_update_version.is_some();
    let has_resume_tip = !has_update_tip && p.foreign_resume_hint.is_some();
    // Tip slot precedence: pending update, then privacy banner (wraps, so its height depends on width), then resume hint, then random tip
    // The update outranks the upsell so a ready update is never invisible; the banner takes the slot back once it's applied
    let tip_height = if !show_picker {
        if has_update_tip {
            1u16
        } else if p.privacy_banner {
            // Same inset the banner paint below uses, so the reserved rows and the wrapped row count can't drift
            let inset = prompt::prompt_inset(p.compact);
            crate::views::privacy_banner::height(content_area.width.saturating_sub(inset * 2))
        } else if has_resume_tip {
            1u16
        } else if let Some(tip_text) = p.tip {
            let inset = prompt::prompt_inset(welcome_compact);
            let tip_width = content_area.width.saturating_sub(inset * 2);
            crate::tips::render::tip_height(tip_width, tip_text)
        } else {
            0
        }
    } else {
        0
    };
    let changelog_height = if p.has_access && !show_picker && !p.changelog_bullets.is_empty() {
        2 + p.changelog_bullets.len() as u16
    } else {
        0
    };
    // Changelog is reachable via this menu row (ctrl+l). Show from the first frame so the menu doesn't shift while the CDN fetch completes.
    let show_changelog_action = p.has_access && !show_picker;

    let gate_menu: [(&str, &str); 2];
    let owned_menu;
    let menu_items: &[(&str, &str)] = if !p.has_access {
        gate_menu = [(key_l, "Logout"), (key_q, "Quit")];
        &gate_menu
    } else {
        let (key_w, key_resume, key_q, key_i_with_x) = (
            "ctrl+w",
            "f3",
            if in_vscode_family { "ctrl+d" } else { "ctrl+q" },
            "ctrl+i  [x]",
        );
        // Insert the import row at the top when there are pending `.claude/` settings to import; it's the most actionable item right now
        let mut items: Vec<(&str, &str)> = Vec::with_capacity(5);
        if p.has_claude_import {
            // The trailing "[x]" is a clickable dismiss control
            // The welcome screen mouse handler treats clicks on the rightmost 3 cells of this row as dismiss instead of open. Keyboard: ctrl-shift-i.
            // The key string is right-aligned by render_menu, so [x] sits at the very end of the row
            items.push((key_i_with_x, "Import Claude settings"));
        }
        items.push((key_w, "New worktree"));
        items.push((key_resume, "Resume session"));
        // "Changelog" above Quit; no shortcut, opened by click (row or block)
        if show_changelog_action {
            items.push(("", "Changelog"));
        }
        items.push((key_q, "Quit"));
        owned_menu = items;
        owned_menu.as_slice()
    };

    let menu_height = if show_picker {
        0
    } else {
        menu_items.len() as u16
    };

    // Session picker height: 1 row per entry (no dividers), scrollable.
    let picker_count = p.session_picker.map_or(0, |s| s.len());
    let picker_height = if show_picker {
        if p.session_picker_loading {
            1
        } else {
            // Reserve a row for the pinned hidden-external hint when shown.
            let hint_row = u16::from(
                !p.chat_mode
                    && crate::views::session_picker::hidden_external_hint(
                        p.session_picker,
                        p.session_picker_source_filter,
                    )
                    .is_some(),
            );
            (picker_count as u16).min(15) + 3 + hint_row // +3 for title + search + gap
        }
    } else {
        0
    };
    let content_height = menu_height + picker_height;
    // The layout measures the announcement slot itself
    // Collapsed is the title plus up to 2 wrapped lines; expanded is the full message, clamped so the box fits
    let mut layout_input = WelcomeLayoutInput {
        content_area,
        error_height: hint_height,
        menu_height: content_height,
        tip_height,
        changelog_height,
        compact: welcome_compact,
        prompt_compact: p.compact,
        announcement: p.announcement,
        expanded: p.welcome_announcement_expanded,
        has_upgrade_cta: p.upgrade_cta.is_some(),
        prompt_height: None,
    };
    // The composer grows with its draft (one row per line / wrapped row) up to the column's cap
    // The picker and the access gate paint no composer
    if !show_picker && p.has_access {
        layout_input.prompt_height = Some(prompt::desired_prompt_height(
            prompt,
            content_area.width,
            p.compact,
            prompt_max_height(&layout_input),
        ));
    }
    let layout = WelcomeLayout::compute(layout_input);

    // The mark owns its own slot above the text, so it never overlaps a widget and needs no opaque fill under them
    if layout.hero_mark.height > 0 && wind_mark_wanted(p, prompt.text().is_empty()) {
        let screen = *buf.area();
        wind_mark::paint_live(buf, screen, layout.hero_mark, theme);
    }

    // Render startup warning in the error area (same slot as auth errors).
    let import_banner_rect =
        render_startup_warnings(layout.error, content_area, buf, theme, p.startup_warnings);

    // Hit-rects / truncation flag, set by whichever layout draws each block.
    let mut changelog_cta_rect: Option<Rect> = None;
    let mut announcement_truncated = false;
    let mut announcement_rect: Option<Rect> = None;
    let mut upgrade_cta_rect: Option<Rect> = None;

    let (menu_rects, picker_close_button) = if show_picker {
        // Use the full area since logo/menu are hidden and shortcuts are now rendered inside the picker content area
        let picker_area = Rect {
            x: content_area.x,
            y: content_area.y,
            width: content_area.width,
            height: content_area.height,
        };
        let hit_areas = render_session_picker(
            picker_area,
            buf,
            theme,
            &mut SessionPickerRenderCtx {
                state: session_picker_state,
                sessions: p.session_picker,
                lanes: p.session_picker_lanes,
                loading: p.session_picker_loading,
                pending_hint: p.pending_hint,
                shortcuts_area: None,
                content_results: p.session_picker_content_results,
                content_loading: p.session_picker_content_loading,
                entries_query: p.session_picker_entries_query,
                tick: p.welcome_tick,
                grouped: p.session_picker_grouped,
                source_filter: p.session_picker_source_filter,
                pending_delete: p.session_picker_pending_delete,
                chat_mode: p.chat_mode,
                cwd: p.cwd,
            },
        );
        (vec![], Some(hit_areas))
    } else if layout.has_hero_box() {
        // Hero layout: the version, tagline and menu as a plain column under the mark
        let rects = hero_box::render_hero_box(
            &layout,
            buf,
            theme,
            menu_items,
            p.selected,
            p.mouse_pos,
            p.announcement,
            p.welcome_announcement_expanded,
            p.changelog_bullets,
            p.changelog_has_full_notes,
            p.upgrade_cta,
        );
        changelog_cta_rect = rects.changelog_cta_rect;
        announcement_truncated = rects.announcement_truncated;
        announcement_rect = rects.announcement_rect;
        upgrade_cta_rect = rects.upgrade_cta_rect;
        (rects.menu_rects, None)
    } else {
        // Narrow layout: stacked menu; its rows are opaque so the backdrop never shows between the labels
        // Inset the menu the same as the input bar (`prompt_inset`) so it keeps side spacing instead of touching the window edge on narrow terminals
        let menu_area = inset_horizontal(layout.menu, prompt::prompt_inset(p.compact));
        (
            render_menu(
                menu_area,
                buf,
                theme,
                menu_items,
                p.selected,
                p.mouse_pos,
                MENU_MIN_WIDTH,
            ),
            None,
        )
    };

    // Stacked info slot below the menu (narrow layout): show the announcement or the changelog (announcement takes priority), mirroring the hero box
    // Inset to match the input bar so it lines up with the menu above.
    if layout.changelog.height > 0 {
        let info_area = inset_horizontal(layout.changelog, prompt::prompt_inset(p.compact));
        if let Some(ann) = p.announcement {
            let (block, truncated, cta_rect) = render_announcement_section(
                info_area,
                buf,
                theme,
                ann,
                MENU_MIN_WIDTH,
                content_area.height,
                p.welcome_announcement_expanded,
                p.mouse_pos,
                p.upgrade_cta,
            );
            announcement_rect = block;
            announcement_truncated = truncated;
            upgrade_cta_rect = cta_rect;
        } else {
            changelog_cta_rect = render_changelog_section(
                info_area,
                buf,
                theme,
                p.changelog_bullets,
                MENU_MIN_WIDTH,
                content_area.height,
                p.changelog_has_full_notes,
                p.mouse_pos,
            );
        }
    }

    // Skip the prompt input when picker is visible to save space; shortcuts are rendered inside the picker content area
    let mut refresh_hit_rect: Option<Rect> = None;
    let mut privacy_banner_opt_in_rect: Option<Rect> = None;
    let mut privacy_banner_opt_out_rect: Option<Rect> = None;
    let mut privacy_banner_terms_rect: Option<Rect> = None;
    let mut privacy_banner_policy_rect: Option<Rect> = None;
    let (cursor_pos, post_flush_escapes) = if show_picker {
        (None, None)
    } else if !p.has_access {
        // Show CTA message and version instead of the prompt.
        let [_, centered, _] = Layout::horizontal([
            Constraint::Min(0),
            Constraint::Length(content_area.width),
            Constraint::Min(0),
        ])
        .flex(Flex::Center)
        .areas(layout.prompt);
        // Show the user's current tier and a clickable refresh button above the gate message
        let tier_label = p.subscription_tier.unwrap_or("Free");
        let tier_prefix = format!("Tier: {tier_label}  ");
        let refresh_text = "[Refresh]";
        let total_width = tier_prefix.len() + refresh_text.len();
        let tier_line = Line::from(vec![
            Span::styled("Tier: ", Style::default().fg(theme.gray)),
            Span::styled(
                tier_label,
                Style::default()
                    .fg(theme.gray_bright)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ", Style::default()),
            Span::styled(
                refresh_text,
                Style::default()
                    .fg(theme.accent_user)
                    .add_modifier(Modifier::UNDERLINED),
            ),
        ])
        .alignment(Alignment::Center);
        let tier_area = Rect {
            height: 1,
            ..centered
        };
        Paragraph::new(tier_line).render(tier_area, buf);

        // Compute the click rect for "[Refresh]" within the centered line.
        let line_start_x = tier_area.x + tier_area.width.saturating_sub(total_width as u16) / 2;
        refresh_hit_rect = Some(Rect {
            x: line_start_x + tier_prefix.len() as u16,
            y: tier_area.y,
            width: refresh_text.len() as u16,
            height: 1,
        });

        let gate_text = p
            .gate
            .map(|g| g.message.as_str())
            .unwrap_or("This account does not have access.");
        let msg = Line::from(Span::styled(
            gate_text,
            Style::default().fg(theme.gray_bright),
        ))
        .alignment(Alignment::Center);
        Paragraph::new(msg).render(
            Rect {
                y: centered.y + 1,
                height: 1,
                ..centered
            },
            buf,
        );

        // The gate states the block and stops. It used to paint a clickable subscription link
        // (defaulting to the upstream vendor's own plan page, referral-tagged); that funnel is gone.

        render_version_badge(
            layout.version,
            buf,
            theme,
            p.team_name,
            h_margin,
            p.credential,
            VersionBadgeMode::Full {
                subscription_tier: p.subscription_tier,
            },
        );
        (None, None)
    } else {
        // Privacy banner owns the tip slot when visible (above the prompt), except a pending-update notification, which outranks it
        if p.privacy_banner && p.pending_update_version.is_none() && layout.tip.height > 0 {
            let [_, tip_centered, _] = Layout::horizontal([
                Constraint::Min(0),
                Constraint::Length(content_area.width),
                Constraint::Min(0),
            ])
            .flex(Flex::Center)
            .areas(layout.tip);
            let inset = prompt::prompt_inset(p.compact);
            let tip_inset = Rect {
                x: tip_centered.x + inset,
                y: tip_centered.y,
                width: tip_centered.width.saturating_sub(inset * 2),
                height: tip_centered.height,
            };
            let rects = crate::views::privacy_banner::render(tip_inset, buf, theme, p.mouse_pos);
            privacy_banner_opt_in_rect = Some(rects.opt_in);
            privacy_banner_opt_out_rect = Some(rects.opt_out);
            privacy_banner_terms_rect = Some(rects.terms);
            privacy_banner_policy_rect = Some(rects.policy);
        } else if let Some(ver) = p.pending_update_version
            && layout.tip.height > 0
        {
            // Background update notification in the tip area.
            let [_, tip_centered, _] = Layout::horizontal([
                Constraint::Min(0),
                Constraint::Length(content_area.width),
                Constraint::Min(0),
            ])
            .flex(Flex::Center)
            .areas(layout.tip);
            let inset = prompt::prompt_inset(p.compact);
            let tip_inset = Rect {
                x: tip_centered.x + inset,
                y: tip_centered.y,
                width: tip_centered.width.saturating_sub(inset * 2),
                height: tip_centered.height,
            };
            let key_name = "ctrl+u";
            let line = Line::from(vec![
                Span::styled(
                    "Update: ",
                    Style::default()
                        .fg(theme.accent_user)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    match p.pending_update_command {
                        Some(cmd) => format!("Fuigo {ver} is available \u{2014} run: {cmd}"),
                        None => format!("v{ver} available, press {key_name} to restart"),
                    },
                    Style::default().fg(theme.accent_user),
                ),
            ]);
            Paragraph::new(line)
                .style(Style::default().bg(theme.bg_base))
                .render(tip_inset, buf);
        }

        // Recent foreign session: offer a one-click resume in the tip area (only when no update is pending; the update shares ctrl+u and wins)
        if !p.privacy_banner
            && p.pending_update_version.is_none()
            && let Some(hint) = p.foreign_resume_hint
            && layout.tip.height > 0
        {
            let [_, tip_centered, _] = Layout::horizontal([
                Constraint::Min(0),
                Constraint::Length(content_area.width),
                Constraint::Min(0),
            ])
            .flex(Flex::Center)
            .areas(layout.tip);
            let inset = prompt::prompt_inset(p.compact);
            let tip_inset = Rect {
                x: tip_centered.x + inset,
                y: tip_centered.y,
                width: tip_centered.width.saturating_sub(inset * 2),
                height: tip_centered.height,
            };
            let mins = hint.age.as_secs() / 60;
            let when = if mins == 0 {
                "moments ago".to_string()
            } else {
                format!("{mins}m ago")
            };
            let accent = Style::default().fg(theme.accent_user);
            let accent_bold = accent.add_modifier(Modifier::BOLD);
            let tool = crate::app::foreign_tool_display_label(hint.tool);
            let line = Line::from(vec![
                Span::styled("Coming from ", accent),
                Span::styled(tool, accent_bold),
                Span::styled(format!("? Resume your session from {when} using "), accent),
                Span::styled("ctrl+u", accent_bold),
            ]);
            Paragraph::new(line)
                .style(Style::default().bg(theme.bg_base))
                .render(tip_inset, buf);
        }

        let warning = p.credit_balance.and_then(|bal| {
            crate::views::credit_bar::usage_warning(bal, p.auto_topup, p.usage_visible)
        });
        let (usage_warning_text, usage_warning_critical) = match warning {
            Some((text, critical)) => (Some(text), critical),
            None => (None, false),
        };
        let usage_info = PromptInfo {
            model_name: p.model_name,
            flags: p.flags,
            multiline: false,
            usage_warning: usage_warning_text.as_deref(),
            usage_warning_critical,
        };

        render_prompt_and_version(
            &layout,
            content_area.width,
            buf,
            theme,
            p.prompt_focus,
            prompt,
            &usage_info,
            if p.privacy_banner
                || p.pending_update_version.is_some()
                || p.foreign_resume_hint.is_some()
            {
                // Banner/update/resume tip already rendered above with custom styling.
                None
            } else {
                p.tip
            },
            p.team_name,
            h_margin,
            p.compact,
            p.pending_hint,
            p.credential,
            layout.has_hero_box(),
        )
    };

    WelcomeRenderResult {
        cursor_pos,
        post_flush_escapes,
        menu_rects,
        prompt_rect: if show_picker || !p.has_access {
            None
        } else {
            Some(layout.prompt)
        },
        session_picker_hit_areas: picker_close_button,
        import_banner_rect,
        auth_url_rect: None,
        auth_fallback_rect: None,
        refresh_rect: refresh_hit_rect,
        consent_link_rects: Vec::new(),
        consent_legibility: None,
        trust_painted: false,
        changelog_action_present: show_changelog_action,
        changelog_cta_rect,
        announcement_truncated,
        announcement_rect,
        upgrade_cta_rect,
        privacy_banner_opt_in_rect,
        privacy_banner_opt_out_rect,
        privacy_banner_terms_rect,
        privacy_banner_policy_rect,
    }
}

/// Context for session picker rendering.
pub(crate) struct SessionPickerRenderCtx<'a> {
    lanes: &'a crate::views::session_picker::SessionPickerLanes,
    pub(crate) state: &'a mut crate::views::picker::PickerState,
    pub(crate) sessions: Option<&'a [SessionPickerEntry]>,
    /// Live working directory (tracks `Effect::SetWorkingDir`), used to pin the current repo's group to the top.
    pub(crate) cwd: &'a std::path::Path,
    pub(crate) loading: bool,
    pub(crate) pending_hint: Option<crate::views::shortcuts_bar::PendingHint>,
    pub(crate) shortcuts_area: Option<Rect>,
    pub(crate) content_results:
        Option<&'a [fuigo_shell::extensions::session_search::SearchSessionHit]>,
    pub(crate) content_loading: bool,
    /// The query `sessions` were server-fetched with (see [`crate::views::session_picker::effective_filter_query`]).
    pub(crate) entries_query: Option<&'a str>,
    pub(crate) tick: u64,
    /// When true, entries are grouped by `repo_name` with non-selectable headers.
    pub(crate) grouped: bool,
    /// Source filter for filtering session entries.
    pub(crate) source_filter: crate::views::session_picker::SourceFilter,
    pub(crate) pending_delete: bool,
    /// Process-wide `--chat`: hides the source-filter chip and the deep-search/filter footer hints (see `WelcomeRenderParams::chat_mode`).
    pub(crate) chat_mode: bool,
}

/// Render the session picker list on the welcome screen.
///
/// Builds `PickerEntry` items from `SessionPickerEntry` data and delegates to `render_picker`.
/// Returns `PickerHitAreas` for mouse hit-testing.
pub(crate) fn render_session_picker(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    ctx: &mut SessionPickerRenderCtx<'_>,
) -> crate::views::picker::PickerHitAreas {
    use crate::views::picker::{self, PickerConfig, PickerEntry, PickerField, PickerRow};
    use crate::views::session_picker::{
        SessionEntryData, build_grouped_picker_entries, build_session_entry_data,
    };

    let entries_data = match ctx.sessions {
        Some(s) => s,
        None => &[],
    };

    // Filter entries by query and source (shared helper)
    // The same effective query must drive filtering AND the content header/rows gates below
    // Otherwise this render disagrees with `handle_welcome_input`'s `build_entry_map` (which receives the effective query) on row indices
    let filter_query =
        crate::views::session_picker::effective_filter_query(ctx.state.query(), ctx.entries_query);
    let filtered_indices =
        crate::app::app_view::filter_session_entries(ctx.sessions, filter_query, ctx.source_filter);

    let content_width = area.width; // approximate for truncation
    let built = build_session_entry_data(
        entries_data,
        &filtered_indices,
        ctx.state,
        content_width,
        ctx.lanes,
    );

    // Build PickerEntry refs that borrow from `built`.
    let fields_vecs: Vec<Vec<PickerField>> = built
        .iter()
        .map(|b| {
            b.field_data
                .iter()
                .map(|(l, v)| PickerField { label: l, value: v })
                .collect()
        })
        .collect();

    // Build picker entries, optionally grouped by repo_name.
    let (mut picker_entries, non_selectable_indices) = if ctx.grouped {
        let current_repo =
            crate::views::session_picker::repo_name_from_cwd(&ctx.cwd.to_string_lossy());
        build_grouped_picker_entries(
            entries_data,
            &filtered_indices,
            &built,
            &fields_vecs,
            ctx.state,
            Some(current_repo.as_str()),
        )
    } else {
        let entries: Vec<PickerEntry> = built
            .iter()
            .zip(fields_vecs.iter())
            .map(|(b, fields)| {
                PickerEntry::Row(PickerRow {
                    label: &b.summary,
                    right_label: &b.right_text,
                    selected: b.is_selected,
                    expanded: b.is_expanded,
                    fields,
                    description_lines: &[],
                    summary_lines: &[],
                    dimmed: false,
                    indent: 0,
                    badge: b.badge,
                    badge_color: None,
                    collapsible: b.collapsible,
                })
            })
            .collect();
        (entries, Vec::new())
    };

    // Append content search result rows (shared helper handles dedup).
    use crate::views::session_picker::{build_content_entry_data, build_content_header_label};
    // Content rows will start after fuzzy rows + 1 header row.
    let content_start = picker_entries.len() + 1;
    let content_entry_data: Vec<SessionEntryData> = if let Some(hits) = ctx.content_results
        && !ctx.source_filter.is_content_search_disabled()
        && !filter_query.is_empty()
    {
        build_content_entry_data(
            hits,
            entries_data,
            &filtered_indices,
            ctx.state,
            content_start,
            ctx.lanes,
        )
    } else {
        Vec::new()
    };

    // Show header only if there are actual deduped content rows to display.
    let has_content_rows = !content_entry_data.is_empty();
    let content_loading = ctx.content_loading && !ctx.source_filter.is_content_search_disabled();
    let spinner_label = build_content_header_label(content_loading, has_content_rows, ctx.tick);
    // Only show the header when content results exist or when content search is in progress with a non-empty query
    // This must match the header condition inside `build_entry_map` as called from `handle_welcome_input` (app_view.rs)
    // The input handler's `entry_count` must agree with the rendered entry list; a mismatch causes arrow-key selection to target the wrong row
    // Both sides therefore gate on the same EFFECTIVE query (`filter_query`), not the live one
    let show_content_header =
        has_content_rows || (content_loading && !filter_query.trim().is_empty());
    if show_content_header {
        picker_entries.push(PickerEntry::Header {
            label: &spinner_label,
        });
    }

    let content_fields: Vec<Vec<PickerField>> = content_entry_data
        .iter()
        .map(|b| {
            b.field_data
                .iter()
                .map(|(l, v)| PickerField { label: l, value: v })
                .collect()
        })
        .collect();

    let content_snippets: Vec<[&str; 1]> = content_entry_data
        .iter()
        .map(|b| [b.snippet_preview.as_deref().unwrap_or("")])
        .collect();

    for (i, (b, fields)) in content_entry_data
        .iter()
        .zip(content_fields.iter())
        .enumerate()
    {
        let has_snippet = b.snippet_preview.is_some();
        picker_entries.push(PickerEntry::Row(PickerRow {
            label: &b.summary,
            right_label: &b.right_text,
            selected: b.is_selected,
            expanded: b.is_expanded,
            fields,
            description_lines: if has_snippet {
                &content_snippets[i]
            } else {
                &[]
            },
            summary_lines: &[],
            dimmed: false,
            indent: 1,
            badge: if has_snippet { "match" } else { "" },
            badge_color: Some(theme.accent_user),
            collapsible: true,
        }));
    }

    let hidden_hint = if ctx.chat_mode {
        None
    } else {
        crate::views::session_picker::hidden_external_hint(ctx.sessions, ctx.source_filter)
    };

    // Build shortcuts for fullscreen mode. Chat mode drops the worktree / deep-search / filter hints (local-Build-row actions).
    let worktree_shortcut: &'static str = "ctrl+w";
    use crate::views::shortcuts_bar::HintItem;
    let mut default_shortcuts: Vec<HintItem> = vec![
        HintItem::new(crate::key!(Esc), "back"),
        HintItem::new(crate::key!(Enter), "select"),
    ];
    if !ctx.chat_mode {
        default_shortcuts.push(HintItem {
            keys: vec![],
            label: "worktree".into(),
            custom_display: Some(worktree_shortcut),
            description: None,
            pinned: false,
        });
    }
    default_shortcuts.push(HintItem {
        keys: vec![],
        label: "navigate".into(),
        custom_display: Some("\u{2191}\u{2193}"),
        description: None,
        pinned: false,
    });
    if ctx.pending_delete {
        default_shortcuts.clear();
        default_shortcuts.push(HintItem {
            keys: vec![],
            label: "confirm delete (may be open elsewhere)".into(),
            custom_display: Some("y"),
            description: None,
            pinned: false,
        });
        default_shortcuts.push(HintItem {
            keys: vec![],
            label: "cancel".into(),
            custom_display: Some("n"),
            description: None,
            pinned: false,
        });
    } else if !ctx.chat_mode {
        default_shortcuts.push(HintItem {
            keys: vec![],
            label: "filter".into(),
            custom_display: Some("f"),
            description: None,
            pinned: false,
        });
        default_shortcuts.push(HintItem {
            keys: vec![],
            label: "delete".into(),
            custom_display: Some("d"),
            description: None,
            pinned: false,
        });
    }

    let config = PickerConfig {
        title: Some("Resume session"),
        show_search_hint: true,
        expandable: true,
        esc_clears_query: true,
        shortcuts: Some(&default_shortcuts),
        pending_hint: ctx.pending_hint,
        non_selectable: &non_selectable_indices,
        non_selectable_clickable: &[],
        shortcuts_area: ctx.shortcuts_area,
        tabs: None,
        active_tab: 0,
        filter_label: (!ctx.chat_mode).then(|| ctx.source_filter.label()),
        filter_key_hint: (!ctx.chat_mode).then_some("f"),
        filter_active: !ctx.chat_mode && ctx.source_filter.is_active(),
        header_note: hidden_hint.as_deref(),
        action_keys: if ctx.chat_mode || ctx.pending_delete {
            &[]
        } else {
            &[('d', "delete")]
        },
        disable_search: false,
        compact_bottom_bar: false,
        search_only_on_slash: false,
        vim_normal_first: crate::appearance::cache::load_vim_mode(),
    };

    picker::render_picker(
        buf,
        area,
        theme,
        ctx.state,
        &picker_entries,
        &config,
        ctx.loading,
        ctx.tick,
    )
}

/// Render the auth token input box (loopback mode).
fn render_auth_input_box(
    area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    input: &str,
    cursor_byte: usize,
    placeholder: &str,
) {
    let prompt_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.accent_user))
        .padding(Padding {
            left: 2,
            right: 1,
            top: 0,
            bottom: 0,
        });
    let inner = prompt_block.inner(area);
    prompt_block.render(area, buf);

    if inner.height > 0 && inner.width > 2 {
        let prompt = crate::glyphs::prompt_arrow();
        let prompt_width = prompt.width() as u16;
        let input_width = inner.width.saturating_sub(prompt_width);
        let (display, cursor_column) =
            masked_auth_token_view(input, cursor_byte, input_width as usize, placeholder);

        let style = if input.is_empty() {
            Style::default().fg(theme.gray_dim)
        } else {
            Style::default().fg(theme.accent_user)
        };

        let line = Line::from(vec![
            Span::styled(prompt, Style::default().fg(theme.accent_user)),
            Span::styled(display, style),
        ]);
        buf.set_line(inner.x, inner.y, &line, inner.width);
        if input_width > 0 {
            let cursor_x = inner.x + prompt_width + cursor_column as u16;
            if let Some(cell) = buf.cell_mut((cursor_x, inner.y)) {
                cell.set_style(theme.block_cursor_over(theme.bg_base));
            }
        }
    }
}

/// The welcome banner's rows for a `content_area`-wide slot: every `Warning` entry, stacked in assemble order (one
/// warning, e.g. a read-only launch folder, must not hide another); with none, the `startup::banner_warning` pick.
/// Each message line and action is wrapped to fit. At most two fifths of the screen: past that, the oldest rows are cut
/// and the first row counts them. The import-claude entry is skipped: the menu's import row carries that call to action.
fn banner_rows(
    warnings: &[StartupWarning],
    content_area: Rect,
) -> Vec<(String, crate::startup::WarningSeverity)> {
    use crate::startup::WarningSeverity;
    let shown: Vec<&StartupWarning> = if warnings
        .iter()
        .any(|w| w.severity == WarningSeverity::Warning)
    {
        warnings
            .iter()
            .filter(|w| w.severity == WarningSeverity::Warning)
            .collect()
    } else {
        crate::startup::banner_warning(warnings)
            .into_iter()
            .collect()
    };
    let width = usize::from(content_area.width.saturating_sub(2).max(20));
    let mut rows = Vec::new();
    for w in shown {
        if w.message.starts_with("Import Claude settings")
            || w.message.starts_with("Claude settings detected")
        {
            continue;
        }
        for line in w.message.lines().chain(w.action.as_deref()) {
            for row in textwrap::wrap(line, width) {
                rows.push((row.into_owned(), w.severity));
            }
        }
    }
    let max = usize::from(content_area.height * 2 / 5).max(2);
    if rows.len() > max {
        let left_out = rows.len() - (max - 1);
        rows.drain(..left_out);
        let full = format!("... {left_out} more lines; make the window taller to see them.");
        // The count row is not wrapped, so a narrow screen gets the short form.
        let note = if full.chars().count() <= width {
            full
        } else {
            format!("... {left_out} more")
        };
        rows.insert(0, (note, WarningSeverity::Warning));
    }
    rows
}

/// Render the startup warnings ([`banner_rows`]) centered in the given area, which the layout sized from the same rows.
/// Severity controls color (yellow for `Warning`, dim for `Info`).
fn render_startup_warnings(
    area: Rect,
    content_area: Rect,
    buf: &mut Buffer,
    theme: &Theme,
    warnings: &[StartupWarning],
) -> Option<Rect> {
    let lines: Vec<Line<'_>> = banner_rows(warnings, content_area)
        .into_iter()
        .map(|(row, severity)| {
            let color = match severity {
                crate::startup::WarningSeverity::Warning => theme.warning,
                crate::startup::WarningSeverity::Info => theme.gray_dim,
            };
            Line::from(Span::styled(row, Style::default().fg(color))).alignment(Alignment::Center)
        })
        .collect();
    if !lines.is_empty() {
        Paragraph::new(lines).render(area, buf);
    }
    None
}

fn auth_token_grapheme_visible(index: usize, total: usize) -> bool {
    total <= 8 || index + 4 >= total
}

struct MaskedAuthToken {
    display: String,
    cursor_byte: usize,
}

fn build_masked_auth_token(input: &str, cursor_byte: usize) -> MaskedAuthToken {
    let graphemes: Vec<(usize, &str)> = input.grapheme_indices(true).collect();
    let total = graphemes.len();
    let mut display = String::new();
    let mut mapped_cursor = None;
    for (index, (byte, grapheme)) in graphemes.into_iter().enumerate() {
        if byte == cursor_byte {
            mapped_cursor = Some(display.len());
        }
        if auth_token_grapheme_visible(index, total) {
            display.push_str(grapheme);
        } else {
            display.push('\u{2022}');
        }
    }
    MaskedAuthToken {
        cursor_byte: mapped_cursor.unwrap_or(display.len()),
        display,
    }
}

fn masked_auth_token_view(
    input: &str,
    cursor_byte: usize,
    width: usize,
    placeholder: &str,
) -> (String, usize) {
    if input.is_empty() {
        return (placeholder.to_string(), 0);
    }
    let masked = build_masked_auth_token(input, cursor_byte);
    let buffer =
        fuigo_ratatui_textarea::EditBuffer::from_parts(masked.display.as_str(), masked.cursor_byte);
    let viewport = buffer.single_line_viewport(width);
    (
        masked.display[viewport.visible_byte_range].to_owned(),
        viewport.cursor_display_column,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P181: the sign-in URL is painted cell by cell, so a hidden character shows as its percent bytes instead of riding along unseen.
    #[test]
    fn auth_url_display_drops_hidden_characters() {
        assert_eq!(
            auth_url_display("https://a\u{00ad}.example/\u{e0041}x\u{2028}y\x1b"),
            "https://a%C2%AD.example/%F3%A0%81%81x%E2%80%A8y%1B"
        );
    }
    use crate::app::app_view::SessionPickerEntry;
    use crate::views::picker::PickerState;
    use crate::views::session_picker::{build_grouped_picker_entries, build_session_entry_data};

    fn badge_text(mode: VersionBadgeMode<'_>, team: Option<&str>) -> String {
        let area = Rect::new(0, 0, 80, 1);
        let mut buf = Buffer::empty(area);
        render_version_badge(area, &mut buf, &Theme::current(), team, 0, None, mode);
        (0..area.width)
            .map(|x| buf.cell((x, 0)).map_or(" ", |c| c.symbol()).to_string())
            .collect::<String>()
            .trim()
            .to_string()
    }

    /// The badge carries the product name, the version, and the channel, and never a release label.
    /// The hero footer prints a channel only on alpha and beta builds, so on stable it must not end on a separator.
    #[test]
    fn version_badge_carries_no_release_label() {
        let full = badge_text(
            VersionBadgeMode::Full {
                subscription_tier: None,
            },
            Some("acme"),
        );
        let inline = badge_text(VersionBadgeMode::HeroInline, None);
        let footer = badge_text(VersionBadgeMode::HeroFooter, Some("acme"));

        for rendered in [&full, &inline, &footer] {
            assert!(
                !rendered.contains("Beta"),
                "badge must not label the product: {rendered:?}"
            );
        }
        assert!(full.contains("Fuigo"), "full badge: {full:?}");
        assert!(inline.contains("Fuigo"), "inline badge: {inline:?}");
        assert!(footer.contains("acme"), "footer keeps the team: {footer:?}");
        assert!(
            !footer.ends_with('\u{2502}'),
            "footer must not end on a separator: {footer:?}"
        );
    }

    #[test]
    fn auth_copy_feedback_covers_delivery_states() {
        let _theme = crate::theme::cache::pin_theme();
        let theme = Theme::current();
        for (delivery, expected) in [
            (crate::clipboard::ClipboardDelivery::Confirmed, "copied!"),
            (
                crate::clipboard::ClipboardDelivery::Unverified,
                "copy sent: verify paste",
            ),
            (crate::clipboard::ClipboardDelivery::Failed, "copy failed"),
        ] {
            let mut lines = Vec::new();
            push_auth_copy_block(&mut lines, &theme, Some(delivery));
            let feedback = lines[3]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            assert_eq!(feedback, expected);
        }
    }

    #[test]
    fn masked_auth_token_preserves_reveal_policy() {
        assert_eq!(
            masked_auth_token_view("", 0, 24, "Paste your token here..."),
            ("Paste your token here...".to_string(), 0)
        );
        assert_eq!(build_masked_auth_token("12345678", 8).display, "12345678");
        assert_eq!(build_masked_auth_token("123456789", 9).display, "•••••6789");

        let input = "abcdefghMIDDLEwxyz";
        let masked = build_masked_auth_token(input, input.len()).display;
        assert!(masked.starts_with("••••"));
        assert!(masked.ends_with("wxyz"));
        assert!(!masked.contains("MIDDLE"));
        assert!(masked.contains("\u{2022}"));

        let input = "测试令牌一二三四五六七八九十";
        let masked = build_masked_auth_token(input, input.len()).display;
        assert!(masked.starts_with("••••"));
        assert!(masked.contains("\u{2022}"));
    }

    #[test]
    fn masked_auth_mapping_handles_zero_width_combining_and_zwj_middle() {
        let prefix = "abcdefgh";
        let hidden = "\u{200b}e\u{301}👩🏽\u{200d}💻MID";
        let suffix = "wxyz";
        let token = format!("{prefix}{hidden}{suffix}");
        let before = prefix.len();
        let inside = prefix.len() + "\u{200b}e\u{301}".len();
        let after = prefix.len() + hidden.len();
        let expected = format!("{}{}", "\u{2022}".repeat(14), suffix);

        let before_masked = build_masked_auth_token(&token, before);
        let inside_masked = build_masked_auth_token(&token, inside);
        let after_masked = build_masked_auth_token(&token, after);
        assert_eq!(before_masked.display, expected);
        assert_eq!(inside_masked.display, expected);
        assert_eq!(after_masked.display, expected);
        assert_eq!(before_masked.cursor_byte, "\u{2022}".len() * 8);
        assert_eq!(inside_masked.cursor_byte, "\u{2022}".len() * 10);
        assert_eq!(after_masked.cursor_byte, "\u{2022}".len() * 14);

        for width in [1, 2, 5] {
            for cursor in [before, inside, after] {
                let (view, cursor_column) = masked_auth_token_view(&token, cursor, width, "");
                assert!(view.width() <= width);
                assert!(cursor_column < width);
                assert!(!view.contains('\u{200b}'));
                assert!(!view.contains("e\u{301}"));
                assert!(!view.contains("👩🏽\u{200d}💻"));
                assert!(!view.contains("MID"));
            }
        }

        let wide_prefix = "中bcdefgh";
        let wide_token = format!("{wide_prefix}HIDDEN{suffix}");
        let (_, cursor_column) = masked_auth_token_view(&wide_token, wide_prefix.len(), 40, "");
        assert_eq!(cursor_column, wide_prefix.graphemes(true).count());
    }

    #[test]
    fn masked_auth_render_keeps_narrow_caret_visible() {
        let _theme = crate::theme::cache::pin_theme();
        let token = "abcdefghSECRET-MIDDLEwxyz";
        let cursor = "abcdefghSECRET".len();
        let area = Rect::new(0, 0, 9, 3);
        let theme = Theme::current();
        let mut buffer = Buffer::empty(area);
        render_auth_input_box(area, &mut buffer, &theme, token, cursor, "");
        assert!((0..area.width).any(|x| buffer[(x, 1)].bg == theme.text_primary));
    }

    use fuigo_shell::auth::provider_status::ProviderStatus;

    const FLUX_KEY: &str = "sk\x2dflux-SUPERSECRETMIDDLE-1234";

    fn picker_status(env: &[(&str, &str)], sso: bool) -> ProviderStatus {
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        ProviderStatus::collect(
            std::path::Path::new("/nonexistent-fuigo-home"),
            move |name| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()),
            sso,
        )
    }

    /// Render the picker as the welcome screen paints it and return its text content.
    fn render_picker_text(status: &ProviderStatus, modal: bool) -> String {
        let auth_state = AuthState::Pending { error: None };
        let trust_state = TrustState::Done;
        let entries = crate::app::pending_menu::menu_entries(
            status,
            modal,
            crate::app::pending_menu::PickerPage::Main,
        );
        let mut params = render_params(&auth_state, &trust_state, None);
        params.menu_entries = &entries;
        params.picker_modal = modal;
        let area = Rect::new(0, 0, 100, 40);
        let mut buffer = Buffer::empty(area);
        let mut prompt = PromptWidget::default();
        let mut picker = crate::views::picker::PickerState::default();
        render_welcome(area, &mut buffer, &params, &mut prompt, &mut picker);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// First run with nothing configured: Flux Router leads and is recommended; subscriptions and
    /// provider keys follow; Quit closes. No enterprise copy.
    #[test]
    fn first_run_picker_offers_flux_first_then_subscriptions_and_keys() {
        let text = render_picker_text(&picker_status(&[], false), false);
        eprintln!("--- first run picker ---\n{text}\n------------------------");
        assert!(text.contains("Choose how Fuigo reaches a model."), "{text}");
        let flux = text
            .find("Flux Router: one key, every model (recommended)")
            .expect("flux row");
        let chatgpt = text
            .find("ChatGPT subscription (Plus/Pro)")
            .expect("chatgpt row");
        let grok = text.find("Grok subscription").expect("grok row");
        let keys = text.find("Provider API key...").expect("keys row");
        let quit = text.find("Quit").expect("quit row");
        assert!(
            flux < chatgpt && chatgpt < grok && grok < keys && keys < quit,
            "{text}"
        );
        assert!(!text.to_lowercase().contains("enterprise"), "{text}");
        assert!(!text.contains("Cancel"), "{text}");
        assert!(!text.contains("Fuigo needs an API key"), "{text}");
    }

    #[test]
    fn a_flux_key_in_the_environment_is_offered_masked_as_the_first_row() {
        let text = render_picker_text(&picker_status(&[("FLUX_API_KEY", FLUX_KEY)], false), false);
        assert!(
            text.contains(
                "Use FLUX_API_KEY from your environment \u{2022}\u{2022}\u{2022}\u{2022}1234"
            ),
            "{text}"
        );
    }

    /// The one thing this screen must never do.
    #[test]
    fn a_full_secret_never_reaches_the_render_buffer() {
        let text = render_picker_text(&picker_status(&[("FLUX_API_KEY", FLUX_KEY)], false), false);
        assert!(
            !text.contains("SUPERSECRETMIDDLE"),
            "a full key reached the render buffer"
        );
        assert!(!text.contains(FLUX_KEY));
    }

    #[test]
    fn the_login_modal_ends_in_cancel_and_the_sso_row_needs_an_issuer() {
        let modal = render_picker_text(&picker_status(&[], false), true);
        eprintln!("--- /login picker ---\n{modal}\n---------------------");
        assert!(
            modal.contains("Cancel") && !modal.contains("Quit"),
            "{modal}"
        );
        assert!(!modal.contains("Enterprise SSO"), "{modal}");
        let with_sso = render_picker_text(&picker_status(&[], true), true);
        assert!(with_sso.contains("Enterprise SSO"), "{with_sso}");
    }

    fn credential_badge_text(credential: Option<&str>) -> String {
        let area = Rect::new(0, 0, 100, 1);
        let mut buf = Buffer::empty(area);
        render_version_badge(
            area,
            &mut buf,
            &Theme::current(),
            None,
            0,
            credential,
            VersionBadgeMode::HeroFooter,
        );
        (0..area.width)
            .map(|x| buf[(x, 0)].symbol())
            .collect::<String>()
    }

    /// "Logged in with API key" was printed whatever the credential was, including for a subscription.
    #[test]
    fn the_footer_names_the_credential_in_use() {
        let _theme = crate::theme::cache::pin_theme();
        assert!(
            credential_badge_text(Some("Grok subscription"))
                .contains("Logged in with Grok subscription")
        );
        assert!(
            credential_badge_text(Some("Flux Router key"))
                .contains("Logged in with Flux Router key")
        );
        assert!(
            credential_badge_text(Some("OpenAI key from OPENAI_API_KEY"))
                .contains("Logged in with OpenAI key from OPENAI_API_KEY")
        );
        assert!(!credential_badge_text(Some("Grok subscription")).contains("API key"));
        assert!(!credential_badge_text(None).contains("Logged in"));
    }

    static EMPTY_LANES: std::sync::LazyLock<crate::views::session_picker::SessionPickerLanes> =
        std::sync::LazyLock::new(Default::default);

    fn make_entry(id: &str, summary: &str, repo_name: &str) -> SessionPickerEntry {
        SessionPickerEntry {
            id: id.into(),
            summary: summary.into(),
            updated_at: chrono::Utc::now(),
            created_at: chrono::Utc::now(),
            cwd: format!("/home/user/{repo_name}"),
            hostname: None,
            source: "local".into(),
            model_id: None,
            num_messages: 1,
            last_active_at: None,
            branch: None,
            repo_name: repo_name.into(),
            worktree_label: None,
            last_turn_summary: None,
            last_recap: None,
            session_kind: None,
            card_detail: None,
        }
    }

    fn render_params<'a>(
        auth_state: &'a AuthState,
        trust_state: &'a TrustState,
        session_picker: Option<&'a [SessionPickerEntry]>,
    ) -> WelcomeRenderParams<'a> {
        WelcomeRenderParams {
            prompt_focus: WelcomePromptFocus::Unfocused,
            auth_state,
            trust_state,
            consent_state: &ConsentState::Done,
            consent_hover_link: None,
            menu_entries: &[],
            picker_modal: false,
            sign_in_notice: None,
            auth_code_input: "",
            auth_code_cursor_byte: 0,
            clipboard_delivery: None,
            show_raw_url: false,
            announcement: None,
            tip: None,
            model_name: "test",
            flags: &[],
            selected: None,
            team_name: None,
            has_access: true,
            has_claude_import: false,
            mouse_pos: None,
            is_zdr_blocked: false,
            session_picker,
            session_picker_loading: false,
            session_picker_lanes: &EMPTY_LANES,
            compact: false,
            pending_hint: None,
            startup_warnings: &[],
            pending_update_version: None,
            pending_update_command: None,
            foreign_resume_hint: None,
            credential: None,
            session_picker_content_results: None,
            session_picker_content_loading: false,
            session_picker_entries_query: None,
            welcome_tick: 0,
            gate: None,
            subscription_tier: None,
            session_picker_grouped: false,
            session_picker_source_filter: crate::views::session_picker::SourceFilter::default(),
            session_picker_pending_delete: false,
            chat_mode: false,
            cwd: std::path::Path::new("/repo"),
            credit_balance: None,
            auto_topup: None,
            usage_visible: true,
            changelog_bullets: &[],
            changelog_has_full_notes: false,
            welcome_announcement_expanded: false,
            upgrade_cta: None,
            privacy_banner: false,
        }
    }

    #[test]
    fn wind_mark_is_wanted_only_while_the_session_is_empty() {
        let params = render_params(&AuthState::Done, &TrustState::Done, None);
        let mut prompt = PromptWidget::new();
        assert!(wind_mark_wanted(&params, prompt.text().is_empty()));
        // One typed character removes it.
        prompt.set_text("a");
        assert!(!wind_mark_wanted(&params, prompt.text().is_empty()));
        // Clearing the input while the session is still empty brings it back.
        prompt.set_text("");
        assert!(wind_mark_wanted(&params, prompt.text().is_empty()));
    }

    #[test]
    fn wind_mark_is_not_wanted_on_login_gate_or_picker_screens() {
        let pending = AuthState::Pending { error: None };
        let params = render_params(&pending, &TrustState::Done, None);
        assert!(!wind_mark_wanted(&params, true));
        let mut gated = render_params(&AuthState::Done, &TrustState::Done, None);
        gated.has_access = false;
        assert!(!wind_mark_wanted(&gated, true));
        let entries: Vec<SessionPickerEntry> = Vec::new();
        let picker = render_params(&AuthState::Done, &TrustState::Done, Some(&entries));
        assert!(!wind_mark_wanted(&picker, true));
    }

    #[test]
    fn regression_welcome_tiny_areas() {
        let trust = TrustState::Pending {
            workspace: "/repo".into(),
            upgrade: false,
            painted_at: None,
        };
        let upgrade = TrustState::Pending {
            workspace: "/repo".into(),
            upgrade: true,
            painted_at: None,
        };
        let entries = crate::app::pending_menu::menu_entries(
            &picker_status(&[], false),
            false,
            crate::app::pending_menu::PickerPage::Main,
        );
        for auth in [AuthState::Done, AuthState::Pending { error: None }] {
            for trust in [&TrustState::Done, &trust, &upgrade] {
                let mut params = render_params(&auth, trust, None);
                params.menu_entries = &entries;
                for (w, h) in (1..=8)
                    .flat_map(|w| (1..=8).map(move |h| (w, h)))
                    .chain((1..=3).map(|h| (80, h)))
                {
                    let area = Rect::new(0, 0, w, h);
                    let mut buf = Buffer::empty(area);
                    render_welcome(
                        area,
                        &mut buf,
                        &params,
                        &mut PromptWidget::new(),
                        &mut PickerState::default(),
                    );
                }
            }
        }
    }

    #[test]
    fn trust_question_scrubs_the_path_and_keeps_the_last_component_visible() {
        let theme = Theme::current();
        let area = Rect::new(0, 0, 60, 24);
        let mut buf = Buffer::empty(area);
        render_welcome_trust(
            area,
            &mut buf,
            &theme,
            std::path::Path::new("/home/user/proj\u{202E}gpj.exe"),
            false,
            None,
            0,
            false,
        );
        let text = buffer_text(&buf);
        assert!(!text.contains('\u{202E}'), "{text:?}");
        assert!(text.contains("proj%E2%80%AEgpj.exe"), "{text:?}");

        let long = format!("/{}/final-component", "very-long-directory/".repeat(10));
        let mut buf = Buffer::empty(area);
        render_welcome_trust(
            area,
            &mut buf,
            &theme,
            std::path::Path::new(&long),
            false,
            None,
            0,
            false,
        );
        let text = buffer_text(&buf);
        assert!(text.contains("final-component"), "{text:?}");
        assert!(text.contains('\u{2026}'), "{text:?}");
    }

    #[test]
    fn regression_r3_trust_stamp_matches_visible_question() {
        assert_trust_stamp_matches_visible_question(false);
    }

    #[test]
    fn regression_r3_upgrade_stamp_matches_visible_question() {
        assert_trust_stamp_matches_visible_question(true);
    }

    fn assert_trust_stamp_matches_visible_question(upgrade: bool) {
        let theme = Theme::current();
        let mut first_visible = None;
        let mut clipped_preamble = false;
        for height in 1..=24 {
            let area = Rect::new(0, 0, 80, height);
            let mut buf = Buffer::empty(area);
            let result = render_welcome_trust(
                area,
                &mut buf,
                &theme,
                std::path::Path::new("project"),
                upgrade,
                None,
                0,
                false,
            );
            let text = buffer_text(&buf);
            let visible = text.contains("Do you trust the files in this folder?");
            if visible && first_visible.is_none() {
                first_visible = Some(height);
                eprintln!("upgrade={upgrade}: first visible question at 80x{height}");
            }
            clipped_preamble |= upgrade && text.contains("Fuigo's folder trust") && !visible;
            assert_eq!(
                result.trust_painted, visible,
                "upgrade={upgrade}, height={height}, rects={:?}, text={text:?}",
                result.menu_rects
            );
        }
        assert!(first_visible.is_some());
        if upgrade {
            assert!(clipped_preamble);
        }
    }

    #[test]
    fn regression_r3_trust_does_not_reserve_composer_rows() {
        let area = Rect::new(0, 0, 80, 17);
        let mut buf = Buffer::empty(area);
        let result = render_welcome_trust(
            area,
            &mut buf,
            &Theme::current(),
            std::path::Path::new("project"),
            false,
            None,
            0,
            false,
        );
        assert_eq!(
            result.menu_rects.len(),
            3,
            "all answer rows fit without an unused composer"
        );
        assert!(
            buffer_text(&buf)
                .contains("would run yourself. Reading, searching and editing work either way."),
            "the warning fits when unused composer rows are released: {:?}",
            buffer_text(&buf)
        );
    }

    fn render_done_text(params: &WelcomeRenderParams<'_>) -> String {
        let area = Rect::new(0, 0, 100, 40);
        let mut buf = Buffer::empty(area);
        let mut prompt = PromptWidget::new();
        let mut picker = PickerState::default();
        render_welcome(area, &mut buf, params, &mut prompt, &mut picker);
        buffer_text(&buf)
    }

    /// An unsupported-platform sandbox warning must be on the first screen, not only on stderr before the TUI starts.
    #[test]
    fn welcome_first_screen_shows_the_sandbox_unavailable_warning() {
        let _theme = crate::theme::cache::pin_theme();
        let auth = AuthState::Done;
        let text = fuigo_sandbox::unavailable_warning_for("workspace", true);
        let warnings: Vec<StartupWarning> =
            crate::startup::sandbox_unavailable_startup_warning(text.as_deref())
                .into_iter()
                .collect();
        let mut params = render_params(&auth, &TrustState::Done, None);
        params.startup_warnings = &warnings;
        let screen = render_done_text(&params);
        assert!(
            screen.contains("Sandbox profile workspace is set"),
            "{screen}"
        );
        assert!(screen.contains("not available on Windows"), "{screen}");
        assert!(screen.contains("run unsandboxed"), "{screen}");
        assert!(screen.contains("WSL2"), "{screen}");
        assert!(screen.contains("WSL2"), "{screen}");
        assert!(screen.contains("WSL2"), "{screen}");
        assert!(screen.contains("WSL2"), "{screen}");
        assert!(screen.contains("WSL2"), "{screen}");
        assert!(crate::startup::sandbox_unavailable_startup_warning(None).is_none());
    }

    /// Every startup warning is on the first screen, stacked and wrapped: a read-only launch folder must not hide a
    /// permission rule that did not load. At 80x24 the menu and the prompt still fit; an Info note yields to them.
    #[test]
    fn welcome_shows_every_startup_warning_stacked_and_wrapped() {
        use crate::startup::WarningSeverity;
        let _theme = crate::theme::cache::pin_theme();
        let auth = AuthState::Done;
        let warning = |message: &str| StartupWarning {
            severity: WarningSeverity::Warning,
            message: message.to_owned(),
            action: None,
        };
        let warnings = vec![
            warning(
                "Sandbox profile read-only keeps the launch folder /work/project read-only; edits and commands that \
                 write there will fail (a profile such as workspace can write there).",
            ),
            StartupWarning {
                severity: WarningSeverity::Info,
                message: "an info note".to_owned(),
                action: None,
            },
            warning(
                "1 permission rule on the command line did not load: --deny `Bogus(x)` (unknown tool).",
            ),
            StartupWarning {
                action: Some("Start typing to see it in the session.".to_owned()),
                ..warning(
                    "1 hook load error (those hooks won't run): failed to parse hook file /h/hooks.json.",
                )
            },
        ];
        let mut params = render_params(&auth, &TrustState::Done, None);
        params.startup_warnings = &warnings;
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        render_welcome(
            area,
            &mut buf,
            &params,
            &mut PromptWidget::new(),
            &mut PickerState::default(),
        );
        let screen = buffer_text(&buf);
        let flat = screen.split_whitespace().collect::<Vec<_>>().join(" ");
        for text in [
            "keeps the launch folder /work/project read-only",
            "workspace can write there).",
            "--deny `Bogus(x)` (unknown tool).",
            // A long path may wrap after a "/".
            "failed to parse hook file /h/",
            "Start typing to see it in the session.",
            "Resume session",
        ] {
            assert!(flat.contains(text), "{text:?} missing:\n{screen}");
        }
        assert!(!flat.contains("an info note"), "{screen}");
        assert!(screen.lines().all(|l| l.chars().count() <= 80));
    }

    /// Past two fifths of the screen the banner says how much it left out instead of pushing the menu off.
    #[test]
    fn welcome_banner_counts_the_rows_that_do_not_fit() {
        let warnings: Vec<StartupWarning> = (0..12)
            .map(|i| StartupWarning {
                severity: crate::startup::WarningSeverity::Warning,
                message: format!("warning {i}"),
                action: None,
            })
            .collect();
        let rows = banner_rows(&warnings, Rect::new(0, 0, 80, 24));
        assert_eq!(rows.len(), 9);
        // The oldest are cut; the newest stay.
        assert_eq!(
            rows[0].0,
            "... 4 more lines; make the window taller to see them."
        );
        assert_eq!(rows[1].0, "warning 4");
        assert_eq!(rows[8].0, "warning 11");
        // On a narrow screen the count row is short enough not to clip.
        let narrow = banner_rows(&warnings, Rect::new(0, 0, 24, 24));
        assert!(narrow[0].0.starts_with("... 4 more"));
        assert!(narrow[0].0.chars().count() <= 22, "{:?}", narrow[0].0);
    }

    /// `--deny` running without the leader is told on the banner too: the TUI paints over the stderr line.
    #[test]
    fn welcome_banner_shows_the_deny_leader_note() {
        assert!(crate::app::banner_note_for(false).is_none());
        let warnings = vec![crate::app::banner_note_for(true).unwrap()];
        let rows = banner_rows(&warnings, Rect::new(0, 0, 100, 24));
        let text = rows
            .iter()
            .map(|r| r.0.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("Leader mode is off: --deny rules are not applied"),
            "{text}"
        );
    }

    #[test]
    fn foreign_resume_tip_names_each_tool_and_age() {
        use fuigo_foreign_sessions::ForeignSessionTool;

        let auth = AuthState::Done;
        let trust = TrustState::Done;
        for (tool, label) in [
            (ForeignSessionTool::Claude, "Claude Code"),
            (ForeignSessionTool::Codex, "Codex"),
            (ForeignSessionTool::Cursor, "Cursor"),
        ] {
            let hint = fuigo_foreign_sessions::RecentForeignSession {
                tool,
                native_id: "native-id".into(),
                age: std::time::Duration::from_secs(125),
            };
            let mut params = render_params(&auth, &trust, None);
            params.foreign_resume_hint = Some(&hint);
            let text = render_done_text(&params);
            assert!(text.contains(&format!("Coming from {label}?")), "{text}");
            assert!(text.contains("2m ago"), "{text}");
            assert!(text.contains("ctrl+u"), "{text}");
        }
    }

    #[test]
    fn pending_update_suppresses_foreign_resume_tip() {
        let auth = AuthState::Done;
        let trust = TrustState::Done;
        let hint = fuigo_foreign_sessions::RecentForeignSession {
            tool: fuigo_foreign_sessions::ForeignSessionTool::Cursor,
            native_id: "native-id".into(),
            age: std::time::Duration::from_secs(30),
        };
        let mut params = render_params(&auth, &trust, None);
        params.foreign_resume_hint = Some(&hint);
        params.pending_update_version = Some("9.9.9");

        let text = render_done_text(&params);
        assert!(text.contains("v9.9.9 available"), "{text}");
        assert!(!text.contains("Coming from Cursor?"), "{text}");
    }

    #[test]
    fn manual_update_tip_shows_the_manager_command_not_ctrl_u() {
        let auth = AuthState::Done;
        let trust = TrustState::Done;
        let mut params = render_params(&auth, &trust, None);
        params.pending_update_version = Some("9.9.9");
        params.pending_update_command = Some("pnpm add -g fuigo@9.9.9");

        let text = render_done_text(&params);
        assert!(
            text.contains("Fuigo 9.9.9 is available \u{2014} run: pnpm add -g fuigo@9.9.9"),
            "{text}"
        );
        assert!(!text.contains("ctrl+u"), "{text}");
    }

    fn png() -> [u8; 8] {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']
    }

    fn seed_static_owner(owner_id: u64) {
        let _ = crate::terminal::overlay::static_image(&png(), 20, 10, 0, 0, owner_id)
            .unwrap()
            .commit();
    }

    fn assert_promptless_clear(result: WelcomeRenderResult, owner_id: u64) {
        let post_flush = result
            .post_flush_escapes
            .expect("promptless welcome must clear ID 1");
        assert!(post_flush.as_str().contains("a=d"));
        let before_write =
            crate::terminal::overlay::static_image(&png(), 20, 10, 0, 0, owner_id).unwrap();
        assert!(
            !before_write.as_str().contains("a=T"),
            "constructing the clear must not commit ownership"
        );
        post_flush.write_to(&mut Vec::new()).unwrap();
        let after_write =
            crate::terminal::overlay::static_image(&png(), 20, 10, 0, 0, owner_id).unwrap();
        assert!(
            after_write.as_str().contains("a=T"),
            "writing the clear must commit ownership"
        );
    }

    #[test]
    fn authenticating_welcome_returns_paired_overlay_clear() {
        let _guard = crate::terminal::image::set_protocol_for_test(
            crate::terminal::image::GraphicsProtocol::Kitty,
        );
        crate::terminal::overlay::reset_owner();
        seed_static_owner(81);
        let auth_state = AuthState::Authenticating {
            request_seq: 1,
            handle: None,
            auth_url: None,
            mode: AuthMode::Command,
        };
        let trust_state = TrustState::Done;
        let params = render_params(&auth_state, &trust_state, None);
        let area = Rect::new(0, 0, 100, 40);
        let mut buf = Buffer::empty(area);
        let mut prompt = PromptWidget::new();
        let mut picker = PickerState::default();

        let result = render_welcome(area, &mut buf, &params, &mut prompt, &mut picker);
        assert_promptless_clear(result, 81);
    }

    #[test]
    fn picker_welcome_returns_paired_overlay_clear() {
        let _guard = crate::terminal::image::set_protocol_for_test(
            crate::terminal::image::GraphicsProtocol::Kitty,
        );
        crate::terminal::overlay::reset_owner();
        seed_static_owner(82);
        let auth_state = AuthState::Done;
        let trust_state = TrustState::Done;
        let sessions = [make_entry("session-1", "summary", "repo")];
        let params = render_params(&auth_state, &trust_state, Some(&sessions));
        let area = Rect::new(0, 0, 100, 40);
        let mut buf = Buffer::empty(area);
        let mut prompt = PromptWidget::new();
        let mut picker = PickerState::default();

        let result = render_welcome(area, &mut buf, &params, &mut prompt, &mut picker);
        assert_promptless_clear(result, 82);
    }

    /// RENDER half of the header-gate invariant (the input half is `session_picker::tests::grouped_entry_map_empty_query_with_loading_has_no_header`).
    /// When the stamped query equals the live one and a re-search is in flight, the "Searching…" header must NOT render.
    /// A render-only header row shifts arrow-key row indices.
    /// Control case: the same search WITHOUT the stamp keeps the header.
    #[test]
    fn render_header_gate_uses_effective_query() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let theme = crate::theme::Theme::default();
        let area = Rect::new(0, 0, 80, 20);
        // Content-only hit: title shares nothing with the query "hit".
        let entries = vec![make_entry("conv-1", "Quarterly roadmap notes", "repo")];

        let render = |entries_query: Option<&str>| -> String {
            let mut buf = Buffer::empty(area);
            let mut state = PickerState::default();
            state.set_query("hit");
            render_session_picker(
                area,
                &mut buf,
                &theme,
                &mut SessionPickerRenderCtx {
                    state: &mut state,
                    sessions: Some(&entries),
                    lanes: &EMPTY_LANES,
                    cwd: std::path::Path::new("/repo"),
                    loading: false,
                    pending_hint: None,
                    shortcuts_area: None,
                    content_results: None,
                    content_loading: true,
                    entries_query,
                    tick: 0,
                    grouped: false,
                    source_filter: crate::views::session_picker::SourceFilter::default(),
                    pending_delete: false,
                    chat_mode: true,
                },
            );
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| {
                            buf.cell((x, y))
                                .map_or(' ', |c| c.symbol().chars().next().unwrap_or(' '))
                        })
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let stamped = render(Some("hit"));
        assert!(
            !stamped.contains("Searching session content"),
            "stamp==live must not render the search header:\n{stamped}"
        );
        assert!(
            stamped.contains("Quarterly roadmap notes"),
            "stamped server hit must render:\n{stamped}"
        );

        let unstamped = render(None);
        assert!(
            unstamped.contains("Searching session content"),
            "in-flight search without the stamp must render the header:\n{unstamped}"
        );
    }

    #[test]
    fn headless_hidden_external_hint_pins_above_list() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let theme = crate::theme::Theme::default();
        let area = Rect::new(0, 0, 80, 24);
        let mut entries: Vec<SessionPickerEntry> = (0..20)
            .map(|i| {
                let mut entry =
                    make_entry(&format!("s{i}"), &format!("native session {i}"), "repo");
                entry.session_kind = Some("headless".into());
                entry
            })
            .collect();
        let mut foreign = make_entry("f1", "Claude work", "repo");
        foreign.source = "claude".into();
        entries.push(foreign);

        let mut buf = Buffer::empty(area);
        let mut state = PickerState::default();
        render_session_picker(
            area,
            &mut buf,
            &theme,
            &mut SessionPickerRenderCtx {
                state: &mut state,
                sessions: Some(&entries),
                lanes: &EMPTY_LANES,
                cwd: std::path::Path::new("/repo"),
                loading: false,
                pending_hint: None,
                shortcuts_area: None,
                content_results: None,
                content_loading: false,
                entries_query: None,
                tick: 0,
                grouped: false,
                source_filter: crate::views::session_picker::SourceFilter::Headless,
                pending_delete: false,
                chat_mode: false,
            },
        );
        let screen = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| {
                        buf.cell((x, y))
                            .map_or(' ', |c| c.symbol().chars().next().unwrap_or(' '))
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let hint = screen.find("external session");
        let first_row = screen.find("native session 0");
        assert!(
            hint.is_some(),
            "Headless page must show the hidden-external hint:\n{screen}"
        );
        assert!(
            first_row.is_none() || hint.unwrap() < first_row.unwrap(),
            "hint must stay pinned above the first list row:\n{screen}"
        );
    }

    #[test]
    fn grouped_entries_insert_headers() {
        let entries = vec![
            make_entry("s1", "Fix auth", "fuigo"),
            make_entry("s2", "Add streaming", "fuigo"),
            make_entry("s3", "Nuke tables", "fw-1"),
        ];
        let indices: Vec<usize> = (0..entries.len()).collect();
        let state = PickerState::default();
        let built = build_session_entry_data(&entries, &indices, &state, 80, &EMPTY_LANES);
        let fields_vecs: Vec<Vec<crate::views::picker::PickerField>> =
            built.iter().map(|_| Vec::new()).collect();

        let (result, non_sel) =
            build_grouped_picker_entries(&entries, &indices, &built, &fields_vecs, &state, None);

        // Two headers and three rows make five entries
        assert_eq!(result.len(), 5);
        // Groups sort alphabetically, and the rename FLIPPED this fixture's
        // order: "grok" sorted after "fw-1", but "fuigo" sorts before it
        // ('u' < 'w'). So the two-row group now leads.
        // Header positions: 0 (fuigo, 2 rows), 3 (fw-1, 1 row).
        assert_eq!(non_sel.len(), 5);
        assert!(non_sel[0], "first entry should be header (non-selectable)");
        assert!(!non_sel[1], "second entry should be selectable row");
        assert!(!non_sel[2], "third entry should be selectable row");
        assert!(non_sel[3], "fourth entry should be header (non-selectable)");
        assert!(!non_sel[4], "fifth entry should be selectable row");

        // Verify headers
        assert!(
            matches!(&result[0], crate::views::picker::PickerEntry::Header { label } if label == &"fuigo")
        );
        assert!(
            matches!(&result[3], crate::views::picker::PickerEntry::Header { label } if label == &"fw-1")
        );
    }

    #[test]
    fn grouped_entries_pin_current_repo_first() {
        // The render path (build_grouped_picker_entries) must pin the current working directory's repo group ahead of the alphabetical rest
        // That matches build_entry_map's index ordering
        let entries = vec![
            make_entry("s1", "Fix auth", "aaa"),
            make_entry("s2", "Add streaming", "zzz"),
        ];
        let indices: Vec<usize> = (0..entries.len()).collect();
        let state = PickerState::default();
        let built = build_session_entry_data(&entries, &indices, &state, 80, &EMPTY_LANES);
        let fields_vecs: Vec<Vec<crate::views::picker::PickerField>> =
            built.iter().map(|_| Vec::new()).collect();

        // Pin "zzz": it leads despite sorting last alphabetically.
        let (result, _) = build_grouped_picker_entries(
            &entries,
            &indices,
            &built,
            &fields_vecs,
            &state,
            Some("zzz"),
        );
        assert!(
            matches!(&result[0], crate::views::picker::PickerEntry::Header { label } if label == &"zzz"),
            "current repo group pinned first"
        );
        assert!(
            matches!(&result[2], crate::views::picker::PickerEntry::Header { label } if label == &"aaa"),
            "remaining group follows alphabetically"
        );
    }

    #[test]
    fn grouped_entries_single_group_has_one_header() {
        let entries = vec![
            make_entry("s1", "Fix auth", "fuigo"),
            make_entry("s2", "Add streaming", "fuigo"),
        ];
        let indices: Vec<usize> = (0..entries.len()).collect();
        let state = PickerState::default();
        let built = build_session_entry_data(&entries, &indices, &state, 80, &EMPTY_LANES);
        let fields_vecs: Vec<Vec<crate::views::picker::PickerField>> =
            built.iter().map(|_| Vec::new()).collect();

        let (result, non_sel) =
            build_grouped_picker_entries(&entries, &indices, &built, &fields_vecs, &state, None);

        assert_eq!(result.len(), 3); // one header and two rows
        assert!(non_sel[0]);
        assert!(!non_sel[1]);
        assert!(!non_sel[2]);
    }

    #[test]
    fn grouped_entries_empty_input() {
        let entries: Vec<SessionPickerEntry> = vec![];
        let indices: Vec<usize> = vec![];
        let state = PickerState::default();
        let built = build_session_entry_data(&entries, &indices, &state, 80, &EMPTY_LANES);
        let fields_vecs: Vec<Vec<crate::views::picker::PickerField>> = vec![];

        let (result, non_sel) =
            build_grouped_picker_entries(&entries, &indices, &built, &fields_vecs, &state, None);

        assert!(result.is_empty());
        assert!(non_sel.is_empty());
    }

    #[test]
    fn grouped_entries_rows_are_indented() {
        let entries = vec![make_entry("s1", "Fix auth", "fuigo")];
        let indices: Vec<usize> = vec![0];
        let state = PickerState::default();
        let built = build_session_entry_data(&entries, &indices, &state, 80, &EMPTY_LANES);
        let fields_vecs: Vec<Vec<crate::views::picker::PickerField>> =
            built.iter().map(|_| Vec::new()).collect();

        let (result, _) =
            build_grouped_picker_entries(&entries, &indices, &built, &fields_vecs, &state, None);

        // Grouped rows are indented one column under their header
        if let crate::views::picker::PickerEntry::Row(row) = &result[1] {
            assert_eq!(row.indent, 1);
        } else {
            panic!("expected Row, got Header");
        }
    }

    fn resume_picker_config() -> crate::views::picker::PickerConfig<'static> {
        crate::views::picker::PickerConfig {
            title: Some("Resume session"),
            show_search_hint: true,
            expandable: true,
            esc_clears_query: true,
            shortcuts: None,
            pending_hint: None,
            non_selectable: &[],
            non_selectable_clickable: &[],
            shortcuts_area: None,
            tabs: None,
            active_tab: 0,
            filter_label: None,
            filter_key_hint: None,
            filter_active: false,
            header_note: None,
            action_keys: &[],
            disable_search: false,
            compact_bottom_bar: false,
            search_only_on_slash: false,
            vim_normal_first: false,
        }
    }

    #[test]
    fn e_key_expands_selected_entry_in_resume_picker() {
        use crate::views::picker::{PickerOutcome, handle_picker_input};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut state = PickerState::default();
        let config = resume_picker_config();
        let ev = Event::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        let outcome = handle_picker_input(&ev, &mut state, 3, &config);
        assert!(matches!(outcome, PickerOutcome::Expand(0)));
    }

    #[test]
    fn e_key_routes_to_search_when_active() {
        use crate::views::picker::{PickerOutcome, handle_picker_input};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let mut state = PickerState::input_active();
        let config = resume_picker_config();
        let ev = Event::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        let outcome = handle_picker_input(&ev, &mut state, 3, &config);
        assert!(matches!(outcome, PickerOutcome::QueryChanged));
        assert_eq!(state.query(), "e");
    }

    #[test]
    fn changelog_hidden_on_short_terminal() {
        let area = Rect::new(0, 0, 80, 15);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            changelog_height: 5,
            ..Default::default()
        });
        assert_eq!(layout.changelog.height, 0);
    }

    #[test]
    fn changelog_shown_on_tall_terminal() {
        // 59 cols: one under the hero layout's 60, so the stacked layout (and its own changelog slot) applies
        let area = Rect::new(0, 0, 59, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            changelog_height: 5,
            ..Default::default()
        });
        assert_eq!(layout.changelog.height, 5);
    }

    #[test]
    fn stacked_slot_sized_for_announcement_over_changelog() {
        // Narrow terminal: 59 cols is under the 60 the hero layout needs
        // With both present, the stacked info slot is sized for the announcement (priority), not the changelog
        let area = Rect::new(0, 0, 59, 50);
        let a = long_ann();
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            changelog_height: 5,
            announcement: Some(&a),
            ..Default::default()
        });
        assert!(!layout.has_hero_box());
        assert_eq!(layout.changelog.height, 3);
    }

    #[test]
    fn stacked_slot_uses_announcement_when_no_changelog() {
        // Narrow terminal, announcement but no changelog: the stacked slot is still allocated for the announcement (it used to be changelog-only)
        let area = Rect::new(0, 0, 59, 50);
        let a = long_ann();
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            announcement: Some(&a),
            ..Default::default()
        });
        assert!(!layout.has_hero_box());
        assert_eq!(layout.changelog.height, 3);
    }

    #[test]
    fn changelog_hidden_when_compact() {
        let area = Rect::new(0, 0, 80, 60);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            changelog_height: 5,
            compact: true,
            prompt_compact: true,
            ..Default::default()
        });
        assert_eq!(layout.changelog.height, 0);
    }

    #[test]
    fn changelog_hidden_when_zero_requested() {
        let area = Rect::new(0, 0, 80, 60);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            ..Default::default()
        });
        assert_eq!(layout.changelog.height, 0);
    }

    #[test]
    fn changelog_boundary_exact_fit() {
        // No logo at h < 22. fixed_above = 0 + 1 + 0 + 0 = 1.
        // fixed_below = 0 (tip) + 0 (tip_gap) + 3 (prompt) + 1 (ver_gap) + 1 (ver) = 5.
        // min_without_changelog = 1 + 4 (menu) + 1 (flex) + 5 = 11.
        // changelog slot = 1 (gap) + 5 (height) = 6. Threshold = 11 + 6 = 17.
        let just_fits = Rect::new(0, 0, 80, 17);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: just_fits,
            menu_height: 4,
            changelog_height: 5,
            ..Default::default()
        });
        assert_eq!(layout.changelog.height, 5);

        let too_short = Rect::new(0, 0, 80, 16);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: too_short,
            menu_height: 4,
            changelog_height: 5,
            ..Default::default()
        });
        assert_eq!(layout.changelog.height, 0);
    }

    #[test]
    fn changelog_hidden_when_tip_steals_space() {
        // Use narrow width to avoid hero box path, keeping stacked layout.
        // With tip_height=2: fixed_below(2) = 8. min = 1 + 4 + 1 + 8 = 14.
        // Threshold = 14 + 6 = 20. At h=19 the tip pushes changelog out.
        let with_tip = Rect::new(0, 0, 59, 19);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: with_tip,
            menu_height: 4,
            tip_height: 2,
            changelog_height: 5,
            ..Default::default()
        });
        assert_eq!(layout.changelog.height, 0);

        // Same size without tip: threshold = 17 <= 19, changelog fits.
        let without_tip = Rect::new(0, 0, 59, 19);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: without_tip,
            menu_height: 4,
            changelog_height: 5,
            ..Default::default()
        });
        assert_eq!(layout.changelog.height, 5);
    }

    fn places_every_row(layout: &WelcomeLayout, input: &WelcomeLayoutInput<'_>) -> bool {
        let prompt_height = input.prompt_height.unwrap_or(PROMPT_HEIGHT);
        let stacked_rows =
            layout.menu.height == input.menu_height && layout.error.height == input.error_height;
        (layout.has_hero_box() || stacked_rows)
            && layout.tip.height == input.tip_height
            && layout.prompt.height == prompt_height
            && layout.version.height == 1
    }

    fn assert_places_every_row(layout: &WelcomeLayout, input: &WelcomeLayoutInput<'_>) {
        assert!(
            places_every_row(layout, input),
            "a row lost height: menu {} tip {} prompt {} version {} for prompt {:?} in {:?}",
            layout.menu.height,
            layout.tip.height,
            layout.prompt.height,
            layout.version.height,
            input.prompt_height,
            input.content_area
        );
    }

    #[test]
    fn hero_box_prompt_grows_into_the_flex_gap_and_holds_the_box_still() {
        let area = Rect::new(0, 0, 90, 50);
        let input = |prompt_height| WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            prompt_height,
            ..Default::default()
        };
        let one_line = WelcomeLayout::compute(input(None));
        let five_lines = WelcomeLayout::compute(input(Some(PROMPT_HEIGHT + 4)));
        assert!(one_line.has_hero_box() && five_lines.has_hero_box());
        assert_eq!(one_line.prompt.height, PROMPT_HEIGHT);
        assert_eq!(five_lines.prompt.height, PROMPT_HEIGHT + 4);
        assert_eq!(five_lines.version, one_line.version);
        assert_eq!(five_lines.prompt.bottom(), one_line.prompt.bottom());
        assert_eq!(
            five_lines.hero_box, one_line.hero_box,
            "a taller draft eats the flex gap before moving the hero box"
        );
        assert_places_every_row(&five_lines, &input(Some(PROMPT_HEIGHT + 4)));
    }

    #[test]
    fn stacked_layout_reserves_the_requested_prompt_rows() {
        let area = Rect::new(0, 0, 60, 40);
        let input = |prompt_height| WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            prompt_height,
            ..Default::default()
        };
        let one_line = WelcomeLayout::compute_stacked(input(None));
        let tall = WelcomeLayout::compute_stacked(input(Some(PROMPT_HEIGHT + 4)));
        assert_eq!(one_line.prompt.height, PROMPT_HEIGHT);
        assert_eq!(tall.prompt.height, PROMPT_HEIGHT + 4);
        assert_eq!(tall.version, one_line.version);
        assert_places_every_row(&tall, &input(Some(PROMPT_HEIGHT + 4)));
    }

    /// The composer may grow to half the screen but never below its default, and never past what the
    /// column can give up once the logo is gone.
    #[test]
    fn prompt_max_height_is_bounded_by_the_column_and_half_the_screen() {
        let input = |height| WelcomeLayoutInput {
            content_area: Rect::new(0, 0, 90, height),
            menu_height: 4,
            ..Default::default()
        };
        assert_eq!(prompt_max_height(&input(60)), 30);
        assert_eq!(prompt_max_height(&input(10)), PROMPT_HEIGHT);
        // 14 rows minus logo gap(1), menu(4), flex gap(1) and the version rows: the column, not half the screen, caps it
        let column_only = 14u16 - (1 + 4 + 1 + WelcomeLayout::fixed_below_with_prompt(0, 0));
        assert!(
            (PROMPT_HEIGHT..7).contains(&column_only),
            "column_only={column_only}"
        );
        assert_eq!(prompt_max_height(&input(14)), column_only);
    }

    #[test]
    fn hero_box_active_on_wide_tall_terminal() {
        // 90 cols, 50 rows: meets the minimum for the hero box.
        let area = Rect::new(0, 0, 90, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            ..Default::default()
        });
        assert!(layout.has_hero_box(), "hero box should be active at 90x50");
        assert!(layout.hero_box.width > 0);
        assert!(layout.hero_box.height > 0);
        // The stacked menu slot is zero in hero box mode (content is inside the box).
        assert_eq!(layout.menu.width, 0);
        // Sub-rects inside the hero box are valid.
        assert!(layout.hero_menu.height > 0);
        assert_eq!(layout.hero_version.height, 1);
    }

    #[test]
    fn hero_box_inactive_on_narrow_terminal() {
        // 59 cols is below the 60-col threshold.
        let area = Rect::new(0, 0, 59, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            ..Default::default()
        });
        assert!(
            !layout.has_hero_box(),
            "hero layout should be inactive at 59x50"
        );
        assert_eq!(layout.hero_box.width, 0);
    }

    #[test]
    fn hero_box_boundary_at_min_width() {
        let just_below = Rect::new(0, 0, 59, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: just_below,
            menu_height: 4,
            ..Default::default()
        });
        assert!(
            !layout.has_hero_box(),
            "hero layout should be inactive at 59 cols"
        );

        let at_threshold = Rect::new(0, 0, 60, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: at_threshold,
            menu_height: 4,
            ..Default::default()
        });
        assert!(
            layout.has_hero_box(),
            "hero layout should be active at 60 cols"
        );
    }

    #[test]
    fn hero_box_inactive_when_compact() {
        // Compact mode (session picker visible) never uses the hero box.
        let area = Rect::new(0, 0, 120, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            compact: true,
            prompt_compact: true,
            ..Default::default()
        });
        assert!(
            !layout.has_hero_box(),
            "hero box should be inactive in compact mode"
        );
        assert_eq!(layout.hero_box.width, 0);
    }

    #[test]
    fn hero_box_inactive_on_short_terminal() {
        // 12 rows is one short of the 13 the text needs (7 text rows + 1 flex gap + 5 fixed-below), so it falls back to the stacked layout
        let area = Rect::new(0, 0, 90, 12);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            ..Default::default()
        });
        assert!(
            !layout.has_hero_box(),
            "hero layout should be inactive at 90x12 (needs 13 rows)"
        );
    }

    #[test]
    fn hero_box_inactive_when_warning_would_overflow() {
        // Regression: even a 3-item menu needs 6 column rows (version, subtitle, gap, menu).
        // A startup warning (error_height = 2) pushes the total past the
        // available height, and the gate must fall back to the stacked layout
        // rather than overflow by a row.
        let area = Rect::new(0, 0, 90, 14);
        let with_warning = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            error_height: 2,
            menu_height: 3,
            ..Default::default()
        });
        assert!(!with_warning.has_hero_box());
        // The same terminal fits the box once the warning is gone.
        let no_warning = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 3,
            ..Default::default()
        });
        assert!(no_warning.has_hero_box());
    }

    /// A long sign-in error wraps instead of running off the edge of a narrow terminal.
    #[test]
    fn blocked_screen_error_wraps_on_a_narrow_terminal() {
        let _theme = crate::theme::cache::pin_theme();
        let error = "Sign-in failed: the authorization server rejected the request because the code expired";
        let area = Rect::new(0, 0, 30, 30);
        let mut buf = Buffer::empty(area);
        let theme = Theme::current();
        let (_menu, _escapes) = render_welcome_blocked(
            area,
            &mut buf,
            Some((error, theme.accent_error)),
            &[("1", "Sign in")],
            None,
            None,
            0,
            false,
        );
        let rows: Vec<String> = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol().to_string()))
                    .collect::<String>()
                    .trim()
                    .to_string()
            })
            .collect();
        let shown: Vec<&String> = rows.iter().filter(|r| !r.is_empty()).collect();
        let text = shown
            .iter()
            .map(|r| r.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("Sign-in failed"),
            "start of the error: {rows:#?}"
        );
        assert!(
            text.contains("expired"),
            "end of the error is not cut off: {rows:#?}"
        );
        let error_rows = rows
            .iter()
            .filter(|r| error.contains(r.as_str()) && !r.is_empty())
            .count();
        assert!(
            error_rows >= 3,
            "the error spans several rows at 30 columns: {rows:#?}"
        );
    }

    #[test]
    fn blocked_layout_stays_stacked_on_wide_terminal() {
        // The login / ZDR screens render through render_welcome_blocked, which only paints the stacked logo/menu rects
        // compute_stacked must never hand them a hero-box layout (which zeroes those rects)
        // That holds even on a wide, tall terminal where the normal path picks the hero box
        let area = Rect::new(0, 0, 120, 40);
        assert!(
            WelcomeLayout::compute(WelcomeLayoutInput {
                content_area: area,
                menu_height: 2,
                ..Default::default()
            })
            .has_hero_box(),
            "sanity: the normal path should pick the hero box at 120x40"
        );
        let blocked = WelcomeLayout::compute_stacked(WelcomeLayoutInput {
            content_area: area,
            menu_height: 2,
            ..Default::default()
        });
        assert!(!blocked.has_hero_box());
        assert!(
            blocked.menu.height > 0,
            "menu must be painted on the login screen"
        );
    }

    #[test]
    fn hero_box_does_not_overflow_with_tall_menu() {
        // A 6-item menu makes the column 2 rows taller than the default-4 column
        // The centering pad (derived from the default column) must be clamped
        // Otherwise the column gets pushed down and the version row clips at exactly min_content_height
        // 15 == min_content_height(0, 6, 0, 0): a 9-row column + 1 flex gap + 5 fixed-below
        let area = Rect::new(0, 0, 100, 15);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 6,
            ..Default::default()
        });
        assert!(
            layout.has_hero_box(),
            "hero box should be active at the boundary"
        );
        // top_pad must clamp to 0, so the box sits at the top, not pushed down.
        assert_eq!(
            layout.hero_box.y, area.y,
            "box pushed down by unclamped pad"
        );
        assert!(
            layout.version.y + layout.version.height <= area.y + area.height,
            "version row (y={}, h={}) overflows content height {}",
            layout.version.y,
            layout.version.height,
            area.height,
        );
    }

    #[test]
    fn hero_column_height_is_the_text_rows_only() {
        // right_col = version 1 + subtitle 1 + gap 1 + menu 3 = 6; no border, no padding.
        let area = Rect::new(0, 0, 100, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 3,
            ..Default::default()
        });
        assert!(layout.has_hero_box());
        assert_eq!(layout.hero_box.height, 6);
    }

    #[test]
    fn hero_column_version_top_aligned() {
        let area = Rect::new(0, 0, 100, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 3,
            ..Default::default()
        });
        // The version line is the first row of the column.
        assert_eq!(layout.hero_version.y, layout.hero_box.y);
    }

    #[test]
    fn hero_box_with_changelog() {
        // With no announcement, the changelog renders inside the box (info slot), not in a separate area below it
        let area = Rect::new(0, 0, 100, 50);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 3,
            changelog_height: 5,
            ..Default::default()
        });
        assert!(layout.has_hero_box());
        assert_eq!(layout.changelog.height, 0);
        assert_eq!(layout.hero_info.height, 5);
        // The subtitle is hidden when the info slot is shown.
        assert_eq!(layout.hero_subtitle.height, 0);
        assert!(layout.hero_info.y > layout.hero_version.y);
    }

    #[test]
    fn hero_box_with_announcement() {
        let area = Rect::new(0, 0, 100, 50);
        let a = long_ann();
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 3,
            announcement: Some(&a),
            ..Default::default()
        });
        assert!(layout.has_hero_box());
        // Collapsed: title (1) + 2 wrapped message lines.
        assert_eq!(layout.hero_info.height, 3);
        // The subtitle is hidden when the info slot is shown.
        assert_eq!(layout.hero_subtitle.height, 0);
        assert!(layout.hero_info.y > layout.hero_version.y);
        // The menu sits one blank row below the info block, with no divider line
        assert_eq!(
            layout.hero_menu.y,
            layout.hero_info.y + layout.hero_info.height + 1
        );
    }

    #[test]
    fn hero_box_announcement_takes_priority_over_changelog() {
        // When both are present, the info slot is sized for the announcement and the changelog is suppressed (never shown outside the box)
        let area = Rect::new(0, 0, 100, 50);
        let a = long_ann();
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 3,
            changelog_height: 5,
            announcement: Some(&a),
            ..Default::default()
        });
        assert!(layout.has_hero_box());
        assert_eq!(layout.hero_info.height, 3); // announcement height, not changelog (5)
        assert_eq!(layout.changelog.height, 0);
    }

    #[test]
    fn hero_box_announcement_clamped_when_tight() {
        // A real announcement can't disable the hero box: the slot is clamped to whatever still fits (the renderer trails a `…`)
        // The box stays active rather than falling back to the stacked layout
        let area = Rect::new(0, 0, 100, 17);
        let a = long_ann();
        let without = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 3,
            ..Default::default()
        });
        assert!(without.has_hero_box());
        let with_ann = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 3,
            announcement: Some(&a),
            ..Default::default()
        });
        assert!(
            with_ann.has_hero_box(),
            "announcement clamps to fit instead of disabling the box"
        );
        assert!(with_ann.hero_info.height > 0);
        assert!(
            hero_box::min_content_height(0, 3, 0, with_ann.hero_info.height) <= area.height,
            "clamped slot must keep the box within the area"
        );
    }

    #[test]
    fn hero_column_menu_ends_flush_with_the_column() {
        // With a changelog/announcement the subtitle is hidden; the menu still ends on the column's last row (no border, no pad)
        let area = Rect::new(0, 0, 100, 50);
        let a = long_ann();
        let no_info = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            ..Default::default()
        });
        let with_info = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            announcement: Some(&a),
            ..Default::default()
        });
        assert_eq!(no_info.hero_subtitle.height, 1);
        assert_eq!(with_info.hero_subtitle.height, 0);
        assert_eq!(with_info.hero_menu.bottom(), with_info.hero_box.bottom());
        assert_eq!(no_info.hero_menu.bottom(), no_info.hero_box.bottom());
    }

    /// Flatten a rendered buffer into one string for substring assertions.
    fn buffer_text(buf: &Buffer) -> String {
        let area = *buf.area();
        let mut out = String::new();
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn extract_user_code_parses_verification_url() {
        assert_eq!(
            extract_user_code("https://accounts.x.ai/oauth2/device?user_code=ABCD-EFGH"),
            Some("ABCD-EFGH"),
        );
        // Trailing params after the code are ignored.
        assert_eq!(
            extract_user_code("https://x.ai/oauth2/device?user_code=WXYZ-1234&foo=bar"),
            Some("WXYZ-1234"),
        );
        // A param whose name merely ends in `user_code` must not be matched.
        assert_eq!(
            extract_user_code("https://x.ai/d?foo_user_code=BAD&user_code=GOOD"),
            Some("GOOD"),
        );
        // No code param, empty code, and unexpected characters all yield None.
        assert_eq!(extract_user_code("https://x.ai/oauth2/device"), None);
        assert_eq!(extract_user_code("https://x.ai/d?user_code="), None);
        assert_eq!(extract_user_code("https://x.ai/d?user_code=AB%20CD"), None);
    }

    #[test]
    fn device_auth_arm_shows_url_and_no_paste_box() {
        let _theme = crate::theme::cache::pin_theme();
        let area = Rect::new(0, 0, 80, 40);
        let mut buf = Buffer::empty(area);
        let theme = Theme::current();
        let url = "https://accounts.x.ai/oauth2/device?user_code=ABCD-EFGH";

        let (copy_rect, fallback_rect) = render_welcome_authenticating(
            area,
            &mut buf,
            &theme,
            0,
            Some(url),
            AuthMode::Device,
            "", // auth_code_input — unused in device mode
            0,
            None,  // clipboard_delivery
            false, // show_raw_url
        );

        let text = buffer_text(&buf);
        assert!(
            text.contains("Approve in your browser"),
            "device arm must show the approval header, got:\n{text}"
        );
        // Device code shown for the browser-match check (anti-phishing).
        assert!(
            text.contains("ABCD-EFGH"),
            "device arm must show the device code, got:\n{text}"
        );
        assert!(
            text.contains("Make sure your browser shows this code"),
            "device arm must show the code caption, got:\n{text}"
        );
        // The click-to-copy line is present
        assert!(
            text.contains("to copy"),
            "device arm must show the copy-URL affordance, got:\n{text}"
        );
        // No manual-paste box in device mode
        assert!(
            !text.contains("Paste your token"),
            "device arm must NOT render the token paste box, got:\n{text}"
        );
        // Copy and fallback links are clickable
        assert!(
            copy_rect.is_some(),
            "device arm must expose a copy hit-rect"
        );
        assert!(
            fallback_rect.is_some(),
            "device arm must expose a show-full-URL hit-rect"
        );
    }

    #[test]
    fn device_auth_arm_raw_url_mode_shows_full_url() {
        let _theme = crate::theme::cache::pin_theme();
        let area = Rect::new(0, 0, 80, 40);
        let mut buf = Buffer::empty(area);
        let theme = Theme::current();
        let url = "https://accounts.x.ai/oauth2/device?user_code=WXYZ-1234";

        render_welcome_authenticating(
            area,
            &mut buf,
            &theme,
            0,
            Some(url),
            AuthMode::Device,
            "",
            0,
            None,
            true, // show_raw_url
        );

        let text = buffer_text(&buf);
        assert!(
            text.contains("WXYZ-1234"),
            "raw URL mode must render the full URL including the user code, got:\n{text}"
        );
    }

    #[test]
    fn raw_url_mode_centers_url_that_fits_on_one_line() {
        let _theme = crate::theme::cache::pin_theme();
        let area = Rect::new(0, 0, 80, 40);
        let mut buf = Buffer::empty(area);
        let theme = Theme::current();
        let url = "https://accounts.x.ai/oauth2/device?user_code=WXYZ-1234";

        render_welcome_authenticating(
            area,
            &mut buf,
            &theme,
            0,
            Some(url),
            AuthMode::Device,
            "",
            0,
            None,
            true, // show_raw_url
        );

        let text = buffer_text(&buf);
        let url_line = text
            .lines()
            .find(|l| l.contains("https://"))
            .expect("raw URL mode must render the URL");
        // Whole URL on one line, not wrapped.
        assert!(url_line.contains(url), "URL must be intact: {url_line:?}");
        // Centered: leading pad within 1 cell of trailing pad (integer split).
        let lead = url_line.len() - url_line.trim_start().len();
        let trail = url_line.len() - url_line.trim_end().len();
        assert!(
            lead > 0 && lead.abs_diff(trail) <= 1,
            "URL must be horizontally centered, lead={lead} trail={trail}:\n{text}"
        );
    }

    #[test]
    fn raw_url_mode_uses_full_width_for_long_urls() {
        let _theme = crate::theme::cache::pin_theme();
        let area = Rect::new(0, 0, 40, 40);
        let mut buf = Buffer::empty(area);
        let theme = Theme::current();
        // 40-col terminal; a URL longer than one row must wrap at the exact screen edge with no leading spaces so copy-paste stays intact
        let url = "https://accounts.x.ai/oauth2/device?user_code=WXYZ-1234&extra=0123456789";

        render_welcome_authenticating(
            area,
            &mut buf,
            &theme,
            0,
            Some(url),
            AuthMode::Device,
            "",
            0,
            None,
            true, // show_raw_url
        );

        let text = buffer_text(&buf);
        let mut lines = text.lines();
        let first = lines
            .by_ref()
            .find(|l| l.contains("https://"))
            .expect("raw URL mode must render the URL");
        let second = lines.next().expect("URL must wrap to a second row");
        // The first row is flush against both edges (full width); the remainder starts at column 0 on the next row
        assert_eq!(
            first,
            &url[..40],
            "long URL row must span the full terminal width:\n{text}"
        );
        assert!(
            second.starts_with(&url[40..]),
            "wrapped remainder must start at column 0:\n{text}"
        );
    }

    #[test]
    fn command_auth_arm_shows_url_and_waiting() {
        let _theme = crate::theme::cache::pin_theme();
        let area = Rect::new(0, 0, 80, 40);
        let mut buf = Buffer::empty(area);
        let theme = Theme::current();
        let url = "https://accounts.x.ai/oauth2/authorize?client_id=grok";

        let (copy_rect, fallback_rect) = render_welcome_authenticating(
            area,
            &mut buf,
            &theme,
            0,
            Some(url),
            AuthMode::Command,
            "", // auth_code_input — unused
            0,
            None,  // clipboard_delivery
            false, // show_raw_url
        );

        let text = buffer_text(&buf);
        assert!(
            text.contains("A browser window will open"),
            "command arm must show the auth header, got:\n{text}"
        );
        assert!(
            text.contains("Waiting for login to complete"),
            "command arm must show the waiting status, got:\n{text}"
        );
        // No device code; that's device-flow only
        assert!(
            !text.contains("Make sure your browser shows this code"),
            "command arm must NOT show the device-code caption, got:\n{text}"
        );
        // No manual-paste box in command mode
        assert!(
            !text.contains("Paste your token"),
            "command arm must NOT render the token paste box, got:\n{text}"
        );
        // Copy and fallback links are clickable
        assert!(
            copy_rect.is_some(),
            "command arm must expose a copy hit-rect"
        );
        assert!(
            fallback_rect.is_some(),
            "command arm must expose a show-full-URL hit-rect"
        );
    }

    fn long_ann() -> fuigo_announcements::RemoteAnnouncement {
        fuigo_announcements::RemoteAnnouncement {
            title: Some("Security policy".into()),
            message: Some(
                "Report security incidents to the security team promptly through \
the usual channels. "
                    .repeat(60),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn announcement_expands_for_long_message() {
        // Wide and tall enough for the hero box; the measured info slot grows when expanded
        let area = Rect::new(0, 0, 120, 60);
        let a = long_ann();
        let collapsed = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            announcement: Some(&a),
            ..Default::default()
        });
        let expanded = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            announcement: Some(&a),
            expanded: true,
            ..Default::default()
        });
        assert!(collapsed.has_hero_box() && expanded.has_hero_box());
        // Collapsed is title (1) + 2 wrapped lines; expanded shows much more.
        assert_eq!(collapsed.hero_info.height, 3);
        assert!(
            expanded.hero_info.height > collapsed.hero_info.height,
            "expanded {} should exceed collapsed {}",
            expanded.hero_info.height,
            collapsed.hero_info.height
        );
    }

    #[test]
    fn announcement_equal_for_short_message() {
        let area = Rect::new(0, 0, 120, 60);
        let a = fuigo_announcements::RemoteAnnouncement {
            title: Some("FYI".into()),
            message: Some("All good.".into()),
            ..Default::default()
        };
        let collapsed = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            announcement: Some(&a),
            ..Default::default()
        });
        let expanded = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            announcement: Some(&a),
            expanded: true,
            ..Default::default()
        });
        // Title (1) + a single wrapped line, identical whether expanded or not.
        assert_eq!(collapsed.hero_info.height, 2);
        assert_eq!(collapsed.hero_info.height, expanded.hero_info.height);
    }

    #[test]
    fn announcement_clamped_in_short_box() {
        let tall = Rect::new(0, 0, 120, 60);
        let short = Rect::new(0, 0, 120, 30);
        let a = long_ann();
        let tall_expanded = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: tall,
            menu_height: 4,
            announcement: Some(&a),
            expanded: true,
            ..Default::default()
        });
        let short_expanded = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: short,
            menu_height: 4,
            announcement: Some(&a),
            expanded: true,
            ..Default::default()
        });
        assert!(tall_expanded.has_hero_box() && short_expanded.has_hero_box());
        // The short box clamps the expansion below the tall-box height...
        assert!(
            short_expanded.hero_info.height < tall_expanded.hero_info.height,
            "short {} should be clamped below tall {}",
            short_expanded.hero_info.height,
            tall_expanded.hero_info.height
        );
        // ...and the clamped height still keeps the hero box within the area.
        assert!(
            hero_box::min_content_height(0, 4, 0, short_expanded.hero_info.height) <= short.height
        );
    }

    #[test]
    fn no_announcement_uses_changelog_for_info_slot() {
        // Without an announcement the info slot falls back to the changelog height (0 here, so the slot is empty)
        let area = Rect::new(0, 0, 120, 60);
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area: area,
            menu_height: 4,
            ..Default::default()
        });
        assert_eq!(layout.hero_info.height, 0);
    }

    #[test]
    fn stacked_info_width_clamps_to_available() {
        // Min menu width is MENU_MIN_WIDTH, capped at the available (inset) slot.
        let unclamped = STACKED_COLUMN_WIDTH.max(30).max(MENU_MIN_WIDTH);
        assert_eq!(stacked_info_width(200, 50, MENU_MIN_WIDTH), unclamped);
        assert_eq!(stacked_info_width(40, 50, MENU_MIN_WIDTH), 40);
    }

    #[test]
    fn stacked_expanded_announcement_allocates_slot() {
        // Narrow terminal, so the stacked layout applies
        // A long expanded announcement must still get a nonzero info slot wherever the column has room
        // Regression: over-reserving once collapsed the whole slot to zero, hiding it
        let a = long_ann();
        for height in 20u16..=60 {
            let area = Rect::new(0, 0, 59, height);
            assert!(area.width < hero_box::HERO_BOX_MIN_WIDTH);
            let layout = WelcomeLayout::compute(WelcomeLayoutInput {
                content_area: area,
                menu_height: 4,
                announcement: Some(&a),
                expanded: true,
                ..Default::default()
            });
            assert!(!layout.has_hero_box());
            let budget = stacked_info_budget(area, 0, 4, 0, false);
            if budget > 0 {
                assert!(
                    layout.changelog.height > 0,
                    "height {height}: stacked slot dropped to 0 with budget {budget}"
                );
            }
        }
    }

    // --- Access gate: the removed competitor-subscription funnel ---
    // The gate used to paint a clickable link line under the message, defaulting to the upstream
    // vendor's own plan page with a referral tag, and to headline "SuperGrok subscription required"
    // when the server sent no copy. Both are gone; these pin that they stay gone.

    /// With no server gate copy the screen states the block in our own words and names no product.
    #[test]
    fn access_gate_default_message_states_the_block_and_sells_nothing() {
        let auth = AuthState::Done;
        let trust = TrustState::Done;
        let mut params = render_params(&auth, &trust, None);
        params.has_access = false;
        params.gate = None;

        let text = render_done_text(&params);
        assert!(
            text.contains("This account does not have access."),
            "{text}"
        );
        let lower = text.to_ascii_lowercase();
        for marketed in ["supergrok", "subscription required", "upgrade subscription"] {
            assert!(
                !lower.contains(marketed),
                "gate markets {marketed:?}:\n{text}"
            );
        }
    }

    /// The gate paints no URL line — not the vendor default it used to, and not one a server sends.
    #[test]
    fn access_gate_paints_no_url_line() {
        let auth = AuthState::Done;
        let trust = TrustState::Done;
        let gate = fuigo_shell::auth::GateInfo {
            message: "Your account is not enabled for this workspace.".into(),
        };
        let mut params = render_params(&auth, &trust, None);
        params.has_access = false;
        params.gate = Some(&gate);

        let text = render_done_text(&params);
        assert!(text.contains("Your account is not enabled"), "{text}");
        for url_ish in ["http://", "https://", "grok.com", ".com/"] {
            assert!(
                !text.contains(url_ish),
                "gate screen painted a link ({url_ish:?}):\n{text}"
            );
        }
    }

    /// The gate menu offers Logout and Quit and nothing else; ctrl+g is not advertised.
    #[test]
    fn access_gate_menu_offers_only_logout_and_quit() {
        let auth = AuthState::Done;
        let trust = TrustState::Done;
        let mut params = render_params(&auth, &trust, None);
        params.has_access = false;

        let text = render_done_text(&params);
        assert!(text.contains("Logout"), "{text}");
        assert!(text.contains("Quit"), "{text}");
        assert!(!text.contains("ctrl+g"), "{text}");
    }

    fn rects_intersect(a: Rect, b: Rect) -> bool {
        a.width > 0 && a.height > 0 && b.width > 0 && b.height > 0 && a.intersects(b)
    }

    /// Layout for the idle signed-in screen the way `render_welcome_done` builds it: four menu rows, a one-row composer.
    fn idle_layout(width: u16, height: u16) -> (Rect, WelcomeLayout) {
        // Top margin, top bar and bottom margin take three rows from the terminal
        let content_area = Rect::new(0, 2, width, height.saturating_sub(3));
        let layout = WelcomeLayout::compute(WelcomeLayoutInput {
            content_area,
            menu_height: 4,
            ..Default::default()
        });
        (content_area, layout)
    }

    #[test]
    fn mark_and_text_never_intersect_across_terminal_sizes() {
        let mut saw_mark = 0;
        for width in (70..=220u16).step_by(5) {
            for height in 24..=60u16 {
                let (area, layout) = idle_layout(width, height);
                let text = [
                    layout.error,
                    layout.hero_box,
                    layout.hero_version,
                    layout.hero_subtitle,
                    layout.hero_info,
                    layout.hero_menu,
                    layout.tip,
                    layout.prompt,
                    layout.version,
                ];
                for (i, r) in text.iter().enumerate() {
                    assert!(
                        r.width == 0 || r.height == 0 || area.contains(r.as_position()) || i == 8,
                        "{width}x{height}: rect {i} {r:?} outside {area:?}"
                    );
                    assert!(
                        !rects_intersect(layout.hero_mark, *r),
                        "{width}x{height}: mark {:?} overlaps text rect {i} {r:?}",
                        layout.hero_mark
                    );
                }
                if layout.hero_mark.height > 0 {
                    saw_mark += 1;
                    assert!(
                        layout.hero_mark.width >= 24
                            && layout.hero_mark.bottom() <= layout.hero_box.y
                    );
                }
            }
        }
        assert!(
            saw_mark > 100,
            "the mark should fit at many sizes, saw {saw_mark}"
        );
    }

    /// Text has priority: whenever the hero layout is active the whole menu is laid out inside the column, whatever the mark does.
    #[test]
    fn menu_always_stays_visible_and_the_mark_yields_first() {
        for width in (70..=220u16).step_by(5) {
            for height in 24..=60u16 {
                let (_, layout) = idle_layout(width, height);
                assert!(
                    layout.has_hero_box(),
                    "{width}x{height}: text must always have the hero layout"
                );
                assert_eq!(
                    layout.hero_menu.height, 4,
                    "{width}x{height}: menu rows must all fit"
                );
                assert!(layout.hero_menu.bottom() <= layout.hero_box.bottom());
                assert!(
                    layout.hero_menu.bottom() <= layout.prompt.y,
                    "{width}x{height}: menu runs into the composer"
                );
            }
        }
        // The mark shrinks before it disappears: a larger terminal never has a smaller mask than a smaller one of equal width
        let rows = |h| idle_layout(120, h).1.hero_mark.height;
        assert!(rows(30) >= 12 || rows(30) == 0);
        assert!(rows(60) >= rows(40) && rows(40) >= rows(30));
        assert_eq!(
            rows(24),
            0,
            "no room at 24 rows: the mark yields, the menu stays"
        );
    }

    #[test]
    fn mark_slot_is_exactly_one_mask_tall() {
        for height in 24..=60u16 {
            let (_, layout) = idle_layout(160, height);
            if layout.hero_mark.height > 0 {
                assert!(
                    wind_mark::MASKS_ROWS.contains(&layout.hero_mark.height),
                    "{height}: {:?}",
                    layout.hero_mark
                );
            }
        }
    }

    /// Nothing paints a fill: every cell on the idle welcome screen has the theme background (the composer is the one box with its own).
    #[test]
    fn no_cell_has_a_fill_background_different_from_the_theme() {
        // `render_welcome` reads the process-global theme more than once; a sibling test that switches it mid-render
        // (the day theme's bg is Rgb(238,238,238)) paints later rows with another bg. Hold the pin for the whole body.
        let _theme_pin = crate::theme::cache::pin_theme();
        let theme = crate::theme::Theme::current();
        let auth_state = AuthState::Done;
        let trust_state = TrustState::Done;
        for (width, height) in [(160u16, 48u16), (100, 30)] {
            let params = render_params(&auth_state, &trust_state, None);
            let area = Rect::new(0, 0, width, height);
            let mut buf = Buffer::empty(area);
            let mut prompt = PromptWidget::new();
            let mut picker = PickerState::default();
            let _ = render_welcome(area, &mut buf, &params, &mut prompt, &mut picker);
            let mut odd = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    let bg = buf[(x, y)].bg;
                    if bg != theme.bg_base {
                        odd.push((x, y, bg));
                    }
                }
            }
            assert!(
                odd.is_empty(),
                "{width}x{height}: cells with a foreign background: {:?}",
                &odd[..odd.len().min(10)]
            );
        }
    }
}
