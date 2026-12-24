//! FFmpeg PATH probes and the "install ffmpeg" banner for inline video posters.

use crate::prompt_images::InlineMediaInfo;

pub const FFMPEG_HINT_TEXT: &str = "Install ffmpeg to view inline";

/// How long a failed probe is trusted before PATH is scanned again.
const FAILED_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Default)]
struct ProbeState {
    found: bool,
    failed_at: Option<std::time::Instant>,
    probing: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum ProbePlan {
    Answer(bool),
    /// Nothing is known yet, or the cached failure expired: answer "missing" now and probe on a background thread.
    ProbeBackground,
}

fn plan_probe(state: &mut ProbeState, now: std::time::Instant) -> ProbePlan {
    if state.found {
        return ProbePlan::Answer(true);
    }
    if state.probing {
        return ProbePlan::Answer(false);
    }
    match state.failed_at {
        Some(at) if now.duration_since(at) < FAILED_PROBE_TTL => ProbePlan::Answer(false),
        _ => {
            state.probing = true;
            ProbePlan::ProbeBackground
        }
    }
}

fn finish_probe(state: &mut ProbeState, available: bool, now: std::time::Instant) {
    state.probing = false;
    if available {
        state.found = true;
    } else {
        state.failed_at = Some(now);
    }
}

/// Caches the first success and re-probes a failure at most every [`FAILED_PROBE_TTL`], so installing ffmpeg mid-session still recovers posters.
/// Render calls this for every visible video placeholder and it never scans PATH itself: the first probe and every refresh run on a worker thread.
/// Until the first probe answers, ffmpeg counts as missing (the placeholder banner shows) and the next render after it finishes picks up the result.
pub fn ffmpeg_available() -> bool {
    #[cfg(test)]
    if let Some(v) = TEST_FFMPEG_OVERRIDE.with(|c| c.get()) {
        return v;
    }

    use std::sync::{Arc, Mutex, OnceLock};
    static STATE: OnceLock<Arc<Mutex<ProbeState>>> = OnceLock::new();
    let state = STATE.get_or_init(|| Arc::new(Mutex::new(ProbeState::default())));
    cached_available(state, || {
        fuigo_config::shell::is_command_available("ffmpeg")
    })
}

/// [`ffmpeg_available`] over an explicit state and probe, so the no-blocking contract is testable.
fn cached_available(
    state: &std::sync::Arc<std::sync::Mutex<ProbeState>>,
    probe: impl FnOnce() -> bool + Send + 'static,
) -> bool {
    let now = std::time::Instant::now();
    let plan = match state.lock() {
        Ok(mut s) => plan_probe(&mut s, now),
        Err(_) => return false,
    };
    match plan {
        ProbePlan::Answer(v) => v,
        ProbePlan::ProbeBackground => {
            let worker_state = std::sync::Arc::clone(state);
            let spawned = std::thread::Builder::new()
                .name("ffmpeg-probe".into())
                .spawn(move || {
                    let available = probe();
                    if let Ok(mut s) = worker_state.lock() {
                        finish_probe(&mut s, available, std::time::Instant::now());
                    }
                });
            if spawned.is_err()
                && let Ok(mut s) = state.lock()
            {
                finish_probe(&mut s, false, std::time::Instant::now());
            }
            false
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_FFMPEG_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_ffmpeg_available_for_test(available: bool) -> FfmpegTestGuard {
    TEST_FFMPEG_OVERRIDE.with(|c| c.set(Some(available)));
    FfmpegTestGuard
}

#[cfg(test)]
pub(crate) struct FfmpegTestGuard;

#[cfg(test)]
impl Drop for FfmpegTestGuard {
    fn drop(&mut self) {
        TEST_FFMPEG_OVERRIDE.with(|c| c.set(None));
    }
}

/// The first package manager found on PATH wins; when none is found the banner shows only the hint, no install line.
fn ffmpeg_install_candidates() -> &'static [(&'static str, &'static str)] {
    if cfg!(target_os = "macos") {
        &[("brew", "! brew install ffmpeg")]
    } else if cfg!(target_os = "windows") {
        &[
            ("winget", "! winget install ffmpeg"),
            ("choco", "! choco install ffmpeg"),
            ("scoop", "! scoop install ffmpeg"),
        ]
    } else {
        &[
            ("apt", "! sudo apt install ffmpeg"),
            ("apt-get", "! sudo apt-get install ffmpeg"),
            ("dnf", "! sudo dnf install ffmpeg"),
            ("pacman", "! sudo pacman -S ffmpeg"),
            ("zypper", "! sudo zypper install ffmpeg"),
            ("apk", "! sudo apk add ffmpeg"),
        ]
    }
}

/// Caches the first success and keeps re-probing failures, so installing a package manager mid-session recovers the install line.
pub fn ffmpeg_install_cmd() -> Option<&'static str> {
    #[cfg(test)]
    if let Some(v) = TEST_FFMPEG_INSTALL_CMD_OVERRIDE.with(|c| c.get()) {
        return v;
    }

    use std::sync::OnceLock;
    static FOUND: OnceLock<&'static str> = OnceLock::new();
    if let Some(cmd) = FOUND.get() {
        return Some(*cmd);
    }
    for (manager, cmd) in ffmpeg_install_candidates() {
        if fuigo_config::shell::is_command_available(manager) {
            let _ = FOUND.set(*cmd);
            return Some(*cmd);
        }
    }
    None
}

#[cfg(test)]
thread_local! {
    static TEST_FFMPEG_INSTALL_CMD_OVERRIDE: std::cell::Cell<Option<Option<&'static str>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_ffmpeg_install_cmd_for_test(
    cmd: Option<&'static str>,
) -> FfmpegInstallCmdTestGuard {
    TEST_FFMPEG_INSTALL_CMD_OVERRIDE.with(|c| c.set(Some(cmd)));
    FfmpegInstallCmdTestGuard
}

#[cfg(test)]
pub(crate) struct FfmpegInstallCmdTestGuard;

#[cfg(test)]
impl Drop for FfmpegInstallCmdTestGuard {
    fn drop(&mut self) {
        TEST_FFMPEG_INSTALL_CMD_OVERRIDE.with(|c| c.set(None));
    }
}

fn ffmpeg_hint_banner_rows() -> u16 {
    if ffmpeg_install_cmd().is_some() { 2 } else { 1 }
}

/// `(image_area, total)` rows for an inline-media preview.
/// Shared by the code that reserves entry height and the code that places the block, so the two cannot drift.
pub fn inline_media_reserved_rows(info: &InlineMediaInfo, content_width: u16) -> (u16, u16) {
    use crate::terminal::image::fit_image_to_cells;

    if info.is_video && !ffmpeg_available() {
        let banner_rows = ffmpeg_hint_banner_rows();
        return (banner_rows, banner_rows + 1);
    }
    let max_cols = content_width.saturating_sub(2);
    let max_rows = (content_width / 2).clamp(4, 20);
    let (_cols, rows) = fit_image_to_cells(info.width, info.height, max_cols, max_rows);
    (rows, rows + 3)
}

/// Narrowest column a video poster gets when several share a row (room for a useful image and its `[Open]   [Copy]`).
const MIN_THUMBNAIL_COLS: u16 = 24;

/// A still picture's small size, in picture cells (the frame adds one cell on every side).
pub const THUMBNAIL_MAX_COLS: u16 = 28;
pub const THUMBNAIL_MAX_ROWS: u16 = 8;
/// Columns between two small pictures sharing a row.
const THUMBNAIL_GAP: u16 = 2;

/// The pictures of one transcript entry that were clicked open: picture path to the row cap chosen at click time.
/// Empty means every picture is small.
pub type MediaExpanded = std::collections::HashMap<std::path::PathBuf, u16>;

/// How a picture is drawn: as it always was (video), a small framed thumbnail, or grown in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSize {
    Plain,
    Small,
    Expanded,
}

/// Where one image of [`inline_media_grid`] sits, relative to the block's content area below its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineMediaCell {
    /// Column offset of the image itself (a framed picture's frame starts one column before it).
    pub col: u16,
    /// Image width; `u16::MAX` for a video poster that has the whole width to itself.
    pub cols: u16,
    /// Rows above this image's padding row: the reserved rows of the grid rows before it.
    pub row: u16,
    /// Image rows.
    pub rows: u16,
    pub size: MediaSize,
}

/// Lay a block's images out. Videos keep the poster layout (as many to a row as fit at [`MIN_THUMBNAIL_COLS`] each).
/// Still images are small framed thumbnails side by side by their framed width, wrapping onto further rows; an
/// expanded one (a row cap in `expanded`) fills the content width up to that cap and takes a row of its own.
/// Every grid row reserves its tallest image plus the frame, padding and button rows.
/// Returns the cells and the total rows to reserve. Shared by the height reservation and the placement, so the two cannot drift.
pub fn inline_media_grid(
    infos: &[InlineMediaInfo],
    content_width: u16,
    expanded: &MediaExpanded,
) -> (Vec<InlineMediaCell>, u16) {
    if infos.iter().any(|info| info.is_video) {
        return poster_grid(infos, content_width);
    }
    use crate::terminal::image::fit_image_to_cells;
    let room = content_width.saturating_sub(2).max(1);
    let mut cells = Vec::with_capacity(infos.len());
    // The grid opens with one blank row: a prompt's text runs right up to where the grid starts
    let (mut x, mut top, mut band, mut after_expanded) = (0u16, 1u16, 0u16, false);
    for info in infos {
        let cap = expanded.get(&info.path).copied();
        let (max_cols, max_rows) = match cap {
            Some(cap) => (room, cap.max(1)),
            None => (THUMBNAIL_MAX_COLS.min(room), THUMBNAIL_MAX_ROWS),
        };
        // Fitted twice: the placement fits the image into exactly this box again, and rounding must agree so the frame hugs the image
        let (cols, rows) = fit_image_to_cells(info.width, info.height, max_cols, max_rows);
        let (cols, rows) = fit_image_to_cells(info.width, info.height, cols, rows);
        let framed = cols + 2;
        let frame_x = if x == 0 { 0 } else { x + THUMBNAIL_GAP };
        if band > 0 && (cap.is_some() || after_expanded || frame_x + framed > content_width) {
            top = top.saturating_add(band + 3);
            band = 0;
            x = 0;
        }
        let frame_x = if x == 0 { 0 } else { x + THUMBNAIL_GAP };
        cells.push(InlineMediaCell {
            col: frame_x + 1,
            cols,
            row: top,
            rows,
            size: if cap.is_some() {
                MediaSize::Expanded
            } else {
                MediaSize::Small
            },
        });
        x = frame_x + framed;
        band = band.max(rows);
        after_expanded = cap.is_some();
    }
    let total = if band > 0 {
        top.saturating_add(band + 3)
    } else {
        0
    };
    (cells, total)
}

fn poster_grid(infos: &[InlineMediaInfo], content_width: u16) -> (Vec<InlineMediaCell>, u16) {
    let per_row = usize::from((content_width / MIN_THUMBNAIL_COLS).max(1)).min(infos.len().max(1));
    let mut cells = Vec::with_capacity(infos.len());
    let mut top = 0u16;
    if per_row == 1 {
        for info in infos {
            let (rows, total) = inline_media_reserved_rows(info, content_width);
            cells.push(InlineMediaCell {
                col: 0,
                cols: u16::MAX,
                row: top,
                rows,
                size: MediaSize::Plain,
            });
            top = top.saturating_add(total);
        }
        return (cells, top);
    }
    let slot = content_width / per_row as u16;
    for row_infos in infos.chunks(per_row) {
        let rows = row_infos
            .iter()
            .map(|info| inline_media_reserved_rows(info, slot).0)
            .max()
            .unwrap_or(0);
        for k in 0..row_infos.len() {
            cells.push(InlineMediaCell {
                col: k as u16 * slot,
                cols: slot,
                row: top,
                rows,
                size: MediaSize::Plain,
            });
        }
        top = top.saturating_add(rows + 3);
    }
    (cells, top)
}

#[cfg(test)]
mod probe_cache_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn failed_probe_is_cached_then_refreshed_in_background() {
        let t0 = Instant::now();
        let mut st = ProbeState::default();
        assert_eq!(plan_probe(&mut st, t0), ProbePlan::ProbeBackground);
        // While the first probe runs, concurrent callers just get "missing"
        assert_eq!(plan_probe(&mut st, t0), ProbePlan::Answer(false));
        finish_probe(&mut st, false, t0);
        // Many render calls inside the TTL never scan PATH again
        for ms in [1u64, 500, 29_000] {
            assert_eq!(
                plan_probe(&mut st, t0 + Duration::from_millis(ms)),
                ProbePlan::Answer(false)
            );
        }
        // Expired: refresh off the render path, answer from the cache meanwhile
        let later = t0 + FAILED_PROBE_TTL + Duration::from_secs(1);
        assert_eq!(plan_probe(&mut st, later), ProbePlan::ProbeBackground);
        assert_eq!(plan_probe(&mut st, later), ProbePlan::Answer(false));
        finish_probe(&mut st, true, later);
        // Installing ffmpeg mid-session is picked up, and success is permanent
        assert_eq!(plan_probe(&mut st, later), ProbePlan::Answer(true));
    }

    /// The render path never waits on the probe, not even the first one: a probe stuck on a slow PATH leaves the caller with an immediate "missing".
    #[test]
    fn first_probe_never_blocks_the_caller() {
        use std::sync::{Arc, Mutex, mpsc};
        let state = Arc::new(Mutex::new(ProbeState::default()));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        // The probe stays stuck until the test lets go, so a caller that waited on it would hang here
        let first = cached_available(&state, move || {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
            true
        });
        assert!(!first, "unknown yet counts as missing");
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("probe runs on a worker");
        // Still probing: further calls answer immediately and start nothing new
        assert!(!cached_available(&state, || panic!("second probe")));
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cached_available(&state, || panic!("no re-probe once found")) {
            assert!(Instant::now() < deadline, "result never became visible");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_install_candidates_are_runnable_prompt_hints() {
        for (manager, cmd) in ffmpeg_install_candidates() {
            assert!(!manager.is_empty(), "empty manager name");
            assert!(cmd.starts_with("! "), "not prompt-runnable: {cmd:?}");
            assert!(cmd.contains("ffmpeg"), "missing package: {cmd:?}");
        }
    }

    #[test]
    fn ffmpeg_install_cmd_override_none_omits_command() {
        let _no_pm = set_ffmpeg_install_cmd_for_test(None);
        assert_eq!(ffmpeg_install_cmd(), None);
    }

    #[test]
    fn ffmpeg_install_cmd_override_some_returns_command() {
        let _pm = set_ffmpeg_install_cmd_for_test(Some("! brew install ffmpeg"));
        assert_eq!(ffmpeg_install_cmd(), Some("! brew install ffmpeg"));
    }

    fn media(is_video: bool) -> InlineMediaInfo {
        InlineMediaInfo {
            path: std::path::PathBuf::from("/tmp/x"),
            width: 640,
            height: 480,
            is_video,
            alt_text: String::new(),
            version: None,
        }
    }

    fn named(n: usize) -> InlineMediaInfo {
        InlineMediaInfo {
            path: std::path::PathBuf::from(format!("/tmp/{n}")),
            ..media(false)
        }
    }

    /// Rows the cells reserve: the tallest picture of each grid row plus the frame, padding and button rows.
    fn placed_rows(cells: &[InlineMediaCell]) -> u16 {
        cells.iter().map(|c| c.row + c.rows + 3).max().unwrap_or(0)
    }

    #[test]
    fn small_picture_is_capped_left_aligned_and_framed() {
        for width in [30u16, 80, 200] {
            let (cells, total) = inline_media_grid(&[media(false)], width, &MediaExpanded::new());
            let c = cells[0];
            assert!(
                c.cols <= THUMBNAIL_MAX_COLS && c.rows <= THUMBNAIL_MAX_ROWS,
                "{c:?}"
            );
            assert_eq!((c.col, c.row, c.size), (1, 1, MediaSize::Small));
            assert_eq!(total, c.rows + 4);
        }
    }

    #[test]
    fn small_pictures_sit_side_by_side_and_wrap() {
        let five = vec![media(false); 5];
        // 640x480 fits 21x8 small: 23 framed, two per row at 50 columns (23 + 2 + 23), then it wraps
        let (cells, total) = inline_media_grid(&five, 50, &MediaExpanded::new());
        assert_eq!(
            cells.iter().map(|c| c.col).collect::<Vec<_>>(),
            vec![1, 26, 1, 26, 1]
        );
        assert_eq!(
            cells.iter().map(|c| c.row).collect::<Vec<_>>(),
            vec![1, 1, 12, 12, 23]
        );
        assert_eq!(total, placed_rows(&cells));
        // Too narrow for a pair: one per row
        let (cells, _) = inline_media_grid(&five, 30, &MediaExpanded::new());
        assert!(cells.iter().all(|c| c.col == 1));
    }

    #[test]
    fn one_expanded_among_three_takes_a_row_and_only_it_grows() {
        let three = [named(0), named(1), named(2)];
        let expanded = MediaExpanded::from([(three[1].path.clone(), 20)]);
        let (small, _) = inline_media_grid(&three, 100, &MediaExpanded::new());
        let (cells, total) = inline_media_grid(&three, 100, &expanded);
        assert_eq!(cells[0], small[0]);
        assert_eq!(cells[1].size, MediaSize::Expanded);
        assert!(cells[1].cols > THUMBNAIL_MAX_COLS && cells[1].rows > THUMBNAIL_MAX_ROWS);
        assert_eq!(
            (cells[1].col, cells[1].row),
            (1, cells[0].row + cells[0].rows + 3)
        );
        // The third starts a row below the expanded one
        assert_eq!(
            (cells[2].col, cells[2].row),
            (1, cells[1].row + cells[1].rows + 3)
        );
        assert_eq!(cells[2].size, MediaSize::Small);
        assert_eq!(total, placed_rows(&cells));
    }

    /// Reserved rows equal placed rows for small, expanded and mixed at each width.
    #[test]
    fn reserved_rows_match_placed_rows() {
        let three = [named(0), named(1), named(2)];
        let mixed = MediaExpanded::from([(three[0].path.clone(), 12), (three[2].path.clone(), 30)]);
        let one = MediaExpanded::from([(three[1].path.clone(), 12)]);
        for width in [30u16, 80, 200] {
            for expanded in [MediaExpanded::new(), one.clone(), mixed.clone()] {
                let (cells, total) = inline_media_grid(&three, width, &expanded);
                assert_eq!(total, placed_rows(&cells), "width {width}");
            }
        }
    }

    #[test]
    fn video_keeps_the_poster_geometry() {
        let _ffmpeg = set_ffmpeg_available_for_test(true);
        let one = [media(true)];
        let (cells, total) = inline_media_grid(&one, 100, &MediaExpanded::new());
        let (rows, alone) = inline_media_reserved_rows(&one[0], 100);
        assert_eq!(
            cells,
            vec![InlineMediaCell {
                col: 0,
                cols: u16::MAX,
                row: 0,
                rows,
                size: MediaSize::Plain
            }]
        );
        assert_eq!(total, alone);
        let three = [media(true), media(true), media(true)];
        let (cells, _) = inline_media_grid(&three, 100, &MediaExpanded::new());
        assert!(cells.iter().all(|c| c.row == 0 && c.cols == 33));
    }

    #[test]
    fn reserved_rows_image_is_full_poster_plus_button() {
        let _no_ffmpeg = set_ffmpeg_available_for_test(false);
        let (image_rows, total_rows) = inline_media_reserved_rows(&media(false), 80);
        assert!(
            (4..=20).contains(&image_rows),
            "poster budget: {image_rows}"
        );
        assert_eq!(total_rows, image_rows + 3);
    }

    #[test]
    fn reserved_rows_video_shrinks_to_two_line_banner_with_install_cmd() {
        let _no_ffmpeg = set_ffmpeg_available_for_test(false);
        let _cmd = set_ffmpeg_install_cmd_for_test(Some("! brew install ffmpeg"));
        assert_eq!(inline_media_reserved_rows(&media(true), 80), (2, 3));
    }

    #[test]
    fn reserved_rows_video_shrinks_to_one_line_banner_without_install_cmd() {
        let _no_ffmpeg = set_ffmpeg_available_for_test(false);
        let _no_pm = set_ffmpeg_install_cmd_for_test(None);
        assert_eq!(inline_media_reserved_rows(&media(true), 80), (1, 2));
    }

    #[test]
    fn reserved_rows_video_is_full_poster_with_ffmpeg() {
        let _ffmpeg = set_ffmpeg_available_for_test(true);
        let (image_rows, total_rows) = inline_media_reserved_rows(&media(true), 80);
        assert!(
            (4..=20).contains(&image_rows),
            "poster budget: {image_rows}"
        );
        assert_eq!(total_rows, image_rows + 3);
    }
}
